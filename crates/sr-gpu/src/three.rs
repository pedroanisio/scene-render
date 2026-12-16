//! The 3D renderer: forward+ PBR shading with shadows, image-based lighting,
//! transmission, Gaussian splats, depth of field and lens distortion. Its
//! output enters the compositor as a layer.
//!
//! Lights are binned into 16 px screen tiles on the CPU and each fragment
//! walks its tile's list. Shadows use one depth-array texture holding every
//! shadow view. The main pass uses the selected raster sample count; transmissive surfaces
//! refract a mip-mapped copy of the opaque result composited over the
//! compositor's backdrop; splats are radix-sorted on the GPU and drawn back
//! to front; blended surfaces follow, sorted back to front.

pub(crate) mod cpu;
mod sort_cache;

use crate::asset_cache::{AssetCache, Charged};
use std::collections::HashMap;
use std::sync::Arc;

use bytemuck::Zeroable;
use glam::{Mat4, Vec3};
use sr_3d::camera::{CameraView, DepthMode};
use sr_3d::{AlphaMode, MaterialParams, Vertex};
use wgpu::util::DeviceExt;

use crate::resources::{grow, grow_bound, nth, Bound, Grown, FORMAT};

/// The multisampled targets of the 3D pass: each format, the usages it is created with and the capabilities it is
/// drawn with at the highest `antialias3d` (4x multisampling, and resolving the colour into a single-sampled texture).
pub(crate) const MULTISAMPLED: [(wgpu::TextureFormat, wgpu::TextureUsages, wgpu::TextureFormatFeatureFlags); 2] = [
    (
        FORMAT,
        wgpu::TextureUsages::RENDER_ATTACHMENT.union(wgpu::TextureUsages::TEXTURE_BINDING),
        wgpu::TextureFormatFeatureFlags::MULTISAMPLE_X4.union(wgpu::TextureFormatFeatureFlags::MULTISAMPLE_RESOLVE),
    ),
    (
        wgpu::TextureFormat::Depth32Float,
        wgpu::TextureUsages::RENDER_ATTACHMENT.union(wgpu::TextureUsages::TEXTURE_BINDING),
        wgpu::TextureFormatFeatureFlags::MULTISAMPLE_X4,
    ),
];
const TILE: u32 = 16;
const MAX_PER_TILE: usize = 63;
const UNIFORM_ALIGN: u64 = 256;
const SHADOW_BUDGET: u64 = 512 << 20;
/// The largest shadow map a software rasteriser draws: it shades every shadow texel on the CPU, and a 2048² map
/// costs four times a 1024² one.
const SOFTWARE_SHADOW_MAP: u32 = 1024;

/// The side of the shadow maps of `layers` views asked at `asked` texels: halved while the array exceeds
/// [`SHADOW_BUDGET`] (down to 64), and at most [`SOFTWARE_SHADOW_MAP`] on a software adapter.
fn shadow_map_size(asked: u32, layers: u32, software: bool) -> u32 {
    let mut size = asked;
    while size > 64 && (size as u64).pow(2) * 4 * layers as u64 > SHADOW_BUDGET {
        size /= 2;
    }
    if software {
        size.min(SOFTWARE_SHADOW_MAP)
    } else {
        size
    }
}

/// Bytes of meshes and textures a frame does not draw that the engine keeps for a later frame, each kind apart.
pub const IDLE_ASSET_BUDGET: u64 = 256 << 20;
/// The blurred occlusion: one channel, as filterable as the colour targets.
const AO_FORMAT: wgpu::TextureFormat = wgpu::TextureFormat::R16Float;
/// Shadow arrays kept between renders. One: a miss reuses its texture, so a pass whose casters change every frame
/// holds no more memory than the pool would.
const KEPT_SHADOW_MAPS: usize = 1;

/// A shadow array kept from an earlier render and the key of what it holds.
struct KeptShadow {
    key: u64,
    tex: wgpu::Texture,
    /// The casters' meshes, held so that no other mesh takes an address the key hashes.
    _meshes: Vec<Arc<MeshGpu>>,
}
const IES_W: usize = 128;
const IES_ROWS: usize = 32;

/// A mesh on the GPU.
pub struct MeshGpu {
    pub vbuf: wgpu::Buffer,
    pub ibuf: wgpu::Buffer,
    pub count: u32,
    /// The vertices and indices on the CPU (the path tracer builds its BVH from them).
    pub cpu: Arc<(Vec<Vertex>, Vec<u32>)>,
    /// Object-space bounds.
    pub lo: Vec3,
    pub hi: Vec3,
}

impl Charged for MeshGpu {
    /// The host copy and the vertex and index buffers.
    fn bytes(&self) -> u64 {
        let (v, i) = (self.cpu.0.len() as u64, self.cpu.1.len() as u64);
        2 * (v * std::mem::size_of::<Vertex>() as u64 + i * 4)
    }
}

/// A texture on the GPU (with mips).
pub struct TexGpu {
    pub view: wgpu::TextureView,
    pub key: u64,
    /// Size on the GPU (the source's, reduced to the device's limit).
    pub size: [u32; 2],
    /// Base-level RGBA8 pixels retained for ray tracing and displacement.
    pub rgba: Arc<[u8]>,
    pub srgb: bool,
    pub sampler: Option<sr_3d::sampling::TextureSampler>,
}

impl Charged for TexGpu {
    /// The retained base level and the texture with its mips.
    fn bytes(&self) -> u64 {
        self.rgba.len() as u64 + u64::from(self.size[0]) * u64::from(self.size[1]) * 4 * 4 / 3
    }
}

impl TexGpu {
    /// Samples the retained base level in linear colour using the texture sampler.
    pub fn sample(&self, uv: [f32; 2]) -> [f32; 4] {
        self.sampler.unwrap_or_default().sample(self.size, uv, |x, y| {
            let offset = (y as usize * self.size[0] as usize + x as usize) * 4;
            std::array::from_fn(|i| {
                let v = self.rgba[offset + i] as f32 / 255.0;
                if self.srgb && i < 3 {
                    sr_3d::material::srgb_to_linear(v)
                } else {
                    v
                }
            })
        })
    }
}

/// A prefiltered environment on the GPU.
pub struct EnvGpu {
    /// Prefiltered radiance for lighting (roughness by mip).
    pub view: wgpu::TextureView,
    /// The visible sky at the source's resolution.
    pub sky: wgpu::TextureView,
    pub mips: u32,
    pub sh: [[f32; 3]; 9],
    /// Mip 0 of `view` as the shader reads it: width, height and f16-rounded rgba texels (for the CPU tracer).
    #[allow(dead_code)] // read by the CPU tracer once it has a caller
    pub(crate) mip0: Arc<(u32, u32, Vec<[f32; 4]>)>,
}

/// Splats on the GPU (model space).
pub struct SplatGpu {
    pub buf: wgpu::Buffer,
    /// Spherical-harmonic coefficients (48 floats a splat), or one dummy entry.
    pub sh: wgpu::Buffer,
    pub sh_degree: u32,
    pub cpu: Arc<[[f32; 16]]>,
    pub cpu_sh: Arc<[[f32; 48]]>,
    pub n: u32,
    pub lo: Vec3,
    pub hi: Vec3,
}

/// Vertices of one draw.
pub enum MeshSrc {
    Cached(Arc<MeshGpu>),
    /// Deformed this frame (skinning, morphs): fresh vertices over the cached indices.
    Deformed(Vec<Vertex>, Arc<MeshGpu>),
}

impl MeshSrc {
    /// The vertices this draw uses (deformed ones when deformed) and the mesh's indices.
    pub fn cpu(&self) -> (&[Vertex], &[u32]) {
        match self {
            MeshSrc::Cached(m) => (&m.cpu.0, &m.cpu.1),
            MeshSrc::Deformed(v, m) => (v, &m.cpu.1),
        }
    }

    fn mesh(&self) -> &MeshGpu {
        match self {
            MeshSrc::Cached(m) | MeshSrc::Deformed(_, m) => m,
        }
    }

    fn bounds(&self) -> (Vec3, Vec3) {
        match self {
            Self::Cached(m) => (m.lo, m.hi),
            Self::Deformed(vertices, _) if vertices.is_empty() => (Vec3::ZERO, Vec3::ZERO),
            Self::Deformed(vertices, _) => {
                vertices.iter().fold((Vec3::splat(f32::MAX), Vec3::splat(f32::MIN)), |(lo, hi), v| {
                    let p = Vec3::from_array(v.pos);
                    (lo.min(p), hi.max(p))
                })
            }
        }
    }
}

/// Texture slots: base colour, normal, metallic-roughness, occlusion, emissive, displacement, and a planet's cloud
/// layer, which its ground reads for the clouds' shadow (the planets draft's rule 4). The cloud layer is bound in the
/// occlusion map's place, which a ground with one leaves it (a stage holds 16 sampled textures and the pass uses them
/// all). Last, a planet's ring strip, which the ring and its ground read through a storage buffer of its linear
/// texels (the planets draft's rule 5).
pub type Maps = [Option<Arc<TexGpu>>; 8];

/// One mesh draw.
pub struct Draw3 {
    pub mesh: MeshSrc,
    pub model: Mat4,
    pub material: MaterialParams,
    pub maps: Maps,
    pub opacity: f32,
    pub cast_shadow: bool,
    pub receive_shadow: bool,
    /// A shadow catcher: draws no colour of its own, only the darkening the shadow casters cause (SREP shadow-catcher).
    pub shadow_catcher: bool,
}

impl Draw3 {
    /// Triangles of the mesh.
    pub fn mesh_triangles(&self) -> u64 {
        self.mesh.mesh().count as u64 / 3
    }

    /// Whether the mesh's bounds, placed by the draw's model matrix, reach into the clip volume of `view_proj`
    /// ([`box_in_view`]).
    pub fn in_view(&self, view_proj: Mat4) -> bool {
        box_in_view(view_proj * self.model, self.mesh.bounds())
    }

    /// The metallic the draw shades with: the material's factor, times the mean blue channel of its
    /// metallic-roughness map when it has one (at most 4,096 texels sampled); none for an unlit material, which
    /// reflects nothing, and for a shadow catcher, which draws no colour of its own.
    pub fn metallic(&self) -> Option<f32> {
        if self.material.unlit || self.shadow_catcher {
            return None;
        }
        let factor = self.material.metallic.clamp(0.0, 1.0);
        let Some(map) = &self.maps[2] else { return Some(factor) };
        let texels = map.rgba.len() / 4;
        if texels == 0 {
            return Some(factor);
        }
        let step = texels.div_ceil(4096);
        let (sum, n) =
            (0..texels).step_by(step).fold((0u64, 0u64), |(s, n), k| (s + map.rgba[4 * k + 2] as u64, n + 1));
        Some(factor * sum as f32 / (255.0 * n as f32))
    }
}

/// Whether a box, its eight corners mapped to clip space by `to_clip`, reaches into the clip volume (reverse-Z: depth
/// from 0 at the far plane to w at the near one): false only when every corner lies beyond the same plane of the volume.
/// This is the usual conservative frustum test: a box that misses the volume near one of its edges still counts as in.
pub fn box_in_view(to_clip: Mat4, (lo, hi): (Vec3, Vec3)) -> bool {
    let corners: [glam::Vec4; 8] = std::array::from_fn(|k| {
        let pick = |bit: usize, a: f32, b: f32| if k & bit == 0 { a } else { b };
        to_clip * Vec3::new(pick(1, lo.x, hi.x), pick(2, lo.y, hi.y), pick(4, lo.z, hi.z)).extend(1.0)
    });
    let beyond = |plane: fn(glam::Vec4) -> bool| corners.iter().all(|c| plane(*c));
    !(beyond(|c| c.x < -c.w)
        || beyond(|c| c.x > c.w)
        || beyond(|c| c.y < -c.w)
        || beyond(|c| c.y > c.w)
        || beyond(|c| c.z < 0.0)
        || beyond(|c| c.z > c.w))
}

/// The metallic at and above which a draw is reported when its 3D pass has no environment image. In this renderer's
/// shading (three.wgsl) a surface's diffuse response is albedo · (1 − metallic), and its specular reflectance at normal
/// incidence is f0 = mix(0.04, albedo, metallic) at the default ior of 1.5. The diffuse part shows the form under any
/// light; the specular part shows only what there is to reflect: a uniform colour from ambient light or from a dome
/// without an image, and highlights from punctual lights. The two parts are equal at metallic = (a − 0.04) / (2a − 0.04)
/// for an albedo a: 0.44 at a = 0.2, 0.48 at 0.5, 0.49 at 1. From 0.5 the reflection outweighs the diffuse response
/// whatever the albedo, so the surface reads mostly as the environment it does not have.
pub const METALLIC_NEEDS_ENVIRONMENT: f32 = 0.5;

/// Splats one storage binding of the device holds: 64 bytes each, 192 with spherical harmonics.
pub fn splat_capacity(limits: &wgpu::Limits, sh: bool) -> u64 {
    limits.max_storage_buffer_binding_size.min(limits.max_buffer_size) / if sh { 192 } else { 64 }
}

/// The note for a splat set of `total` of which the device holds `kept`.
pub fn splat_note(total: u64, kept: u64) -> Option<String> {
    (kept < total).then(|| {
        format!("{} of {total} Gaussian splats are not drawn: this device holds {kept} in one buffer", total - kept)
    })
}

/// A `w`×`h` image's size reduced, in proportion, to at most `cap` a side.
pub fn fit_texture(w: u32, h: u32, cap: u32) -> [u32; 2] {
    let m = w.max(h);
    if m <= cap {
        return [w, h];
    }
    [w, h].map(|v| ((v as u64 * cap as u64 / m as u64) as u32).max(1))
}

/// Which lights get shadow views: a view is a layer of one depth array, so once the device's
/// `max_layers` are taken the remaining lights light without shadows. A point light takes six
/// views, a directional one four cascades (one view under an orthographic camera), a spot one.
pub fn shadow_casters(lights: &[Light3], cascades: bool, max_layers: u32) -> Vec<bool> {
    let mut used = 0u32;
    lights
        .iter()
        .map(|l| {
            let views = match l.kind {
                _ if !l.cast_shadow => return false,
                LightKind::Ambient => return false,
                LightKind::Directional if cascades => 4,
                LightKind::Directional | LightKind::Spot => 1,
                _ => 6,
            };
            let fits = used + views <= max_layers;
            if fits {
                used += views;
            }
            fits
        })
        .collect()
}

/// The note for shadow-casting lights that [`shadow_casters`] leaves without shadows.
pub fn shadow_note(lights: &[Light3], cascades: bool, max_layers: u32) -> Option<String> {
    let cast = shadow_casters(lights, cascades, max_layers);
    let lost = lights.iter().zip(&cast).filter(|(l, c)| l.cast_shadow && l.kind != LightKind::Ambient && !**c).count();
    (lost > 0)
        .then(|| format!("{lost} light(s) cast no shadows: their shadow views exceed the {max_layers} this device has"))
}

/// Light kinds, as the shader numbers them.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LightKind {
    Ambient = 0,
    Directional = 1,
    Point = 2,
    Spot = 3,
    Rect = 4,
    Disk = 5,
    Sphere = 6,
}

/// One light (dome lights become the environment).
#[derive(Clone, Debug)]
pub struct Light3 {
    pub kind: LightKind,
    pub pos: Vec3,
    /// Direction of travel (unit).
    pub dir: Vec3,
    /// Right axis (unit), for IES azimuth.
    pub right: Vec3,
    /// Linear colour × intensity × 2^exposure.
    pub color: Vec3,
    /// Scene units; 0 = unbounded.
    pub range: f32,
    pub falloff: f32,
    pub cos_outer: f32,
    pub cos_inner: f32,
    pub cast_shadow: bool,
    pub softness: f32,
    pub bias: f32,
    pub map_size: u32,
    /// width, height, radius.
    pub size: [f32; 3],
    pub ies: Option<Arc<Vec<f32>>>,
    pub affects_diffuse: bool,
    pub affects_specular: bool,
    /// Screen-space contact-shadow length in scene units (0: off).
    pub contact: f32,
}

/// The dome environment.
pub struct Env3 {
    pub env: Arc<EnvGpu>,
    pub intensity: f32,
    /// Environment → world rotation: the dome's yaw, pitch and roll.
    pub rotation: Mat4,
    pub visible: bool,
    /// A procedural sky (SREP 71): `env` is its baked image for lighting, and the visible background and the path
    /// tracer evaluate the sky itself.
    pub sky: Option<sr_3d::sky::Sky>,
    /// A physical sky's discs (`sr_3d::physical_sky::PhysicalSky::uniforms`): `env` lights with the sky and the
    /// sun's power, its visible image holds the sky alone, and the raster background draws the discs over it. The
    /// path tracer sees `env` alone.
    pub physical: Option<[[f32; 4]; 5]>,
    /// A physical sky's aerial perspective and height fog on the surfaces of this pass's camera (rules 10 and 11).
    pub aerial: Option<Arc<AerialGpu>>,
}

/// The physical-sky draft's rules 10 and 11 for one camera (`sr_3d::aerial`): the frame's uniforms, the aerial volume
/// packed along z as its radiance slices then its transmittance slices, and the fog's horizon table.
pub struct AerialGpu {
    pub uniforms: [[f32; 4]; 2],
    pub(crate) volume: wgpu::TextureView,
    pub(crate) horizon: wgpu::TextureView,
}

/// A planet's atmosphere shell for one eye (`sr_3d::planet_shell::PlanetShell`): its table, which the background and
/// the stars read for the rays that meet no surface, and its march to the surfaces, which takes the dome's aerial
/// perspective's place.
pub struct PlanetShellGpu {
    pub(crate) table: wgpu::Buffer,
    /// The table as the path tracer binds it (its sampled textures leave room for one more, its storage buffers not).
    pub(crate) texture: wgpu::TextureView,
    pub aerial: Arc<AerialGpu>,
}

/// One star of a dome light's field (the star-fields draft): its world direction, and its flux per channel with
/// the radius of its disc in pixels of the pass.
#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq, bytemuck::Pod, bytemuck::Zeroable)]
pub struct StarInstance {
    pub dir: [f32; 4],
    /// rgb flux, w the disc's radius in pixels.
    pub rgb: [f32; 4],
}

/// Rule 5 of the star-fields draft over a pass: the coverage of the constellation labels or boundaries, one byte a
/// pixel of the pass, rows first, and their grey.
#[derive(Clone, Debug, PartialEq)]
pub struct StarOverlay {
    pub coverage: Vec<u8>,
    pub grey: [f32; 3],
}

/// One splat cloud.
pub struct SplatDraw {
    pub gpu: Arc<SplatGpu>,
    pub model: Mat4,
    pub opacity: f32,
}

/// Depth of field.
#[derive(Clone, Copy, Debug)]
pub struct Dof {
    /// CoC px = scale · |1/focus − 1/depth|.
    pub coc_scale: f32,
    pub focus: f32,
    pub max_coc: f32,
    pub blades: u32,
}

/// Everything one 3D pass draws.
pub struct Scene3 {
    pub cam: CameraView,
    /// Maps the camera's frame clip space onto the target (offscreens); identity at the root.
    pub clip_fix: Mat4,
    pub size: [u32; 2],
    pub exposure: f32,
    pub dof: Option<Dof>,
    pub lens_k1: f32,
    pub draws: Vec<Draw3>,
    pub lights: Vec<Light3>,
    pub env: Option<Env3>,
    /// The dome light's star field, drawn behind every surface.
    pub stars: Vec<StarInstance>,
    /// Its constellation labels or boundaries, drawn with it.
    pub star_overlay: Option<StarOverlay>,
    pub splats: Vec<SplatDraw>,
    /// Participating media in the same world and depth system as surface geometry.
    pub volumes: Vec<crate::volume::VolumeDraw>,
    /// Encode the output with the sRGB curve (working spaces that blend on encoded values).
    pub encode_srgb: bool,
    /// Screen-space ambient occlusion: radius (scene units) and intensity.
    pub ao: Option<[f32; 2]>,
    /// Screen-space reflections.
    pub ssr: bool,
    /// Path trace instead of rasterising.
    pub path: Option<crate::pathtrace::PathOpts>,
    /// Trace the geodesics of a black hole instead: nothing else of the scene is drawn.
    pub geodesic: Option<crate::geodesic::GeodesicScene>,
    /// A planet's atmosphere shell (the planets draft's rule 6), seen from this pass's eye.
    pub planet_shell: Option<Arc<PlanetShellGpu>>,
}

impl Scene3 {
    /// Whether rendering reads what lies behind the pass: glass refracts it, and the path tracer shows it where a
    /// path meets nothing but glass. The geodesic tracer draws the black hole's sky alone.
    pub fn reads_backdrop(&self) -> bool {
        self.geodesic.is_none()
            && (self.path.is_some()
                || !self.volumes.is_empty()
                || self.draws.iter().any(|d| d.material.transmission > 0.0 && !d.material.unlit))
    }

    /// Identity of a self-contained raster pass for contrast counterfactuals.
    /// Hash resolved geometry and shader inputs, not frame time or node ids:
    /// shutter samples and simulated geometry can differ at the same time.
    /// External textures, media and backdrop-dependent transmission stay uncached.
    pub(crate) fn contrast_cache_key(&self) -> Option<[u8; 32]> {
        use sha2::{Digest, Sha256};
        let Self {
            cam,
            clip_fix,
            size,
            exposure,
            dof,
            lens_k1,
            draws,
            lights,
            env,
            stars,
            star_overlay,
            splats,
            volumes,
            encode_srgb,
            ao,
            ssr,
            path,
            geodesic,
            planet_shell,
        } = self;
        if env.is_some()
            || planet_shell.is_some()
            || !stars.is_empty()
            || star_overlay.is_some()
            || !splats.is_empty()
            || !volumes.is_empty()
            || path.is_some()
            || geodesic.is_some()
        {
            return None;
        }
        let CameraView { view, proj, eye, focal_px, near, far, orthographic, depth } = cam;
        let mut hash = Sha256::new();
        hash.update(b"contrast-raster-v1");
        hash.update(bytemuck::cast_slice(size));
        for matrix in [view, proj, clip_fix] {
            hash.update(bytemuck::cast_slice(&matrix.to_cols_array()));
        }
        hash.update(bytemuck::cast_slice(&[eye.x, eye.y, eye.z, *focal_px, *near, *far, *exposure, *lens_k1]));
        hash.update([*orthographic as u8, *encode_srgb as u8, *ssr as u8, dof.is_some() as u8, ao.is_some() as u8]);
        hash.update([*depth as u8]);
        if let Some(Dof { coc_scale, focus, max_coc, blades }) = dof {
            hash.update(bytemuck::cast_slice(&[*coc_scale, *focus, *max_coc]));
            hash.update(blades.to_le_bytes());
        }
        if let Some(ao) = ao {
            hash.update(bytemuck::cast_slice(ao));
        }
        hash.update((draws.len() as u64).to_le_bytes());
        for Draw3 { mesh, model, material, maps, opacity, cast_shadow, receive_shadow, shadow_catcher } in draws {
            if maps.iter().any(Option::is_some) || material.transmission != 0.0 || material.foam_mix.is_some() {
                return None;
            }
            let (vertices, indices) = mesh.cpu();
            hash.update([matches!(mesh, MeshSrc::Deformed(..)) as u8]);
            hash.update((vertices.len() as u64).to_le_bytes());
            hash.update(bytemuck::cast_slice(vertices));
            hash.update((indices.len() as u64).to_le_bytes());
            hash.update(bytemuck::cast_slice(indices));
            let gpu = mesh.mesh();
            hash.update(gpu.count.to_le_bytes());
            hash.update(bytemuck::cast_slice(&[gpu.lo.x, gpu.lo.y, gpu.lo.z, gpu.hi.x, gpu.hi.y, gpu.hi.z]));
            hash.update(bytemuck::cast_slice(&model.to_cols_array()));
            hash.update(bytemuck::bytes_of(&material_u(material, maps)));
            hash.update(opacity.to_le_bytes());
            hash.update([*cast_shadow as u8, *receive_shadow as u8, *shadow_catcher as u8]);
        }
        hash.update((lights.len() as u64).to_le_bytes());
        for Light3 {
            kind,
            pos,
            dir,
            right,
            color,
            range,
            falloff,
            cos_outer,
            cos_inner,
            cast_shadow,
            softness,
            bias,
            map_size,
            size,
            ies,
            affects_diffuse,
            affects_specular,
            contact,
        } in lights
        {
            if ies.is_some() {
                return None;
            }
            hash.update((*kind as u32).to_le_bytes());
            hash.update(bytemuck::cast_slice(&[
                pos.x, pos.y, pos.z, dir.x, dir.y, dir.z, right.x, right.y, right.z, color.x, color.y, color.z, *range,
                *falloff, *cos_outer, *cos_inner, *softness, *bias, size[0], size[1], size[2], *contact,
            ]));
            hash.update(map_size.to_le_bytes());
            hash.update([*cast_shadow as u8, *affects_diffuse as u8, *affects_specular as u8]);
        }
        Some(hash.finalize().into())
    }
}

/// Bytes of the depth of field's aperture taps: 128 vec4s.
const APERTURE_BYTES: u64 = 128 * 16;

/// Counters for statistics and tests.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Stats3 {
    /// Objects prepared for at least one raster camera or shadow pass.
    pub prepared_objects: usize,
    /// Splat clouds whose depth order was computed this pass.
    pub splat_sorts: usize,
    /// Packed vertex/BVH buffer sets uploaded by the path tracer this pass.
    pub pt_geometry_uploads: usize,
    /// Texels (and IES profile values) the path tracer packed into its texture atlas this pass.
    pub pt_atlas_texels: usize,
    /// Scenes the CPU tracer built this pass: none when the GPU traced it or a kept one served.
    pub pt_cpu_scenes: usize,
    /// Buffers a rasterised pass made for its frame, lights, tiles, shadow matrices, objects, materials and object
    /// order: none when the set kept from an earlier pass holds them.
    pub buffers_created: usize,
    /// Material bind groups a rasterised pass made: none when every draw's maps had one from an earlier pass.
    pub material_binds_created: usize,
    pub draws: usize,
    pub triangles: u64,
    pub shadow_views: usize,
    pub splats: u64,
    pub transmissive: usize,
    pub tile_overflow: bool,
    /// Path tracer CPU seconds: scene assembly, BVH construction and buffer packing.
    pub pt_assemble_seconds: f64,
    pub pt_bvh_seconds: f64,
    pub pt_pack_seconds: f64,
    /// Size of the ambient-occlusion targets, when that pass ran.
    pub ao_size: Option<[u32; 2]>,
    /// Whether depth was resolved for the depth of field, and whether the transparent pass ran.
    pub depth_resolved: bool,
    pub transparent_pass: bool,
}

#[repr(C)]
#[derive(Clone, Copy, bytemuck::Pod, bytemuck::Zeroable)]
struct FrameU {
    view_proj: [[f32; 4]; 4],
    view: [[f32; 4]; 4],
    inv_view_proj: [[f32; 4]; 4],
    eye: [f32; 4],
    screen: [f32; 4],
    params: [f32; 4],
    params2: [f32; 4],
    dof: [f32; 4],
    post: [f32; 4],
    lens: [f32; 4],
    fx: [f32; 4],
    sh: [[f32; 4]; 9],
    env_rot: [[f32; 4]; 4],
    sky: [[f32; 4]; 5],
    aerial: [[f32; 4]; 2],
    /// 1 with a planet's atmosphere shell, unused ×3
    shell: [f32; 4],
}

#[repr(C)]
#[derive(Clone, Copy, bytemuck::Pod, bytemuck::Zeroable)]
struct LightU {
    pos: [f32; 4],
    dir: [f32; 4],
    color: [f32; 4],
    spot: [f32; 4],
    size: [f32; 4],
    flags: [f32; 4],
    right: [f32; 4],
}

#[repr(C)]
#[derive(Clone, Copy, bytemuck::Pod, bytemuck::Zeroable)]
struct MaterialU {
    base_color: [f32; 4],
    emissive: [f32; 4],
    p0: [f32; 4],
    p1: [f32; 4],
    p2: [f32; 4],
    p3: [f32; 4],
    attenuation: [f32; 4],
    sheen: [f32; 4],
    specular_color: [f32; 4],
    irid: [f32; 4],
    aniso: [f32; 4],
    uv: [f32; 4],
    /// unevenness, feature size, seed (bits), unused
    finish: [f32; 4],
    sampling: [[u32; 4]; 6],
    borders: [[f32; 4]; 6],
    /// SREP 71 subsurface: the profile's shape parameter d per channel (scene units), the lobe's weight
    sss: [f32; 4],
    /// the subsurface albedo (linear), unused
    sss_color: [f32; 4],
    /// the planets draft: the direction toward the Sun, the twilight band (degrees)
    planet: [f32; 4],
    /// the limb darkening's exponent per channel, flags (1 night mask, 2 limb darkening)
    planet_limb: [f32; 4],
    /// the cloud shadow: the world-to-layer rows with the direction toward the Sun in w, the shell's centre and
    /// equatorial radius (0: none), the body's flattening
    cloud: [[f32; 4]; 5],
    /// the rings: the world-to-body rows with the direction toward the Sun in w, the body's centre and equatorial
    /// radius, then its flattening, the annulus' inner and outer radii and the role (0 none, 1 the ring, 2 its ground)
    ring: [[f32; 4]; 5],
}

#[repr(C)]
#[derive(Clone, Copy, bytemuck::Pod, bytemuck::Zeroable)]
struct ObjectU {
    model: [[f32; 4]; 4],
    normal: [[f32; 4]; 4],
    params: [f32; 4],
    spacing: [f32; 4],
    padding: [[f32; 4]; 6],
}

#[repr(C)]
#[derive(Clone, Copy, bytemuck::Pod, bytemuck::Zeroable)]
struct SortU {
    n: u32,
    blocks: u32,
    shift: u32,
    pad: u32,
    view: [[f32; 4]; 4],
}

#[repr(C)]
#[derive(Clone, Copy, bytemuck::Pod, bytemuck::Zeroable)]
struct SplatObjU {
    model: [[f32; 4]; 4],
    /// Scene space to the splats' own space (for view directions of their SH colour).
    model_inv: [[f32; 4]; 4],
    /// opacity, SH degree, unused ×2
    params: [f32; 4],
}

fn pad(v: &mut Vec<u8>, bytes: &[u8]) -> u32 {
    let off = v.len() as u32;
    v.extend_from_slice(bytes);
    v.resize(v.len().div_ceil(UNIFORM_ALIGN as usize) * UNIFORM_ALIGN as usize, 0);
    off
}

fn push_object(bytes: &mut Vec<u8>, object: &ObjectU, limit: u64) -> Result<u32, String> {
    let size = std::mem::size_of::<ObjectU>();
    let next = bytes.len().checked_add(size).ok_or("3D instance object size overflow")?;
    if next as u64 > limit || next > u32::MAX as usize {
        return Err("3D instance objects exceed device storage buffer limit".into());
    }
    let offset = bytes.len() as u32;
    bytes.extend_from_slice(bytemuck::bytes_of(object));
    Ok(offset)
}

/// A planet's emission for the shaders (the planets draft's rule 3): the direction toward the Sun and the twilight
/// band, then the limb darkening's exponent per channel and the flags (1 night mask, 2 limb darkening).
pub(crate) fn planet_u(m: &MaterialParams) -> [[f32; 4]; 2] {
    let (night, limb) = m.planet.map_or((None, None), |p| (p.night, p.limb));
    let (d, twilight) = night.unwrap_or(([0.0; 3], 0.0));
    let a = limb.unwrap_or([0.0; 3]);
    [[d[0], d[1], d[2], twilight], [a[0], a[1], a[2], (night.is_some() as u32 | (limb.is_some() as u32) << 1) as f32]]
}

fn material_u(m: &MaterialParams, maps: &Maps) -> MaterialU {
    let mut bits = 0u32;
    for (k, t) in maps.iter().enumerate() {
        if t.is_some() {
            bits |= 1 << k;
        }
    }
    let mode = match m.alpha_mode {
        AlphaMode::Opaque => 0.0,
        AlphaMode::Mask => 1.0,
        AlphaMode::Blend => 2.0,
    };
    MaterialU {
        base_color: m.base_color,
        emissive: [m.emissive[0], m.emissive[1], m.emissive[2], m.emissive_strength],
        p0: [m.metallic, m.roughness, m.opacity, m.alpha_cutoff],
        p1: [mode, m.double_sided as u32 as f32, m.unlit as u32 as f32, m.normal_scale],
        p2: [m.clearcoat, m.clearcoat_roughness, m.transmission, m.ior.max(1.0)],
        p3: [
            m.thickness,
            if m.attenuation_distance.is_finite() { m.attenuation_distance } else { 0.0 },
            m.dispersion,
            m.specular,
        ],
        attenuation: [m.attenuation_color[0], m.attenuation_color[1], m.attenuation_color[2], 1.0],
        sheen: [m.sheen_color[0], m.sheen_color[1], m.sheen_color[2], m.sheen_roughness],
        specular_color: [m.specular_color[0], m.specular_color[1], m.specular_color[2], 1.0],
        irid: [m.iridescence, m.iridescence_ior, m.iridescence_thickness, m.occlusion_strength],
        aniso: [m.anisotropy, m.anisotropy_rotation, m.displacement_scale, bits as f32],
        uv: [m.uv_scale[0], m.uv_scale[1], m.separate_uvs as u32 as f32, 0.0],
        finish: [m.unevenness, m.unevenness_scale.max(1e-6), f32::from_bits(m.unevenness_seed), 0.0],
        sampling: std::array::from_fn(|i| [maps[i].as_ref().and_then(|t| t.sampler).map_or(0, |s| s.flags()), 0, 0, 0]),
        borders: std::array::from_fn(|i| maps[i].as_ref().and_then(|t| t.sampler).map_or([0.0; 4], |s| s.border)),
        sss: {
            let d =
                sr_3d::subsurface::shape_parameters(m.subsurface_radius, m.subsurface_radius_scale, m.subsurface_color);
            [d[0], d[1], d[2], m.subsurface]
        },
        sss_color: [m.subsurface_color[0], m.subsurface_color[1], m.subsurface_color[2], 0.0],
        planet: planet_u(m)[0],
        planet_limb: planet_u(m)[1],
        // the occlusion map's binding holds the cloud layer only on a ground without one (`Maps`)
        cloud: if maps[3].is_some() { [[0.0; 4]; 5] } else { cloud_u(m) },
        ring: if maps[7].is_some() { ring_u(m) } else { [[0.0; 4]; 5] },
    }
}

/// A planet's ring or the ground under it for the shaders (the planets draft's rule 5): the world-to-body rows with
/// the direction toward the Sun in w, the body's centre and equatorial radius, then its flattening, the annulus' radii
/// and the role (1 the ring, 2 the ground); zeros without one.
pub(crate) fn ring_u(m: &MaterialParams) -> [[f32; 4]; 5] {
    m.rings.map_or([[0.0; 4]; 5], |g| {
        let r = g.to_body;
        [
            [r[0][0], r[0][1], r[0][2], g.sun[0]],
            [r[1][0], r[1][1], r[1][2], g.sun[1]],
            [r[2][0], r[2][1], r[2][2], g.sun[2]],
            [g.centre[0], g.centre[1], g.centre[2], g.radius],
            [g.flattening, g.inner, g.outer, if g.on_ring { 1.0 } else { 2.0 }],
        ]
    })
}

/// The first row of a ring strip's texels in linear RGBA: the colour decoded from sRGB when the texture is, the
/// alpha as stored.
pub(crate) fn ring_texels(t: &TexGpu) -> Vec<[f32; 4]> {
    let c = |v: u8| if t.srgb { sr_3d::material::srgb_to_linear(f32::from(v) / 255.0) } else { f32::from(v) / 255.0 };
    t.rgba[..t.size[0] as usize * 4]
        .as_chunks::<4>()
        .0
        .iter()
        .map(|p| [c(p[0]), c(p[1]), c(p[2]), f32::from(p[3]) / 255.0])
        .collect()
}

/// A planet's ground under its clouds' shadow for the shaders (the planets draft's rule 4): the world-to-layer rows
/// with the direction toward the Sun in w, the shell's centre and equatorial radius, then the body's flattening; zeros
/// without one.
pub(crate) fn cloud_u(m: &MaterialParams) -> [[f32; 4]; 5] {
    m.cloud_shadow.map_or([[0.0; 4]; 5], |c| {
        let r = c.to_layer;
        [
            [r[0][0], r[0][1], r[0][2], c.sun[0]],
            [r[1][0], r[1][1], r[1][2], c.sun[1]],
            [r[2][0], r[2][1], r[2][2], c.sun[2]],
            [c.centre[0], c.centre[1], c.centre[2], c.radius],
            [c.flattening, 0.0, 0.0, 0.0],
        ]
    })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
struct PipeKey {
    cull: bool,
    blend: bool,
    plain: bool,
    global_lights: bool,
    light_signature: u32,
    alpha_mask: bool,
    /// The camera's depth is logarithmic: the fragment writes its depth (`fs_main_log`).
    log_depth: bool,
}

/// A prepass pipeline: the opaque pass's culling and material specializations, and whether the reflectance is written.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
struct PreKey {
    cull: bool,
    plain: bool,
    alpha_mask: bool,
    reflectance: bool,
}

impl PreKey {
    /// The prepass pipeline of a draw on the opaque pipeline `pipe`, writing the reflectance when `ssr` reads it.
    fn of(pipe: &PipeKey, ssr: bool) -> PreKey {
        PreKey { cull: pipe.cull, plain: pipe.plain, alpha_mask: pipe.alpha_mask, reflectance: ssr }
    }
}

fn plain_material(draw: &Draw3) -> bool {
    let m = &draw.material;
    draw.maps.iter().all(Option::is_none)
        && m.foam_mix.is_none()
        && m.unevenness == 0.0
        && m.anisotropy.abs() <= 1e-3
        && m.clearcoat == 0.0
        && m.sheen_color == [0.0; 3]
        && m.iridescence == 0.0
        && m.transmission == 0.0
        && m.subsurface == 0.0
        && m.planet.is_none()
        && m.cloud_shadow.is_none()
        && m.rings.is_none()
}

/// The buffers one rasterised pass binds and the material bind groups over its material buffer, kept for the
/// passes after the next submit. Several passes may be recorded before one submit, and a `queue.write_buffer`
/// lands before that submit's first command, so each pass between submits has its own set; the renderer says when
/// the queue took them with [`ThreeEngine::submitted`].
#[derive(Default)]
struct PassSet {
    bufs: [Option<Grown>; 7],
    mat_binds: HashMap<[u64; 8], wgpu::BindGroup>,
    /// The vertices of the pass's deformed draws, in draw order. As the two lists below, it stays as long as the
    /// most a pass used, so a pass with fewer leaves the rest for the next one with more.
    deformed: Vec<Option<Grown>>,
    /// The parameters of the pass's splat sorts and the uniforms of its splat draws, in order.
    sort_params: Vec<Option<Grown>>,
    splat_objects: Vec<Option<Grown>>,
}

/// The buffers a splat sort works in, kept for the sorts after it and grown to the largest: the keys of both
/// halves, the second values, and the histogram. The sorted order itself is a buffer of its own that the sort cache
/// keeps.
#[derive(Clone)]
struct SortScratch {
    n: u32,
    blocks: u32,
    keys_a: wgpu::Buffer,
    keys_b: wgpu::Buffer,
    vals_b: wgpu::Buffer,
    hist: wgpu::Buffer,
}

/// Sets kept at most: a pass beyond them between two submits makes its own and drops it.
const KEPT_SETS: usize = 16;

impl PassSet {
    const FRAME: usize = 0;
    const LIGHTS: usize = 1;
    const TILES: usize = 2;
    const SHADOW_MATS: usize = 3;
    const OBJECTS: usize = 4;
    const MATERIALS: usize = 5;
    const ORDER: usize = 6;
    const LABELS: [&'static str; 7] = [
        "three-frame",
        "three-lights",
        "three-tiles",
        "three-shadow-mats",
        "three-objects",
        "three-materials",
        "three-object-order",
    ];

    /// Writes `bytes` to buffer `which`, making it when it is missing or too small (counted in `made`); true when
    /// the buffer is new, so what bound the old one is stale.
    fn write(
        &mut self,
        d: &wgpu::Device,
        q: &wgpu::Queue,
        which: usize,
        bytes: &[u8],
        usage: wgpu::BufferUsages,
        made: &mut usize,
    ) -> bool {
        grow(&mut self.bufs[which], d, q, bytes, usage, Self::LABELS[which], made)
    }

    /// Buffer `which` as the pass binds it; panics when the pass has not written it.
    fn bound(&self, which: usize) -> Bound {
        let b = self.bufs[which].as_ref().expect("written before it is bound");
        Bound { buf: b.buf.clone(), len: b.len }
    }
}

/// GPU state of the 3D renderer.
pub struct ThreeEngine {
    device: Arc<wgpu::Device>,
    /// Format of the view-depth and reflectance target of the screen-space pre-pass.
    gbuffer: wgpu::TextureFormat,
    /// Format of the resolved depth and the depth-of-field tile maps.
    scalar: wgpu::TextureFormat,
    samples: u32,
    targets: Arc<std::sync::Mutex<TargetPool>>,
    queue: Arc<wgpu::Queue>,
    /// The device's shaders, layouts and pipelines for these formats and sample count, which the ones below are of.
    kit: Arc<crate::gpu::OfDevice<Kit>>,
    #[cfg(test)]
    specialize_plain: bool,
    #[cfg(test)]
    specialize_alpha_mask: bool,
    /// Off, every shadow filter takes its nine filtered taps (tests compare the frames).
    #[cfg(test)]
    gather_shadows: bool,
    /// Off, every pass runs whether or not anything reads it (tests compare the frames).
    #[cfg(test)]
    skip_unused_passes: bool,
    /// The IES table of a scene without IES lights: it never changes.
    ies_empty: Option<wgpu::TextureView>,
    /// IES tables uploaded so far.
    #[cfg(test)]
    ies_uploads: usize,
    /// Shadow arrays drawn by earlier renders, least recently used first.
    shadow_maps: Vec<KeptShadow>,
    #[cfg(test)]
    keep_shadow_maps: bool,
    /// The light-tile words of the previous render, refilled by the next one.
    tile_words: Vec<u32>,
    /// Unroll up to four lights even when some tile leaves one out: the reference of the tiled loop.
    #[cfg(test)]
    unroll_every_light: bool,
    /// Shadow views drawn so far.
    #[cfg(test)]
    shadow_views_drawn: usize,
    specialize_global_lights: bool,
    bgl_frame: wgpu::BindGroupLayout,
    bgl_mat: wgpu::BindGroupLayout,
    bgl_obj: wgpu::BindGroupLayout,
    bgl_splat: wgpu::BindGroupLayout,
    bgl_ssr: wgpu::BindGroupLayout,
    /// Path-tracing pipelines, built on first use.
    pt: Option<crate::pathtrace::PtGpu>,
    pt_geometry: crate::pathtrace::BuildCache,
    /// Renderers in the process sharing the default cache budgets (parallel delivery workers): 1 alone.
    budget_share: usize,
    /// This engine's share of [`IDLE_ASSET_BUDGET`].
    idle_budget: u64,
    geodesic: Option<crate::geodesic::GeodesicGpu>,
    /// Depth and normal prepass pipelines, built on first use.
    pre_pipes: HashMap<PreKey, wgpu::RenderPipeline>,
    ssao_pipe: wgpu::RenderPipeline,
    ao_blur_pipe: wgpu::RenderPipeline,
    /// The occlusion passes writing four channels and reading depth apart, the reference of the packed ones.
    #[cfg(test)]
    ao_separate: (wgpu::RenderPipeline, wgpu::RenderPipeline),
    #[cfg(test)]
    pack_ao: bool,
    ssr_pipe: wgpu::RenderPipeline,
    bgl_post: wgpu::BindGroupLayout,
    bgl_depth: wgpu::BindGroupLayout,
    bgl_sort: wgpu::BindGroupLayout,
    pipes: HashMap<PipeKey, wgpu::RenderPipeline>,
    shadow_pipe: wgpu::RenderPipeline,
    dome_pipe: wgpu::RenderPipeline,
    star_pipe: wgpu::RenderPipeline,
    star_overlay_pipe: wgpu::RenderPipeline,
    bgl_star_overlay: wgpu::BindGroupLayout,
    splat_pipe: wgpu::RenderPipeline,
    blit_pipe: wgpu::RenderPipeline,
    under_pipe: wgpu::RenderPipeline,
    dof_pipe: wgpu::RenderPipeline,
    dof_kernel_pipe: Option<wgpu::ComputePipeline>,
    tile_max_pipe: wgpu::RenderPipeline,
    tile_dilate_pipe: wgpu::RenderPipeline,
    depth_pipe: wgpu::RenderPipeline,
    depth_coc_pipe: wgpu::RenderPipeline,
    sort_pipes: [wgpu::ComputePipeline; 4],
    software_scatter: Option<wgpu::ComputePipeline>,
    sorted_splats: sort_cache::Cache,
    sort_scratch: Option<SortScratch>,
    /// Enables linear-work splat scattering on software adapters. Renderer sets
    /// this from the selected adapter; direct engine users can select it too.
    pub software_adapter: bool,
    pub(crate) cpu_profile: cpu::Profile,
    repeat_smp: wgpu::Sampler,
    clamp_smp: wgpu::Sampler,
    cmp_smp: wgpu::Sampler,
    white: Arc<TexGpu>,
    /// The ring strip's binding without a ring: one transparent texel.
    no_ring: wgpu::Buffer,
    brdf: wgpu::TextureView,
    black_env: wgpu::TextureView,
    /// The frame group's aerial bindings when the pass has none.
    no_aerial: Arc<AerialGpu>,
    /// The shell table bound without a planet's atmosphere shell.
    no_shell: wgpu::Buffer,
    /// The aperture of a camera without depth of field: zeroed, never written.
    no_aperture: wgpu::Buffer,
    /// The sets of the passes recorded since the last submit, in order, and the kept ones after them.
    sets: Vec<PassSet>,
    sets_used: usize,
    /// Meshes keyed by the caller, dropped by [`Self::end_frame`] when idle beyond the budget.
    pub meshes: AssetCache<MeshGpu>,
    /// The mesh of each parametric surface or heightfield node (SREP 70) with its content key: one upload per node,
    /// replaced when the sampled mesh changes, so an animated surface holds one mesh, not one per frame.
    pub param_meshes: HashMap<Arc<str>, (u64, Arc<MeshGpu>)>,
    /// Textures keyed by the caller, dropped by [`Self::end_frame`] when idle beyond the budget.
    pub textures: AssetCache<TexGpu>,
    pub(crate) drape_order: std::collections::VecDeque<String>,
    /// Environments keyed by the caller.
    pub envs: HashMap<String, Arc<EnvGpu>>,
    /// Splats keyed by the caller.
    pub splat_cache: HashMap<String, Arc<SplatGpu>>,
    next_key: u64,
    ies_rows: HashMap<usize, usize>,
    /// The atlas of the last render's profiles, with the tables it holds: reused while the lights hold the same.
    ies_kept: Option<(Vec<Arc<Vec<f32>>>, wgpu::TextureView)>,
    /// Statistics of the last render.
    pub stats: Stats3,
    /// Whether raster and path-traced passes record timestamp queries.
    pub time_gpu: bool,
    /// Timestamps of the path-traced passes recorded since the caller last cleared them.
    pub pt_timers: Vec<crate::fx::Timer>,
    /// The samples each path-traced pass of the frame traced.
    pub pt_samples: Vec<crate::pathtrace::SampleCount>,
    /// Whether path-traced passes traverse with ray queries where the device has them, and whether the last one did.
    rays: bool,
    traced_with_rays: bool,
    /// Timestamps of raster passes recorded since the caller last cleared them.
    pub raster_timers: Vec<crate::fx::Timer>,
}

fn raster_stamp<'a>(
    timer: &'a mut Option<crate::fx::Timer>,
    label: &str,
) -> Option<wgpu::RenderPassTimestampWrites<'a>> {
    let timer = timer.as_mut()?;
    let begin = timer.labelled_pair(label)?;
    Some(wgpu::RenderPassTimestampWrites {
        query_set: &timer.set,
        beginning_of_pass_write_index: Some(begin),
        end_of_pass_write_index: Some(begin + 1),
    })
}

fn tex_entry(
    binding: u32,
    vis: wgpu::ShaderStages,
    sample: wgpu::TextureSampleType,
    dim: wgpu::TextureViewDimension,
    ms: bool,
) -> wgpu::BindGroupLayoutEntry {
    wgpu::BindGroupLayoutEntry {
        binding,
        visibility: vis,
        ty: wgpu::BindingType::Texture { sample_type: sample, view_dimension: dim, multisampled: ms },
        count: None,
    }
}

fn buf_entry(
    binding: u32,
    vis: wgpu::ShaderStages,
    ty: wgpu::BufferBindingType,
    dynamic: bool,
) -> wgpu::BindGroupLayoutEntry {
    wgpu::BindGroupLayoutEntry {
        binding,
        visibility: vis,
        ty: wgpu::BindingType::Buffer { ty, has_dynamic_offset: dynamic, min_binding_size: None },
        count: None,
    }
}

fn smp_entry(binding: u32, vis: wgpu::ShaderStages, ty: wgpu::SamplerBindingType) -> wgpu::BindGroupLayoutEntry {
    wgpu::BindGroupLayoutEntry { binding, visibility: vis, ty: wgpu::BindingType::Sampler(ty), count: None }
}

const VS_FS: wgpu::ShaderStages = wgpu::ShaderStages::VERTEX_FRAGMENT;
const F: wgpu::TextureSampleType = wgpu::TextureSampleType::Float { filterable: true };
const D2: wgpu::TextureViewDimension = wgpu::TextureViewDimension::D2;

fn vertex_layout() -> wgpu::VertexBufferLayout<'static> {
    const ATTRS: [wgpu::VertexAttribute; 9] = wgpu::vertex_attr_array![0 => Float32x3, 1 => Float32x3, 2 => Float32x2, 3 => Float32x4, 4 => Float32x2, 5 => Float32x2, 6 => Float32x2, 7 => Float32x2, 8 => Float32x4];
    wgpu::VertexBufferLayout {
        array_stride: std::mem::size_of::<Vertex>() as u64,
        step_mode: wgpu::VertexStepMode::Vertex,
        attributes: &ATTRS,
    }
}

const PREMUL: wgpu::BlendState = wgpu::BlendState {
    color: wgpu::BlendComponent {
        src_factor: wgpu::BlendFactor::One,
        dst_factor: wgpu::BlendFactor::OneMinusSrcAlpha,
        operation: wgpu::BlendOperation::Add,
    },
    alpha: wgpu::BlendComponent {
        src_factor: wgpu::BlendFactor::One,
        dst_factor: wgpu::BlendFactor::OneMinusSrcAlpha,
        operation: wgpu::BlendOperation::Add,
    },
};

/// Render targets of [`ThreeEngine::render`] kept between calls. Each is a large dedicated
/// allocation, and creating and dropping them every frame cost more CPU time than the rest of the
/// pass. A target is lent for one call and returned at its end; the encoder orders the
/// passes of successive calls, so reuse is safe, and targets unused for a while are dropped.
#[derive(Default)]
struct TargetPool {
    free: HashMap<TargetKey, Vec<(wgpu::Texture, u64)>>,
    lent: Vec<(TargetKey, wgpu::Texture)>,
    calls: u64,
}

type TargetKey = ([u32; 2], wgpu::TextureFormat, u32, u32, u32, &'static str);

/// Calls a pooled target may go unused before it is freed.
const POOL_KEEP: u64 = 64;

impl TargetPool {
    fn take(&mut self, device: &wgpu::Device, key: TargetKey) -> wgpu::Texture {
        let t = match self.free.get_mut(&key).and_then(|v| v.pop()) {
            Some((t, _)) => t,
            None => {
                let (size, format, mips, samples, layers, label) = key;
                texture(device, size, format, mips, samples, layers, label)
            }
        };
        self.lent.push((key, t.clone()));
        t
    }

    /// Returns the targets lent during this call and frees those unused for [`POOL_KEEP`] calls.
    fn end_call(&mut self) {
        self.calls += 1;
        let now = self.calls;
        for (k, t) in self.lent.drain(..) {
            self.free.entry(k).or_default().push((t, now));
        }
        self.free.retain(|_, v| {
            v.retain(|(_, used)| now - used <= POOL_KEEP);
            !v.is_empty()
        });
    }
}

fn texture(
    device: &wgpu::Device,
    size: [u32; 2],
    format: wgpu::TextureFormat,
    mips: u32,
    samples: u32,
    layers: u32,
    label: &str,
) -> wgpu::Texture {
    device.create_texture(&wgpu::TextureDescriptor {
        label: Some(label),
        size: wgpu::Extent3d { width: size[0].max(1), height: size[1].max(1), depth_or_array_layers: layers },
        mip_level_count: mips,
        sample_count: samples,
        dimension: wgpu::TextureDimension::D2,
        format,
        usage: wgpu::TextureUsages::RENDER_ATTACHMENT
            | wgpu::TextureUsages::TEXTURE_BINDING
            | if samples == 1 {
                wgpu::TextureUsages::COPY_DST | wgpu::TextureUsages::COPY_SRC
            } else {
                wgpu::TextureUsages::empty()
            },
        view_formats: &[],
    })
}

/// The aerial bindings: `slices` = [columns across, columns up, 2 × depth] of half-float texels, x fastest, and the
/// horizon nodes.
/// The texels a row of a shell table's texture holds (the path tracer's `shell_at` reads its width).
const SHELL_TABLE_WIDTH: usize = 1024;

/// A planet's shell table ([`sr_3d::planet_shell::PlanetShell::table`]) as an f32 texture, row-major in rows of
/// [`SHELL_TABLE_WIDTH`] texels, the last one padded with zeros, read without filtering.
fn shell_table_gpu(device: &wgpu::Device, queue: &wgpu::Queue, table: &[[f32; 4]]) -> wgpu::TextureView {
    let width = table.len().min(SHELL_TABLE_WIDTH);
    let height = table.len().div_ceil(width);
    let mut texels = table.to_vec();
    texels.resize(width * height, [0.0; 4]);
    let size = wgpu::Extent3d { width: width as u32, height: height as u32, depth_or_array_layers: 1 };
    let tex = device.create_texture(&wgpu::TextureDescriptor {
        label: Some("three-planet-shell"),
        size,
        mip_level_count: 1,
        sample_count: 1,
        dimension: wgpu::TextureDimension::D2,
        format: wgpu::TextureFormat::Rgba32Float,
        usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
        view_formats: &[],
    });
    queue.write_texture(
        tex.as_image_copy(),
        bytemuck::cast_slice(&texels),
        wgpu::TexelCopyBufferLayout {
            offset: 0,
            bytes_per_row: Some(size.width * 16),
            rows_per_image: Some(size.height),
        },
        size,
    );
    tex.create_view(&Default::default())
}

fn aerial_gpu(
    device: &wgpu::Device,
    queue: &wgpu::Queue,
    uniforms: [[f32; 4]; 2],
    size: [u32; 3],
    texels: &[[u16; 4]],
    horizon: &[[f32; 4]],
) -> AerialGpu {
    let extent = wgpu::Extent3d { width: size[0], height: size[1], depth_or_array_layers: size[2] };
    let tex = device.create_texture(&wgpu::TextureDescriptor {
        label: Some("three-aerial"),
        size: extent,
        mip_level_count: 1,
        sample_count: 1,
        dimension: wgpu::TextureDimension::D3,
        format: wgpu::TextureFormat::Rgba16Float,
        usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
        view_formats: &[],
    });
    queue.write_texture(
        tex.as_image_copy(),
        bytemuck::cast_slice(texels),
        wgpu::TexelCopyBufferLayout { offset: 0, bytes_per_row: Some(size[0] * 8), rows_per_image: Some(size[1]) },
        extent,
    );
    // a row of f32 texels, read without filtering: the shaders interpolate around the azimuth's wrap themselves
    let width = horizon.len() as u32;
    let row = device.create_texture(&wgpu::TextureDescriptor {
        label: Some("three-aerial-horizon"),
        size: wgpu::Extent3d { width, height: 1, depth_or_array_layers: 1 },
        mip_level_count: 1,
        sample_count: 1,
        dimension: wgpu::TextureDimension::D2,
        format: wgpu::TextureFormat::Rgba32Float,
        usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
        view_formats: &[],
    });
    queue.write_texture(
        row.as_image_copy(),
        bytemuck::cast_slice(horizon),
        wgpu::TexelCopyBufferLayout { offset: 0, bytes_per_row: Some(width * 16), rows_per_image: Some(1) },
        wgpu::Extent3d { width, height: 1, depth_or_array_layers: 1 },
    );
    AerialGpu { uniforms, volume: tex.create_view(&Default::default()), horizon: row.create_view(&Default::default()) }
}

fn half4(v: [f32; 4]) -> [u16; 4] {
    v.map(|x| half::f16::from_f32(x).to_bits())
}

/// The shaders, layouts and pipelines of the engines of one device, target formats and sample count. They are
/// immutable objects of the device, so the engines on it share one set while any of them is alive ([`KITS`]): on a
/// software adapter a set holds hundreds of megabytes, which engines running at once each compiled and held again.
#[derive(Debug)]
struct Kit {
    main_mod: wgpu::ShaderModule,
    main_layout: wgpu::PipelineLayout,
    bgl_frame: wgpu::BindGroupLayout,
    bgl_mat: wgpu::BindGroupLayout,
    bgl_obj: wgpu::BindGroupLayout,
    bgl_splat: wgpu::BindGroupLayout,
    bgl_ssr: wgpu::BindGroupLayout,
    bgl_post: wgpu::BindGroupLayout,
    bgl_depth: wgpu::BindGroupLayout,
    bgl_sort: wgpu::BindGroupLayout,
    shadow_pipe: wgpu::RenderPipeline,
    dome_pipe: wgpu::RenderPipeline,
    star_pipe: wgpu::RenderPipeline,
    star_overlay_pipe: wgpu::RenderPipeline,
    bgl_star_overlay: wgpu::BindGroupLayout,
    splat_pipe: wgpu::RenderPipeline,
    blit_pipe: wgpu::RenderPipeline,
    ssao_pipe: wgpu::RenderPipeline,
    ao_blur_pipe: wgpu::RenderPipeline,
    ssr_pipe: wgpu::RenderPipeline,
    under_pipe: wgpu::RenderPipeline,
    dof_pipe: wgpu::RenderPipeline,
    tile_max_pipe: wgpu::RenderPipeline,
    tile_dilate_pipe: wgpu::RenderPipeline,
    depth_pipe: wgpu::RenderPipeline,
    depth_coc_pipe: wgpu::RenderPipeline,
    sort_pipes: [wgpu::ComputePipeline; 4],
    /// The occlusion passes writing four channels and reading depth apart, the reference of the packed ones.
    #[cfg(test)]
    ao_separate: (wgpu::RenderPipeline, wgpu::RenderPipeline),
    gbuffer: wgpu::TextureFormat,
    samples: u32,
    /// The material pipelines by key and shadow gathering, the prepass pipelines, the depth-of-field aperture kernel
    /// and the software splat scatter: built by the first engine whose scene needs one.
    pipes: std::sync::Mutex<HashMap<(PipeKey, bool), wgpu::RenderPipeline>>,
    pre_pipes: std::sync::Mutex<HashMap<PreKey, wgpu::RenderPipeline>>,
    dof_kernel: std::sync::OnceLock<wgpu::ComputePipeline>,
    software_scatter: std::sync::OnceLock<wgpu::ComputePipeline>,
    cpu_filters: std::sync::OnceLock<cpu::Filters>,
    cpu_planar: std::sync::OnceLock<wgpu::RenderPipeline>,
}

/// The kits of the engines alive, by device and (view-depth format, scalar format, samples).
static KITS: crate::gpu::PerDevice<(wgpu::TextureFormat, wgpu::TextureFormat, u32), Kit> = crate::gpu::PerDevice::new();

impl Kit {
    fn new(d: &wgpu::Device, gbuffer: wgpu::TextureFormat, scalar: wgpu::TextureFormat, samples: u32) -> Kit {
        let module = |src: String, label: &str| {
            d.create_shader_module(wgpu::ShaderModuleDescriptor {
                label: Some(label),
                source: wgpu::ShaderSource::Wgsl(src.into()),
            })
        };
        let main_mod = module(main_src(), "three");
        let splat_mod = module(splat_src(), "three-splat");
        let post_mod = module(post_src(), "three-post");
        let depth_mod = module(depth_src_for(samples), "three-depth");
        let sort_mod = module(sort_src(), "three-sort");
        let ro = wgpu::BufferBindingType::Storage { read_only: true };
        let rw = wgpu::BufferBindingType::Storage { read_only: false };
        let uni = wgpu::BufferBindingType::Uniform;
        let filt = wgpu::SamplerBindingType::Filtering;
        let bgl = |entries: &[wgpu::BindGroupLayoutEntry], label: &str| {
            d.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor { label: Some(label), entries })
        };
        let bgl_frame = bgl(
            &[
                buf_entry(0, VS_FS, uni, false),
                buf_entry(1, VS_FS, ro, false),
                buf_entry(2, VS_FS, ro, false),
                tex_entry(3, VS_FS, wgpu::TextureSampleType::Depth, wgpu::TextureViewDimension::D2Array, false),
                smp_entry(4, VS_FS, wgpu::SamplerBindingType::Comparison),
                buf_entry(5, VS_FS, ro, false),
                tex_entry(6, VS_FS, F, D2, false),
                smp_entry(7, VS_FS, filt),
                tex_entry(8, VS_FS, F, D2, false),
                tex_entry(9, VS_FS, F, D2, false),
                tex_entry(10, VS_FS, F, D2, false),
                smp_entry(11, VS_FS, filt),
                tex_entry(12, VS_FS, F, D2, false),
                tex_entry(13, VS_FS, wgpu::TextureSampleType::Float { filterable: false }, D2, false),
                tex_entry(14, VS_FS, F, D2, false),
                tex_entry(15, VS_FS, F, wgpu::TextureViewDimension::D3, false),
                tex_entry(16, VS_FS, wgpu::TextureSampleType::Float { filterable: false }, D2, false),
                buf_entry(17, VS_FS, ro, false),
            ],
            "three-frame",
        );
        let mut mat_entries = vec![buf_entry(0, VS_FS, uni, true)];
        for b in 1..=6 {
            mat_entries.push(tex_entry(b, VS_FS, F, D2, false));
        }
        mat_entries.push(smp_entry(7, VS_FS, filt));
        mat_entries.push(buf_entry(8, wgpu::ShaderStages::FRAGMENT, ro, false));
        let bgl_mat = bgl(&mat_entries, "three-material");
        let bgl_obj = bgl(
            &[
                buf_entry(0, VS_FS, wgpu::BufferBindingType::Storage { read_only: true }, false),
                buf_entry(1, wgpu::ShaderStages::VERTEX, wgpu::BufferBindingType::Storage { read_only: true }, false),
            ],
            "three-object",
        );
        let bgl_splat = bgl(
            &[
                buf_entry(0, VS_FS, ro, false),
                buf_entry(1, VS_FS, ro, false),
                buf_entry(2, VS_FS, uni, false),
                buf_entry(3, VS_FS, ro, false),
            ],
            "three-splat",
        );
        let bgl_post = bgl(
            &[
                buf_entry(0, VS_FS, uni, false),
                tex_entry(1, VS_FS, F, D2, false),
                tex_entry(2, VS_FS, wgpu::TextureSampleType::Float { filterable: false }, D2, false),
                smp_entry(3, VS_FS, filt),
                tex_entry(4, VS_FS, wgpu::TextureSampleType::Float { filterable: false }, D2, false),
                buf_entry(5, VS_FS, uni, false),
            ],
            "three-post",
        );
        let bgl_depth = bgl(
            &[
                tex_entry(
                    0,
                    wgpu::ShaderStages::FRAGMENT,
                    wgpu::TextureSampleType::Float { filterable: false },
                    D2,
                    samples > 1,
                ),
                buf_entry(1, wgpu::ShaderStages::FRAGMENT, uni, false),
            ],
            "three-depth",
        );
        let cs = wgpu::ShaderStages::COMPUTE;
        let bgl_sort = bgl(
            &[
                buf_entry(0, cs, uni, true),
                buf_entry(1, cs, ro, false),
                buf_entry(2, cs, rw, false),
                buf_entry(3, cs, rw, false),
                buf_entry(4, cs, rw, false),
                buf_entry(5, cs, rw, false),
                buf_entry(6, cs, rw, false),
            ],
            "three-sort",
        );
        let layout = |bgls: &[&wgpu::BindGroupLayout]| {
            let v: Vec<Option<&wgpu::BindGroupLayout>> = bgls.iter().map(|b| Some(*b)).collect();
            d.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
                label: None,
                bind_group_layouts: &v,
                immediate_size: 0,
            })
        };
        let main_layout = layout(&[&bgl_frame, &bgl_mat, &bgl_obj]);
        let shadow_pipe = {
            let _creation = crate::gpu::creation_lock();
            d.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
                label: Some("three-shadow"),
                layout: Some(&main_layout),
                vertex: wgpu::VertexState {
                    module: &main_mod,
                    entry_point: Some("vs_shadow"),
                    compilation_options: Default::default(),
                    buffers: &[Some(vertex_layout())],
                },
                primitive: wgpu::PrimitiveState { cull_mode: None, ..Default::default() },
                depth_stencil: Some(wgpu::DepthStencilState {
                    format: wgpu::TextureFormat::Depth32Float,
                    depth_write_enabled: Some(true),
                    depth_compare: Some(wgpu::CompareFunction::LessEqual),
                    stencil: Default::default(),
                    bias: wgpu::DepthBiasState { constant: 2, slope_scale: 2.0, clamp: 0.0 },
                }),
                multisample: Default::default(),
                fragment: None,
                multiview_mask: None,
                cache: None,
            })
        };
        let ms = wgpu::MultisampleState { count: samples, ..Default::default() };
        let depth_state = |write: bool| wgpu::DepthStencilState {
            format: wgpu::TextureFormat::Depth32Float,
            depth_write_enabled: Some(write),
            depth_compare: Some(wgpu::CompareFunction::GreaterEqual),
            stencil: Default::default(),
            bias: Default::default(),
        };
        let target = |blend: Option<wgpu::BlendState>| {
            [Some(wgpu::ColorTargetState { format: FORMAT, blend, write_mask: wgpu::ColorWrites::ALL })]
        };
        let dome_pipe = {
            let _creation = crate::gpu::creation_lock();
            d.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
                label: Some("three-dome"),
                layout: Some(&main_layout),
                vertex: wgpu::VertexState {
                    module: &main_mod,
                    entry_point: Some("vs_full"),
                    compilation_options: Default::default(),
                    buffers: &[],
                },
                primitive: Default::default(),
                depth_stencil: Some(depth_state(false)),
                multisample: ms,
                fragment: Some(wgpu::FragmentState {
                    module: &main_mod,
                    entry_point: Some("fs_dome"),
                    compilation_options: Default::default(),
                    targets: &target(None),
                }),
                multiview_mask: None,
                cache: None,
            })
        };
        // the star field: one quad per star, its flux added to what the dome drew (the star-fields draft)
        let star_pipe = {
            const ATTRS: [wgpu::VertexAttribute; 2] = wgpu::vertex_attr_array![0 => Float32x4, 1 => Float32x4];
            let _creation = crate::gpu::creation_lock();
            d.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
                label: Some("three-stars"),
                layout: Some(&main_layout),
                vertex: wgpu::VertexState {
                    module: &main_mod,
                    entry_point: Some("vs_star"),
                    compilation_options: Default::default(),
                    buffers: &[Some(wgpu::VertexBufferLayout {
                        array_stride: std::mem::size_of::<StarInstance>() as u64,
                        step_mode: wgpu::VertexStepMode::Instance,
                        attributes: &ATTRS,
                    })],
                },
                primitive: wgpu::PrimitiveState {
                    topology: wgpu::PrimitiveTopology::TriangleStrip,
                    ..Default::default()
                },
                depth_stencil: Some(depth_state(false)),
                multisample: ms,
                fragment: Some(wgpu::FragmentState {
                    module: &main_mod,
                    entry_point: Some("fs_star"),
                    compilation_options: Default::default(),
                    targets: &target(Some(wgpu::BlendState {
                        color: wgpu::BlendComponent {
                            src_factor: wgpu::BlendFactor::One,
                            dst_factor: wgpu::BlendFactor::One,
                            operation: wgpu::BlendOperation::Add,
                        },
                        alpha: wgpu::BlendComponent::OVER,
                    })),
                }),
                multiview_mask: None,
                cache: None,
            })
        };
        // rule 5's labels and boundaries: a mask over the frame added in one grey (three_star_overlay.wgsl)
        let bgl_star_overlay = bgl(
            &[
                tex_entry(0, wgpu::ShaderStages::FRAGMENT, F, D2, false),
                buf_entry(1, wgpu::ShaderStages::FRAGMENT, uni, false),
            ],
            "three-star-overlay",
        );
        let star_overlay_pipe = {
            let overlay_mod = module(include_str!("three_star_overlay.wgsl").to_string(), "three-star-overlay");
            let _creation = crate::gpu::creation_lock();
            d.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
                label: Some("three-star-overlay"),
                layout: Some(&layout(&[&bgl_star_overlay])),
                vertex: wgpu::VertexState {
                    module: &overlay_mod,
                    entry_point: Some("vs_overlay"),
                    compilation_options: Default::default(),
                    buffers: &[],
                },
                primitive: wgpu::PrimitiveState::default(),
                depth_stencil: Some(depth_state(false)),
                multisample: ms,
                fragment: Some(wgpu::FragmentState {
                    module: &overlay_mod,
                    entry_point: Some("fs_overlay"),
                    compilation_options: Default::default(),
                    targets: &target(Some(wgpu::BlendState {
                        color: wgpu::BlendComponent {
                            src_factor: wgpu::BlendFactor::One,
                            dst_factor: wgpu::BlendFactor::One,
                            operation: wgpu::BlendOperation::Add,
                        },
                        alpha: wgpu::BlendComponent::OVER,
                    })),
                }),
                multiview_mask: None,
                cache: None,
            })
        };
        let splat_layout = layout(&[&bgl_frame, &bgl_splat]);
        let splat_pipe = {
            let _creation = crate::gpu::creation_lock();
            d.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
                label: Some("three-splat"),
                layout: Some(&splat_layout),
                vertex: wgpu::VertexState {
                    module: &splat_mod,
                    entry_point: Some("vs_splat"),
                    compilation_options: Default::default(),
                    buffers: &[],
                },
                primitive: Default::default(),
                depth_stencil: Some(depth_state(false)),
                multisample: ms,
                fragment: Some(wgpu::FragmentState {
                    module: &splat_mod,
                    entry_point: Some("fs_splat"),
                    compilation_options: Default::default(),
                    targets: &target(Some(PREMUL)),
                }),
                multiview_mask: None,
                cache: None,
            })
        };
        let post_layout = layout(&[&bgl_post]);
        let post = |entry: &str, format: wgpu::TextureFormat| {
            let _creation = crate::gpu::creation_lock();
            d.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
                label: Some(entry),
                layout: Some(&post_layout),
                vertex: wgpu::VertexState {
                    module: &post_mod,
                    entry_point: Some("vs_post"),
                    compilation_options: Default::default(),
                    buffers: &[],
                },
                primitive: Default::default(),
                depth_stencil: None,
                multisample: Default::default(),
                fragment: Some(wgpu::FragmentState {
                    module: &post_mod,
                    entry_point: Some(entry),
                    compilation_options: Default::default(),
                    targets: &[Some(format.into())],
                }),
                multiview_mask: None,
                cache: None,
            })
        };
        let blit_pipe = post("fs_blit", FORMAT);
        let ao_post = |entry: &str, format: wgpu::TextureFormat, packed: bool| {
            let _creation = crate::gpu::creation_lock();
            let constants = [("PACKED_AO", packed as u32 as f64)];
            let options = wgpu::PipelineCompilationOptions { constants: &constants, ..Default::default() };
            d.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
                label: Some(entry),
                layout: Some(&post_layout),
                vertex: wgpu::VertexState {
                    module: &post_mod,
                    entry_point: Some("vs_post"),
                    compilation_options: Default::default(),
                    buffers: &[],
                },
                primitive: Default::default(),
                depth_stencil: None,
                multisample: Default::default(),
                fragment: Some(wgpu::FragmentState {
                    module: &post_mod,
                    entry_point: Some(entry),
                    compilation_options: options,
                    targets: &[Some(format.into())],
                }),
                multiview_mask: None,
                cache: None,
            })
        };
        // the raw occlusion shares the depth target's format, so its depth channel holds the same value
        let ssao_pipe = ao_post("fs_ssao", gbuffer, true);
        let ao_blur_pipe = ao_post("fs_ao_blur", AO_FORMAT, true);
        #[cfg(test)]
        let ao_separate = (ao_post("fs_ssao", FORMAT, false), ao_post("fs_ao_blur", FORMAT, false));
        let ssr_mod = module(ssr_src(), "three-ssr");
        let unf = wgpu::TextureSampleType::Float { filterable: false };
        let bgl_ssr = bgl(
            &[
                buf_entry(0, VS_FS, uni, false),
                tex_entry(1, VS_FS, F, D2, false),
                tex_entry(2, VS_FS, unf, D2, false),
                tex_entry(3, VS_FS, unf, D2, false),
                tex_entry(4, VS_FS, F, D2, false),
                smp_entry(5, VS_FS, filt),
                smp_entry(6, VS_FS, filt),
            ],
            "three-ssr",
        );
        let ssr_layout = layout(&[&bgl_ssr]);
        let ssr_pipe = {
            let _creation = crate::gpu::creation_lock();
            d.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
                label: Some("three-ssr"),
                layout: Some(&ssr_layout),
                vertex: wgpu::VertexState {
                    module: &ssr_mod,
                    entry_point: Some("vs_ssr"),
                    compilation_options: Default::default(),
                    buffers: &[],
                },
                primitive: Default::default(),
                depth_stencil: None,
                multisample: Default::default(),
                fragment: Some(wgpu::FragmentState {
                    module: &ssr_mod,
                    entry_point: Some("fs_ssr"),
                    compilation_options: Default::default(),
                    targets: &[Some(FORMAT.into())],
                }),
                multiview_mask: None,
                cache: None,
            })
        };
        let under_pipe = post("fs_under", FORMAT);
        let dof_pipe = post("fs_dof", FORMAT);
        let tile_format = if scalar == wgpu::TextureFormat::R32Float
            && matches!(gbuffer, wgpu::TextureFormat::Rg32Float | wgpu::TextureFormat::Rgba32Float)
        {
            gbuffer
        } else {
            scalar
        };
        let tile_max_pipe = post("fs_tile_max", tile_format);
        let tile_dilate_pipe = post("fs_tile_dilate", tile_format);
        let depth_layout = layout(&[&bgl_depth]);
        let depth_pipeline = |entry: &str, target: wgpu::TextureFormat| {
            let _creation = crate::gpu::creation_lock();
            d.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
                label: Some("three-depth-resolve"),
                layout: Some(&depth_layout),
                vertex: wgpu::VertexState {
                    module: &depth_mod,
                    entry_point: Some("vs_post"),
                    compilation_options: Default::default(),
                    buffers: &[],
                },
                primitive: Default::default(),
                depth_stencil: None,
                multisample: Default::default(),
                fragment: Some(wgpu::FragmentState {
                    module: &depth_mod,
                    entry_point: Some(entry),
                    compilation_options: Default::default(),
                    targets: &[Some(target.into())],
                }),
                multiview_mask: None,
                cache: None,
            })
        };
        let depth_pipe = depth_pipeline("fs_depth_resolve", scalar);
        let depth_coc_pipe = depth_pipeline("fs_depth_coc", gbuffer);
        let sort_layout = layout(&[&bgl_sort]);
        let sort_pipes = ["cs_keys", "cs_hist", "cs_scan", "cs_scatter"].map(|e| {
            let _creation = crate::gpu::creation_lock();
            d.create_compute_pipeline(&wgpu::ComputePipelineDescriptor {
                label: Some(e),
                layout: Some(&sort_layout),
                module: &sort_mod,
                entry_point: Some(e),
                compilation_options: Default::default(),
                cache: None,
            })
        });
        Kit {
            main_mod,
            main_layout,
            bgl_frame,
            bgl_mat,
            bgl_obj,
            bgl_splat,
            bgl_ssr,
            bgl_post,
            bgl_depth,
            bgl_sort,
            shadow_pipe,
            dome_pipe,
            star_pipe,
            star_overlay_pipe,
            bgl_star_overlay,
            splat_pipe,
            blit_pipe,
            ssao_pipe,
            ao_blur_pipe,
            ssr_pipe,
            under_pipe,
            dof_pipe,
            tile_max_pipe,
            tile_dilate_pipe,
            depth_pipe,
            depth_coc_pipe,
            sort_pipes,
            #[cfg(test)]
            ao_separate,
            gbuffer,
            samples,
            pipes: Default::default(),
            pre_pipes: Default::default(),
            dof_kernel: Default::default(),
            software_scatter: Default::default(),
            cpu_filters: Default::default(),
            cpu_planar: Default::default(),
        }
    }

    /// The prepass pipeline of `key`, compiled the first time an engine on the device asks for it.
    fn pre_pipe(&self, d: &wgpu::Device, key: PreKey) -> wgpu::RenderPipeline {
        let mut pipes = self.pre_pipes.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        let (m, l, gbuffer) = (&self.main_mod, &self.main_layout, self.gbuffer);
        pipes
            .entry(key)
            .or_insert_with(|| {
                let _creation = crate::gpu::creation_lock();
                d.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
                    label: Some("three-prepass"),
                    layout: Some(l),
                    vertex: wgpu::VertexState {
                        module: m,
                        entry_point: Some("vs_main"),
                        compilation_options: Default::default(),
                        buffers: &[Some(vertex_layout())],
                    },
                    primitive: wgpu::PrimitiveState {
                        front_face: wgpu::FrontFace::Ccw,
                        cull_mode: if key.cull { Some(wgpu::Face::Back) } else { None },
                        ..Default::default()
                    },
                    depth_stencil: Some(wgpu::DepthStencilState {
                        format: wgpu::TextureFormat::Depth32Float,
                        depth_write_enabled: Some(true),
                        depth_compare: Some(wgpu::CompareFunction::GreaterEqual),
                        stencil: Default::default(),
                        bias: Default::default(),
                    }),
                    multisample: Default::default(),
                    fragment: Some(wgpu::FragmentState {
                        module: m,
                        entry_point: Some("fs_prepass"),
                        compilation_options: wgpu::PipelineCompilationOptions {
                            constants: &[
                                ("PLAIN_MATERIAL", key.plain as u32 as f64),
                                ("ALPHA_MASK", key.alpha_mask as u32 as f64),
                                ("PREPASS_REFLECTANCE", key.reflectance as u32 as f64),
                            ],
                            ..Default::default()
                        },
                        targets: &[Some(FORMAT.into()), Some(gbuffer.into())],
                    }),
                    multiview_mask: None,
                    cache: None,
                })
            })
            .clone()
    }

    /// The material pipeline of `key`, gathering its shadow taps or not, compiled the first time an engine on the
    /// device asks for it.
    fn pipe(&self, d: &wgpu::Device, key: PipeKey, gather: bool) -> wgpu::RenderPipeline {
        let mut pipes = self.pipes.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        let (m, l, samples) = (&self.main_mod, &self.main_layout, self.samples);
        pipes
            .entry((key, gather))
            .or_insert_with(|| {
                let _creation = crate::gpu::creation_lock();
                d.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
                    label: Some("three-main"),
                    layout: Some(l),
                    vertex: wgpu::VertexState {
                        module: m,
                        entry_point: Some("vs_main"),
                        compilation_options: Default::default(),
                        buffers: &[Some(vertex_layout())],
                    },
                    // (b − a) × (c − a) points outward; after the projection's y flip those triangles wind counter-clockwise in NDC
                    primitive: wgpu::PrimitiveState {
                        front_face: wgpu::FrontFace::Ccw,
                        cull_mode: if key.cull { Some(wgpu::Face::Back) } else { None },
                        ..Default::default()
                    },
                    depth_stencil: Some(wgpu::DepthStencilState {
                        format: wgpu::TextureFormat::Depth32Float,
                        depth_write_enabled: Some(!key.blend),
                        depth_compare: Some(wgpu::CompareFunction::GreaterEqual),
                        stencil: Default::default(),
                        bias: Default::default(),
                    }),
                    multisample: wgpu::MultisampleState { count: samples, ..Default::default() },
                    fragment: Some(wgpu::FragmentState {
                        module: m,
                        entry_point: Some(if key.log_depth { "fs_main_log" } else { "fs_main" }),
                        compilation_options: wgpu::PipelineCompilationOptions {
                            constants: &[
                                ("PLAIN_MATERIAL", key.plain as u32 as f64),
                                ("ALL_GLOBAL_LIGHTS", key.global_lights as u32 as f64),
                                ("LIGHT_SIGNATURE", key.light_signature as f64),
                                ("ALPHA_MASK", key.alpha_mask as u32 as f64),
                                ("GATHER_SHADOW", gather as u32 as f64),
                            ],
                            ..Default::default()
                        },
                        targets: &[Some(wgpu::ColorTargetState {
                            format: FORMAT,
                            blend: if key.blend { Some(PREMUL) } else { None },
                            write_mask: wgpu::ColorWrites::ALL,
                        })],
                    }),
                    multiview_mask: None,
                    cache: None,
                })
            })
            .clone()
    }

    /// The kernel that rasterises the depth-of-field aperture, compiled on first use.
    fn dof_kernel(&self, d: &wgpu::Device) -> &wgpu::ComputePipeline {
        self.dof_kernel.get_or_init(|| {
            let shader = d.create_shader_module(wgpu::ShaderModuleDescriptor {
                label: Some("three-dof-aperture"),
                source: wgpu::ShaderSource::Wgsl(format!("{TYPES}\n{}", include_str!("three_dof_kernel.wgsl")).into()),
            });
            let _creation = crate::gpu::creation_lock();
            d.create_compute_pipeline(&wgpu::ComputePipelineDescriptor {
                label: Some("three-dof-aperture"),
                layout: None,
                module: &shader,
                entry_point: Some("cs_aperture"),
                compilation_options: Default::default(),
                cache: None,
            })
        })
    }

    /// The linear-work splat scatter of software adapters, compiled on first use.
    fn software_scatter(&self, d: &wgpu::Device) -> &wgpu::ComputePipeline {
        self.software_scatter.get_or_init(|| {
            let module = d.create_shader_module(wgpu::ShaderModuleDescriptor {
                label: Some("three-sort-cpu"),
                source: wgpu::ShaderSource::Wgsl(sort_src().into()),
            });
            let layout = d.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
                label: None,
                bind_group_layouts: &[Some(&self.bgl_sort)],
                immediate_size: 0,
            });
            let _creation = crate::gpu::creation_lock();
            d.create_compute_pipeline(&wgpu::ComputePipelineDescriptor {
                label: Some("cs_scatter_cpu"),
                layout: Some(&layout),
                module: &module,
                entry_point: Some("cs_scatter_cpu"),
                compilation_options: Default::default(),
                cache: None,
            })
        })
    }
}

impl ThreeEngine {
    pub fn new(device: Arc<wgpu::Device>, queue: Arc<wgpu::Queue>) -> ThreeEngine {
        ThreeEngine::new_with(device, queue, wgpu::TextureFormat::Rgba32Float, wgpu::TextureFormat::R32Float)
    }

    /// An engine whose float targets use formats the device renders to: view depth and
    /// reflectance in `gbuffer`, resolved depth and depth-of-field tiles in `scalar` (see
    /// `Gpu::gbuffer_depth` and `Gpu::scalar_target`: 32-bit float where the device can).
    pub fn new_with(
        device: Arc<wgpu::Device>,
        queue: Arc<wgpu::Queue>,
        gbuffer: wgpu::TextureFormat,
        scalar: wgpu::TextureFormat,
    ) -> ThreeEngine {
        Self::new_with_samples(device, queue, gbuffer, scalar, 1)
    }

    /// Builds the raster pipelines for an adapter-supported count of 1, 2 or 4 samples.
    pub fn new_with_samples(
        device: Arc<wgpu::Device>,
        queue: Arc<wgpu::Queue>,
        gbuffer: wgpu::TextureFormat,
        scalar: wgpu::TextureFormat,
        samples: u32,
    ) -> ThreeEngine {
        assert!(matches!(samples, 1 | 2 | 4));
        let d = &*device;
        let kit = KITS.get(&device, (gbuffer, scalar, samples), || Kit::new(d, gbuffer, scalar, samples));
        let bgl_frame = kit.bgl_frame.clone();
        let bgl_mat = kit.bgl_mat.clone();
        let bgl_obj = kit.bgl_obj.clone();
        let bgl_splat = kit.bgl_splat.clone();
        let bgl_ssr = kit.bgl_ssr.clone();
        let bgl_post = kit.bgl_post.clone();
        let bgl_depth = kit.bgl_depth.clone();
        let bgl_sort = kit.bgl_sort.clone();
        let shadow_pipe = kit.shadow_pipe.clone();
        let dome_pipe = kit.dome_pipe.clone();
        let star_pipe = kit.star_pipe.clone();
        let star_overlay_pipe = kit.star_overlay_pipe.clone();
        let bgl_star_overlay = kit.bgl_star_overlay.clone();
        let splat_pipe = kit.splat_pipe.clone();
        let blit_pipe = kit.blit_pipe.clone();
        let ssao_pipe = kit.ssao_pipe.clone();
        let ao_blur_pipe = kit.ao_blur_pipe.clone();
        let ssr_pipe = kit.ssr_pipe.clone();
        let under_pipe = kit.under_pipe.clone();
        let dof_pipe = kit.dof_pipe.clone();
        let tile_max_pipe = kit.tile_max_pipe.clone();
        let tile_dilate_pipe = kit.tile_dilate_pipe.clone();
        let depth_pipe = kit.depth_pipe.clone();
        let depth_coc_pipe = kit.depth_coc_pipe.clone();
        let sort_pipes = kit.sort_pipes.clone();
        #[cfg(test)]
        let ao_separate = kit.ao_separate.clone();
        let repeat_smp = d.create_sampler(&wgpu::SamplerDescriptor {
            address_mode_u: wgpu::AddressMode::Repeat,
            address_mode_v: wgpu::AddressMode::Repeat,
            mag_filter: wgpu::FilterMode::Linear,
            min_filter: wgpu::FilterMode::Linear,
            mipmap_filter: wgpu::MipmapFilterMode::Linear,
            ..Default::default()
        });
        let clamp_smp = d.create_sampler(&wgpu::SamplerDescriptor {
            mag_filter: wgpu::FilterMode::Linear,
            min_filter: wgpu::FilterMode::Linear,
            mipmap_filter: wgpu::MipmapFilterMode::Linear,
            ..Default::default()
        });
        let cmp_smp = d.create_sampler(&wgpu::SamplerDescriptor {
            mag_filter: wgpu::FilterMode::Linear,
            min_filter: wgpu::FilterMode::Linear,
            compare: Some(wgpu::CompareFunction::LessEqual),
            ..Default::default()
        });
        let no_aerial = Arc::new(aerial_gpu(d, &queue, [[0.0; 4]; 2], [1, 1, 2], &[[0; 4]; 2], &[[0.0; 4]]));
        let no_shell = d.create_buffer_init(&wgpu::util::BufferInitDescriptor {
            label: Some("three-no-shell"),
            contents: bytemuck::cast_slice(&[[0.0f32; 4]]),
            usage: wgpu::BufferUsages::STORAGE,
        });
        let mut eng = ThreeEngine {
            gbuffer,
            scalar,
            samples,
            targets: Default::default(),
            white: Arc::new(TexGpu {
                view: texture(d, [1, 1], wgpu::TextureFormat::Rgba8Unorm, 1, 1, 1, "white")
                    .create_view(&Default::default()),
                key: 0,
                size: [1, 1],
                rgba: Arc::from([255u8; 4]),
                srgb: false,
                sampler: None,
            }),
            no_ring: d.create_buffer_init(&wgpu::util::BufferInitDescriptor {
                label: Some("three-no-ring"),
                contents: &[0u8; 16],
                usage: wgpu::BufferUsages::STORAGE,
            }),
            brdf: texture(d, [1, 1], FORMAT, 1, 1, 1, "brdf").create_view(&Default::default()),
            black_env: texture(d, [1, 1], FORMAT, 1, 1, 1, "black-env").create_view(&Default::default()),
            no_aerial,
            no_shell,
            no_aperture: d.create_buffer(&wgpu::BufferDescriptor {
                label: Some("three-no-aperture"),
                size: APERTURE_BYTES,
                usage: wgpu::BufferUsages::STORAGE | wgpu::BufferUsages::UNIFORM,
                mapped_at_creation: false,
            }),
            device: device.clone(),
            queue,
            kit,
            #[cfg(test)]
            specialize_plain: true,
            #[cfg(test)]
            specialize_alpha_mask: true,
            #[cfg(test)]
            gather_shadows: true,
            specialize_global_lights: true,
            bgl_frame,
            bgl_mat,
            bgl_obj,
            bgl_splat,
            bgl_ssr,
            pt: None,
            pt_geometry: Default::default(),
            budget_share: 1,
            idle_budget: IDLE_ASSET_BUDGET,
            geodesic: None,
            pre_pipes: HashMap::new(),
            ssao_pipe,
            ao_blur_pipe,
            #[cfg(test)]
            ao_separate,
            #[cfg(test)]
            pack_ao: true,
            ssr_pipe,
            bgl_post,
            bgl_depth,
            bgl_sort,
            pipes: HashMap::new(),
            shadow_pipe,
            dome_pipe,
            star_pipe,
            star_overlay_pipe,
            bgl_star_overlay,
            splat_pipe,
            blit_pipe,
            under_pipe,
            dof_pipe,
            dof_kernel_pipe: None,
            tile_max_pipe,
            tile_dilate_pipe,
            depth_pipe,
            depth_coc_pipe,
            sort_pipes,
            software_scatter: None,
            sorted_splats: Default::default(),
            sort_scratch: None,
            software_adapter: false,
            cpu_profile: cpu::Profile::Reference,
            repeat_smp,
            clamp_smp,
            cmp_smp,
            sets: Vec::new(),
            sets_used: 0,
            meshes: AssetCache::default(),
            param_meshes: HashMap::new(),
            textures: AssetCache::default(),
            drape_order: Default::default(),
            envs: HashMap::new(),
            splat_cache: HashMap::new(),
            next_key: 1,
            ies_rows: HashMap::new(),
            ies_kept: None,
            ies_empty: None,
            #[cfg(test)]
            ies_uploads: 0,
            shadow_maps: Vec::new(),
            #[cfg(test)]
            keep_shadow_maps: true,
            tile_words: Vec::new(),
            #[cfg(test)]
            unroll_every_light: false,
            #[cfg(test)]
            shadow_views_drawn: 0,
            #[cfg(test)]
            skip_unused_passes: true,
            stats: Stats3::default(),
            time_gpu: false,
            pt_timers: Vec::new(),
            pt_samples: Vec::new(),
            rays: true,
            traced_with_rays: false,
            raster_timers: Vec::new(),
        };
        // 1×1 white and the BRDF table
        let white = eng.upload_rgba8(1, 1, &[255, 255, 255, 255], false);
        eng.white = white;
        let n = 32;
        let lut: Vec<u16> = sr_3d::env::brdf_lut(n).iter().flat_map(|p| half4([p[0], p[1], 0.0, 1.0])).collect();
        let t = texture(&eng.device, [n as u32, n as u32], FORMAT, 1, 1, 1, "brdf");
        eng.write_tex(&t, 0, [n as u32, n as u32], bytemuck::cast_slice(&lut), 8);
        eng.brdf = t.create_view(&Default::default());
        eng
    }

    fn write_tex(&self, t: &wgpu::Texture, mip: u32, size: [u32; 2], data: &[u8], bpp: u32) {
        self.queue.write_texture(
            wgpu::TexelCopyTextureInfo {
                texture: t,
                mip_level: mip,
                origin: wgpu::Origin3d::ZERO,
                aspect: wgpu::TextureAspect::All,
            },
            data,
            wgpu::TexelCopyBufferLayout {
                offset: 0,
                bytes_per_row: Some(size[0] * bpp),
                rows_per_image: Some(size[1]),
            },
            wgpu::Extent3d { width: size[0], height: size[1], depth_or_array_layers: 1 },
        );
    }

    /// The depth and normal prepass for the screen-space effects (view normal + roughness, view depth +
    /// reflectance), specialized as `key` says: from the device's kit (see [`Kit::pre_pipe`]); the engine keeps the keys
    /// its scenes used.
    fn pre_pipe(&mut self, key: PreKey) {
        let (kit, d) = (&self.kit, &self.device);
        self.pre_pipes.entry(key).or_insert_with(|| kit.pre_pipe(d, key));
    }

    /// The material pipeline of `key`, from the device's kit (see [`Kit::pipe`]); the engine keeps the keys its scenes
    /// used.
    fn pipe(&mut self, key: PipeKey) -> &wgpu::RenderPipeline {
        #[cfg(test)]
        let gather = self.gather_shadows;
        #[cfg(not(test))]
        let gather = true;
        let (kit, d) = (&self.kit, &self.device);
        self.pipes.entry(key).or_insert_with(|| kit.pipe(d, key, gather))
    }

    /// Keeps a `1 / workers` share of the default path tracer cache budgets, for one of `workers` renderers in a
    /// process.
    pub fn share_budgets(&mut self, workers: usize) {
        self.budget_share = workers.max(1);
        self.idle_budget = IDLE_ASSET_BUDGET / self.budget_share as u64;
        self.pt_geometry.set_budget(crate::pathtrace::GEOMETRY_BUDGET / self.budget_share);
        if let Some(pt) = &self.pt {
            pt.share_budgets(self.budget_share);
        }
    }

    /// Keeps at most `bytes` of idle meshes and at most `bytes` of idle textures between frames.
    pub fn set_idle_budget(&mut self, bytes: u64) {
        self.idle_budget = bytes;
    }

    /// Ends a frame: drops the meshes and textures no pass used since the last call, least recently used first,
    /// until the idle ones of each kind fit the budget. Returns how many were dropped.
    pub fn end_frame(&mut self) -> usize {
        self.meshes.end_frame(self.idle_budget) + self.textures.end_frame(self.idle_budget)
    }

    /// The path tracer, made on first use with this engine's share of the cache budgets.
    fn path_tracer(&mut self) -> &mut crate::pathtrace::PtGpu {
        let (device, share) = (&self.device, self.budget_share);
        self.pt.get_or_insert_with(|| {
            let pt = crate::pathtrace::PtGpu::new(device, FORMAT);
            pt.share_budgets(share);
            pt
        })
    }

    /// Bytes of path traced geometry this engine retains at most.
    pub fn pt_geometry_budget(&self) -> usize {
        self.pt_geometry.budget()
    }

    /// Bytes of packed path tracer storage this engine keeps at most (making the path tracer).
    pub fn pt_packed_budget(&mut self) -> u64 {
        self.path_tracer().packed_budget()
    }

    /// Uploads an RGBA8 image with a CPU-built mip chain, reduced to the device's texture
    /// limit (8192 at most, as 2D images are) when it is larger.
    pub fn upload_rgba8(&mut self, w: u32, h: u32, rgba: &[u8], srgb: bool) -> Arc<TexGpu> {
        let cap = self.device.limits().max_texture_dimension_2d.min(8192);
        let mut img = image::RgbaImage::from_raw(w, h, rgba.to_vec()).unwrap_or_else(|| image::RgbaImage::new(w, h));
        let [w, h] = fit_texture(w.max(1), h.max(1), cap);
        if img.dimensions() != (w, h) {
            img = image::imageops::thumbnail(&img, w, h);
        }
        let rgba: Arc<[u8]> = img.as_raw().clone().into();
        let mips = 32 - w.max(h).max(1).leading_zeros();
        let format = if srgb { wgpu::TextureFormat::Rgba8UnormSrgb } else { wgpu::TextureFormat::Rgba8Unorm };
        let t = texture(&self.device, [w, h], format, mips, 1, 1, "material-map");
        for level in 0..mips {
            let (lw, lh) = ((w >> level).max(1), (h >> level).max(1));
            if level > 0 {
                img = image::imageops::resize(&img, lw, lh, image::imageops::FilterType::Triangle);
            }
            self.write_tex(&t, level, [lw, lh], img.as_raw(), 4);
        }
        self.next_key += 1;
        Arc::new(TexGpu {
            view: t.create_view(&Default::default()),
            key: self.next_key,
            size: [w, h],
            rgba,
            srgb,
            sampler: None,
        })
    }

    /// Uploads a decoded material texture, retaining its explicit sampling contract.
    pub fn upload_texture(&mut self, texture: &sr_3d::Texture) -> Arc<TexGpu> {
        let mut gpu = self.upload_rgba8(texture.width, texture.height, &texture.rgba, texture.srgb);
        Arc::get_mut(&mut gpu).expect("new texture").sampler = texture.sampler;
        gpu
    }

    /// Uploads a mesh.
    pub fn upload_mesh(&self, vertices: &[Vertex], indices: &[u32]) -> Arc<MeshGpu> {
        self.upload_mesh_owned(vertices.to_vec(), indices.to_vec())
    }

    /// As [`Self::upload_mesh`], keeping the vectors as the host copy instead of copying them.
    pub fn upload_mesh_owned(&self, vertices: Vec<Vertex>, indices: Vec<u32>) -> Arc<MeshGpu> {
        self.upload_mesh_shared(Arc::new((vertices, indices)))
    }

    /// As [`Self::upload_mesh`], sharing the vectors as the host copy.
    pub fn upload_mesh_shared(&self, cpu: Arc<(Vec<Vertex>, Vec<u32>)>) -> Arc<MeshGpu> {
        let (vertices, indices) = (&cpu.0, &cpu.1);
        let (mut lo, mut hi) = (Vec3::splat(f32::MAX), Vec3::splat(f32::MIN));
        for v in vertices {
            lo = lo.min(Vec3::from(v.pos));
            hi = hi.max(Vec3::from(v.pos));
        }
        if vertices.is_empty() {
            (lo, hi) = (Vec3::ZERO, Vec3::ZERO);
        }
        let vbuf = self.device.create_buffer_init(&wgpu::util::BufferInitDescriptor {
            label: Some("mesh-v"),
            contents: bytemuck::cast_slice(vertices),
            usage: wgpu::BufferUsages::VERTEX,
        });
        let ibuf = self.device.create_buffer_init(&wgpu::util::BufferInitDescriptor {
            label: Some("mesh-i"),
            contents: bytemuck::cast_slice(indices),
            usage: wgpu::BufferUsages::INDEX,
        });
        let count = indices.len() as u32;
        Arc::new(MeshGpu { vbuf, ibuf, count, cpu, lo, hi })
    }

    /// Uploads a camera's aerial perspective and fog (`sr_3d::aerial::AerialSky`): the volume of its march when it
    /// has one, the horizon table of its closed form.
    pub fn upload_aerial(
        &self,
        uniforms: [[f32; 4]; 2],
        volume: Option<&sr_3d::aerial::AerialVolume>,
        horizon: &[[f64; 3]],
    ) -> Arc<AerialGpu> {
        let horizon: Vec<[f32; 4]> = horizon.iter().map(|c| [c[0] as f32, c[1] as f32, c[2] as f32, 1.0]).collect();
        let (size, texels) = match volume {
            Some(v) => {
                let [w, h, n] = v.size();
                let texels: Vec<[u16; 4]> = v.inscatter().iter().chain(v.transmittance()).map(|t| half4(*t)).collect();
                ([w as u32, h as u32, 2 * n as u32], texels)
            }
            None => ([1, 1, 2], vec![[0; 4]; 2]),
        };
        Arc::new(aerial_gpu(&self.device, &self.queue, uniforms, size, &texels, &horizon))
    }

    /// Uploads a planet's atmosphere shell for one eye: its table ([`sr_3d::planet_shell::PlanetShell::table`]) and
    /// the march to the surfaces, whose uniforms are [`AerialGpu`]'s.
    pub fn upload_planet_shell(
        &self,
        table: &[[f32; 4]],
        uniforms: [[f32; 4]; 2],
        volume: &sr_3d::aerial::AerialVolume,
    ) -> Arc<PlanetShellGpu> {
        let texture = shell_table_gpu(&self.device, &self.queue, table);
        let table = self.device.create_buffer_init(&wgpu::util::BufferInitDescriptor {
            label: Some("three-planet-shell"),
            contents: bytemuck::cast_slice(table),
            usage: wgpu::BufferUsages::STORAGE,
        });
        Arc::new(PlanetShellGpu { table, texture, aerial: self.upload_aerial(uniforms, Some(volume), &[[0.0; 3]]) })
    }

    /// Prefilters and uploads an environment.
    pub fn upload_env(&self, eq: &sr_3d::env::Equirect) -> Arc<EnvGpu> {
        self.upload_sky(eq, eq, &[])
    }

    /// Prefilters and uploads an environment that lights with `eq` and its `discs` (`sr_3d::env::prefilter_discs`)
    /// and is seen as `seen`: a physical sky lights with its sun's power and draws the disc itself.
    pub fn upload_sky(
        &self,
        eq: &sr_3d::env::Equirect,
        seen: &sr_3d::env::Equirect,
        discs: &[sr_3d::env::Disc],
    ) -> Arc<EnvGpu> {
        // lighting uses a 512-wide prefiltered chain; the visible sky keeps the source's resolution
        let base = eq.width.clamp(64, 512).next_power_of_two().min(512);
        let levels = (base.trailing_zeros() as usize).saturating_sub(2).clamp(2, 7);
        let pf = sr_3d::env::prefilter_discs(eq, base, levels, discs);
        let t = texture(&self.device, [pf.mips[0].0, pf.mips[0].1], FORMAT, levels as u32, 1, 1, "environment");
        for (k, (w, h, px)) in pf.mips.iter().enumerate() {
            let data: Vec<u16> = px.iter().flat_map(|p| half4(*p)).collect();
            self.write_tex(&t, k as u32, [*w, *h], bytemuck::cast_slice(&data), 8);
        }
        let cap = self.device.limits().max_texture_dimension_2d.min(8192);
        let resized;
        let src = if seen.width > cap || seen.height > cap {
            let w = cap.min(seen.width * cap / seen.height.max(1)).max(1);
            resized = seen.resized(w, (seen.height * w / seen.width).max(1));
            &resized
        } else {
            seen
        };
        let (w0, h0, px0) = &pf.mips[0];
        let mip0 =
            Arc::new((*w0, *h0, px0.iter().map(|p| half4(*p).map(|b| half::f16::from_bits(b).to_f32())).collect()));
        let sky = texture(&self.device, [src.width, src.height], FORMAT, 1, 1, 1, "sky");
        let data: Vec<u16> = src.rgb.iter().flat_map(|p| half4([p[0], p[1], p[2], 1.0])).collect();
        self.write_tex(&sky, 0, [src.width, src.height], bytemuck::cast_slice(&data), 8);
        Arc::new(EnvGpu {
            view: t.create_view(&Default::default()),
            sky: sky.create_view(&Default::default()),
            mips: levels as u32,
            sh: pf.sh,
            mip0,
        })
    }

    /// Uploads splats: position and opacity, the covariance R S Sᵀ Rᵀ, colour. A set larger
    /// than one storage binding of the device is cut to what fits ([`splat_note`] reports it).
    pub fn upload_splats(&self, s: &sr_3d::Splats) -> Arc<SplatGpu> {
        let sh = s.sh_degree > 0 && s.sh.len() == s.len();
        self.upload_splats_within(s, splat_capacity(&self.device.limits(), sh).min(u32::MAX as u64) as usize)
    }

    /// [`upload_splats`](Self::upload_splats) of the first `cap` splats.
    pub fn upload_splats_within(&self, s: &sr_3d::Splats, cap: usize) -> Arc<SplatGpu> {
        let n = s.len().min(cap);
        let mut data: Vec<[f32; 16]> = Vec::with_capacity(n);
        let (mut lo, mut hi) = (Vec3::splat(f32::MAX), Vec3::splat(f32::MIN));
        for i in 0..n {
            let p = Vec3::from(s.pos[i]);
            lo = lo.min(p);
            hi = hi.max(p);
            let r = glam::Mat3::from_quat(glam::Quat::from_array(s.rot[i]));
            let m = r * glam::Mat3::from_diagonal(Vec3::from(s.scale[i]));
            let c = m * m.transpose();
            let col = s.color[i];
            data.push([
                p.x, p.y, p.z, col[3], c.x_axis.x, c.y_axis.x, c.z_axis.x, c.y_axis.y, c.z_axis.y, c.z_axis.z, 0.0,
                0.0, col[0], col[1], col[2], 1.0,
            ]);
        }
        if data.is_empty() {
            data.push([0.0; 16]);
            (lo, hi) = (Vec3::ZERO, Vec3::ZERO);
        }
        let buf = self.device.create_buffer_init(&wgpu::util::BufferInitDescriptor {
            label: Some("splats"),
            contents: bytemuck::cast_slice(&data),
            usage: wgpu::BufferUsages::STORAGE,
        });
        let has_sh = s.sh_degree > 0 && s.sh.len() == s.len() && n > 0;
        let dummy = [[0.0f32; 48]];
        let sh = self.device.create_buffer_init(&wgpu::util::BufferInitDescriptor {
            label: Some("splat-sh"),
            contents: bytemuck::cast_slice(if has_sh { &s.sh[..n] } else { &dummy[..] }),
            usage: wgpu::BufferUsages::STORAGE,
        });
        Arc::new(SplatGpu {
            buf,
            sh,
            sh_degree: if has_sh { s.sh_degree.min(3) } else { 0 },
            n: n as u32,
            lo,
            hi,
            cpu: data.into(),
            cpu_sh: if has_sh { s.sh[..n].to_vec().into() } else { Arc::from([]) },
        })
    }

    /// The sets the next pass writes: the first the queue has not taken since [`Self::submitted`], or a new one.
    fn take_set(&mut self) -> (usize, PassSet) {
        let slot = self.sets_used;
        self.sets_used += 1;
        let set = if slot < self.sets.len() { std::mem::take(&mut self.sets[slot]) } else { PassSet::default() };
        (slot, set)
    }

    /// Keeps `set` as the one of pass `slot` since the last submit, for the pass in that place after the next.
    fn keep_set(&mut self, slot: usize, set: PassSet) {
        if slot < self.sets.len() {
            self.sets[slot] = set;
        } else if slot < KEPT_SETS {
            self.sets.resize_with(slot, Default::default);
            self.sets.push(set);
        }
    }

    /// The queue took every pass recorded so far: their buffer sets serve the passes recorded next. The renderer
    /// calls this after each submit; until it does, every pass recorded gets a set of its own.
    pub fn submitted(&mut self) {
        self.sets_used = 0;
    }

    /// The key of the bind group over `maps` and `uniform` in `binds`, made when it is missing (counted in `made`).
    fn mat_bind(
        &self,
        binds: &mut HashMap<[u64; 8], wgpu::BindGroup>,
        maps: &Maps,
        uniform: &wgpu::Buffer,
        made: &mut usize,
    ) -> [u64; 8] {
        let key = std::array::from_fn(|k| maps[k].as_ref().map(|t| t.key).unwrap_or(0));
        if let std::collections::hash_map::Entry::Vacant(e) = binds.entry(key) {
            let slot = |k: usize| match k {
                3 => maps[3].as_ref().or(maps[6].as_ref()),
                k => maps[k].as_ref(),
            };
            let views: Vec<&wgpu::TextureView> =
                (0..6).map(|k| slot(k).map(|t| &t.view).unwrap_or(&self.white.view)).collect();
            let mut entries = vec![wgpu::BindGroupEntry {
                binding: 0,
                resource: wgpu::BindingResource::Buffer(wgpu::BufferBinding {
                    buffer: uniform,
                    offset: 0,
                    size: std::num::NonZeroU64::new(std::mem::size_of::<MaterialU>() as u64),
                }),
            }];
            for (k, v) in views.iter().enumerate() {
                entries.push(wgpu::BindGroupEntry {
                    // the six material maps at 1 to 6, the sampler at 7
                    binding: k as u32 + 1,
                    resource: wgpu::BindingResource::TextureView(v),
                });
            }
            entries
                .push(wgpu::BindGroupEntry { binding: 7, resource: wgpu::BindingResource::Sampler(&self.repeat_smp) });
            // a ring's strip, its texels read exactly (the planets draft's rule 5); the bind group keeps the buffer
            let strip = maps[7].as_ref().map(|t| {
                self.device.create_buffer_init(&wgpu::util::BufferInitDescriptor {
                    label: Some("three-ring-strip"),
                    contents: bytemuck::cast_slice(&ring_texels(t)),
                    usage: wgpu::BufferUsages::STORAGE,
                })
            });
            entries.push(wgpu::BindGroupEntry {
                binding: 8,
                resource: strip.as_ref().unwrap_or(&self.no_ring).as_entire_binding(),
            });
            let bg = self.device.create_bind_group(&wgpu::BindGroupDescriptor {
                label: Some("three-material"),
                layout: &self.bgl_mat,
                entries: &entries,
            });
            e.insert(bg);
            *made += 1;
        }
        key
    }
}

/// A shadow view: its matrix (standard depth, 0..1).
fn shadow_proj(fov_deg: f32, near: f32, far: f32) -> Mat4 {
    let f = 1.0 / (fov_deg.to_radians() * 0.5).tan();
    let (n, fa) = (near, far.max(near + 1.0));
    Mat4::from_cols_array(&[
        f,
        0.0,
        0.0,
        0.0,
        0.0,
        f,
        0.0,
        0.0,
        0.0,
        0.0,
        fa / (fa - n),
        1.0,
        0.0,
        0.0,
        -fa * n / (fa - n),
        0.0,
    ])
}

/// View matrix looking from `eye` along `dir` (camera convention: z forward, y down).
fn look(eye: Vec3, dir: Vec3) -> Mat4 {
    let f = dir.normalize_or(Vec3::Z);
    let hint = if f.y.abs() > 0.99 { Vec3::Z } else { Vec3::Y };
    let r = hint.cross(f).normalize() * -1.0;
    let d = f.cross(r).normalize() * -1.0;
    Mat4::from_cols(r.extend(0.0), d.extend(0.0), f.extend(0.0), eye.extend(1.0)).inverse()
}

fn corners(lo: Vec3, hi: Vec3) -> [Vec3; 8] {
    std::array::from_fn(|k| {
        Vec3::new(
            if k & 1 == 0 { lo.x } else { hi.x },
            if k & 2 == 0 { lo.y } else { hi.y },
            if k & 4 == 0 { lo.z } else { hi.z },
        )
    })
}

/// Conservatively rejects object bounds outside a standard-depth clip volume.
fn bounds_outside_clip(lo: Vec3, hi: Vec3, model: Mat4, clip: Mat4) -> bool {
    if !lo.is_finite() || !hi.is_finite() || lo.cmpgt(hi).any() {
        return false;
    }
    let abs = |m: Mat4| Mat4::from_cols(m.x_axis.abs(), m.y_axis.abs(), m.z_axis.abs(), m.w_axis.abs());
    let (model_abs, clip_abs) = (abs(model), abs(clip));
    let mut outside = 0b11_1111u8;
    for corner in corners(lo, hi) {
        let local = corner.extend(1.0);
        // Match the vertex shader's two transforms. Bound cancellation error
        // with absolute products, rather than the potentially tiny result.
        let p = clip * (model * local);
        if !p.is_finite() {
            return false;
        }
        let magnitude = (clip_abs * (model_abs * local.abs())).max_element();
        let margin = 64.0 * f32::EPSILON * magnitude.max(1.0);
        let planes = [p.x + p.w, p.w - p.x, p.y + p.w, p.w - p.y, p.z, p.w - p.z];
        let mut bits = 0;
        for (k, distance) in planes.into_iter().enumerate() {
            if distance < -margin {
                bits |= 1 << k;
            }
        }
        outside &= bits;
        if outside == 0 {
            return false;
        }
    }
    outside != 0
}

/// Screen tile range touched by a light (inclusive), or `None` when it is off screen.
fn light_tiles(l: &Light3, vp: &Mat4, size: [u32; 2], tiles: [u32; 2]) -> Option<[u32; 4]> {
    let all = Some([0, 0, tiles[0] - 1, tiles[1] - 1]);
    if matches!(l.kind, LightKind::Ambient | LightKind::Directional) || l.range <= 0.0 {
        return all;
    }
    let r = l.range + l.size[0].max(l.size[1]).max(l.size[2]);
    let (mut lo, mut hi) = (glam::Vec2::splat(f32::MAX), glam::Vec2::splat(f32::MIN));
    for c in corners(l.pos - Vec3::splat(r), l.pos + Vec3::splat(r)) {
        let q = *vp * c.extend(1.0);
        if q.w <= 1e-3 {
            return all;
        }
        let ndc = glam::Vec2::new(q.x / q.w, q.y / q.w);
        let px = glam::Vec2::new((ndc.x * 0.5 + 0.5) * size[0] as f32, (0.5 - ndc.y * 0.5) * size[1] as f32);
        lo = lo.min(px);
        hi = hi.max(px);
    }
    if hi.x < 0.0 || hi.y < 0.0 || lo.x >= size[0] as f32 || lo.y >= size[1] as f32 {
        return None;
    }
    let t = |v: f32, n: u32| ((v.max(0.0) as u32) / TILE).min(n - 1);
    Some([t(lo.x, tiles[0]), t(lo.y, tiles[1]), t(hi.x, tiles[0]), t(hi.y, tiles[1])])
}

/// The key of a shadow array's content and the casters' meshes it hashes by address, or `None` when a caster is
/// deformed (`deformed`) or displaced: their vertices are not known by the mesh alone.
fn shadow_key(
    scene: &Scene3,
    mats: &[Mat4],
    map_size: u32,
    runs: &[(usize, u32, u32, u32)],
    obj_bytes: &[u8],
    deformed: impl Fn(usize) -> bool,
) -> Option<(u64, Vec<Arc<MeshGpu>>)> {
    use std::hash::{Hash, Hasher};
    let mut h = std::collections::hash_map::DefaultHasher::new();
    let mut meshes = Vec::new();
    (map_size, mats.len(), runs.len()).hash(&mut h);
    for m in mats {
        m.to_cols_array().map(f32::to_bits).hash(&mut h);
    }
    for &(i, view, offset, count) in runs {
        let dr = &scene.draws[i];
        let MeshSrc::Cached(mesh) = &dr.mesh else { return None };
        if deformed(i) || dr.maps[5].is_some() {
            return None;
        }
        (Arc::as_ptr(mesh) as usize, view, count).hash(&mut h);
        meshes.push(mesh.clone());
        for k in 0..count as usize {
            let at = offset as usize + k * 256;
            let o: &ObjectU = bytemuck::from_bytes(&obj_bytes[at..at + std::mem::size_of::<ObjectU>()]);
            (o.model.map(|c| c.map(f32::to_bits)), o.spacing[3].to_bits()).hash(&mut h);
        }
    }
    Some((h.finish(), meshes))
}

/// Fills `words` with the lights of each tile, row by row: a tile's [`MAX_PER_TILE`] + 1 words hold its count, then
/// the lights whose tile rectangle (`rects`, by light) covers it, in scene order, at most [`MAX_PER_TILE`]. Words past
/// a tile's count are left as they were: nothing reads them. Returns whether some tile had more lights.
fn fill_tile_lists(words: &mut Vec<u32>, rects: &[Option<[u32; 4]>], tiles: [u32; 2]) -> bool {
    let stride = MAX_PER_TILE + 1;
    words.resize((tiles[0] * tiles[1]) as usize * stride, 0);
    for count in words.iter_mut().step_by(stride) {
        *count = 0;
    }
    let mut overflow = false;
    for (li, r) in rects.iter().enumerate() {
        let Some([x0, y0, x1, y1]) = *r else { continue };
        for ty in y0..=y1 {
            for tx in x0..=x1 {
                let base = (ty * tiles[0] + tx) as usize * stride;
                let n = words[base] as usize;
                if n < MAX_PER_TILE {
                    words[base + 1 + n] = li as u32;
                    words[base] += 1;
                } else {
                    overflow = true;
                }
            }
        }
    }
    overflow
}

impl ThreeEngine {
    /// The IES table of `lights` and each light's row in it (-1 without a profile).
    fn ies_atlas(&mut self, lights: &[Light3], skip_unused: bool) -> (wgpu::TextureView, Vec<f32>) {
        let mut rows: Vec<Arc<Vec<f32>>> = Vec::new();
        let mut index = Vec::new();
        self.ies_rows.clear();
        for l in lights {
            match &l.ies {
                Some(t) => {
                    let key = Arc::as_ptr(t) as usize;
                    let row = *self.ies_rows.entry(key).or_insert_with(|| {
                        rows.push(t.clone());
                        rows.len() - 1
                    });
                    index.push(row as f32);
                }
                None => index.push(-1.0),
            }
        }
        if let (true, true, Some(view)) = (skip_unused, rows.is_empty(), &self.ies_empty) {
            return (view.clone(), index);
        }
        if let Some((kept, view)) = &self.ies_kept {
            if !rows.is_empty() && kept.len() == rows.len() && kept.iter().zip(&rows).all(|(a, b)| Arc::ptr_eq(a, b)) {
                return (view.clone(), index);
            }
        }
        let h = (rows.len().max(1) * IES_ROWS) as u32;
        let tex = texture(&self.device, [IES_W as u32, h], FORMAT, 1, 1, 1, "ies");
        let mut data = vec![0u16; IES_W * h as usize * 4];
        for (r, t) in rows.iter().enumerate() {
            for (k, v) in t.iter().enumerate().take(IES_W * IES_ROWS) {
                let o = (r * IES_W * IES_ROWS + k) * 4;
                data[o..o + 4].copy_from_slice(&half4([*v, *v, *v, 1.0]));
            }
        }
        self.write_tex(&tex, 0, [IES_W as u32, h], bytemuck::cast_slice(&data), 8);
        let view = tex.create_view(&Default::default());
        if rows.is_empty() {
            self.ies_empty = Some(view.clone());
        } else {
            self.ies_kept = Some((rows, view.clone()));
        }
        #[cfg(test)]
        {
            self.ies_uploads += 1;
        }
        (view, index)
    }

    /// Bakes an IES profile into the table this engine samples.
    pub fn bake_ies(ies: &sr_3d::light::Ies) -> Arc<Vec<f32>> {
        Arc::new(ies.bake(IES_W, IES_ROWS))
    }

    /// Records the 3D pass into `enc`, writing premultiplied linear colour into `out`
    /// (same size as the scene). `backdrop` is what lies behind (for transmission).
    /// Invalid or over-budget volumes return an error before recording a pass.
    pub fn render(
        &mut self,
        enc: &mut wgpu::CommandEncoder,
        scene: &Scene3,
        backdrop: Option<&wgpu::TextureView>,
        out: &wgpu::TextureView,
    ) -> Result<(), String> {
        if let Some(geo) = &scene.geodesic {
            let pass = self.geodesic.get_or_insert_with(|| crate::geodesic::GeodesicGpu::new(&self.device, FORMAT));
            pass.render(&self.device, enc, geo, crate::geodesic::Output::Picture, None, out);
            self.stats = Stats3::default();
            return Ok(());
        }
        let limits = self.device.limits();
        let path = scene.path.or_else(|| {
            (!scene.volumes.is_empty()).then_some(crate::pathtrace::PathOpts {
                samples: 4,
                bounces: 2,
                denoise: true,
                noise: None,
            })
        });
        let note = path.and_then(|_| crate::pathtrace::limit_note(scene, &limits));
        if !scene.volumes.is_empty() {
            if let Some(note) = &note {
                return Err(note.clone());
            }
        }
        // a scene too large for the tracer's buffers is rasterised (the caller reports `limit_note`)
        if let Some(opts) = path.filter(|_| note.is_none()) {
            let (data, ticket) = self.pt_geometry.build_for_render(scene);
            let (rays, software) = (self.rays, self.software_adapter);
            let pt = self.path_tracer();
            pt.set_hardware_rays(rays);
            pt.cpu_adapter = software;
            let env_view = scene.env.as_ref().map(|e| &e.env.view).unwrap_or(&self.black_env);
            let inputs = crate::pathtrace::PtInputs {
                env: env_view,
                backdrop,
                black: &self.black_env,
                sampler: &self.repeat_smp,
                env_texels: scene.env.as_ref().map(|e| &*e.env.mip0),
                // a planet's atmosphere shell takes the dome's aerial perspective's place, as in the raster pass
                aerial: scene
                    .planet_shell
                    .as_ref()
                    .map(|s| &*s.aerial)
                    .or_else(|| scene.env.as_ref().and_then(|e| e.aerial.as_deref())),
                shell: scene.planet_shell.as_ref().map(|s| &s.texture),
            };
            let timing = crate::pathtrace::render_cached(
                self.pt.as_ref().expect("built"),
                &self.device,
                enc,
                scene,
                &data,
                opts,
                &inputs,
                out,
                self.time_gpu,
                ticket.as_ref().map(|t| t.id),
            );
            self.pt_timers.extend(timing.gpu);
            self.traced_with_rays = timing.samples.hardware_rays;
            self.pt_samples.push(timing.samples);
            self.stats = Stats3 {
                draws: scene.draws.len(),
                triangles: scene.draws.iter().map(Draw3::mesh_triangles).sum::<u64>()
                    + scene.splats.iter().map(|s| u64::from(s.gpu.n)).sum::<u64>(),
                pt_assemble_seconds: data.timing.assemble_seconds,
                pt_bvh_seconds: data.timing.bvh_seconds,
                pt_pack_seconds: timing.pack_seconds,
                pt_geometry_uploads: timing.geometry_uploads,
                pt_atlas_texels: timing.atlas_texels,
                pt_cpu_scenes: timing.cpu_scenes,
                ..Default::default()
            };
            self.pt_geometry.recycle(data, ticket);
            return Ok(());
        }
        let d = self.device.clone();
        let size = [scene.size[0].max(1), scene.size[1].max(1)];
        let targets = self.targets.clone();
        let pool = |size: [u32; 2], format, mips, samples, layers, label| {
            targets.lock().unwrap_or_else(|e| e.into_inner()).take(&d, (size, format, mips, samples, layers, label))
        };

        let mut stats = Stats3::default();
        let vp = scene.clip_fix * scene.cam.view_proj();
        let adaptive = self.cpu_profile.enabled(scene);
        let plane = self.cpu_profile.plane(scene, vp);
        let mirror_vp = plane.map(|y| vp * cpu::mirror(y));
        // passes whose output nothing reads are left out
        #[cfg(not(test))]
        let skip_unused = true;
        #[cfg(test)]
        let skip_unused = self.skip_unused_passes;
        // ------------------------------------------------ lights, IES, shadow views
        let (ies_view, ies_rows) = self.ies_atlas(&scene.lights, skip_unused);
        // Skinning, morphs and terrain deformation can move vertices outside the
        // uploaded mesh. Compute current bounds once for lighting and depth sorting.
        let draw_bounds: Vec<_> = scene.draws.iter().map(|dr| dr.mesh.bounds()).collect();
        let (mut blo, mut bhi) = (Vec3::splat(f32::MAX), Vec3::splat(f32::MIN));
        for (dr, &(lo, hi)) in scene.draws.iter().zip(&draw_bounds) {
            for c in corners(lo, hi) {
                let w = dr.model.transform_point3(c);
                blo = blo.min(w);
                bhi = bhi.max(w);
            }
        }
        for sp in &scene.splats {
            for c in corners(sp.gpu.lo, sp.gpu.hi) {
                let w = sp.model.transform_point3(c);
                blo = blo.min(w);
                bhi = bhi.max(w);
            }
        }
        if blo.x > bhi.x {
            (blo, bhi) = (Vec3::ZERO, Vec3::ONE);
        }
        let extent = (bhi - blo).length().max(1.0);
        // cascaded shadow maps for directional lights: the view frustum out to the scene's
        // farthest point, split in depth (the practical split scheme: a blend of logarithmic
        // and uniform splits), each slice as world-space corners with its far distance
        const CASCADES: usize = 4;
        let cascades: Option<Vec<([Vec3; 8], f32)>> = (!scene.cam.orthographic).then(|| {
            let inv = scene.cam.view.inverse();
            let near = scene.cam.near.max(1e-3);
            let far = corners(blo, bhi)
                .iter()
                .map(|c| scene.cam.view.transform_point3(*c).z)
                .fold(near * 2.0, f32::max)
                .min(scene.cam.far);
            let (hw, hh) = (size[0] as f32 * 0.5 / scene.cam.focal_px, size[1] as f32 * 0.5 / scene.cam.focal_px);
            let split = |i: usize| {
                let f = i as f32 / CASCADES as f32;
                0.8 * near * (far / near).powf(f) + 0.2 * (near + (far - near) * f)
            };
            (0..CASCADES)
                .map(|c| {
                    let mut out = [Vec3::ZERO; 8];
                    for (k, z) in [split(c), split(c + 1)].into_iter().enumerate() {
                        for (j, (sx, sy)) in
                            [(-1.0, -1.0), (1.0, -1.0), (-1.0, 1.0), (1.0, 1.0)].into_iter().enumerate()
                        {
                            out[k * 4 + j] = inv.transform_point3(Vec3::new(sx * hw * z, sy * hh * z, z));
                        }
                    }
                    (out, split(c + 1))
                })
                .collect()
        });
        let casters = shadow_casters(&scene.lights, cascades.is_some(), limits.max_texture_array_layers);
        let mut shadow_mats: Vec<Mat4> = Vec::new();
        let mut map_size = 16u32;
        let mut lights_u: Vec<LightU> = Vec::with_capacity(scene.lights.len());
        for (li, l) in scene.lights.iter().enumerate() {
            let mut first = -1.0;
            let mut views = 1.0;
            // cascade split depths of a directional light (view z where cascades 0–2 end)
            let mut splits = [0.0f32; 3];
            if casters[li] {
                first = shadow_mats.len() as f32;
                map_size = map_size.max(l.map_size.clamp(16, 8192));
                match l.kind {
                    LightKind::Directional => {
                        let v = look(Vec3::ZERO, l.dir);
                        let (mut lo, mut hi) = (Vec3::splat(f32::MAX), Vec3::splat(f32::MIN));
                        for c in corners(blo, bhi) {
                            let q = v.transform_point3(c);
                            lo = lo.min(q);
                            hi = hi.max(q);
                        }
                        // one ortho view over light-space box [lo, hi], padded
                        let ortho_of = |lo: Vec3, hi: Vec3| {
                            let side = (hi.x - lo.x).max(hi.y - lo.y);
                            let pad = Vec3::new(side * 0.02, side * 0.02, extent * 0.02);
                            let (lo, hi) = (lo - pad, hi + pad);
                            Mat4::from_cols_array(&[
                                2.0 / (hi.x - lo.x),
                                0.0,
                                0.0,
                                0.0,
                                0.0,
                                2.0 / (hi.y - lo.y),
                                0.0,
                                0.0,
                                0.0,
                                0.0,
                                1.0 / (hi.z - lo.z),
                                0.0,
                                -(hi.x + lo.x) / (hi.x - lo.x),
                                -(hi.y + lo.y) / (hi.y - lo.y),
                                -lo.z / (hi.z - lo.z),
                                1.0,
                            ]) * v
                        };
                        match &cascades {
                            // each cascade covers its slice across the light (within the scene),
                            // and the whole scene along it, so casters outside the slice still shade it
                            Some(cs) => {
                                views = CASCADES as f32;
                                for (k, (slice, far)) in cs.iter().enumerate() {
                                    let (mut vlo, mut vhi) = (Vec3::splat(f32::MAX), Vec3::splat(f32::MIN));
                                    for c in slice {
                                        let q = v.transform_point3(*c);
                                        vlo = vlo.min(q);
                                        vhi = vhi.max(q);
                                    }
                                    let (nlo, nhi) = (lo.max(vlo), hi.min(vhi));
                                    let (clo, chi) = if nlo.x < nhi.x && nlo.y < nhi.y {
                                        (Vec3::new(nlo.x, nlo.y, lo.z), Vec3::new(nhi.x, nhi.y, hi.z))
                                    } else {
                                        (lo, hi)
                                    };
                                    shadow_mats.push(ortho_of(clo, chi));
                                    if k < 3 {
                                        splits[k] = *far;
                                    }
                                }
                            }
                            None => shadow_mats.push(ortho_of(lo, hi)),
                        }
                    }
                    LightKind::Spot => {
                        let far = if l.range > 0.0 { l.range } else { (l.pos - (blo + bhi) * 0.5).length() + extent };
                        let fov = (2.0 * l.cos_outer.clamp(-1.0, 1.0).acos().to_degrees() + 4.0).min(170.0);
                        shadow_mats.push(shadow_proj(fov, 1.0, far) * look(l.pos, l.dir));
                    }
                    _ => {
                        let far = if l.range > 0.0 { l.range } else { (l.pos - (blo + bhi) * 0.5).length() + extent };
                        views = 6.0;
                        for dir in [Vec3::X, Vec3::NEG_X, Vec3::Y, Vec3::NEG_Y, Vec3::Z, Vec3::NEG_Z] {
                            shadow_mats.push(shadow_proj(90.0, 1.0, far) * look(l.pos, dir));
                        }
                    }
                }
            }
            lights_u.push(LightU {
                pos: [l.pos.x, l.pos.y, l.pos.z, l.kind as u32 as f32],
                dir: [l.dir.x, l.dir.y, l.dir.z, l.range],
                color: [l.color.x, l.color.y, l.color.z, l.falloff],
                spot: [l.cos_outer, l.cos_inner, first, l.softness.max(1.0)],
                // directional lights have no size: their cascade splits ride in it
                size: if l.kind == LightKind::Directional && views > 1.5 {
                    [splits[0], splits[1], splits[2], ies_rows[li]]
                } else {
                    [l.size[0], l.size[1], l.size[2], ies_rows[li]]
                },
                flags: [l.affects_diffuse as u32 as f32, l.affects_specular as u32 as f32, l.bias, views],
                right: [l.right.x, l.right.y, l.right.z, l.contact.max(0.0)],
            });
        }
        if lights_u.is_empty() {
            lights_u.push(LightU::zeroed());
        }
        let layers = shadow_mats.len().max(1) as u32;
        let map_size = shadow_map_size(map_size, layers, self.software_adapter);
        stats.shadow_views = shadow_mats.len();
        let mut timer = self.time_gpu.then(|| crate::fx::Timer::new(&d, shadow_mats.len() as u32 + 32));
        // ------------------------------------------------ tiles
        let tiles = [size[0].div_ceil(TILE), size[1].div_ceil(TILE)];
        // Every global light appears in every tile in scene order. Keep the
        // original 63-light cap and overflow diagnostic without a repeated list.
        let global_lights = self.specialize_global_lights
            && scene.lights.iter().all(|l| matches!(l.kind, LightKind::Ambient | LightKind::Directional));
        // Up to four lights that every tile holds, in scene order, expose each kind and index to the shader
        // compiler: three bits of kind per light, the count above them. Longer lists and lights culled from some
        // tile keep the tiled loop.
        #[cfg(not(test))]
        let unroll_every_light = false;
        #[cfg(test)]
        let unroll_every_light = self.unroll_every_light;
        let everywhere = || {
            let all = Some([0, 0, tiles[0] - 1, tiles[1] - 1]);
            unroll_every_light || scene.lights.iter().all(|l| light_tiles(l, &vp, size, tiles) == all)
        };
        let light_signature =
            if self.specialize_global_lights && scene.lights.len() <= 4 && (global_lights || everywhere()) {
                ((scene.lights.len() as u32) << 12)
                    | scene.lights.iter().enumerate().fold(0, |mask, (k, light)| mask | (light.kind as u32) << (3 * k))
            } else {
                u32::MAX
            };
        let tile_data = if global_lights || light_signature != u32::MAX {
            stats.tile_overflow = scene.lights.len() > MAX_PER_TILE;
            vec![0u32]
        } else {
            let rects: Vec<_> = scene.lights.iter().map(|l| light_tiles(l, &vp, size, tiles)).collect();
            let mut words = std::mem::take(&mut self.tile_words);
            stats.tile_overflow = fill_tile_lists(&mut words, &rects, tiles);
            words
        };
        // ------------------------------------------------ frame uniform
        let env = scene.env.as_ref();
        let star_buf = (!scene.stars.is_empty()).then(|| {
            self.device.create_buffer_init(&wgpu::util::BufferInitDescriptor {
                label: Some("three-stars"),
                contents: bytemuck::cast_slice(&scene.stars),
                usage: wgpu::BufferUsages::VERTEX,
            })
        });
        let star_overlay = scene.star_overlay.as_ref().map(|o| {
            debug_assert_eq!(o.coverage.len(), (size[0] * size[1]) as usize);
            let t = texture(&self.device, size, wgpu::TextureFormat::R8Unorm, 1, 1, 1, "three-star-overlay");
            self.write_tex(&t, 0, size, &o.coverage, 1);
            let grey = self.device.create_buffer_init(&wgpu::util::BufferInitDescriptor {
                label: Some("three-star-overlay"),
                contents: bytemuck::cast_slice(&[o.grey[0], o.grey[1], o.grey[2], 0.0]),
                usage: wgpu::BufferUsages::UNIFORM,
            });
            self.device.create_bind_group(&wgpu::BindGroupDescriptor {
                label: Some("three-star-overlay"),
                layout: &self.bgl_star_overlay,
                entries: &[
                    wgpu::BindGroupEntry {
                        binding: 0,
                        resource: wgpu::BindingResource::TextureView(&t.create_view(&Default::default())),
                    },
                    wgpu::BindGroupEntry { binding: 1, resource: grey.as_entire_binding() },
                ],
            })
        });
        let mut sh = [[0.0f32; 4]; 9];
        if let Some(e) = env {
            for (dst, src) in sh.iter_mut().zip(&e.env.sh) {
                *dst = [src[0], src[1], src[2], 0.0];
            }
        }
        // Compute CoC only when both original depth and paired storage retain f32 precision.
        let precompute_coc = scene.dof.is_some()
            && self.scalar == wgpu::TextureFormat::R32Float
            && matches!(self.gbuffer, wgpu::TextureFormat::Rg32Float | wgpu::TextureFormat::Rgba32Float);
        let dof = scene.dof.unwrap_or(Dof { coc_scale: 0.0, focus: 1.0, max_coc: 0.0, blades: 0 });
        // a planet's atmosphere shell marches to the surfaces in the dome's aerial perspective's place: under a dome with
        // a physical sky the shell is not drawn
        let aerial_of = |e: &ThreeEngine| {
            let shell = scene.planet_shell.as_ref().map(|s| s.aerial.clone());
            shell.or(env.and_then(|e| e.aerial.clone())).unwrap_or_else(|| e.no_aerial.clone())
        };
        let aerial_uniforms = aerial_of(self).uniforms;
        let frame = FrameU {
            view_proj: vp.to_cols_array_2d(),
            view: scene.cam.view.to_cols_array_2d(),
            inv_view_proj: vp.inverse().to_cols_array_2d(),
            // w: 1 through a perspective camera, 0 through an orthographic one (the line of sight is the view axis)
            eye: scene.cam.eye.extend(if scene.cam.orthographic { 0.0 } else { 1.0 }).to_array(),
            screen: [size[0] as f32, size[1] as f32, 1.0 / size[0] as f32, 1.0 / size[1] as f32],
            params: [
                scene.exposure,
                scene.lights.len() as f32,
                tiles[0] as f32,
                env.map(|e| e.intensity).unwrap_or(0.0),
            ],
            params2: [
                0.0,
                env.map(|e| e.visible as u32 as f32).unwrap_or(0.0),
                env.is_some() as u32 as f32,
                env.map(|e| e.env.mips as f32).unwrap_or(1.0),
            ],
            dof: [dof.coc_scale, dof.focus.max(1e-3), dof.max_coc.min(64.0), dof.blades as f32],
            post: [scene.lens_k1, scene.dof.is_some() as u32 as f32, scene.cam.near, scene.cam.far],
            lens: [
                scene.clip_fix.x_axis.x * scene.cam.proj.x_axis.x * size[0] as f32 * 0.5,
                scene.encode_srgb as u32 as f32,
                scene.ao.is_some() as u32 as f32,
                (scene.cam.depth == DepthMode::Logarithmic) as u32 as f32,
            ],
            fx: [
                scene.ao.map(|a| a[0]).unwrap_or(0.0),
                scene.ao.map(|a| a[1]).unwrap_or(0.0),
                scene.ssr as u32 as f32,
                precompute_coc as u32 as f32,
            ],
            sh,
            env_rot: env.map(|e| e.rotation.transpose()).unwrap_or(Mat4::IDENTITY).to_cols_array_2d(),
            sky: env.and_then(|e| e.sky.map(|s| s.uniforms()).or(e.physical)).unwrap_or([[0.0; 4]; 5]),
            aerial: aerial_uniforms,
            shell: [
                scene.planet_shell.is_some() as u32 as f32,
                plane.is_some() as u32 as f32,
                plane.unwrap_or_default(),
                0.0,
            ],
        };
        let (slot, mut set) = self.take_set();
        let mut deformed_draws = 0;
        let (q, mut buffers_made, mut binds_made) = (self.queue.clone(), 0, 0);
        let (uniform, storage) = (wgpu::BufferUsages::UNIFORM, wgpu::BufferUsages::STORAGE);
        set.write(&d, &q, PassSet::FRAME, bytemuck::bytes_of(&frame), uniform, &mut buffers_made);
        set.write(&d, &q, PassSet::LIGHTS, bytemuck::cast_slice(&lights_u), storage, &mut buffers_made);
        set.write(&d, &q, PassSet::TILES, bytemuck::cast_slice(&tile_data), storage, &mut buffers_made);
        if tile_data.len() > 1 {
            self.tile_words = tile_data;
        }
        let mats: Vec<[[f32; 4]; 4]> = if shadow_mats.is_empty() {
            vec![Mat4::IDENTITY.to_cols_array_2d()]
        } else {
            shadow_mats.iter().map(|m| m.to_cols_array_2d()).collect()
        };
        set.write(&d, &q, PassSet::SHADOW_MATS, bytemuck::cast_slice(&mats), storage, &mut buffers_made);
        let contact = scene.lights.iter().any(|l| l.contact > 0.0);
        let prepass = scene.ao.is_some() || scene.ssr || contact;
        // ------------------------------------------------ draws: classify, uniforms
        #[derive(Clone, Copy, PartialEq)]
        enum Kind {
            Opaque,
            Transmissive,
            Blend,
        }
        let mut obj_bytes = Vec::new();
        let mut mat_bytes = Vec::new();
        let mut material_slots = HashMap::<Vec<u8>, u32>::new();
        struct Prep {
            kind: Kind,
            obj: u32,
            mat: u32,
            key: [u64; 8],
            vbuf: Option<Bound>,
            depth: f32,
            pipe: PipeKey,
            visible: bool,
            active: bool,
        }
        let mut preps: Vec<Prep> = Vec::new();
        for (dr, &(lo, hi)) in scene.draws.iter().zip(&draw_bounds) {
            let m = dr.mesh.mesh();
            stats.triangles += m.count as u64 / 3;
            let outside = |matrix| {
                matches!(&dr.mesh, MeshSrc::Cached(mesh)
                if dr.maps[5].is_none() && bounds_outside_clip(mesh.lo, mesh.hi, dr.model, matrix))
            };
            let visible = !outside(vp);
            let casts = dr.cast_shadow
                && !dr.shadow_catcher
                && dr.opacity > 0.0
                && shadow_mats.iter().any(|&matrix| !outside(matrix));
            if !visible && !casts && !mirror_vp.is_some_and(|m| !outside(m)) {
                // Keep scene indices stable for batching; no uniforms, materials,
                // pipeline or bindings are prepared for this placeholder.
                preps.push(Prep {
                    kind: Kind::Opaque,
                    obj: 0,
                    mat: 0,
                    key: [0; 8],
                    vbuf: None,
                    depth: 0.0,
                    pipe: PipeKey {
                        cull: false,
                        blend: false,
                        plain: false,
                        global_lights: false,
                        light_signature: u32::MAX,
                        alpha_mask: true,
                        log_depth: false,
                    },
                    visible: false,
                    active: false,
                });
                continue;
            }
            stats.prepared_objects += 1;
            let o = ObjectU {
                model: dr.model.to_cols_array_2d(),
                normal: dr.model.inverse().transpose().to_cols_array_2d(),
                // the uniform part of the model matrix: scene units per unit of the mesh (for the unevenness noise)
                params: [
                    dr.opacity,
                    (dr.receive_shadow || dr.shadow_catcher) as u32 as f32,
                    dr.model.x_axis.truncate().length(),
                    dr.shadow_catcher as u32 as f32,
                ],
                spacing: [0.0; 4],
                padding: [[0.; 4]; 6],
            };
            let obj =
                push_object(&mut obj_bytes, &o, limits.max_storage_buffer_binding_size.min(limits.max_buffer_size))?;
            let value = material_u(&dr.material, &dr.maps);
            let bytes = bytemuck::bytes_of(&value);
            let mat = *material_slots.entry(bytes.to_vec()).or_insert_with(|| pad(&mut mat_bytes, bytes));
            let kind = if dr.material.transmission > 0.0 && !dr.material.unlit {
                Kind::Transmissive
            } else if dr.shadow_catcher
                || dr.material.alpha_mode == AlphaMode::Blend
                || dr.opacity < 1.0
                || dr.material.opacity < 1.0
            {
                Kind::Blend
            } else {
                Kind::Opaque
            };
            let plain = plain_material(dr);
            #[cfg(test)]
            let plain = plain && self.specialize_plain;
            // Only masked materials may discard fragments. Specializing this
            // branch leaves opaque depth rejection available to the driver.
            let alpha_mask = dr.material.alpha_mode == AlphaMode::Mask;
            #[cfg(test)]
            let alpha_mask = alpha_mask || !self.specialize_alpha_mask;
            let pipe = PipeKey {
                cull: !dr.material.double_sided,
                blend: kind == Kind::Blend,
                plain,
                global_lights,
                light_signature,
                alpha_mask,
                log_depth: scene.cam.depth == DepthMode::Logarithmic,
            };
            self.pipe(pipe);
            if prepass {
                self.pre_pipe(PreKey::of(&pipe, scene.ssr));
            }
            let center = dr.model.transform_point3(lo * 0.5 + hi * 0.5);
            let vbuf = match &dr.mesh {
                MeshSrc::Deformed(vs, _) => {
                    deformed_draws += 1;
                    let bytes = bytemuck::cast_slice(vs);
                    let vertex = wgpu::BufferUsages::VERTEX;
                    let slot = nth(&mut set.deformed, deformed_draws - 1);
                    Some(grow_bound(slot, &d, &q, bytes, vertex, "three-deformed", &mut buffers_made))
                }
                MeshSrc::Cached(_) => None,
            };
            preps.push(Prep {
                kind,
                obj,
                mat,
                key: [0; 8],
                vbuf,
                depth: scene.cam.depth_of(center),
                pipe,
                visible,
                active: true,
            });
        }
        stats.draws = preps.len();
        // shadow-pass object uniforms: one per (caster, view)
        let mut shadow_objs: Vec<(usize, u32, u32)> = Vec::new();
        for (v, &shadow_mat) in shadow_mats.iter().enumerate() {
            for (i, dr) in scene.draws.iter().enumerate() {
                if preps[i].active && dr.cast_shadow && !dr.shadow_catcher && dr.opacity > 0.0 {
                    // Cached undeformed bounds are authoritative only without
                    // shader displacement. Other casters keep the full path.
                    if let MeshSrc::Cached(mesh) = &dr.mesh {
                        if dr.maps[5].is_none() && bounds_outside_clip(mesh.lo, mesh.hi, dr.model, shadow_mat) {
                            continue;
                        }
                    }
                    let mut o: ObjectU = *bytemuck::from_bytes(
                        &obj_bytes[preps[i].obj as usize..preps[i].obj as usize + std::mem::size_of::<ObjectU>()],
                    );
                    o.spacing[3] = v as f32;
                    let offset = push_object(
                        &mut obj_bytes,
                        &o,
                        limits.max_storage_buffer_binding_size.min(limits.max_buffer_size),
                    )?;
                    shadow_objs.push((i, v as u32, offset));
                }
            }
        }
        if obj_bytes.is_empty() {
            pad(&mut obj_bytes, &[0u8; 256]);
        }
        if mat_bytes.is_empty() {
            // the dome still binds a material slot when nothing else is drawn
            pad(&mut mat_bytes, &[0u8; std::mem::size_of::<MaterialU>()]);
        }
        if obj_bytes.len() as u64 > limits.max_storage_buffer_binding_size
            || obj_bytes.len() as u64 > limits.max_buffer_size
        {
            return Err("3D instance objects exceed device storage buffer limit".into());
        }
        set.write(&d, &q, PassSet::OBJECTS, &obj_bytes, storage, &mut buffers_made);
        // the material bind groups reference the material buffer: a new one makes them stale
        if set.write(&d, &q, PassSet::MATERIALS, &mat_bytes, uniform, &mut buffers_made) {
            set.mat_binds.clear();
        }
        let mat_buf = set.bound(PassSet::MATERIALS).buf;
        let mut keys_used = Vec::new();
        for (i, dr) in scene.draws.iter().enumerate() {
            if preps[i].active {
                preps[i].key = self.mat_bind(&mut set.mat_binds, &dr.maps, &mat_buf, &mut binds_made);
                keys_used.push(preps[i].key);
            }
        }
        if preps.iter().all(|p| !p.active) {
            let none: Maps = Default::default();
            keys_used.push(self.mat_bind(&mut set.mat_binds, &none, &mat_buf, &mut binds_made));
        }
        // bind groups keep their textures alive: only the ones this pass binds stay
        set.mat_binds.retain(|key, _| keys_used.contains(key));
        let mut order: Vec<usize> = (0..preps.len()).filter(|&i| preps[i].visible).collect();
        order.sort_by(|a, b| preps[*a].depth.total_cmp(&preps[*b].depth));
        let opaque: Vec<usize> = order.iter().copied().filter(|i| preps[*i].kind == Kind::Opaque).collect();
        let mut trans: Vec<usize> = order.iter().copied().filter(|i| preps[*i].kind == Kind::Transmissive).collect();
        let mut blended: Vec<usize> = order.iter().copied().filter(|i| preps[*i].kind == Kind::Blend).collect();
        stats.transmissive = trans.len();
        trans.reverse();
        blended.reverse();
        // Identity slots serve shadow/prepass draws. Sorted slots keep every
        // primary pass's existing order while allowing nonadjacent object storage.
        let mut object_indices: Vec<u32> = (0..(obj_bytes.len() / 256) as u32).collect();
        let mut batches = |list: &[usize]| {
            let mut runs: Vec<(usize, u32, u32)> = Vec::new();
            for &i in list {
                let merge = runs.last().is_some_and(|&(first, _, _)| {
                    preps[i].mat == preps[first].mat
                        && preps[i].key == preps[first].key
                        && preps[i].pipe == preps[first].pipe
                        && matches!((&scene.draws[i].mesh, &scene.draws[first].mesh),
                            (MeshSrc::Cached(a), MeshSrc::Cached(b)) if Arc::ptr_eq(a, b))
                });
                if merge {
                    runs.last_mut().unwrap().2 += 1;
                } else {
                    runs.push((i, object_indices.len() as u32, 1));
                }
                object_indices.push(preps[i].obj / 256);
            }
            runs
        };
        let opaque_runs = batches(&opaque);
        let mirror_runs = mirror_vp.map(|m| {
            let list = preps
                .iter()
                .enumerate()
                .filter_map(|(i, p)| {
                    let dr = &scene.draws[i];
                    (p.active
                        && p.kind == Kind::Opaque
                        && !dr.shadow_catcher
                        && (dr.maps[5].is_some() || dr.in_view(m)))
                    .then_some(i)
                })
                .collect::<Vec<_>>();
            batches(&list)
        });
        let trans_runs = batches(&trans);
        let blended_runs = batches(&blended);
        stats.draws =
            opaque_runs.len() + trans_runs.len() + blended_runs.len() + mirror_runs.as_ref().map_or(0, Vec::len);
        set.write(&d, &q, PassSet::ORDER, bytemuck::cast_slice(&object_indices), storage, &mut buffers_made);
        stats.material_binds_created = binds_made;
        let (frame_buf, light_buf, tile_buf) =
            (set.bound(PassSet::FRAME), set.bound(PassSet::LIGHTS), set.bound(PassSet::TILES));
        let (smat_buf, obj_buf, index_buf) =
            (set.bound(PassSet::SHADOW_MATS), set.bound(PassSet::OBJECTS), set.bound(PassSet::ORDER));
        let mat_binds = set.mat_binds.clone();
        let mut shadow_runs: Vec<(usize, u32, u32, u32)> = Vec::new();
        for &(i, view, offset) in &shadow_objs {
            let merge = shadow_runs.last().is_some_and(|&(first, v, off, count)| {
                view == v
                    && offset == off + count * 256
                    && preps[i].mat == preps[first].mat
                    && preps[i].key == preps[first].key
                    && matches!((&scene.draws[i].mesh, &scene.draws[first].mesh),
                        (MeshSrc::Cached(a), MeshSrc::Cached(b)) if Arc::ptr_eq(a, b))
            });
            if merge {
                shadow_runs.last_mut().unwrap().3 += 1;
            } else {
                shadow_runs.push((i, view, offset, 1));
            }
        }
        // A shadow array is kept while its views and what they draw hold: the views' matrices and size, and for
        // each caster its mesh and placement. A deformed or displaced caster draws it anew every render.
        #[cfg(not(test))]
        let keep_maps = true;
        #[cfg(test)]
        let keep_maps = self.keep_shadow_maps;
        let kept = (keep_maps && !shadow_mats.is_empty())
            .then(|| shadow_key(scene, &shadow_mats, map_size, &shadow_runs, &obj_bytes, |i| preps[i].vbuf.is_some()))
            .flatten();
        let (shadow, draw_shadows) = match kept {
            Some((key, meshes)) => match self.shadow_maps.iter().position(|k| k.key == key) {
                Some(at) => {
                    let hit = self.shadow_maps.remove(at);
                    let tex = hit.tex.clone();
                    self.shadow_maps.push(hit);
                    (tex, false)
                }
                None => {
                    let extent = wgpu::Extent3d { width: map_size, height: map_size, depth_or_array_layers: layers };
                    let evicted = (self.shadow_maps.len() >= KEPT_SHADOW_MAPS).then(|| self.shadow_maps.remove(0));
                    let tex = match evicted {
                        Some(old) if old.tex.size() == extent => old.tex,
                        _ => {
                            texture(&d, [map_size; 2], wgpu::TextureFormat::Depth32Float, 1, 1, layers, "three-shadows")
                        }
                    };
                    self.shadow_maps.push(KeptShadow { key, tex: tex.clone(), _meshes: meshes });
                    (tex, true)
                }
            },
            None => {
                (pool([map_size, map_size], wgpu::TextureFormat::Depth32Float, 1, 1, layers, "three-shadows"), true)
            }
        };
        let shadow_view = shadow.create_view(&wgpu::TextureViewDescriptor {
            dimension: Some(wgpu::TextureViewDimension::D2Array),
            ..Default::default()
        });
        #[cfg(test)]
        if draw_shadows {
            self.shadow_views_drawn += shadow_mats.len();
        }
        let obj_bind = d.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("three-object"),
            layout: &self.bgl_obj,
            entries: &[
                wgpu::BindGroupEntry { binding: 0, resource: obj_buf.binding() },
                wgpu::BindGroupEntry { binding: 1, resource: index_buf.binding() },
            ],
        });
        // ------------------------------------------------ targets
        let resolved_t = pool(size, FORMAT, 1, 1, 1, "three-resolved");
        let resolved = resolved_t.create_view(&Default::default());
        let color_ms = if self.samples == 1 {
            resolved.clone()
        } else {
            pool(size, FORMAT, 1, self.samples, 1, "three-color-ms").create_view(&Default::default())
        };
        let depth_ms = pool(size, wgpu::TextureFormat::Depth32Float, 1, self.samples, 1, "three-depth-ms")
            .create_view(&Default::default());
        let dummy_shadow = pool([1, 1], wgpu::TextureFormat::Depth32Float, 1, 1, 1, "three-no-shadows");
        let dummy_shadow_view = dummy_shadow.create_view(&wgpu::TextureViewDescriptor {
            dimension: Some(wgpu::TextureViewDimension::D2Array),
            ..Default::default()
        });
        // the visible sky at the source's resolution, apart from the prefiltered chain
        let sky_view = env.map(|e| &e.env.sky).unwrap_or(&self.black_env);
        let aerial = aerial_of(self);
        let shell_table = scene.planet_shell.as_ref().map(|s| &s.table).unwrap_or(&self.no_shell);
        let no_tiles = pool([1, 1], self.scalar, 1, 1, 1, "three-no-tiles").create_view(&Default::default());
        // a camera with depth of field fills its blade-shaped aperture each render
        let aperture = if scene.dof.is_some() {
            d.create_buffer(&wgpu::BufferDescriptor {
                label: Some("three-dof-aperture"),
                size: APERTURE_BYTES,
                usage: wgpu::BufferUsages::STORAGE | wgpu::BufferUsages::UNIFORM,
                mapped_at_creation: false,
            })
        } else {
            self.no_aperture.clone()
        };
        if scene.dof.is_some() {
            let kit = &self.kit;
            let pipe = self.dof_kernel_pipe.get_or_insert_with(|| kit.dof_kernel(&d).clone());
            let bind = d.create_bind_group(&wgpu::BindGroupDescriptor {
                label: Some("three-dof-aperture"),
                layout: &pipe.get_bind_group_layout(0),
                entries: &[
                    wgpu::BindGroupEntry { binding: 0, resource: frame_buf.binding() },
                    wgpu::BindGroupEntry { binding: 1, resource: aperture.as_entire_binding() },
                ],
            });
            let stamp = timer.as_mut().and_then(|timer| {
                let begin = timer.labelled_pair("three-dof-aperture")?;
                Some(wgpu::ComputePassTimestampWrites {
                    query_set: &timer.set,
                    beginning_of_pass_write_index: Some(begin),
                    end_of_pass_write_index: Some(begin + 1),
                })
            });
            let mut pass = enc.begin_compute_pass(&wgpu::ComputePassDescriptor {
                label: Some("three-dof-aperture"),
                timestamp_writes: stamp,
            });
            pass.set_pipeline(pipe);
            pass.set_bind_group(0, &bind, &[]);
            pass.dispatch_workgroups(1, 4, 1);
        }
        let post_bind3 = |src: &wgpu::TextureView, aux: &wgpu::TextureView, tiles: &wgpu::TextureView| {
            d.create_bind_group(&wgpu::BindGroupDescriptor {
                label: Some("three-post"),
                layout: &self.bgl_post,
                entries: &[
                    wgpu::BindGroupEntry { binding: 0, resource: frame_buf.binding() },
                    wgpu::BindGroupEntry { binding: 1, resource: wgpu::BindingResource::TextureView(src) },
                    wgpu::BindGroupEntry { binding: 2, resource: wgpu::BindingResource::TextureView(aux) },
                    wgpu::BindGroupEntry { binding: 3, resource: wgpu::BindingResource::Sampler(&self.clamp_smp) },
                    wgpu::BindGroupEntry { binding: 4, resource: wgpu::BindingResource::TextureView(tiles) },
                    wgpu::BindGroupEntry { binding: 5, resource: aperture.as_entire_binding() },
                ],
            })
        };
        let post_bind = |src: &wgpu::TextureView, aux: &wgpu::TextureView| post_bind3(src, aux, &no_tiles);
        let post_pass = |enc: &mut wgpu::CommandEncoder,
                         pipe: &wgpu::RenderPipeline,
                         bind: &wgpu::BindGroup,
                         dst: &wgpu::TextureView,
                         stamp: Option<wgpu::RenderPassTimestampWrites<'_>>| {
            let mut rp = enc.begin_render_pass(&wgpu::RenderPassDescriptor {
                label: Some("three-post"),
                color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                    view: dst,
                    resolve_target: None,
                    depth_slice: None,
                    ops: wgpu::Operations {
                        load: wgpu::LoadOp::Clear(wgpu::Color::TRANSPARENT),
                        store: wgpu::StoreOp::Store,
                    },
                })],
                depth_stencil_attachment: None,
                timestamp_writes: stamp,
                occlusion_query_set: None,
                multiview_mask: None,
            });
            rp.set_pipeline(pipe);
            rp.set_bind_group(0, bind, &[]);
            rp.draw(0..3, 0..1);
        };
        // ------------------------------------------------ screen-space targets
        // A software rasteriser shades every prepass and occlusion pixel on the CPU: when only the
        // occlusion reads the prepass, both run at half size, and the opaque pass reads the result
        // at its own pixel's position.
        let gsize = if self.software_adapter && scene.ao.is_some() && !scene.ssr && !contact {
            [size[0].div_ceil(2), size[1].div_ceil(2)]
        } else {
            size
        };
        let no_gbuffer = pool([1, 1], self.gbuffer, 1, 1, 1, "three-no-gbuffer").create_view(&Default::default());
        let (gb_n, gb_z, gb_d) = if prepass {
            (
                Some(pool(gsize, FORMAT, 1, 1, 1, "three-gb-normal").create_view(&Default::default())),
                Some(pool(gsize, self.gbuffer, 1, 1, 1, "three-gb-depth").create_view(&Default::default())),
                Some(
                    pool(gsize, wgpu::TextureFormat::Depth32Float, 1, 1, 1, "three-gb-zbuffer")
                        .create_view(&Default::default()),
                ),
            )
        } else {
            (None, None, None)
        };
        stats.ao_size = scene.ao.map(|_| gsize);
        #[cfg(not(test))]
        let pack_ao = true;
        #[cfg(test)]
        let pack_ao = self.pack_ao;
        let (raw_format, ao_format) = if pack_ao { (self.gbuffer, AO_FORMAT) } else { (FORMAT, FORMAT) };
        let ao_views = scene.ao.map(|_| {
            (
                pool(gsize, raw_format, 1, 1, 1, "three-ao-raw").create_view(&Default::default()),
                pool(gsize, ao_format, 1, 1, 1, "three-ao").create_view(&Default::default()),
            )
        });
        let ao_view = ao_views.as_ref().map(|a| &a.1).unwrap_or(&self.white.view);
        let gbz_view = gb_z.as_ref().unwrap_or(&no_gbuffer);
        let frame_bind_full = |scene_color: &wgpu::TextureView,
                               env_view: &wgpu::TextureView,
                               shadow_view: &wgpu::TextureView,
                               ao: &wgpu::TextureView,
                               gbz: &wgpu::TextureView| {
            d.create_bind_group(&wgpu::BindGroupDescriptor {
                label: Some("three-frame"),
                layout: &self.bgl_frame,
                entries: &[
                    wgpu::BindGroupEntry { binding: 0, resource: frame_buf.binding() },
                    wgpu::BindGroupEntry { binding: 1, resource: light_buf.binding() },
                    wgpu::BindGroupEntry { binding: 2, resource: tile_buf.binding() },
                    wgpu::BindGroupEntry { binding: 3, resource: wgpu::BindingResource::TextureView(shadow_view) },
                    wgpu::BindGroupEntry { binding: 4, resource: wgpu::BindingResource::Sampler(&self.cmp_smp) },
                    wgpu::BindGroupEntry { binding: 5, resource: smat_buf.binding() },
                    wgpu::BindGroupEntry { binding: 6, resource: wgpu::BindingResource::TextureView(env_view) },
                    wgpu::BindGroupEntry { binding: 7, resource: wgpu::BindingResource::Sampler(&self.repeat_smp) },
                    wgpu::BindGroupEntry { binding: 8, resource: wgpu::BindingResource::TextureView(&self.brdf) },
                    wgpu::BindGroupEntry { binding: 9, resource: wgpu::BindingResource::TextureView(&ies_view) },
                    wgpu::BindGroupEntry { binding: 10, resource: wgpu::BindingResource::TextureView(scene_color) },
                    wgpu::BindGroupEntry { binding: 11, resource: wgpu::BindingResource::Sampler(&self.clamp_smp) },
                    wgpu::BindGroupEntry { binding: 12, resource: wgpu::BindingResource::TextureView(ao) },
                    wgpu::BindGroupEntry { binding: 13, resource: wgpu::BindingResource::TextureView(gbz) },
                    wgpu::BindGroupEntry { binding: 14, resource: wgpu::BindingResource::TextureView(sky_view) },
                    wgpu::BindGroupEntry { binding: 15, resource: wgpu::BindingResource::TextureView(&aerial.volume) },
                    wgpu::BindGroupEntry { binding: 16, resource: wgpu::BindingResource::TextureView(&aerial.horizon) },
                    wgpu::BindGroupEntry { binding: 17, resource: shell_table.as_entire_binding() },
                ],
            })
        };
        // passes that write the occlusion or the prepass bind stand-ins for them
        let frame_bind_with =
            |scene_color: &wgpu::TextureView, env_view: &wgpu::TextureView, shadow_view: &wgpu::TextureView| {
                frame_bind_full(scene_color, env_view, shadow_view, &self.white.view, &no_gbuffer)
            };
        let frame_bind = |scene_color: &wgpu::TextureView, env_view: &wgpu::TextureView| {
            frame_bind_full(scene_color, env_view, &shadow_view, ao_view, gbz_view)
        };
        let env_view = env.map(|e| &e.env.view).unwrap_or(&self.black_env);
        let fb_plain = frame_bind(&self.white.view, env_view);
        // shadow passes write the shadow array, so they bind a frame group without it
        let fb_shadow = frame_bind_with(&self.white.view, env_view, &dummy_shadow_view);
        // ------------------------------------------------ shadow passes
        for v in (0..shadow_mats.len()).filter(|_| draw_shadows) {
            let layer = shadow.create_view(&wgpu::TextureViewDescriptor {
                dimension: Some(wgpu::TextureViewDimension::D2),
                base_array_layer: v as u32,
                array_layer_count: Some(1),
                ..Default::default()
            });
            let mut rp = enc.begin_render_pass(&wgpu::RenderPassDescriptor {
                label: Some("three-shadow"),
                color_attachments: &[],
                depth_stencil_attachment: Some(wgpu::RenderPassDepthStencilAttachment {
                    view: &layer,
                    depth_ops: Some(wgpu::Operations { load: wgpu::LoadOp::Clear(1.0), store: wgpu::StoreOp::Store }),
                    stencil_ops: None,
                }),
                timestamp_writes: raster_stamp(&mut timer, "three-shadow"),
                occlusion_query_set: None,
                multiview_mask: None,
            });
            rp.set_pipeline(&self.shadow_pipe);
            rp.set_bind_group(0, &fb_shadow, &[]);
            for &(i, vv, off, count) in &shadow_runs {
                if vv as usize != v {
                    continue;
                }
                let dr = &scene.draws[i];
                let m = dr.mesh.mesh();
                rp.set_bind_group(1, &mat_binds[&preps[i].key], &[preps[i].mat]);
                rp.set_bind_group(2, &obj_bind, &[]);
                rp.set_vertex_buffer(0, preps[i].vbuf.as_ref().map_or(m.vbuf.slice(..), |b| b.buf.slice(..b.len)));
                rp.set_index_buffer(m.ibuf.slice(..), wgpu::IndexFormat::Uint32);
                rp.draw_indexed(0..m.count, 0, off / 256..off / 256 + count);
            }
        }
        // ------------------------------------------------ opaque pass
        let draw_list = |rp: &mut wgpu::RenderPass, runs: &[(usize, u32, u32)], eng: &ThreeEngine| {
            for &(i, first, count) in runs {
                let m = scene.draws[i].mesh.mesh();
                rp.set_pipeline(&eng.pipes[&preps[i].pipe]);
                rp.set_bind_group(1, &mat_binds[&preps[i].key], &[preps[i].mat]);
                rp.set_bind_group(2, &obj_bind, &[]);
                rp.set_vertex_buffer(0, preps[i].vbuf.as_ref().map_or(m.vbuf.slice(..), |b| b.buf.slice(..b.len)));
                rp.set_index_buffer(m.ibuf.slice(..), wgpu::IndexFormat::Uint32);
                rp.draw_indexed(0..m.count, 0, first..first + count);
            }
        };
        // ------------------------------------------------ depth and normal prepass, ambient occlusion
        if let (Some(gn), Some(gz), Some(gd)) = (&gb_n, &gb_z, &gb_d) {
            let fb_pre = frame_bind_with(&self.white.view, env_view, &shadow_view);
            {
                let clear = wgpu::Operations {
                    load: wgpu::LoadOp::Clear(wgpu::Color::TRANSPARENT),
                    store: wgpu::StoreOp::Store,
                };
                let mut rp = enc.begin_render_pass(&wgpu::RenderPassDescriptor {
                    label: Some("three-prepass"),
                    color_attachments: &[
                        Some(wgpu::RenderPassColorAttachment {
                            view: gn,
                            resolve_target: None,
                            depth_slice: None,
                            ops: clear,
                        }),
                        Some(wgpu::RenderPassColorAttachment {
                            view: gz,
                            resolve_target: None,
                            depth_slice: None,
                            ops: clear,
                        }),
                    ],
                    depth_stencil_attachment: Some(wgpu::RenderPassDepthStencilAttachment {
                        view: gd,
                        depth_ops: Some(wgpu::Operations {
                            load: wgpu::LoadOp::Clear(0.0),
                            store: wgpu::StoreOp::Store,
                        }),
                        stencil_ops: None,
                    }),
                    timestamp_writes: raster_stamp(&mut timer, "three-prepass"),
                    occlusion_query_set: None,
                    multiview_mask: None,
                });
                rp.set_bind_group(0, &fb_pre, &[]);
                for &(i, first, count) in &opaque_runs {
                    let dr = &scene.draws[i];
                    let m = dr.mesh.mesh();
                    rp.set_pipeline(&self.pre_pipes[&PreKey::of(&preps[i].pipe, scene.ssr)]);
                    rp.set_bind_group(1, &mat_binds[&preps[i].key], &[preps[i].mat]);
                    rp.set_bind_group(2, &obj_bind, &[]);
                    rp.set_vertex_buffer(0, preps[i].vbuf.as_ref().map_or(m.vbuf.slice(..), |b| b.buf.slice(..b.len)));
                    rp.set_index_buffer(m.ibuf.slice(..), wgpu::IndexFormat::Uint32);
                    rp.draw_indexed(0..m.count, 0, first..first + count);
                }
            }
            if let Some((raw, ao)) = &ao_views {
                let (ssao, blur) = (&self.ssao_pipe, &self.ao_blur_pipe);
                // the packed occlusion is read through the unfilterable depth binding
                let blur_bind = post_bind(&self.white.view, raw);
                #[cfg(test)]
                let (ssao, blur, blur_bind) = if pack_ao {
                    (ssao, blur, blur_bind)
                } else {
                    (&self.ao_separate.0, &self.ao_separate.1, post_bind(raw, gz))
                };
                post_pass(enc, ssao, &post_bind(gn, gz), raw, raster_stamp(&mut timer, "three-ssao"));
                post_pass(enc, blur, &blur_bind, ao, raster_stamp(&mut timer, "three-ao-blur"));
            }
        }
        {
            let mut rp = enc.begin_render_pass(&wgpu::RenderPassDescriptor {
                label: Some("three-opaque"),
                color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                    view: &color_ms,
                    resolve_target: (self.samples > 1 && !trans.is_empty()).then_some(&resolved),
                    depth_slice: None,
                    ops: wgpu::Operations {
                        load: wgpu::LoadOp::Clear(wgpu::Color::TRANSPARENT),
                        store: wgpu::StoreOp::Store,
                    },
                })],
                depth_stencil_attachment: Some(wgpu::RenderPassDepthStencilAttachment {
                    view: &depth_ms,
                    depth_ops: Some(wgpu::Operations { load: wgpu::LoadOp::Clear(0.0), store: wgpu::StoreOp::Store }),
                    stencil_ops: None,
                }),
                timestamp_writes: raster_stamp(&mut timer, "three-opaque"),
                occlusion_query_set: None,
                multiview_mask: None,
            });
            rp.set_bind_group(0, &fb_plain, &[]);
            // the dome, and a planet's atmosphere shell over it or over nothing
            if env.map(|e| e.visible).unwrap_or(false) || scene.planet_shell.is_some() {
                rp.set_pipeline(&self.dome_pipe);
                rp.set_bind_group(1, &mat_binds[&preps.first().map(|p| p.key).unwrap_or([0; 8])], &[0]);
                rp.set_bind_group(2, &obj_bind, &[]);
                rp.draw(0..3, 0..1);
            }
            // the constellation overlay and the star field over the dome and behind every surface drawn after them
            if let Some(overlay) = &star_overlay {
                rp.set_pipeline(&self.star_overlay_pipe);
                rp.set_bind_group(0, overlay, &[]);
                rp.draw(0..3, 0..1);
                rp.set_bind_group(0, &fb_plain, &[]);
                rp.set_bind_group(1, &mat_binds[&preps.first().map(|p| p.key).unwrap_or([0; 8])], &[0]);
                rp.set_bind_group(2, &obj_bind, &[]);
            }
            if let Some(stars) = &star_buf {
                rp.set_pipeline(&self.star_pipe);
                rp.set_bind_group(1, &mat_binds[&preps.first().map(|p| p.key).unwrap_or([0; 8])], &[0]);
                rp.set_bind_group(2, &obj_bind, &[]);
                rp.set_vertex_buffer(0, stars.slice(..));
                rp.draw(0..4, 0..scene.stars.len() as u32);
            }
            draw_list(&mut rp, &opaque_runs, self);
        }
        // ------------------------------------------------ transmission: backdrop + opaque, mip chain
        let mut fb_trans = None;
        if !trans.is_empty() {
            let mips = 32 - size[0].max(size[1]).leading_zeros();
            let mips = mips.min(8);
            let sc = pool(size, FORMAT, mips, 1, 1, "three-scene-color");
            let lvl = |k: u32| {
                sc.create_view(&wgpu::TextureViewDescriptor {
                    base_mip_level: k,
                    mip_level_count: Some(1),
                    ..Default::default()
                })
            };
            let black = pool([1, 1], FORMAT, 1, 1, 1, "three-black").create_view(&Default::default());
            let under = post_bind(&resolved, backdrop.unwrap_or(&black));
            post_pass(enc, &self.under_pipe, &under, &lvl(0), raster_stamp(&mut timer, "three-backdrop"));
            for k in 1..mips {
                let b = post_bind(&lvl(k - 1), &black);
                post_pass(enc, &self.blit_pipe, &b, &lvl(k), raster_stamp(&mut timer, "three-mip"));
            }
            fb_trans = Some(frame_bind(&sc.create_view(&Default::default()), env_view));
        }
        // ------------------------------------------------ splat sort
        if self.software_adapter && !scene.splats.is_empty() && self.software_scatter.is_none() {
            self.software_scatter = Some(self.kit.software_scatter(&d).clone());
        }
        let mut splat_binds = Vec::new();
        let mut sorts = 0;
        for (sp_no, sp) in scene.splats.iter().enumerate() {
            let n = sp.gpu.n.max(1);
            stats.splats += sp.gpu.n as u64;
            let transform = scene.cam.view * sp.model;
            let view = transform.to_cols_array_2d();
            let key = transform.to_cols_array().map(f32::to_bits);
            let va = if let Some(indices) = self.sorted_splats.get(&sp.gpu, key) {
                indices
            } else {
                stats.splat_sorts += 1;
                let blocks = n.div_ceil(256);
                let mut ubytes = Vec::new();
                for pass in 0..4u32 {
                    let u = SortU { n: sp.gpu.n, blocks, shift: pass * 8, pad: 0, view };
                    pad(&mut ubytes, bytemuck::bytes_of(&u));
                }
                sorts += 1;
                let ubuf = grow_bound(
                    nth(&mut set.sort_params, sorts - 1),
                    &d,
                    &q,
                    &ubytes,
                    uniform,
                    "three-sort-params",
                    &mut buffers_made,
                )
                .buf;
                let mk = |label: &str, len: u64| {
                    d.create_buffer(&wgpu::BufferDescriptor {
                        label: Some(label),
                        size: len * 4,
                        usage: wgpu::BufferUsages::STORAGE,
                        mapped_at_creation: false,
                    })
                };
                let va = mk("vals-a", n as u64);
                buffers_made += 1;
                let scratch = match &self.sort_scratch {
                    Some(s) if s.n >= n && s.blocks >= blocks => s.clone(),
                    _ => {
                        buffers_made += 4;
                        let s = SortScratch {
                            n,
                            blocks,
                            keys_a: mk("keys-a", n as u64),
                            keys_b: mk("keys-b", n as u64),
                            vals_b: mk("vals-b", n as u64),
                            hist: mk("hist", 256 * blocks as u64),
                        };
                        self.sort_scratch = Some(s.clone());
                        s
                    }
                };
                let (ka, kb, vb, hist) = (&scratch.keys_a, &scratch.keys_b, &scratch.vals_b, &scratch.hist);
                let bind = |ki: &wgpu::Buffer, vi: &wgpu::Buffer, ko: &wgpu::Buffer, vo: &wgpu::Buffer| {
                    d.create_bind_group(&wgpu::BindGroupDescriptor {
                        label: Some("sort"),
                        layout: &self.bgl_sort,
                        entries: &[
                            wgpu::BindGroupEntry {
                                binding: 0,
                                resource: wgpu::BindingResource::Buffer(wgpu::BufferBinding {
                                    buffer: &ubuf,
                                    offset: 0,
                                    size: std::num::NonZeroU64::new(std::mem::size_of::<SortU>() as u64),
                                }),
                            },
                            wgpu::BindGroupEntry { binding: 1, resource: sp.gpu.buf.as_entire_binding() },
                            wgpu::BindGroupEntry { binding: 2, resource: ki.as_entire_binding() },
                            wgpu::BindGroupEntry { binding: 3, resource: vi.as_entire_binding() },
                            wgpu::BindGroupEntry { binding: 4, resource: ko.as_entire_binding() },
                            wgpu::BindGroupEntry { binding: 5, resource: vo.as_entire_binding() },
                            wgpu::BindGroupEntry { binding: 6, resource: hist.as_entire_binding() },
                        ],
                    })
                };
                let ab = bind(ka, &va, kb, vb);
                let ba = bind(kb, vb, ka, &va);
                let groups = [blocks.min(65535), blocks.div_ceil(65535)];
                {
                    let mut cp = enc.begin_compute_pass(&wgpu::ComputePassDescriptor {
                        label: Some("splat-sort"),
                        timestamp_writes: None,
                    });
                    cp.set_pipeline(&self.sort_pipes[0]);
                    cp.set_bind_group(0, &ab, &[0]);
                    cp.dispatch_workgroups(groups[0], groups[1], 1);
                    for pass in 0..4u32 {
                        let bg = if pass % 2 == 0 { &ab } else { &ba };
                        let off = pass * UNIFORM_ALIGN as u32;
                        cp.set_bind_group(0, bg, &[off]);
                        cp.set_pipeline(&self.sort_pipes[1]);
                        cp.dispatch_workgroups(groups[0], groups[1], 1);
                        cp.set_pipeline(&self.sort_pipes[2]);
                        cp.dispatch_workgroups(1, 1, 1);
                        cp.set_pipeline(if self.software_adapter {
                            self.software_scatter.as_ref().expect("software scatter compiled")
                        } else {
                            &self.sort_pipes[3]
                        });
                        cp.dispatch_workgroups(groups[0], groups[1], 1);
                    }
                }
                self.sorted_splats.insert(&sp.gpu, key, va.clone(), enc);
                va
            };
            // four passes end back in the "a" buffers
            let so = SplatObjU {
                model: sp.model.to_cols_array_2d(),
                model_inv: sp.model.inverse().to_cols_array_2d(),
                params: [sp.opacity, sp.gpu.sh_degree as f32, 0.0, 0.0],
            };
            let so_bytes = bytemuck::bytes_of(&so);
            let obuf = grow_bound(
                nth(&mut set.splat_objects, sp_no),
                &d,
                &q,
                so_bytes,
                uniform,
                "three-splat-object",
                &mut buffers_made,
            );
            let sb = d.create_bind_group(&wgpu::BindGroupDescriptor {
                label: Some("splat"),
                layout: &self.bgl_splat,
                entries: &[
                    wgpu::BindGroupEntry { binding: 0, resource: sp.gpu.buf.as_entire_binding() },
                    wgpu::BindGroupEntry { binding: 1, resource: va.as_entire_binding() },
                    wgpu::BindGroupEntry { binding: 2, resource: obuf.binding() },
                    wgpu::BindGroupEntry { binding: 3, resource: sp.gpu.sh.as_entire_binding() },
                ],
            });
            splat_binds.push((sb, sp.gpu.n));
        }
        stats.buffers_created = buffers_made;
        // ------------------------------------------------ transmissive, splats, blended
        // the pass draws the transparent objects and resolves a multisampled target: without either it changes nothing
        let transparent = (fb_trans.is_some() && !trans_runs.is_empty())
            || !splat_binds.is_empty()
            || !blended_runs.is_empty()
            || self.samples > 1;
        stats.transparent_pass = transparent || !skip_unused;
        if stats.transparent_pass {
            let mut rp = enc.begin_render_pass(&wgpu::RenderPassDescriptor {
                label: Some("three-transparent"),
                color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                    view: &color_ms,
                    resolve_target: (self.samples > 1).then_some(&resolved),
                    depth_slice: None,
                    ops: wgpu::Operations { load: wgpu::LoadOp::Load, store: wgpu::StoreOp::Store },
                })],
                depth_stencil_attachment: Some(wgpu::RenderPassDepthStencilAttachment {
                    view: &depth_ms,
                    depth_ops: Some(wgpu::Operations { load: wgpu::LoadOp::Load, store: wgpu::StoreOp::Store }),
                    stencil_ops: None,
                }),
                timestamp_writes: raster_stamp(&mut timer, "three-transparent"),
                occlusion_query_set: None,
                multiview_mask: None,
            });
            if let Some(fb) = &fb_trans {
                rp.set_bind_group(0, fb, &[]);
                draw_list(&mut rp, &trans_runs, self);
            }
            rp.set_bind_group(0, &fb_plain, &[]);
            for (sb, n) in &splat_binds {
                rp.set_pipeline(&self.splat_pipe);
                rp.set_bind_group(1, sb, &[]);
                rp.draw(0..6, 0..*n);
            }
            draw_list(&mut rp, &blended_runs, self);
        }
        // ------------------------------------------------ depth resolve, post
        // only the depth of field reads the resolved depth: without it the post pass is given a stand-in
        let depth_format = if precompute_coc { self.gbuffer } else { self.scalar };
        stats.depth_resolved = scene.dof.is_some() || !skip_unused;
        let depth_t = pool(if stats.depth_resolved { size } else { [1, 1] }, depth_format, 1, 1, 1, "three-depth");
        let depth_view = depth_t.create_view(&Default::default());
        if stats.depth_resolved {
            let db = d.create_bind_group(&wgpu::BindGroupDescriptor {
                label: Some("three-depth"),
                layout: &self.bgl_depth,
                entries: &[
                    wgpu::BindGroupEntry { binding: 0, resource: wgpu::BindingResource::TextureView(&depth_ms) },
                    wgpu::BindGroupEntry { binding: 1, resource: frame_buf.binding() },
                ],
            });
            let mut rp = enc.begin_render_pass(&wgpu::RenderPassDescriptor {
                label: Some("three-depth-resolve"),
                color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                    view: &depth_view,
                    resolve_target: None,
                    depth_slice: None,
                    ops: wgpu::Operations {
                        load: wgpu::LoadOp::Clear(wgpu::Color::TRANSPARENT),
                        store: wgpu::StoreOp::Store,
                    },
                })],
                depth_stencil_attachment: None,
                timestamp_writes: raster_stamp(&mut timer, "three-depth-resolve"),
                occlusion_query_set: None,
                multiview_mask: None,
            });
            rp.set_pipeline(if precompute_coc { &self.depth_coc_pipe } else { &self.depth_pipe });
            rp.set_bind_group(0, &db, &[]);
            rp.draw(0..3, 0..1);
        }
        // ------------------------------------------------ screen-space reflections
        let ssr_view = if let (true, Some(gn), Some(gz)) = (scene.ssr, &gb_n, &gb_z) {
            let v = pool(size, FORMAT, 1, 1, 1, "three-ssr").create_view(&Default::default());
            let bind = |layout: &wgpu::BindGroupLayout, aux: Option<&wgpu::TextureView>| {
                let entries = [
                    wgpu::BindGroupEntry { binding: 0, resource: frame_buf.binding() },
                    wgpu::BindGroupEntry { binding: 1, resource: wgpu::BindingResource::TextureView(&resolved) },
                    wgpu::BindGroupEntry { binding: 2, resource: wgpu::BindingResource::TextureView(gz) },
                    wgpu::BindGroupEntry { binding: 3, resource: wgpu::BindingResource::TextureView(gn) },
                    wgpu::BindGroupEntry { binding: 4, resource: wgpu::BindingResource::TextureView(env_view) },
                    wgpu::BindGroupEntry { binding: 5, resource: wgpu::BindingResource::Sampler(&self.clamp_smp) },
                    wgpu::BindGroupEntry { binding: 6, resource: wgpu::BindingResource::Sampler(&self.repeat_smp) },
                    wgpu::BindGroupEntry {
                        binding: 7,
                        resource: wgpu::BindingResource::TextureView(aux.unwrap_or(&self.white.view)),
                    },
                ];
                let entries = &entries[..if aux.is_some() { 8 } else { 7 }];
                d.create_bind_group(&wgpu::BindGroupDescriptor { label: Some("three-ssr"), layout, entries })
            };
            if adaptive {
                let half = size.map(|x| x.div_ceil(2));
                let filters = self.kit.cpu_filters.get_or_init(|| cpu::Filters::new(&d));
                let reflected = mirror_runs.as_ref().map(|runs| {
                    let pipe = self.kit.cpu_planar.get_or_init(|| cpu::planar_pipeline(&d, &self.kit));
                    let view = pool(half, FORMAT, 1, 1, 1, "three-planar").create_view(&Default::default());
                    let depth = pool(half, wgpu::TextureFormat::Depth32Float, 1, 1, 1, "three-planar-z")
                        .create_view(&Default::default());
                    {
                        let mut rp = enc.begin_render_pass(&wgpu::RenderPassDescriptor {
                            label: Some("three-planar"),
                            color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                                view: &view,
                                resolve_target: None,
                                depth_slice: None,
                                ops: wgpu::Operations {
                                    load: wgpu::LoadOp::Clear(wgpu::Color::TRANSPARENT),
                                    store: wgpu::StoreOp::Store,
                                },
                            })],
                            depth_stencil_attachment: Some(wgpu::RenderPassDepthStencilAttachment {
                                view: &depth,
                                depth_ops: Some(wgpu::Operations {
                                    load: wgpu::LoadOp::Clear(0.),
                                    store: wgpu::StoreOp::Discard,
                                }),
                                stencil_ops: None,
                            }),
                            timestamp_writes: raster_stamp(&mut timer, "three-planar"),
                            occlusion_query_set: None,
                            multiview_mask: None,
                        });
                        rp.set_pipeline(pipe);
                        rp.set_bind_group(0, &fb_plain, &[]);
                        rp.set_bind_group(2, &obj_bind, &[]);
                        for &(i, first, count) in runs {
                            let m = scene.draws[i].mesh.mesh();
                            rp.set_bind_group(1, &mat_binds[&preps[i].key], &[preps[i].mat]);
                            rp.set_vertex_buffer(
                                0,
                                preps[i].vbuf.as_ref().map_or(m.vbuf.slice(..), |b| b.buf.slice(..b.len)),
                            );
                            rp.set_index_buffer(m.ibuf.slice(..), wgpu::IndexFormat::Uint32);
                            rp.draw_indexed(0..m.count, 0, first..first + count);
                        }
                    }
                    view
                });
                let delta = pool(half, FORMAT, 1, 1, 1, "three-ssr-delta").create_view(&Default::default());
                let trace = bind(&filters.layout, Some(reflected.as_ref().unwrap_or(&self.white.view)));
                post_pass(enc, &filters.trace, &trace, &delta, raster_stamp(&mut timer, "three-cpu-trace"));
                let combine = bind(&filters.layout, Some(&delta));
                post_pass(enc, &filters.resolve, &combine, &v, raster_stamp(&mut timer, "three-cpu-resolve"));
            } else {
                let bind = bind(&self.bgl_ssr, None);
                post_pass(enc, &self.ssr_pipe, &bind, &v, raster_stamp(&mut timer, "three-ssr"));
            }
            Some(v)
        } else {
            None
        };
        let resolved = ssr_view.as_ref().unwrap_or(&resolved);
        let pb = if scene.dof.is_some() {
            let tsize = [size[0].div_ceil(16), size[1].div_ceil(16)];
            let tile_format = if precompute_coc { self.gbuffer } else { self.scalar };
            let a = pool(tsize, tile_format, 1, 1, 1, "three-coc-tiles").create_view(&Default::default());
            let b = pool(tsize, tile_format, 1, 1, 1, "three-coc-dilated").create_view(&Default::default());
            post_pass(
                enc,
                &self.tile_max_pipe,
                &post_bind(resolved, &depth_view),
                &a,
                raster_stamp(&mut timer, "three-coc-tiles"),
            );
            post_pass(
                enc,
                &self.tile_dilate_pipe,
                &post_bind(resolved, &a),
                &b,
                raster_stamp(&mut timer, "three-coc-dilate"),
            );
            post_bind3(resolved, &depth_view, &b)
        } else {
            post_bind(resolved, &depth_view)
        };
        post_pass(enc, &self.dof_pipe, &pb, out, raster_stamp(&mut timer, "three-dof"));
        if let Some(timer) = timer {
            timer.resolve(enc);
            self.raster_timers.push(timer);
        }
        self.targets.lock().unwrap_or_else(|e| e.into_inner()).end_call();
        self.keep_set(slot, set);
        self.stats = stats;
        Ok(())
    }
}

impl ThreeEngine {
    /// A render target for [`ThreeEngine::render`].
    pub fn target(&self, size: [u32; 2]) -> wgpu::Texture {
        texture(&self.device, size, FORMAT, 1, 1, 1, "three-out")
    }

    /// Reads back an RGBA16F texture (tests and tools).
    pub fn read(&self, t: &wgpu::Texture) -> Vec<[f32; 4]> {
        let (w, h) = (t.width(), t.height());
        let row = (w * 8).div_ceil(256) * 256;
        let buf = self.device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("three-read"),
            size: (row * h) as u64,
            usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
            mapped_at_creation: false,
        });
        let mut enc = self.device.create_command_encoder(&Default::default());
        enc.copy_texture_to_buffer(
            wgpu::TexelCopyTextureInfo {
                texture: t,
                mip_level: 0,
                origin: wgpu::Origin3d::ZERO,
                aspect: wgpu::TextureAspect::All,
            },
            wgpu::TexelCopyBufferInfo {
                buffer: &buf,
                layout: wgpu::TexelCopyBufferLayout { offset: 0, bytes_per_row: Some(row), rows_per_image: Some(h) },
            },
            wgpu::Extent3d { width: w, height: h, depth_or_array_layers: 1 },
        );
        crate::gpu::submit(&self.queue, [enc.finish()]);
        crate::gpu::map_read(&self.device, buf.slice(..))
            .unwrap_or_else(|e| panic!("reading back a {w}x{h} texture: {e}"));
        let data = buf.slice(..).get_mapped_range().expect("mapped");
        let mut out = Vec::with_capacity((w * h) as usize);
        for y in 0..h {
            for px in data[(y * row) as usize..(y * row + w * 8) as usize].as_chunks::<8>().0 {
                let c = |k: usize| half::f16::from_le_bytes([px[k], px[k + 1]]).to_f32();
                out.push([c(0), c(2), c(4), c(6)]);
            }
        }
        out
    }

    /// Whether path-traced passes find their hits with the device's ray queries where it has them (the default), or
    /// always walk the tracer's own BVH.
    pub fn set_hardware_rays(&mut self, on: bool) {
        self.rays = on;
    }

    /// Whether the last path-traced pass found its hits with ray queries.
    pub fn hardware_rays(&self) -> bool {
        self.traced_with_rays
    }

    /// Records and submits one render (tests and tools).
    pub fn render_now(&mut self, scene: &Scene3, backdrop: Option<&wgpu::TextureView>) -> Vec<[f32; 4]> {
        let out = self.target(scene.size);
        let mut enc = self.device.create_command_encoder(&Default::default());
        self.render(&mut enc, scene, backdrop, &out.create_view(&Default::default())).expect("valid 3D test scene");
        crate::gpu::submit(&self.queue, [enc.finish()]);
        self.submitted();
        self.read(&out)
    }

    /// Uploads an RGBA16F texture (tests and tools).
    pub fn upload_f16(&self, size: [u32; 2], px: &[[f32; 4]]) -> wgpu::Texture {
        let t = texture(&self.device, size, FORMAT, 1, 1, 1, "three-in");
        let data: Vec<u16> = px.iter().flat_map(|p| half4(*p)).collect();
        self.write_tex(&t, 0, size, bytemuck::cast_slice(&data), 8);
        t
    }
}

const TYPES: &str = include_str!("three_types.wgsl");
const BIND: &str = include_str!("three_bind.wgsl");

/// Main passes: meshes, shadows, dome background.
pub fn main_src() -> String {
    format!("{TYPES}\n{BIND}\n{}\n{}", include_str!("sampling.wgsl"), include_str!("three.wgsl"))
}

/// Splat drawing.
pub fn splat_src() -> String {
    format!("{TYPES}\n{BIND}\n{}", include_str!("three_splat.wgsl"))
}

/// Post passes: blits, backdrop composite, depth of field.
pub fn ssr_src() -> String {
    format!("{TYPES}\n{}", include_str!("three_ssr.wgsl"))
}

pub fn post_src() -> String {
    format!("{TYPES}\n{}\n{}", include_str!("three_coc.wgsl"), include_str!("three_post.wgsl"))
}

/// Single-sample depth resolve.
pub fn depth_src() -> String {
    depth_src_for(1)
}

fn depth_src_for(samples: u32) -> String {
    let (texture, resolve) = if samples == 1 {
        ("texture_2d<f32>", "return textureLoad(ms_depth, q, 0).r;")
    } else {
        ("texture_multisampled_2d<f32>", "var d = 0.0;\n    for (var s = 0u; s < textureNumSamples(ms_depth); s++) { d = max(d, textureLoad(ms_depth, q, i32(s)).r); }\n    return d;")
    };
    let body = include_str!("three_depth.wgsl").replace("DEPTH_TEXTURE", texture).replace("DEPTH_RESOLVE", resolve);
    format!("{TYPES}\n{}\n{body}", include_str!("three_coc.wgsl"))
}

/// 360 reprojection.
pub fn sphere_src() -> String {
    include_str!("sphere.wgsl").to_string()
}

/// Splat radix sort.
pub fn sort_src() -> String {
    include_str!("three_sort.wgsl").to_string()
}

/// Translates every entry point of the WGSL `src`, with its overrides set to `constants` (the rest keep their
/// defaults), to the GLSL wgpu gives an OpenGL 4.5 driver (Mesa's llvmpipe and its D3D12 driver under WSL2 report 4.5
/// or later, and wgpu caps the version at 450), and fails on what that compiler refuses: a construct GLSL 450 lacks,
/// or an identifier with the `gl_` prefix GLSL reserves for its built-ins (naga renames a WGSL `gl` to `gl_1`).
#[cfg(test)]
pub(crate) fn assert_translates_to_glsl(name: &str, src: &str, constants: &[(&str, f64)]) {
    use naga::back::glsl;
    let module = naga::front::wgsl::parse_str(src).unwrap_or_else(|e| panic!("{name}: {}", e.emit_to_string(src)));
    let info = naga::valid::Validator::new(naga::valid::ValidationFlags::all(), naga::valid::Capabilities::all())
        .validate(&module)
        .unwrap_or_else(|e| panic!("{name}: {}", e.emit_to_string(src)));
    let options = glsl::Options { version: glsl::Version::Desktop(450), ..glsl::Options::default() };
    // the built-ins are `gl_` and a capital letter
    let reserved = regex::Regex::new(r"\bgl_[^A-Z]\w*").expect("pattern");
    assert!(!module.entry_points.is_empty(), "{name}: no entry points");
    let mut values = naga::back::PipelineConstants::default();
    for (k, v) in constants {
        values.insert((*k).to_string(), *v);
    }
    for ep in &module.entry_points {
        // as wgpu does before it writes GLSL: the overrides become constants
        let (module, info) =
            naga::back::pipeline_constants::process_overrides(&module, &info, Some((ep.stage, &ep.name)), &values)
                .unwrap_or_else(|e| panic!("{name}, {}: {e}", ep.name));
        let pipeline = glsl::PipelineOptions { shader_stage: ep.stage, entry_point: ep.name.clone(), multiview: None };
        let mut out = String::new();
        glsl::Writer::new(&mut out, &module, &info, &options, &pipeline, naga::proc::BoundsCheckPolicies::default())
            .and_then(|mut w| w.write())
            .unwrap_or_else(|e| panic!("{name}, {}: no GLSL 450: {e}", ep.name));
        let bad: Vec<&str> = reserved.find_iter(&out).map(|m| m.as_str()).collect();
        assert!(bad.is_empty(), "{name}, {}: GLSL reserves the gl_ prefix: {bad:?}", ep.name);
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn a_software_adapter_draws_shadow_maps_of_at_most_1024_texels_within_the_budget() {
        use super::shadow_map_size;
        // the asked size on a GPU, within the 512 MiB budget: four 8192² layers halve once
        assert_eq!(shadow_map_size(2048, 1, false), 2048);
        assert_eq!(shadow_map_size(8192, 4, false), 4096);
        assert_eq!(shadow_map_size(8192, 64, false), 1024);
        // a software rasteriser shades every shadow texel on the CPU: at most 1024, never more than asked
        assert_eq!(shadow_map_size(2048, 1, true), 1024);
        assert_eq!(shadow_map_size(8192, 4, true), 1024);
        assert_eq!(shadow_map_size(512, 1, true), 512);
        assert_eq!(shadow_map_size(8192, 2048, true), 256, "the budget still binds below the cap");
    }

    /// The planets draft's rule 6: the background of a sunlit planet's atmosphere shell is its table read as
    /// `sr_3d::planet_shell::PlanetShell::radiance` reads it, bilinear over elevation and azimuth, pixel by pixel.
    #[test]
    fn a_planets_atmosphere_shell_reads_its_table_as_the_kernel_does() {
        use super::*;
        let gpu = sr_testkit::require_gpu!(
            crate::gpu::test_gpu(),
            "a_planets_atmosphere_shell_reads_its_table_as_the_kernel_does"
        );
        let mut e = ThreeEngine::new(gpu.device.clone(), gpu.queue.clone());
        let (w, h) = (96u32, 64u32);
        let cam = sr_3d::camera::resolve(&sr_3d::camera::CameraParams::default(), w as f32, h as f32);
        let inv = cam.view_proj().inverse();
        let forward = (inv.project_point3(Vec3::new(0.0, 0.0, 0.5)) - cam.eye).normalize();
        let side = forward.cross(Vec3::Y).normalize();
        // the nadir below the view axis, 71.5° from it: the frame's width runs along the band, across its azimuths
        let (r, air) = (6_378_137.0, 100_000.0);
        let m = 71.5f32.to_radians();
        let down = side.cross(forward).normalize();
        let nadir = (forward * m.cos() + down * m.sin()).normalize();
        let observer = (-nadir.as_dvec3() * (r + 400_000.0)).to_array();
        let sun = (-nadir * 0.6 + side * 0.8).normalize().as_dvec3().to_array();
        let shell = sr_3d::planet_shell::PlanetShell::new(r, air, observer, Some(sun), [1.0; 3]).unwrap();
        let ray = |_: f64, _: f64| (observer, forward.as_dvec3().to_array());
        let volume = shell.volume(&ray, 1.0, [2, 2, 2]).unwrap();
        let scene = Scene3 {
            cam,
            clip_fix: Mat4::IDENTITY,
            size: [w, h],
            exposure: 1.0,
            dof: None,
            lens_k1: 0.0,
            draws: Vec::new(),
            lights: Vec::new(),
            env: None,
            stars: Vec::new(),
            star_overlay: None,
            splats: Vec::new(),
            volumes: Vec::new(),
            encode_srgb: false,
            ao: None,
            ssr: false,
            path: None,
            geodesic: None,
            planet_shell: Some(e.upload_planet_shell(&shell.table(), [[0.0; 4]; 2], &volume)),
        };
        let px = e.render_now(&scene, None);
        let (mut seen, mut dark, mut turned) = (0, 0, (f64::INFINITY, f64::NEG_INFINITY));
        for y in 0..h {
            for x in 0..w {
                let ndc =
                    Vec3::new((x as f32 + 0.5) / w as f32 * 2.0 - 1.0, 1.0 - (y as f32 + 0.5) / h as f32 * 2.0, 0.5);
                let d = (inv.project_point3(ndc) - cam.eye).normalize().as_dvec3().to_array();
                let want = shell.radiance(d);
                let got = px[(y * w + x) as usize];
                if want == [0.0; 3] {
                    // toward the planet and past the top: nothing
                    assert_eq!(got, [0.0; 4], "({x}, {y})");
                    dark += 1;
                    continue;
                }
                if want[1] < 1e-3 {
                    continue;
                }
                for c in 0..3 {
                    assert!(
                        (got[c] as f64 - want[c]).abs() <= 5e-3 * want[c] + 1e-5,
                        "({x}, {y}) channel {c}: {got:?}, {want:?}"
                    );
                }
                // the turn about the nadir, across the frame's width
                let dv = glam::DVec3::from(d);
                let a = dv.dot(side.as_dvec3()).atan2(dv.dot(forward.as_dvec3()));
                turned = (turned.0.min(a), turned.1.max(a));
                seen += 1;
            }
        }
        assert!(seen > 150 && dark > 150, "{seen} pixels of the band, {dark} dark");
        assert!((turned.1 - turned.0).to_degrees() > 10.0, "the band's pixels span {:?}", turned);
    }

    /// The planets draft's rule 6: a star seen through a planet's atmosphere shell keeps the shell's transmittance
    /// toward it, and one above the shell's top its whole flux. The shell has no sun, so it adds no light.
    #[test]
    fn a_planets_atmosphere_shell_dims_the_stars_seen_through_it() {
        use super::*;
        let gpu = sr_testkit::require_gpu!(
            crate::gpu::test_gpu(),
            "a_planets_atmosphere_shell_dims_the_stars_seen_through_it"
        );
        let mut e = ThreeEngine::new(gpu.device.clone(), gpu.queue.clone());
        let cam = sr_3d::camera::resolve(&sr_3d::camera::CameraParams::default(), 96.0, 64.0);
        let inv = cam.view_proj().inverse();
        let forward = (inv.project_point3(Vec3::new(0.0, 0.0, 0.5)) - cam.eye).normalize();
        let side = forward.cross(Vec3::Y).normalize();
        // the nadir 71° from the view axis (the limb is at 70.19°), 400 km over a planet of Earth's radius under 100 km of air
        let (r, h) = (6_378_137.0, 100_000.0);
        let m = 71f32.to_radians();
        let nadir = (forward * m.cos() - side * m.sin()).normalize();
        let observer = (-nadir.as_dvec3() * (r + 400_000.0)).to_array();
        let shell = sr_3d::planet_shell::PlanetShell::new(r, h, observer, None, [0.0; 3]).unwrap();
        let ray = |_: f64, _: f64| (observer, forward.as_dvec3().to_array());
        let volume = shell.volume(&ray, 1.0, [2, 2, 2]).unwrap();
        let gpu_shell = e.upload_planet_shell(&shell.table(), [[0.0; 4]; 2], &volume);
        let flux = 0.5f32;
        let star = |d: Vec3| StarInstance { dir: [d.x, d.y, d.z, 0.0], rgb: [flux, flux, flux, 1.5] };
        // the axis is in the band; 4° to the other side of it the ray passes above the top (72.87° from the nadir)
        let above = (forward * 4f32.to_radians().cos() + side * 4f32.to_radians().sin()).normalize();
        for (d, beyond) in [(forward, false), (above, true)] {
            let scene = Scene3 {
                cam,
                clip_fix: Mat4::IDENTITY,
                size: [96, 64],
                exposure: 1.0,
                dof: None,
                lens_k1: 0.0,
                draws: Vec::new(),
                lights: Vec::new(),
                env: None,
                stars: vec![star(d)],
                star_overlay: None,
                splats: Vec::new(),
                volumes: Vec::new(),
                encode_srgb: false,
                ao: None,
                ssr: false,
                path: None,
                geodesic: None,
                planet_shell: Some(gpu_shell.clone()),
            };
            let px = e.render_now(&scene, None);
            let got: [f32; 3] = std::array::from_fn(|c| px.iter().map(|p| p[c]).sum::<f32>() / flux);
            let want = shell.transmittance(d.as_dvec3().to_array());
            if beyond {
                assert_eq!(want, [1.0; 3]);
            } else {
                assert!(want.iter().all(|t| *t > 0.05 && *t < 0.95), "a transmittance that tells: {want:?}");
            }
            for c in 0..3 {
                assert!((got[c] as f64 - want[c]).abs() < 0.01 * want[c] + 1e-3, "channel {c}: {got:?}, {want:?}");
            }
        }
    }

    #[test]
    fn idle_meshes_and_textures_beyond_the_engine_budget_are_dropped() {
        let gpu = sr_testkit::require_gpu!(
            crate::gpu::test_gpu(),
            "idle_meshes_and_textures_beyond_the_engine_budget_are_dropped"
        );
        let mut e = super::ThreeEngine::new(gpu.device.clone(), gpu.queue.clone());
        let v = |x: f32| sr_3d::Vertex { pos: [x, 0.0, 0.0], ..Default::default() };
        let tri = e.upload_mesh(&[v(0.0), v(1.0), v(0.5)], &[0, 1, 2]);
        let px = e.upload_rgba8(2, 2, &[255; 16], true);
        e.meshes.insert("tri".into(), tri);
        e.textures.insert("px".into(), px);
        let (mesh_bytes, tex_bytes) = (e.meshes.bytes(), e.textures.bytes());
        assert!(mesh_bytes > 0 && tex_bytes > 0, "{mesh_bytes} {tex_bytes}");
        // both fit the idle budget: kept over two frames that draw neither
        e.set_idle_budget(mesh_bytes.max(tex_bytes));
        assert_eq!(e.end_frame() + e.end_frame(), 0);
        assert_eq!((e.meshes.len(), e.textures.len()), (1, 1));
        // neither fits: both go
        e.set_idle_budget(mesh_bytes.min(tex_bytes) - 1);
        assert_eq!(e.end_frame(), 2);
        assert!(e.meshes.is_empty() && e.textures.is_empty());
    }

    /// The largest distance between two renders of one size, in steps of the half floats the target stores.
    fn half_steps(a: &[[f32; 4]], b: &[[f32; 4]]) -> u32 {
        assert_eq!(a.len(), b.len(), "renders of one size");
        // half floats ordered as integers: negative values mirrored below zero
        let ordered = |x: f32| {
            let bits = half::f16::from_f32(x).to_bits();
            if bits & 0x8000 == 0 {
                i32::from(bits)
            } else {
                -i32::from(bits & 0x7fff)
            }
        };
        a.iter().flatten().zip(b.iter().flatten()).map(|(&x, &y)| ordered(x).abs_diff(ordered(y))).max().unwrap_or(0)
    }

    /// Asserts that a specialised pipeline renders what the general one does. Both evaluate the same expressions, but a
    /// driver may contract or reorder them differently once a constant is folded in (naga marks no SPIR-V result
    /// `NoContraction`): llvmpipe, the adapter CI pins, renders both identically and is held to that, while the NVIDIA
    /// driver (615.71, RTX 3050) differs by one half-float step in some channels, the bound for a hardware adapter.
    /// Two engines built apart from each other are held to the same bound: with a cold shader cache that driver does
    /// not render two compilations of the same shaders bit-identically either.
    /// `stats` without what a pass made for its buffer set: the first pass on an engine makes the set, the next
    /// writes into it, and the renders the tests compare are otherwise the same work.
    fn warm(mut stats: super::Stats3) -> super::Stats3 {
        stats.buffers_created = 0;
        stats.material_binds_created = 0;
        stats
    }

    fn assert_same_render(info: &wgpu::AdapterInfo, actual: &[[f32; 4]], expected: &[[f32; 4]], what: &str) {
        let bound = if info.name.to_lowercase().contains("llvmpipe") { 0 } else { 1 };
        let steps = half_steps(actual, expected);
        assert!(steps <= bound, "{what}: {steps} half-float steps apart on {} (at most {bound})", info.name);
    }

    #[test]
    fn half_steps_count_the_half_floats_between_two_renders() {
        let one_step = 1.0 + 2f32.powi(-10);
        assert_eq!(half_steps(&[[0.5, 1.0, -0.0, 0.0]], &[[0.5, 1.0, 0.0, 0.0]]), 0, "signed zeros are one value");
        assert_eq!(half_steps(&[[1.0, 0.25, 0.0, 1.0]], &[[1.0, 0.25, 0.0, one_step]]), 1);
        assert_eq!(
            half_steps(&[[2f32.powi(-24), 0.0, 0.0, 0.0]], &[[-(2f32.powi(-24)), 0.0, 0.0, 0.0]]),
            2,
            "across zero"
        );
        assert_eq!(half_steps(&[[1.0; 4], [0.0; 4]], &[[1.0; 4], [1.0, 0.0, 0.0, 0.0]]), 15360, "the largest channel");
    }

    /// Each tile's words hold its count and its lights in scene order, at most [`MAX_PER_TILE`]; refilling a
    /// buffer that held other lists gives the lists of a fresh one.
    #[test]
    fn tile_lists_hold_each_tiles_lights_in_order_and_cap_them() {
        use super::*;
        let stride = MAX_PER_TILE + 1;
        let list =
            |words: &[u32], t: usize| words[t * stride + 1..t * stride + 1 + words[t * stride] as usize].to_vec();
        let tiles = [3, 2];
        let rects = [Some([0, 0, 2, 1]), None, Some([1, 1, 2, 1]), Some([2, 0, 2, 0])];
        let mut words = Vec::new();
        assert!(!fill_tile_lists(&mut words, &rects, tiles));
        assert_eq!(words.len(), 6 * stride);
        let want: [&[u32]; 6] = [&[0], &[0], &[0, 3], &[0], &[0, 2], &[0, 2]];
        for (t, w) in want.iter().enumerate() {
            assert_eq!(list(&words, t), *w, "tile {t}");
        }
        // a tile with more lights than the cap keeps the first ones in scene order and reports the overflow
        let many = vec![Some([0, 0, 0, 0]); MAX_PER_TILE + 2];
        let mut crowded = Vec::new();
        assert!(fill_tile_lists(&mut crowded, &many, [1, 1]));
        assert_eq!(list(&crowded, 0), (0..MAX_PER_TILE as u32).collect::<Vec<_>>());
        // refilled with other lights, the reused words give the lists a fresh buffer gives
        let other = [None, Some([1, 0, 2, 1]), None, None];
        let mut fresh = Vec::new();
        fill_tile_lists(&mut fresh, &other, tiles);
        fill_tile_lists(&mut words, &other, tiles);
        for t in 0..6 {
            assert_eq!(list(&words, t), list(&fresh, t), "tile {t}");
        }
        assert_eq!(list(&words, 0), Vec::<u32>::new());
    }

    #[test]
    fn a_box_is_out_of_view_only_wholly_beyond_one_plane() {
        use super::*;
        let cam = sr_3d::camera::resolve(&sr_3d::camera::CameraParams::default(), 128.0, 128.0);
        let vp = cam.view_proj();
        let cube = |c: Vec3, r: f32| (c - Vec3::splat(r), c + Vec3::splat(r));
        assert!(box_in_view(vp, cube(Vec3::new(64.0, 64.0, 0.0), 10.0)), "at the frame's centre");
        assert!(!box_in_view(vp, cube(Vec3::new(64.0, 64.0, -1000.0), 10.0)), "behind the camera");
        assert!(!box_in_view(vp, cube(Vec3::new(5000.0, 64.0, 0.0), 10.0)), "far to the right");
        assert!(!box_in_view(vp, cube(Vec3::new(64.0, 64.0, 20000.0), 10.0)), "beyond the far plane");
        // straddling the right edge of the frame, and around the camera itself
        assert!(box_in_view(vp, cube(Vec3::new(130.0, 64.0, 0.0), 10.0)));
        assert!(box_in_view(vp, cube(cam.eye, 50.0)));
    }

    #[test]
    fn instance_object_admission_is_aligned_bounded_and_transactional() {
        use super::*;
        assert_eq!(std::mem::size_of::<ObjectU>(), 256, "WGSL storage array stride");
        let mut bytes = Vec::new();
        let object = ObjectU::zeroed();
        assert_eq!(push_object(&mut bytes, &object, 512).unwrap(), 0);
        assert_eq!(push_object(&mut bytes, &object, 512).unwrap(), 256);
        let before = bytes.clone();
        assert!(push_object(&mut bytes, &object, 512).is_err());
        assert_eq!(bytes, before, "reject before growing resident object storage");
    }

    #[test]
    fn passes_nothing_reads_are_skipped_without_changing_the_frame() {
        use super::*;
        let gpu = sr_testkit::require_gpu!(crate::gpu::test_gpu(), "passes_nothing_reads_are_skipped");
        for samples in [1, 4] {
            let mut engine = ThreeEngine::new_with_samples(
                gpu.device.clone(),
                gpu.queue.clone(),
                gpu.gbuffer_depth,
                gpu.scalar_target,
                samples,
            );
            let sphere = sr_3d::prim::sphere(22.0, 24);
            let mesh = engine.upload_mesh(&sphere.vertices, &sphere.indices);
            let draw = |at: Vec3| Draw3 {
                mesh: MeshSrc::Cached(mesh.clone()),
                model: Mat4::from_translation(at),
                material: MaterialParams { base_color: [0.7, 0.3, 0.2, 1.0], roughness: 0.4, ..Default::default() },
                maps: Default::default(),
                opacity: 1.0,
                cast_shadow: true,
                receive_shadow: true,
                shadow_catcher: false,
            };
            let light = Light3 {
                kind: LightKind::Directional,
                pos: Vec3::new(20.0, 5.0, -80.0),
                dir: Vec3::new(0.3, 0.4, 1.0).normalize(),
                right: Vec3::X,
                color: Vec3::new(0.8, 0.6, 0.4),
                range: 0.0,
                falloff: 2.0,
                cos_outer: 0.0,
                cos_inner: 1.0,
                cast_shadow: true,
                softness: 0.0,
                bias: 0.001,
                map_size: 64,
                size: [0.0; 3],
                ies: None,
                affects_diffuse: true,
                affects_specular: true,
                contact: 0.0,
            };
            let mut scene = Scene3 {
                cam: sr_3d::camera::resolve(&sr_3d::camera::CameraParams::default(), 96.0, 64.0),
                clip_fix: Mat4::IDENTITY,
                size: [96, 64],
                exposure: 0.83,
                dof: None,
                lens_k1: 0.0,
                draws: vec![draw(Vec3::new(48.0, 32.0, 0.0)), draw(Vec3::new(30.0, 40.0, 30.0))],
                lights: vec![light],
                env: None,
                stars: Vec::new(),
                star_overlay: None,
                splats: Vec::new(),
                volumes: Vec::new(),
                encode_srgb: false,
                ao: None,
                ssr: false,
                path: None,
                geodesic: None,
                planet_shell: None,
            };
            for case in 0..8 {
                let (dof, blended, ao) = (case & 1 != 0, case & 2 != 0, case & 4 != 0);
                scene.dof = dof.then_some(Dof { coc_scale: 24000.0, focus: 100.0, max_coc: 9.1, blades: 7 });
                scene.draws[1].opacity = if blended { 0.5 } else { 1.0 };
                scene.ao = ao.then_some([16.0, 1.0]);
                engine.skip_unused_passes = true;
                let uploads = engine.ies_uploads;
                let actual = engine.render_now(&scene, None);
                let stats = engine.stats;
                let uploaded = engine.ies_uploads - uploads;
                engine.skip_unused_passes = false;
                let expected = engine.render_now(&scene, None);
                assert!(actual.iter().any(|p| p[3] > 0.01));
                assert_eq!(actual, expected, "samples {samples}, case {case}");
                // depth is resolved only for the depth of field; the transparent pass runs when something is
                // transparent or a multisampled target needs its resolve
                assert_eq!(stats.depth_resolved, dof, "samples {samples}, case {case}");
                assert_eq!(stats.transparent_pass, blended || samples > 1, "samples {samples}, case {case}");
                assert!(engine.stats.depth_resolved && engine.stats.transparent_pass);
                // without an IES light the empty profile table is uploaded once, not every render
                assert_eq!(uploaded, usize::from(case == 0), "samples {samples}, case {case}");
            }
        }
    }

    #[test]
    fn the_ies_atlas_is_kept_while_the_lights_hold_the_same_profiles() {
        use super::*;
        let gpu = sr_testkit::require_gpu!(crate::gpu::test_gpu(), "the_ies_atlas_is_kept");
        let mut engine = ThreeEngine::new(gpu.device.clone(), gpu.queue.clone());
        let sphere = sr_3d::prim::sphere(22.0, 24);
        let mesh = engine.upload_mesh(&sphere.vertices, &sphere.indices);
        let profile = |v: f32| Arc::new(vec![v; IES_W * IES_ROWS]);
        let light = |ies: Arc<Vec<f32>>| Light3 {
            kind: LightKind::Spot,
            pos: Vec3::new(48.0, 32.0, -90.0),
            dir: Vec3::Z,
            right: Vec3::X,
            color: Vec3::splat(3.0),
            range: 400.0,
            falloff: 2.0,
            cos_outer: 0.5,
            cos_inner: 0.8,
            cast_shadow: false,
            softness: 0.0,
            bias: 0.001,
            map_size: 64,
            size: [0.0; 3],
            ies: Some(ies),
            affects_diffuse: true,
            affects_specular: true,
            contact: 0.0,
        };
        let mut scene = Scene3 {
            cam: sr_3d::camera::resolve(&sr_3d::camera::CameraParams::default(), 96.0, 64.0),
            clip_fix: Mat4::IDENTITY,
            size: [96, 64],
            exposure: 1.0,
            dof: None,
            lens_k1: 0.0,
            draws: vec![Draw3 {
                mesh: MeshSrc::Cached(mesh),
                model: Mat4::from_translation(Vec3::new(48.0, 32.0, 0.0)),
                material: MaterialParams { base_color: [0.7, 0.3, 0.2, 1.0], roughness: 0.4, ..Default::default() },
                maps: Default::default(),
                opacity: 1.0,
                cast_shadow: true,
                receive_shadow: true,
                shadow_catcher: false,
            }],
            lights: vec![light(profile(0.5))],
            env: None,
            stars: Vec::new(),
            star_overlay: None,
            splats: Vec::new(),
            volumes: Vec::new(),
            encode_srgb: false,
            ao: None,
            ssr: false,
            path: None,
            geodesic: None,
            planet_shell: None,
        };
        let first = engine.render_now(&scene, None);
        assert_eq!(engine.ies_uploads, 1);
        assert!(first.iter().any(|p| p[0] > 0.01));
        scene.draws[0].model = Mat4::from_translation(Vec3::new(50.0, 32.0, 0.0));
        let warm = engine.render_now(&scene, None);
        assert_eq!(engine.ies_uploads, 1, "the same profiles keep their atlas");
        let mut fresh = ThreeEngine::new(gpu.device.clone(), gpu.queue.clone());
        assert_eq!(warm, fresh.render_now(&scene, None));
        scene.lights[0].ies = Some(profile(0.25));
        engine.render_now(&scene, None);
        assert_eq!(engine.ies_uploads, 2, "other profiles are another atlas");
    }

    #[test]
    fn gathered_shadow_filter_matches_the_nine_filtered_taps() {
        use super::*;
        let gpu =
            sr_testkit::require_gpu!(crate::gpu::test_gpu(), "gathered_shadow_filter_matches_the_nine_filtered_taps");
        let engine = |gather: bool| {
            let mut e =
                ThreeEngine::new_with(gpu.device.clone(), gpu.queue.clone(), gpu.gbuffer_depth, gpu.scalar_target);
            e.gather_shadows = gather;
            e
        };
        let (mut gathered, mut tapped) = (engine(true), engine(false));
        let ball = sr_3d::prim::sphere(18.0, 32);
        let wall = sr_3d::prim::cuboid(240.0, 200.0, 4.0);
        let draw = |mesh: Arc<MeshGpu>, at: Vec3| Draw3 {
            mesh: MeshSrc::Cached(mesh),
            model: Mat4::from_translation(at),
            material: MaterialParams { base_color: [0.8, 0.7, 0.6, 1.0], roughness: 0.7, ..Default::default() },
            maps: Default::default(),
            opacity: 1.0,
            cast_shadow: true,
            receive_shadow: true,
            shadow_catcher: false,
        };
        let light = |kind: LightKind, softness: f32| Light3 {
            kind,
            pos: Vec3::new(40.0, 20.0, -60.0),
            dir: Vec3::new(0.3, 0.4, 1.0).normalize(),
            right: Vec3::X,
            color: Vec3::splat(if kind == LightKind::Directional { 0.9 } else { 9000.0 }),
            range: 0.0,
            falloff: 2.0,
            cos_outer: 0.5,
            cos_inner: 0.9,
            cast_shadow: true,
            softness,
            bias: 0.001,
            map_size: 256,
            size: [0.0; 3],
            ies: None,
            affects_diffuse: true,
            affects_specular: true,
            contact: 0.0,
        };
        let scene = |e: &ThreeEngine, lights: Vec<Light3>| Scene3 {
            cam: sr_3d::camera::resolve(&sr_3d::camera::CameraParams::default(), 128.0, 96.0),
            clip_fix: Mat4::IDENTITY,
            size: [128, 96],
            exposure: 0.83,
            dof: None,
            lens_k1: 0.0,
            draws: vec![
                draw(e.upload_mesh(&ball.vertices, &ball.indices), Vec3::new(56.0, 40.0, 0.0)),
                draw(e.upload_mesh(&wall.vertices, &wall.indices), Vec3::new(64.0, 48.0, 40.0)),
            ],
            lights,
            env: None,
            stars: Vec::new(),
            star_overlay: None,
            splats: Vec::new(),
            volumes: Vec::new(),
            encode_srgb: false,
            ao: None,
            ssr: false,
            path: None,
            geodesic: None,
            planet_shell: None,
        };
        // taps one texel apart (softness up to 1): four gathers filter the same 4 x 4 texels with exact weights
        for (kind, softness) in [(LightKind::Directional, 0.0), (LightKind::Spot, 1.0), (LightKind::Point, 0.6)] {
            let (sa, sb) = (scene(&gathered, vec![light(kind, softness)]), scene(&tapped, vec![light(kind, softness)]));
            let (a, b) = (gathered.render_now(&sa, None), tapped.render_now(&sb, None));
            let lit = b.iter().map(|p| p[0]).fold(0.0f32, f32::max);
            assert!(lit > 0.05, "{kind:?}: the wall is lit");
            let shadowed = b.iter().filter(|p| p[3] > 0.99 && p[0] < 0.25 * lit).count();
            assert!(shadowed > 20, "{kind:?}: the ball shadows the wall ({shadowed} pixels)");
            let diff = a.iter().zip(&b).flat_map(|(p, q)| (0..3).map(move |c| (p[c] - q[c]).abs())).fold(0.0, f32::max);
            assert!(diff <= 0.01 * lit, "{kind:?}: gathered and tapped filters differ by {diff} (lit {lit})");
        }
        // wider taps keep the nine filtered samples
        let soft = |e: &mut ThreeEngine| {
            let s = scene(e, vec![light(LightKind::Directional, 2.5)]);
            e.render_now(&s, None)
        };
        assert_eq!(soft(&mut gathered), soft(&mut tapped));
    }

    #[test]
    fn alpha_discard_specialization_matches_general_shader() {
        use super::*;
        let gpu =
            sr_testkit::require_gpu!(crate::gpu::test_gpu(), "alpha_discard_specialization_matches_general_shader");
        let mut engine =
            ThreeEngine::new_with(gpu.device.clone(), gpu.queue.clone(), gpu.gbuffer_depth, gpu.scalar_target);
        let sphere = sr_3d::prim::sphere(22.0, 24);
        let mesh = engine.upload_mesh(&sphere.vertices, &sphere.indices);
        let light = Light3 {
            kind: LightKind::Directional,
            pos: Vec3::new(20.0, 5.0, -80.0),
            dir: Vec3::new(0.3, 0.4, 1.0).normalize(),
            right: Vec3::X,
            color: Vec3::new(0.8, 0.6, 0.4),
            range: 0.0,
            falloff: 2.0,
            cos_outer: 0.0,
            cos_inner: 1.0,
            cast_shadow: false,
            softness: 0.0,
            bias: 0.001,
            map_size: 64,
            size: [0.0; 3],
            ies: None,
            affects_diffuse: true,
            affects_specular: true,
            contact: 0.0,
        };
        let mut ambient = light.clone();
        ambient.kind = LightKind::Ambient;
        ambient.color = Vec3::splat(0.25);
        let draw = Draw3 {
            mesh: MeshSrc::Cached(mesh),
            model: Mat4::from_translation(Vec3::new(48.0, 32.0, 0.0)),
            material: MaterialParams::default(),
            maps: Default::default(),
            opacity: 1.0,
            cast_shadow: false,
            receive_shadow: false,
            shadow_catcher: false,
        };
        let mut scene = Scene3 {
            cam: sr_3d::camera::resolve(&sr_3d::camera::CameraParams::default(), 96.0, 64.0),
            clip_fix: Mat4::IDENTITY,
            size: [96, 64],
            exposure: 0.83,
            dof: None,
            lens_k1: 0.0,
            draws: vec![draw],
            lights: vec![light, ambient],
            env: None,
            stars: Vec::new(),
            star_overlay: None,
            splats: Vec::new(),
            volumes: Vec::new(),
            encode_srgb: false,
            ao: None,
            ssr: false,
            path: None,
            geodesic: None,
            planet_shell: None,
        };
        let plane = sr_3d::prim::plane(100.0, 80.0, 1);
        scene.draws.push(Draw3 {
            mesh: MeshSrc::Cached(engine.upload_mesh(&plane.vertices, &plane.indices)),
            model: Mat4::from_translation(Vec3::new(48.0, 32.0, 28.0)),
            material: MaterialParams { base_color: [0.13, 0.63, 0.27, 1.0], double_sided: true, ..Default::default() },
            maps: Default::default(),
            opacity: 1.0,
            cast_shadow: false,
            receive_shadow: false,
            shadow_catcher: false,
        });
        let mask = engine.upload_rgba8(
            2,
            2,
            &[255, 255, 255, 0, 255, 128, 64, 255, 64, 128, 255, 255, 255, 255, 255, 0],
            false,
        );
        for (mode, prepass) in
            [AlphaMode::Opaque, AlphaMode::Mask, AlphaMode::Blend].into_iter().flat_map(|m| [(m, 0), (m, 1), (m, 2)])
        {
            // the prepass specializes as the opaque pass does: none, occlusion only, occlusion and reflections
            scene.ao = (prepass > 0).then_some([16.0, 1.0]);
            scene.ssr = prepass == 2;
            for alpha in [0.0, 0.49, 1.0] {
                for opacity in [0.4, 1.0] {
                    for mapped in [false, true] {
                        scene.draws[0].material = MaterialParams {
                            base_color: [0.73, 0.21, 1.5, alpha],
                            alpha_mode: mode,
                            roughness: 0.38,
                            metallic: 0.4,
                            double_sided: mapped,
                            ..Default::default()
                        };
                        scene.draws[0].maps[0] = mapped.then(|| mask.clone());
                        scene.draws[0].opacity = opacity;
                        engine.specialize_alpha_mask = true;
                        let actual = engine.render_now(&scene, None);
                        let stats = engine.stats;
                        engine.specialize_alpha_mask = false;
                        let expected = engine.render_now(&scene, None);
                        assert!(actual.iter().any(|p| p[3] > 0.01));
                        assert_eq!(
                            actual, expected,
                            "mode={mode:?}, prepass={prepass}, alpha={alpha}, opacity={opacity}, mapped={mapped}"
                        );
                        assert_eq!(warm(stats), warm(engine.stats));
                    }
                }
            }
        }
        assert!(engine.pipes.keys().any(|key| key.alpha_mask));
        assert!(engine.pipes.keys().any(|key| !key.alpha_mask), "non-masked materials must omit discard");
        assert!(engine.pre_pipes.keys().any(|key| key.alpha_mask));
        assert!(engine.pre_pipes.keys().any(|key| !key.alpha_mask), "the prepass omits discard as well");
        assert!(engine.pre_pipes.keys().any(|key| key.reflectance));
        assert!(engine.pre_pipes.keys().any(|key| !key.reflectance), "without reflections nothing reads it");
    }

    #[test]
    fn plain_material_matches_general_shader() {
        use super::*;
        let gpu = sr_testkit::require_gpu!(crate::gpu::test_gpu(), "plain_material_matches_general_shader");
        let mut engine =
            ThreeEngine::new_with(gpu.device.clone(), gpu.queue.clone(), gpu.gbuffer_depth, gpu.scalar_target);
        let mut rgba_reference = ThreeEngine::new_with(
            gpu.device.clone(),
            gpu.queue.clone(),
            wgpu::TextureFormat::Rgba32Float,
            gpu.scalar_target,
        );
        let sphere = sr_3d::prim::sphere(22.0, 24);
        let mesh = engine.upload_mesh(&sphere.vertices, &sphere.indices);
        let light = Light3 {
            kind: LightKind::Directional,
            pos: Vec3::new(20.0, 5.0, -80.0),
            dir: Vec3::new(0.3, 0.4, 1.0).normalize(),
            right: Vec3::X,
            color: Vec3::new(0.8, 0.6, 0.4),
            range: 0.0,
            falloff: 2.0,
            cos_outer: 0.0,
            cos_inner: 1.0,
            cast_shadow: false,
            softness: 0.0,
            bias: 0.001,
            map_size: 64,
            size: [0.0; 3],
            ies: None,
            affects_diffuse: true,
            affects_specular: true,
            contact: 0.0,
        };
        let mut ambient = light.clone();
        ambient.kind = LightKind::Ambient;
        ambient.color = Vec3::splat(0.25);
        let draw = Draw3 {
            mesh: MeshSrc::Cached(mesh),
            model: Mat4::from_translation(Vec3::new(48.0, 32.0, 0.0)),
            material: MaterialParams::default(),
            maps: Default::default(),
            opacity: 1.0,
            cast_shadow: false,
            receive_shadow: false,
            shadow_catcher: false,
        };
        let mut scene = Scene3 {
            cam: sr_3d::camera::resolve(&sr_3d::camera::CameraParams::default(), 96.0, 64.0),
            clip_fix: Mat4::IDENTITY,
            size: [96, 64],
            exposure: 0.83,
            dof: None,
            lens_k1: 0.0,
            draws: vec![draw],
            lights: vec![light, ambient],
            env: None,
            stars: Vec::new(),
            star_overlay: None,
            splats: Vec::new(),
            volumes: Vec::new(),
            encode_srgb: false,
            ao: None,
            ssr: false,
            path: None,
            geodesic: None,
            planet_shell: None,
        };
        for case in 0..24 {
            scene.draws[0].material = MaterialParams {
                base_color: [0.23, 0.71, 1.5, if case % 4 == 0 { 0.45 } else { 1.0 }],
                metallic: [0.0, 0.4, 1.0][case % 3],
                roughness: [0.03, 0.38, 0.95][case / 3 % 3],
                ior: if case % 2 == 0 { 1.5 } else { 2.3 },
                specular: if case % 3 == 0 { 0.0 } else { 0.75 },
                specular_color: [0.8, 0.3, 0.6],
                emissive: [0.05, 0.0, 0.01],
                unlit: case % 7 == 0,
                double_sided: case % 2 == 0,
                alpha_mode: if case % 4 == 0 { AlphaMode::Blend } else { AlphaMode::Opaque },
                ..Default::default()
            };
            scene.encode_srgb = case % 2 == 1;
            // and through the prepass: occlusion on every other case, reflections on every third
            scene.ao = (case % 2 == 0).then_some([16.0, 1.0]);
            scene.ssr = case % 3 == 0;
            assert!(plain_material(&scene.draws[0]));
            engine.specialize_plain = true;
            engine.specialize_global_lights = true;
            let actual = engine.render_now(&scene, None);
            engine.specialize_global_lights = false;
            assert_eq!(actual, engine.render_now(&scene, None), "global lighting, material case {case}");
            engine.specialize_plain = false;
            let expected = engine.render_now(&scene, None);
            assert!(actual.iter().any(|p| p[3] > 0.01));
            assert_eq!(actual, expected, "material case {case}");
        }
        assert!(engine.pipes.keys().any(|key| key.plain));
        assert!(engine.pipes.keys().any(|key| !key.plain));
        assert!(engine.pre_pipes.keys().any(|key| key.plain));
        assert!(engine.pre_pipes.keys().any(|key| !key.plain));
        scene.ao = None;
        scene.ssr = false;
        // Exercise both G-buffer channels and the paired depth/CoC target,
        // including their interactions with transparent refraction and MSAA edges.
        let plane = sr_3d::prim::plane(100.0, 80.0, 1);
        scene.draws.push(Draw3 {
            mesh: MeshSrc::Cached(engine.upload_mesh(&plane.vertices, &plane.indices)),
            model: Mat4::from_translation(Vec3::new(48.0, 32.0, 28.0)),
            material: MaterialParams {
                base_color: [0.13, 0.63, 0.27, 1.0],
                double_sided: true,
                roughness: 0.2,
                metallic: 0.7,
                ..Default::default()
            },
            maps: Default::default(),
            opacity: 1.0,
            cast_shadow: false,
            receive_shadow: false,
            shadow_catcher: false,
        });
        engine.specialize_plain = true;
        for feature in 0..32 {
            scene.ao = (feature & 1 != 0).then_some([16.0, 1.0]);
            scene.ssr = feature & 2 != 0;
            scene.lights[0].contact = if feature & 4 != 0 { 32.0 } else { 0.0 };
            scene.dof = (feature & 8 != 0).then_some(Dof { coc_scale: 24000.0, focus: 100.0, max_coc: 9.1, blades: 7 });
            scene.draws[0].material = MaterialParams {
                base_color: [0.73, 0.21, 1.5, 1.0],
                roughness: 0.15,
                metallic: 0.4,
                transmission: if feature & 16 != 0 { 0.6 } else { 0.0 },
                ..Default::default()
            };
            let actual = engine.render_now(&scene, None);
            assert!(actual.iter().any(|p| p[0] > 0.01 && p[3] > 0.01));
            let rgba_render = rgba_reference.render_now(&scene, None);
            assert_same_render(&gpu.info, &actual, &rgba_render, &format!("depth format: feature bits {feature}"));
        }
        scene.draws[0].material = MaterialParams::default();
        assert!(plain_material(&scene.draws[0]));
        // Exact reference uses the original tiled list and local-light branches.
        // Include every supported small-light order, the tile cap, local-light
        // fallback and shadow paths. Both opaque and blended pipelines are checked.
        let template = scene.lights[0].clone();
        let scenarios = [(5usize, false, None), (63, false, None), (64, false, None), (3, true, None)]
            .into_iter()
            .chain((0..=4).flat_map(|count| (0..(1u32 << count)).map(move |kinds| (count, false, Some(kinds)))));
        for (count, mixed, kinds) in scenarios {
            scene.lights = (0..count)
                .map(|k| {
                    let mut light = template.clone();
                    light.kind = if mixed && k == 1 {
                        LightKind::Point
                    } else if kinds.map_or(k % 3 == 0, |mask| mask & (1 << k) == 0) {
                        LightKind::Ambient
                    } else {
                        LightKind::Directional
                    };
                    light.color = Vec3::new(0.03 * (k % 5 + 1) as f32, 0.07, 0.11);
                    light.pos = Vec3::new(30.0, 15.0, -50.0);
                    light.range = if mixed { 300.0 } else { 0.0 };
                    light.cast_shadow = k == 1;
                    light.contact = if k == 2 { 12.0 } else { 0.0 };
                    light
                })
                .collect();
            scene.draws[0].cast_shadow = true;
            scene.draws[0].receive_shadow = true;
            for transparent in [false, true] {
                scene.draws[0].material = MaterialParams {
                    base_color: [0.23, 0.71, 1.5, if transparent { 0.45 } else { 1.0 }],
                    roughness: 0.38,
                    metallic: 0.4,
                    alpha_mode: if transparent { AlphaMode::Blend } else { AlphaMode::Opaque },
                    ..Default::default()
                };
                engine.specialize_plain = true;
                engine.specialize_global_lights = true;
                let actual = engine.render_now(&scene, None);
                let actual_stats = engine.stats;
                engine.specialize_global_lights = false;
                let expected = engine.render_now(&scene, None);
                assert_same_render(
                    &gpu.info,
                    &actual,
                    &expected,
                    &format!("global count={count}, kinds={kinds:?}, mixed={mixed}, transparent={transparent}"),
                );
                assert_eq!(warm(actual_stats), warm(engine.stats), "lighting statistics and overflow stay unchanged");
                assert_eq!(actual_stats.tile_overflow, count > MAX_PER_TILE);
            }
        }
        assert!(engine.pipes.keys().any(|key| key.global_lights));
        assert!(engine.pipes.keys().any(|key| !key.global_lights));
        let signatures: std::collections::HashSet<_> = engine
            .pipes
            .keys()
            .filter(|key| key.global_lights && key.light_signature != u32::MAX)
            .map(|key| key.light_signature)
            .collect();
        assert_eq!(signatures.len(), 31, "all light orders through four lights must activate specialization");
        scene.draws[0].material = MaterialParams::default();
        let m = &mut scene.draws[0].material;
        m.clearcoat = 0.5;
        assert!(!plain_material(&scene.draws[0]));
    }

    /// Lights culled from tiles render as every light evaluated everywhere: what a tile leaves out contributes
    /// nothing. Point and spot lights of short range in different corners, with and without shadows.
    #[test]
    fn culled_lights_render_like_every_light_everywhere() {
        use super::*;
        let gpu = sr_testkit::require_gpu!(crate::gpu::test_gpu(), "culled_lights_render_like_every_light_everywhere");
        let mut engine =
            ThreeEngine::new_with(gpu.device.clone(), gpu.queue.clone(), gpu.gbuffer_depth, gpu.scalar_target);
        let plane = sr_3d::prim::plane(400.0, 300.0, 4);
        let floor = engine.upload_mesh(&plane.vertices, &plane.indices);
        let sphere = sr_3d::prim::sphere(10.0, 16);
        let ball = engine.upload_mesh(&sphere.vertices, &sphere.indices);
        let draw = |mesh: &Arc<MeshGpu>, at: Vec3| Draw3 {
            mesh: MeshSrc::Cached(mesh.clone()),
            model: Mat4::from_translation(at),
            material: MaterialParams { base_color: [0.8, 0.8, 0.8, 1.0], roughness: 0.5, ..Default::default() },
            maps: Default::default(),
            opacity: 1.0,
            cast_shadow: true,
            receive_shadow: true,
            shadow_catcher: false,
        };
        let light = |kind, pos: Vec3, range: f32, shadow: bool| Light3 {
            kind,
            pos,
            dir: Vec3::Z,
            right: Vec3::X,
            color: Vec3::new(1.0, 0.8, 0.6) * 30.0,
            range,
            falloff: 2.0,
            cos_outer: 0.5,
            cos_inner: 0.9,
            cast_shadow: shadow,
            softness: 0.0,
            bias: 0.001,
            map_size: 64,
            size: [0.0; 3],
            ies: None,
            affects_diffuse: true,
            affects_specular: true,
            contact: 0.0,
        };
        let mut scene = Scene3 {
            cam: sr_3d::camera::resolve(&sr_3d::camera::CameraParams::default(), 160.0, 96.0),
            clip_fix: Mat4::IDENTITY,
            size: [160, 96],
            exposure: 1.0,
            dof: None,
            lens_k1: 0.0,
            draws: vec![draw(&floor, Vec3::new(80.0, 48.0, 10.0)), draw(&ball, Vec3::new(30.0, 20.0, 0.0))],
            lights: Vec::new(),
            env: None,
            stars: Vec::new(),
            star_overlay: None,
            splats: Vec::new(),
            volumes: Vec::new(),
            encode_srgb: false,
            ao: None,
            ssr: false,
            path: None,
            geodesic: None,
            planet_shell: None,
        };
        let (point, spot) = (LightKind::Point, LightKind::Spot);
        for (case, lights) in [
            vec![light(point, Vec3::new(25.0, 15.0, -15.0), 40.0, false)],
            vec![
                light(point, Vec3::new(25.0, 15.0, -15.0), 40.0, true),
                light(spot, Vec3::new(130.0, 75.0, -20.0), 50.0, false),
            ],
            vec![
                light(LightKind::Ambient, Vec3::ZERO, 0.0, false),
                light(point, Vec3::new(140.0, 20.0, -10.0), 35.0, false),
                light(point, Vec3::new(20.0, 80.0, -10.0), 35.0, true),
                light(spot, Vec3::new(80.0, 48.0, -30.0), 60.0, false),
            ],
        ]
        .into_iter()
        .enumerate()
        {
            scene.lights = lights;
            engine.unroll_every_light = false;
            let tiled = engine.render_now(&scene, None);
            assert!(
                engine.pipes.keys().any(|k| k.light_signature == u32::MAX && !k.global_lights),
                "case {case} takes the tiled loop"
            );
            engine.unroll_every_light = true;
            let everywhere = engine.render_now(&scene, None);
            assert!(tiled.iter().any(|p| p[0] > 0.05 && p[3] > 0.01), "case {case} is lit");
            assert_same_render(&gpu.info, &tiled, &everywhere, &format!("culled lights case {case}"));
        }
    }

    /// Up to four lights that reach every tile are unrolled by kind, local ones too; a light culled from some tile
    /// keeps the tiled loop. Both render the frame the tiled loop renders.
    #[test]
    fn local_lights_reaching_every_tile_unroll_without_changing_the_frame() {
        use super::*;
        let gpu = sr_testkit::require_gpu!(crate::gpu::test_gpu(), "local_lights_reaching_every_tile_unroll");
        let mut engine =
            ThreeEngine::new_with(gpu.device.clone(), gpu.queue.clone(), gpu.gbuffer_depth, gpu.scalar_target);
        let sphere = sr_3d::prim::sphere(22.0, 24);
        let plane = sr_3d::prim::plane(160.0, 120.0, 1);
        let draw = |mesh, at: Vec3, base_color| Draw3 {
            mesh: MeshSrc::Cached(mesh),
            model: Mat4::from_translation(at),
            material: MaterialParams { base_color, roughness: 0.4, metallic: 0.3, ..Default::default() },
            maps: Default::default(),
            opacity: 1.0,
            cast_shadow: true,
            receive_shadow: true,
            shadow_catcher: false,
        };
        let ball = engine.upload_mesh(&sphere.vertices, &sphere.indices);
        let floor = engine.upload_mesh(&plane.vertices, &plane.indices);
        let light = |kind, pos: Vec3, range: f32, shadow: bool, contact: f32| Light3 {
            kind,
            pos,
            dir: (Vec3::new(48.0, 32.0, 0.0) - pos).normalize(),
            right: Vec3::X,
            color: Vec3::new(0.9, 0.7, 0.5) * if kind == LightKind::Ambient { 0.2 } else { 40.0 },
            range,
            falloff: 2.0,
            cos_outer: 0.8,
            cos_inner: 0.95,
            cast_shadow: shadow,
            softness: 0.0,
            bias: 0.001,
            map_size: 64,
            size: if matches!(kind, LightKind::Rect | LightKind::Disk | LightKind::Sphere) {
                [12.0, 8.0, 6.0]
            } else {
                [0.0; 3]
            },
            ies: None,
            affects_diffuse: true,
            affects_specular: true,
            contact,
        };
        let mut scene = Scene3 {
            cam: sr_3d::camera::resolve(&sr_3d::camera::CameraParams::default(), 96.0, 64.0),
            clip_fix: Mat4::IDENTITY,
            size: [96, 64],
            exposure: 0.83,
            dof: None,
            lens_k1: 0.0,
            draws: vec![
                draw(ball, Vec3::new(48.0, 32.0, 0.0), [0.8, 0.4, 0.3, 1.0]),
                draw(floor, Vec3::new(48.0, 32.0, 30.0), [0.5, 0.6, 0.7, 1.0]),
            ],
            lights: Vec::new(),
            env: None,
            stars: Vec::new(),
            star_overlay: None,
            splats: Vec::new(),
            volumes: Vec::new(),
            encode_srgb: false,
            ao: None,
            ssr: false,
            path: None,
            geodesic: None,
            planet_shell: None,
        };
        let above = Vec3::new(30.0, 10.0, -60.0);
        let (amb, dir, point, spot) = (LightKind::Ambient, LightKind::Directional, LightKind::Point, LightKind::Spot);
        let unrolled = [
            vec![light(point, above, 0.0, false, 0.0)],
            vec![
                light(amb, above, 0.0, false, 0.0),
                light(spot, above, 4000.0, true, 0.0),
                light(point, above, 3000.0, false, 0.0),
            ],
            vec![light(spot, above, 0.0, false, 8.0), light(dir, above, 0.0, true, 0.0)],
            vec![
                light(LightKind::Rect, above, 0.0, false, 0.0),
                light(LightKind::Disk, above, 500.0, false, 0.0),
                light(LightKind::Sphere, above, 0.0, true, 0.0),
                light(amb, above, 0.0, false, 0.0),
            ],
        ];
        // a short-range light lights a corner: other tiles leave it out
        let culled =
            vec![light(amb, above, 0.0, false, 0.0), light(point, Vec3::new(4.0, 4.0, -10.0), 20.0, false, 0.0)];
        let local_signatures = |e: &ThreeEngine| {
            e.pipes
                .keys()
                .filter(|k| !k.global_lights && k.light_signature != u32::MAX)
                .map(|k| k.light_signature)
                .collect::<std::collections::HashSet<_>>()
        };
        for (case, lights) in unrolled.iter().chain([&culled]).enumerate() {
            scene.lights = lights.clone();
            let before = local_signatures(&engine).len();
            engine.specialize_global_lights = true;
            let actual = engine.render_now(&scene, None);
            let actual_stats = engine.stats;
            let added = local_signatures(&engine).len() - before;
            engine.specialize_global_lights = false;
            let expected = engine.render_now(&scene, None);
            assert!(actual.iter().any(|p| p[0] > 0.01 && p[3] > 0.01), "case {case} draws something");
            assert_same_render(&gpu.info, &actual, &expected, &format!("lights case {case}"));
            assert_eq!(warm(actual_stats), warm(engine.stats), "case {case}: statistics unchanged");
            assert_eq!(
                added,
                usize::from(case < unrolled.len()),
                "case {case}: unrolled only when every tile holds every light"
            );
        }
    }

    /// A shadow map whose views, casters and their placement are unchanged is kept from the previous render
    /// instead of being drawn again; any change to them, a deformed caster or a displaced one draws it anew. Every
    /// render matches one drawn without the cache.
    #[test]
    fn unchanged_shadow_maps_are_kept_without_changing_the_frame() {
        use super::*;
        let gpu = sr_testkit::require_gpu!(crate::gpu::test_gpu(), "unchanged_shadow_maps_are_kept");
        let mut engine =
            ThreeEngine::new_with(gpu.device.clone(), gpu.queue.clone(), gpu.gbuffer_depth, gpu.scalar_target);
        let sphere = sr_3d::prim::sphere(18.0, 16);
        let cube = sr_3d::prim::cuboid(30.0, 30.0, 30.0);
        let plane = sr_3d::prim::plane(160.0, 120.0, 1);
        let ball = engine.upload_mesh(&sphere.vertices, &sphere.indices);
        let block = engine.upload_mesh(&cube.vertices, &cube.indices);
        let floor = engine.upload_mesh(&plane.vertices, &plane.indices);
        let draw = |mesh: &Arc<MeshGpu>, at: Vec3| Draw3 {
            mesh: MeshSrc::Cached(mesh.clone()),
            model: Mat4::from_translation(at),
            material: MaterialParams { base_color: [0.7, 0.6, 0.5, 1.0], roughness: 0.5, ..Default::default() },
            maps: Default::default(),
            opacity: 1.0,
            cast_shadow: true,
            receive_shadow: true,
            shadow_catcher: false,
        };
        let light = |kind, pos: Vec3| Light3 {
            kind,
            pos,
            dir: (Vec3::new(48.0, 32.0, 20.0) - pos).normalize(),
            right: Vec3::X,
            color: Vec3::splat(60.0),
            range: 4000.0,
            falloff: 2.0,
            cos_outer: 0.7,
            cos_inner: 0.9,
            cast_shadow: true,
            softness: 0.0,
            bias: 0.001,
            map_size: 128,
            size: [0.0; 3],
            ies: None,
            affects_diffuse: true,
            affects_specular: true,
            contact: 0.0,
        };
        let mut scene = Scene3 {
            cam: sr_3d::camera::resolve(&sr_3d::camera::CameraParams::default(), 96.0, 64.0),
            clip_fix: Mat4::IDENTITY,
            size: [96, 64],
            exposure: 0.83,
            dof: None,
            lens_k1: 0.0,
            draws: vec![draw(&ball, Vec3::new(48.0, 32.0, 0.0)), draw(&floor, Vec3::new(48.0, 32.0, 30.0))],
            lights: vec![
                light(LightKind::Spot, Vec3::new(20.0, 0.0, -80.0)),
                light(LightKind::Point, Vec3::new(70.0, 10.0, -60.0)),
            ],
            env: None,
            stars: Vec::new(),
            star_overlay: None,
            splats: Vec::new(),
            volumes: Vec::new(),
            encode_srgb: false,
            ao: None,
            ssr: false,
            path: None,
            geodesic: None,
            planet_shell: None,
        };
        let bump = engine.upload_rgba8(2, 2, &[200; 16], false);
        // one spot view and six cube faces
        let views = 7;
        type Step = Box<dyn Fn(&mut Scene3)>;
        let steps: Vec<(&str, Step, usize)> = vec![
            ("cold", Box::new(|_| {}), views),
            ("unchanged", Box::new(|_| {}), 0),
            (
                "camera moved",
                Box::new(|s| {
                    s.cam = sr_3d::camera::resolve(
                        &sr_3d::camera::CameraParams { offset: Vec3::new(6.0, 0.0, 0.0), ..Default::default() },
                        96.0,
                        64.0,
                    )
                }),
                0,
            ),
            (
                "caster moved",
                Box::new(|s| s.draws[0].model = Mat4::from_translation(Vec3::new(44.0, 30.0, 0.0))),
                views,
            ),
            ("unchanged again", Box::new(|_| {}), 0),
            ("light moved", Box::new(|s| s.lights[0].pos.x += 5.0), views),
            ("mesh swapped", Box::new(move |s| s.draws[0].mesh = MeshSrc::Cached(block.clone())), views),
            ("caster added", Box::new(move |s| s.draws.push(draw(&ball, Vec3::new(70.0, 40.0, 10.0)))), views),
            ("map size", Box::new(|s| s.lights.iter_mut().for_each(|l| l.map_size = 64)), views),
            (
                "displaced",
                Box::new(move |s| {
                    s.draws[0].maps[5] = Some(bump.clone());
                    s.draws[0].material.displacement_scale = 2.0
                }),
                views,
            ),
            ("still displaced", Box::new(|_| {}), views),
            (
                "deformed",
                Box::new(|s| {
                    s.draws[0].maps[5] = None;
                    let (MeshSrc::Cached(m) | MeshSrc::Deformed(_, m)) = &s.draws[0].mesh;
                    let m = m.clone();
                    s.draws[0].mesh = MeshSrc::Deformed(m.cpu.0.clone(), m)
                }),
                views,
            ),
            ("still deformed", Box::new(|_| {}), views),
            (
                "cached again",
                Box::new(|s| {
                    let (MeshSrc::Cached(m) | MeshSrc::Deformed(_, m)) = &s.draws[0].mesh;
                    let m = m.clone();
                    s.draws[0].mesh = MeshSrc::Cached(m)
                }),
                0,
            ),
            ("moved after", Box::new(|s| s.draws[0].model = Mat4::from_translation(Vec3::new(50.0, 34.0, 0.0))), views),
            ("unchanged after", Box::new(|_| {}), 0),
        ];
        // "cached again" is the scene of "map size", whose array is still kept: the displaced and deformed
        // renders keep none
        for (what, step, drawn) in &steps {
            step(&mut scene);
            engine.keep_shadow_maps = true;
            let before = engine.shadow_views_drawn;
            let actual = engine.render_now(&scene, None);
            assert_eq!(engine.shadow_views_drawn - before, *drawn, "{what}: shadow views drawn");
            engine.keep_shadow_maps = false;
            let expected = engine.render_now(&scene, None);
            assert!(actual.iter().any(|p| p[0] > 0.01 && p[3] > 0.01), "{what} draws something");
            assert_same_render(&gpu.info, &actual, &expected, what);
        }
    }

    /// The occlusion passes packed into one (occlusion, depth) target, and a one-channel result, render the frame
    /// the four-channel passes reading depth apart render, within a half-float step: the packed blur averages the
    /// occlusion before it is rounded to f16. At full size and at the reduced size of a software adapter, with
    /// contact shadows and reflections beside them.
    #[test]
    fn packed_occlusion_matches_the_separate_targets() {
        use super::*;
        let gpu = sr_testkit::require_gpu!(crate::gpu::test_gpu(), "packed_occlusion_matches_the_separate_targets");
        let mut engine =
            ThreeEngine::new_with(gpu.device.clone(), gpu.queue.clone(), gpu.gbuffer_depth, gpu.scalar_target);
        let sphere = sr_3d::prim::sphere(16.0, 20);
        let cube = sr_3d::prim::cuboid(24.0, 24.0, 24.0);
        let plane = sr_3d::prim::plane(200.0, 160.0, 1);
        let ball = engine.upload_mesh(&sphere.vertices, &sphere.indices);
        let block = engine.upload_mesh(&cube.vertices, &cube.indices);
        let floor = engine.upload_mesh(&plane.vertices, &plane.indices);
        let draw = |mesh: &Arc<MeshGpu>, model: Mat4| Draw3 {
            mesh: MeshSrc::Cached(mesh.clone()),
            model,
            material: MaterialParams { base_color: [0.8, 0.75, 0.7, 1.0], roughness: 0.6, ..Default::default() },
            maps: Default::default(),
            opacity: 1.0,
            cast_shadow: false,
            receive_shadow: false,
            shadow_catcher: false,
        };
        let light = |kind| Light3 {
            kind,
            pos: Vec3::new(30.0, 0.0, -80.0),
            dir: Vec3::new(0.2, 0.5, 1.0).normalize(),
            right: Vec3::X,
            color: Vec3::splat(if kind == LightKind::Ambient { 0.6 } else { 1.5 }),
            range: 0.0,
            falloff: 2.0,
            cos_outer: 0.0,
            cos_inner: 1.0,
            cast_shadow: false,
            softness: 0.0,
            bias: 0.001,
            map_size: 64,
            size: [0.0; 3],
            ies: None,
            affects_diffuse: true,
            affects_specular: true,
            contact: 0.0,
        };
        let mut scene = Scene3 {
            cam: sr_3d::camera::resolve(&sr_3d::camera::CameraParams::default(), 120.0, 80.0),
            clip_fix: Mat4::IDENTITY,
            size: [120, 80],
            exposure: 1.0,
            dof: None,
            lens_k1: 0.0,
            draws: vec![
                draw(&floor, Mat4::from_translation(Vec3::new(60.0, 40.0, 20.0))),
                draw(&ball, Mat4::from_translation(Vec3::new(50.0, 40.0, 4.0))),
                draw(&block, Mat4::from_translation(Vec3::new(75.0, 45.0, 6.0)) * Mat4::from_rotation_y(0.6)),
            ],
            lights: vec![light(LightKind::Ambient), light(LightKind::Directional)],
            env: None,
            stars: Vec::new(),
            star_overlay: None,
            splats: Vec::new(),
            volumes: Vec::new(),
            encode_srgb: false,
            ao: None,
            ssr: false,
            path: None,
            geodesic: None,
            planet_shell: None,
        };
        for case in 0..8 {
            scene.ao = Some([[6.0, 16.0, 40.0][case % 3], [0.5, 1.0, 2.0][case % 3]]);
            engine.software_adapter = case & 1 != 0;
            scene.lights[1].contact = if case & 2 != 0 { 12.0 } else { 0.0 };
            scene.ssr = case & 4 != 0;
            engine.pack_ao = true;
            let packed = engine.render_now(&scene, None);
            let packed_size = engine.stats.ao_size;
            engine.pack_ao = false;
            let separate = engine.render_now(&scene, None);
            assert_eq!(packed_size, engine.stats.ao_size, "case {case}");
            // the blur reads the occlusion at the depth target's precision, not rounded to f16 first
            let steps = half_steps(&packed, &separate);
            assert!(steps <= 1, "occlusion case {case}: {steps} half-float steps apart");
            let ao = scene.ao.take();
            let open = engine.render_now(&scene, None);
            scene.ao = ao;
            assert!(half_steps(&packed, &open) > 16, "case {case}: the occlusion darkens the frame");
        }
        engine.software_adapter = false;
    }

    #[test]
    fn dof_matches_original_aperture_shader() {
        use super::*;
        let gpu = sr_testkit::require_gpu!(crate::gpu::test_gpu(), "dof_matches_original_aperture_shader");
        let mut engine =
            ThreeEngine::new_with(gpu.device.clone(), gpu.queue.clone(), gpu.gbuffer_depth, gpu.scalar_target);
        let mut rgba_reference = ThreeEngine::new_with(
            gpu.device.clone(),
            gpu.queue.clone(),
            wgpu::TextureFormat::Rgba32Float,
            gpu.scalar_target,
        );
        // Compare the conversion with the original WGSL cast on the GPU, including
        // adjacent float values at powers of two, nonfinite values, and both axes
        // of the large-dimension fallback. Pixel coordinates select runtime inputs.
        let mut bits = vec![0u32, 0x80000000, 0x7f800000, 0xff800000, 0x7fc00000, 0xffc00000, 0x7f7fffff, 0xff7fffff];
        for exponent in -24..=31 {
            let power = 2.0f32.powi(exponent).to_bits();
            for value in [power - 1, power, power + 1] {
                bits.extend([value, value ^ 0x80000000]);
            }
        }
        let bit_literals = bits.iter().map(|b| format!("0x{b:08x}u")).collect::<Vec<_>>().join(",");
        let conversion_probe = format!(
            r#"
const CAST_BITS: array<u32, {count}> = array<u32, {count}>({bit_literals});
const CAST_DIMS: array<f32, 11> = array<f32, 11>(1.0, 2.0, 97.0, 8192.0, 16384.0, 8388607.0, 8388608.0, 8388609.0, 16777216.0, 2147483648.0, 4294967296.0);
@fragment
fn fs_conversion_probe(i: PostOut) -> @location(0) vec4<f32> {{
    let pixel = u32(i.pos.y) * 97u + u32(i.pos.x);
    let index = pixel % ({count}u * 11u);
    let value = bitcast<f32>(CAST_BITS[index % {count}u]);
    let dim = CAST_DIMS[index / {count}u];
    let dims = select(vec2(dim, 97.0), vec2(97.0, dim), pixel >= {count}u * 11u);
    let position = vec2(value, -value);
    let expected = vec2<i32>(clamp(position, vec2(0.0), dims - 1.0));
    let actual = clamped_texel(position, dims);
    return vec4(select(0.0, 1.0, all(actual == expected)));
}}
"#,
            count = bits.len(),
        );
        let shader = gpu.device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("original-dof-oracle"),
            source: wgpu::ShaderSource::Wgsl(
                format!(
                    "{}\n{}\n{conversion_probe}",
                    post_src(),
                    include_str!("../tests/fixtures/three_dof_reference.wgsl")
                )
                .into(),
            ),
        });
        let layout = gpu.device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: None,
            bind_group_layouts: &[Some(&engine.bgl_post)],
            immediate_size: 0,
        });
        let dof_pipeline = |entry: &str| {
            let _creation = crate::gpu::creation_lock();
            gpu.device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
                label: Some("original-dof-oracle"),
                layout: Some(&layout),
                vertex: wgpu::VertexState {
                    module: &shader,
                    entry_point: Some("vs_post"),
                    compilation_options: Default::default(),
                    buffers: &[],
                },
                primitive: Default::default(),
                depth_stencil: None,
                multisample: Default::default(),
                fragment: Some(wgpu::FragmentState {
                    module: &shader,
                    entry_point: Some(entry),
                    compilation_options: Default::default(),
                    targets: &[Some(FORMAT.into())],
                }),
                multiview_mask: None,
                cache: None,
            })
        };
        let mut reference = dof_pipeline("fs_dof_reference");
        let mut classification = dof_pipeline("fs_uniform_coc_classification");
        let mut conversion = dof_pipeline("fs_conversion_probe");
        let plane = sr_3d::prim::plane(25.0, 19.0, 1);
        let mesh = engine.upload_mesh(&plane.vertices, &plane.indices);
        let draws = [
            ([15.0, 18.0, -24.0], [0.9, 0.05, 0.2, 1.0]),
            ([49.0, 28.0, 40.0], [0.07, 0.83, 0.21, 1.0]),
            ([78.0, 42.0, 10.0], [0.04, 0.13, 1.7, 0.65]),
        ]
        .into_iter()
        .map(|(position, color)| Draw3 {
            mesh: MeshSrc::Cached(mesh.clone()),
            model: Mat4::from_translation(Vec3::from_array(position)),
            material: MaterialParams {
                base_color: color,
                unlit: true,
                double_sided: true,
                alpha_mode: if color[3] < 1.0 { AlphaMode::Blend } else { AlphaMode::Opaque },
                ..Default::default()
            },
            maps: Default::default(),
            opacity: 1.0,
            cast_shadow: false,
            receive_shadow: false,
            shadow_catcher: false,
        })
        .collect();
        let mut scene = Scene3 {
            cam: sr_3d::camera::resolve(&sr_3d::camera::CameraParams::default(), 97.0, 61.0),
            clip_fix: Mat4::IDENTITY,
            size: [97, 61],
            exposure: 0.73,
            dof: None,
            lens_k1: 0.0,
            draws,
            lights: Vec::new(),
            env: None,
            stars: Vec::new(),
            star_overlay: None,
            splats: Vec::new(),
            volumes: Vec::new(),
            encode_srgb: false,
            ao: None,
            ssr: false,
            path: None,
            geodesic: None,
            planet_shell: None,
        };
        scene.size = [97, 79];
        assert!(scene.size[0] as usize * scene.size[1] as usize >= bits.len() * 11 * 2);
        scene.dof = Some(Dof { coc_scale: 24000.0, focus: 100.0, max_coc: 9.1, blades: 7 });
        std::mem::swap(&mut engine.dof_pipe, &mut conversion);
        let mask = engine.render_now(&scene, None);
        std::mem::swap(&mut engine.dof_pipe, &mut conversion);
        for (pixel, color) in mask.iter().enumerate() {
            assert_eq!(*color, [1.0; 4], "clamped texture-coordinate conversion at probe pixel {pixel}");
        }
        scene.size = [97, 61];
        // Cross ring-count thresholds, circular and polygonal apertures, transparent
        // edges, HDR colour, lens distortion and encoded/linear working spaces.
        for blades in [0, 3, 7, 11] {
            for (case, max_coc) in [0.49, 0.51, 3.1, 6.1, 9.1, 64.0].into_iter().enumerate() {
                scene.dof = Some(Dof { coc_scale: 24000.0, focus: 100.0, max_coc, blades });
                scene.encode_srgb = case % 2 == 0;
                scene.lens_k1 = if case % 3 == 0 { 0.035 } else { 0.0 };
                let actual = engine.render_now(&scene, None);
                let rgba_render = rgba_reference.render_now(&scene, None);
                let what = format!("depth format: blades={blades}, max_coc={max_coc}");
                assert_same_render(&gpu.info, &actual, &rgba_render, &what);
                std::mem::swap(&mut engine.dof_pipe, &mut reference);
                let expected = engine.render_now(&scene, None);
                std::mem::swap(&mut engine.dof_pipe, &mut reference);
                assert!(actual.iter().any(|p| p[3] > 0.01), "the oracle must render visible geometry");
                assert_same_render(&gpu.info, &actual, &expected, &format!("blades={blades}, max_coc={max_coc}"));
            }
        }

        // A full-screen constant-depth surface with varying HDR vertex colours
        // must activate the shortcut without making a wrong kernel look correct.
        let mut plane = sr_3d::prim::plane(400.0, 400.0, 64);
        for v in &mut plane.vertices {
            // A symmetric blur can preserve a linear ramp despite wrong taps.
            // Small alternating cells and asymmetric channel periods avoid that blind spot.
            let x = ((v.pos[0] + 200.0) / 6.25).round() as u32;
            let y = ((v.pos[1] + 200.0) / 6.25).round() as u32;
            v.color = [
                if (x + y).is_multiple_of(2) { 1.7 } else { 0.05 },
                if x.is_multiple_of(3) { 0.13 } else { 0.91 },
                if y.is_multiple_of(3) { 0.2 } else { 1.1 },
                1.0,
            ];
        }
        scene.draws = vec![Draw3 {
            mesh: MeshSrc::Cached(engine.upload_mesh(&plane.vertices, &plane.indices)),
            model: Mat4::from_translation(Vec3::new(48.5, 30.5, 0.0)),
            material: MaterialParams { unlit: true, double_sided: true, ..Default::default() },
            maps: Default::default(),
            opacity: 1.0,
            cast_shadow: false,
            receive_shadow: false,
            shadow_catcher: false,
        }];
        scene.dof = None;
        let pattern = engine.render_now(&scene, None);
        assert!(pattern.iter().any(|p| (p[0] - pattern[0][0]).abs() > 0.1), "nonlinear colour oracle is visible");
        let mut radii = vec![0.49, 0.51, 3.1, 6.1, 9.1, 64.0];
        // Neighbors of powers of two stress rounding in smoothstep's +/-1 edges.
        for radius in [1.0f32, 2.0, 4.0, 8.0, 16.0, 32.0, 64.0] {
            radii.extend([f32::from_bits(radius.to_bits() - 1), radius, f32::from_bits(radius.to_bits() + 1)]);
        }
        for blades in [0, 3, 7, 11] {
            for (case, max_coc) in radii.iter().copied().enumerate() {
                scene.dof = Some(Dof { coc_scale: 48000.0, focus: 100.0, max_coc, blades });
                scene.encode_srgb = case % 2 == 0;
                scene.lens_k1 = if case % 3 == 0 { 0.035 } else { 0.0 };
                let actual = engine.render_now(&scene, None);
                let rgba_render = rgba_reference.render_now(&scene, None);
                let what = format!("depth format: blades={blades}, max_coc={max_coc}");
                assert_same_render(&gpu.info, &actual, &rgba_render, &what);
                std::mem::swap(&mut engine.dof_pipe, &mut reference);
                let expected = engine.render_now(&scene, None);
                std::mem::swap(&mut engine.dof_pipe, &mut reference);
                assert!(actual.iter().all(|p| p[3] > 0.99), "whole frame has geometry");
                assert_same_render(
                    &gpu.info,
                    &actual,
                    &expected,
                    &format!("uniform CoC: blades={blades}, max_coc={max_coc}"),
                );
            }
        }
        if gpu.scalar_target == wgpu::TextureFormat::R32Float
            && matches!(gpu.gbuffer_depth, wgpu::TextureFormat::Rg32Float | wgpu::TextureFormat::Rgba32Float)
        {
            std::mem::swap(&mut engine.dof_pipe, &mut classification);
            let mask = engine.render_now(&scene, None);
            std::mem::swap(&mut engine.dof_pipe, &mut classification);
            assert!(mask.iter().all(|p| p[0] > 0.99), "the uniform-CoC shortcut must be exercised");
            // A larger radius in the conservative border invalidates the proof,
            // even if it lies beyond the original maximum's tile neighborhood.
            scene.dof = Some(Dof { coc_scale: 24000.0, focus: 100.0, max_coc: 64.0, blades: 7 });
            scene.encode_srgb = false;
            scene.lens_k1 = 0.0;
            let edge = sr_3d::prim::plane(12.0, 200.0, 1);
            scene.draws.push(Draw3 {
                mesh: MeshSrc::Cached(engine.upload_mesh(&edge.vertices, &edge.indices)),
                model: Mat4::from_translation(Vec3::new(78.0, 30.5, -24.0)),
                material: MaterialParams {
                    base_color: [0.1, 0.9, 0.3, 1.0],
                    unlit: true,
                    double_sided: true,
                    ..Default::default()
                },
                maps: Default::default(),
                opacity: 1.0,
                cast_shadow: false,
                receive_shadow: false,
                shadow_catcher: false,
            });
            let actual = engine.render_now(&scene, None);
            std::mem::swap(&mut engine.dof_pipe, &mut reference);
            let expected = engine.render_now(&scene, None);
            std::mem::swap(&mut engine.dof_pipe, &mut reference);
            assert_same_render(&gpu.info, &actual, &expected, "uniform-region boundary");
            let rgba_render = rgba_reference.render_now(&scene, None);
            assert_same_render(&gpu.info, &actual, &rgba_render, "depth format at uniform-region boundary");
            std::mem::swap(&mut engine.dof_pipe, &mut classification);
            let mask = engine.render_now(&scene, None);
            std::mem::swap(&mut engine.dof_pipe, &mut classification);
            assert_eq!(mask[30 * 97][0], 0.0, "expanded-neighborhood maximum participates in proof");
        }
    }

    #[test]
    fn raster_compiles_only_pipelines_used_by_the_scene() {
        use super::*;
        let gpu = sr_testkit::require_gpu!(crate::gpu::test_gpu(), "raster_compiles_only_pipelines_used_by_the_scene");
        let mut engine = ThreeEngine::new(gpu.device.clone(), gpu.queue.clone());
        let mesh = sr_3d::prim::plane(16.0, 16.0, 1);
        let draw = Draw3 {
            mesh: MeshSrc::Cached(engine.upload_mesh(&mesh.vertices, &mesh.indices)),
            model: Mat4::from_translation(Vec3::new(16.0, 16.0, 0.0)),
            material: MaterialParams::default(),
            maps: Default::default(),
            opacity: 1.0,
            cast_shadow: false,
            receive_shadow: false,
            shadow_catcher: false,
        };
        let mut scene = Scene3 {
            cam: sr_3d::camera::resolve(&sr_3d::camera::CameraParams::default(), 32.0, 32.0),
            clip_fix: Mat4::IDENTITY,
            size: [32, 32],
            exposure: 1.0,
            dof: None,
            lens_k1: 0.0,
            draws: vec![draw],
            lights: Vec::new(),
            env: None,
            stars: Vec::new(),
            star_overlay: None,
            splats: Vec::new(),
            volumes: Vec::new(),
            encode_srgb: false,
            ao: None,
            ssr: false,
            path: None,
            geodesic: None,
            planet_shell: None,
        };
        assert_eq!(engine.render_now(&scene, None).len(), 32 * 32);
        assert_eq!(engine.pipes.len(), 1, "one material and blend/culling configuration");
        let MeshSrc::Cached(prototype) = &scene.draws[0].mesh else { unreachable!() };
        let prototype = prototype.clone();
        scene.draws = (0..128)
            .map(|i| Draw3 {
                mesh: MeshSrc::Cached(prototype.clone()),
                model: Mat4::from_translation(Vec3::new(
                    (i % 16) as f32 * 2.,
                    (i / 16) as f32 * 4.,
                    ((i * 37) % 128) as f32 / 128.,
                )),
                material: MaterialParams { unlit: true, ..Default::default() },
                maps: Default::default(),
                opacity: 1.,
                cast_shadow: false,
                receive_shadow: false,
                shadow_catcher: false,
            })
            .collect();
        for mode in 0..3 {
            for (i, draw) in scene.draws.iter_mut().enumerate() {
                draw.mesh = MeshSrc::Cached(prototype.clone());
                draw.opacity = if mode == 1 { 0.25 + (i % 3) as f32 * 0.25 } else { 1. };
                draw.material.base_color = if mode == 2 && i % 2 == 0 { [1., 0., 0., 1.] } else { [1.; 4] };
            }
            let batched = engine.render_now(&scene, None);
            assert_eq!(engine.stats.draws, if mode == 2 { 128 } else { 1 }, "compatible instance runs, mode {mode}");
            // Independent uploads force the ordinary single-instance path.
            for draw in &mut scene.draws {
                draw.mesh = MeshSrc::Cached(engine.upload_mesh(&mesh.vertices, &mesh.indices));
            }
            let individual = engine.render_now(&scene, None);
            assert_eq!(engine.stats.draws, 128);
            assert_eq!(batched, individual, "instance transforms/materials/opacity must preserve pixels, mode {mode}");
        }
        engine.pipes.clear();
        scene.draws.clear();
        engine.render_now(&scene, None);
        assert!(engine.pipes.is_empty(), "an empty scene needs no material pipeline");
    }

    #[test]
    // That the pipelines go with the last engine holding them is asserted by the registry's own test: the other tests of this binary
    // run engines on the same device at the same time, so the last holder here is not known.
    fn engines_on_one_device_share_its_pipelines() {
        use super::*;
        let gpu = sr_testkit::require_gpu!(crate::gpu::test_gpu(), "engines_on_one_device_share_its_pipelines");
        let engine = || {
            let mut e =
                ThreeEngine::new_with(gpu.device.clone(), gpu.queue.clone(), gpu.gbuffer_depth, gpu.scalar_target);
            e.software_adapter = true;
            e
        };
        let (mut a, mut b) = (engine(), engine());
        assert!(Arc::ptr_eq(&a.kit, &b.kit), "one set of pipelines per device and target formats");
        assert_eq!(
            (&a.ssao_pipe, &a.dof_pipe, &a.dome_pipe, &a.sort_pipes),
            (&b.ssao_pipe, &b.dof_pipe, &b.dome_pipe, &b.sort_pipes)
        );
        let mesh = sr_3d::prim::plane(16.0, 16.0, 1);
        let mut points = sr_3d::Splats { basis: Mat4::IDENTITY, ..Default::default() };
        for i in 0..16 {
            points.pos.push([8.0 + i as f32, 16.0, 40.0 + i as f32]);
            points.scale.push([2.0; 3]);
            points.rot.push([0.0, 0.0, 0.0, 1.0]);
            points.color.push([0.8, 0.4, 0.2, 0.5]);
        }
        let scene = |e: &mut ThreeEngine| Scene3 {
            cam: sr_3d::camera::resolve(&sr_3d::camera::CameraParams::default(), 32.0, 32.0),
            clip_fix: Mat4::IDENTITY,
            size: [32, 32],
            exposure: 1.0,
            dof: Some(Dof { coc_scale: 24000.0, focus: 100.0, max_coc: 4.0, blades: 6 }),
            lens_k1: 0.0,
            draws: vec![Draw3 {
                mesh: MeshSrc::Cached(e.upload_mesh(&mesh.vertices, &mesh.indices)),
                model: Mat4::from_translation(Vec3::new(16.0, 16.0, 0.0)),
                material: MaterialParams::default(),
                maps: Default::default(),
                opacity: 1.0,
                cast_shadow: false,
                receive_shadow: false,
                shadow_catcher: false,
            }],
            lights: Vec::new(),
            env: None,
            stars: Vec::new(),
            star_overlay: None,
            splats: vec![SplatDraw { gpu: e.upload_splats(&points), model: Mat4::IDENTITY, opacity: 1.0 }],
            volumes: Vec::new(),
            encode_srgb: false,
            ao: Some([4.0, 1.0]),
            ssr: true,
            path: None,
            geodesic: None,
            planet_shell: None,
        };
        let (sa, sb) = (scene(&mut a), scene(&mut b));
        let first = a.render_now(&sa, None);
        assert_eq!(b.render_now(&sb, None), first, "an engine using pipelines another built renders the same");
        assert_eq!(a.pipes.len(), 1);
        assert_eq!(a.pipes, b.pipes, "a material pipeline is compiled once for the device");
        assert!(!a.pre_pipes.is_empty(), "the screen-space effects draw the prepass");
        assert_eq!(a.pre_pipes, b.pre_pipes, "a prepass pipeline is compiled once for the device");
        assert_eq!(a.dof_kernel_pipe, b.dof_kernel_pipe);
        assert!(a.software_scatter.is_some());
        assert_eq!(a.software_scatter, b.software_scatter);
        if gpu.raster_sample_counts.sample_count_supported(4) {
            let c = ThreeEngine::new_with_samples(
                gpu.device.clone(),
                gpu.queue.clone(),
                gpu.gbuffer_depth,
                gpu.scalar_target,
                4,
            );
            assert!(!Arc::ptr_eq(&a.kit, &c.kit), "another sample count has pipelines of its own");
            assert_ne!(a.dome_pipe, c.dome_pipe);
        }
    }

    #[test]
    fn splats_test_depth_alike_under_a_logarithmic_camera() {
        use super::*;
        use sr_3d::camera::{resolve, CameraParams, DepthMode};
        let gpu =
            sr_testkit::require_gpu!(crate::gpu::test_gpu(), "splats_test_depth_alike_under_a_logarithmic_camera");
        let mut e = ThreeEngine::new_with(gpu.device.clone(), gpu.queue.clone(), gpu.gbuffer_depth, gpu.scalar_target);
        // an opaque plane at 100, splats in front of it on the left and behind it on the right
        let mesh = sr_3d::prim::plane(32.0, 32.0, 1);
        let mut points = sr_3d::Splats { basis: Mat4::IDENTITY, ..Default::default() };
        for (x, z) in [(10.0, 60.0), (22.0, 160.0)] {
            points.pos.push([x, 16.0, z]);
            points.scale.push([2.0; 3]);
            points.rot.push([0.0, 0.0, 0.0, 1.0]);
            points.color.push([0.2, 0.9, 0.3, 1.0]);
        }
        let mesh_gpu = e.upload_mesh(&mesh.vertices, &mesh.indices);
        let splats = e.upload_splats(&points);
        let mut render = |depth: DepthMode| {
            let cam = CameraParams {
                near: 1.0,
                far: 1e6,
                position: Some(Vec3::new(16.0, 16.0, 0.0)),
                depth,
                ..Default::default()
            };
            let scene = Scene3 {
                cam: resolve(&cam, 32.0, 32.0),
                clip_fix: Mat4::IDENTITY,
                size: [32, 32],
                exposure: 1.0,
                dof: None,
                lens_k1: 0.0,
                draws: vec![Draw3 {
                    mesh: MeshSrc::Cached(mesh_gpu.clone()),
                    model: Mat4::from_translation(Vec3::new(16.0, 16.0, 100.0)),
                    material: MaterialParams { unlit: true, ..Default::default() },
                    maps: Default::default(),
                    opacity: 1.0,
                    cast_shadow: false,
                    receive_shadow: false,
                    shadow_catcher: false,
                }],
                lights: Vec::new(),
                env: None,
                stars: Vec::new(),
                star_overlay: None,
                splats: vec![SplatDraw { gpu: splats.clone(), model: Mat4::IDENTITY, opacity: 1.0 }],
                volumes: Vec::new(),
                encode_srgb: false,
                ao: None,
                ssr: false,
                path: None,
                geodesic: None,
                planet_shell: None,
            };
            e.render_now(&scene, None)
        };
        let (rev, log) = (render(DepthMode::Reversed), render(DepthMode::Logarithmic));
        let green = |px: &[[f32; 4]]| px.iter().filter(|c| c[1] > c[0] + 0.3).count();
        assert!(green(&rev) > 4, "the near splat is drawn over the plane: {}", green(&rev));
        let worst = rev
            .iter()
            .zip(&log)
            .map(|(a, b)| (0..4).map(|i| (a[i] - b[i]).abs()).fold(0f32, f32::max))
            .fold(0f32, f32::max);
        assert!(worst <= 1.0 / 255.0, "the logarithmic image differs by {}", worst * 255.0);
    }

    #[test]
    fn shadow_bounds_cull_only_when_wholly_outside_one_clip_plane() {
        use super::*;
        let lo = Vec3::new(-0.25, -0.25, 0.25);
        let hi = Vec3::new(0.25, 0.25, 0.75);
        let outside = |shift| bounds_outside_clip(lo, hi, Mat4::from_translation(shift), Mat4::IDENTITY);
        assert!(!outside(Vec3::ZERO));
        for shift in [Vec3::X * 2.0, -Vec3::X * 2.0, Vec3::Y * 2.0, -Vec3::Y * 2.0, Vec3::Z, -Vec3::Z] {
            assert!(outside(shift), "wholly outside: {shift:?}");
        }
        for shift in [Vec3::X, -Vec3::X, Vec3::Y, -Vec3::Y, Vec3::Z * 0.5, -Vec3::Z * 0.5] {
            assert!(!outside(shift), "intersects: {shift:?}");
        }
        // Contact with a plane, including roundoff-sized excursions, stays visible.
        assert!(!outside(Vec3::X * (1.25 + f32::EPSILON)));
        assert!(!bounds_outside_clip(Vec3::splat(-2.0), Vec3::splat(2.0), Mat4::IDENTITY, Mat4::IDENTITY));
        let perspective = shadow_proj(70.0, 1.0, 100.0);
        assert!(!bounds_outside_clip(lo, hi, Mat4::from_translation(Vec3::Z), perspective));
        assert!(bounds_outside_clip(lo, hi, Mat4::from_translation(-Vec3::Z * 4.0), perspective));
        // Invalid or cancellation-heavy transforms are retained conservatively.
        assert!(!bounds_outside_clip(Vec3::splat(f32::NAN), hi, Mat4::IDENTITY, Mat4::IDENTITY));
        assert!(!bounds_outside_clip(lo, hi, Mat4::from_translation(Vec3::splat(f32::INFINITY)), perspective));
        let huge = Mat4::from_translation(Vec3::splat(1e20));
        assert!(!bounds_outside_clip(lo, hi, huge, huge.inverse()));
    }

    #[test]
    fn the_shared_subsurface_quantiles_are_sr_3d_s() {
        // sampling.wgsl's SSS_Q is sr_3d::subsurface::QUANTILES (the shaders of both 3D renderers include it)
        let src = include_str!("sampling.wgsl");
        let start = src.find("const SSS_Q = array<f32, 16>(").expect("SSS_Q") + "const SSS_Q = array<f32, 16>(".len();
        let end = start + src[start..].find(')').unwrap();
        let q: Vec<f32> = src[start..end].split(',').map(|v| v.trim().parse().unwrap()).collect();
        assert_eq!(q.as_slice(), sr_3d::subsurface::QUANTILES.as_slice());
    }

    #[test]
    fn shaders_validate() {
        for (name, src) in [
            ("main", super::main_src()),
            ("splat", super::splat_src()),
            ("post", super::post_src()),
            ("depth", super::depth_src()),
            ("depth-ms", super::depth_src_for(4)),
            ("sort", super::sort_src()),
            ("sphere", super::sphere_src()),
        ] {
            let m = naga::front::wgsl::parse_str(&src).unwrap_or_else(|e| panic!("{name}: {}", e.emit_to_string(&src)));
            naga::valid::Validator::new(naga::valid::ValidationFlags::all(), naga::valid::Capabilities::all())
                .validate(&m)
                .unwrap_or_else(|e| panic!("{name}: {}", e.emit_to_string(&src)));
        }
    }

    #[test]
    fn shaders_translate_to_the_glsl_opengl_compiles() {
        for (name, src) in [
            ("main", super::main_src()),
            ("splat", super::splat_src()),
            ("ssr", super::ssr_src()),
            ("post", super::post_src()),
            ("depth", super::depth_src()),
            ("sort", super::sort_src()),
            ("sphere", super::sphere_src()),
        ] {
            super::assert_translates_to_glsl(name, &src, &[]);
        }
        // the variants the main pass compiles
        for plain in [0.0, 1.0] {
            for lights in [0.0, 1.0] {
                let constants = [
                    ("PLAIN_MATERIAL", plain),
                    ("ALL_GLOBAL_LIGHTS", lights),
                    ("ALPHA_MASK", 1.0 - plain),
                    ("PREPASS_REFLECTANCE", lights),
                ];
                super::assert_translates_to_glsl("main", &super::main_src(), &constants);
            }
        }
    }
}

#[cfg(test)]
mod splat_sort;

#[cfg(test)]
mod wgsl_layout_tests {
    //! The Rust structs bound to WGSL structs have their layout (`crate::wgsl_layout`).
    use crate::wgsl_layout::{assert_agree, rust_fields};

    #[test]
    fn frame_u_matches_wgsl_frame() {
        let fields = rust_fields!(super::FrameU; view_proj, view, inv_view_proj, eye, screen, params, params2, dof, post, lens, fx, sh, env_rot, sky, aerial, shell);
        assert_agree(include_str!("three_types.wgsl"), "Frame", std::mem::size_of::<super::FrameU>(), &fields);
    }

    #[test]
    fn light_u_matches_wgsl_light() {
        let fields = rust_fields!(super::LightU; pos, dir, color, spot, size, flags, right);
        assert_agree(include_str!("three_types.wgsl"), "Light", std::mem::size_of::<super::LightU>(), &fields);
    }

    #[test]
    fn material_u_matches_wgsl_material() {
        let fields = rust_fields!(super::MaterialU; base_color, emissive, p0, p1, p2, p3, attenuation, sheen, specular_color, irid, aniso, uv, finish, sampling, borders, sss, sss_color, planet, planet_limb, cloud, ring);
        assert_agree(include_str!("three.wgsl"), "Material", std::mem::size_of::<super::MaterialU>(), &fields);
    }

    #[test]
    fn object_u_matches_wgsl_object() {
        let fields = rust_fields!(super::ObjectU; model, normal, params, spacing, padding);
        assert_agree(include_str!("three.wgsl"), "Object", std::mem::size_of::<super::ObjectU>(), &fields);
    }

    #[test]
    fn sort_u_matches_wgsl_sort_params() {
        let fields = rust_fields!(super::SortU; n, blocks, shift, pad, view);
        assert_agree(include_str!("three_sort.wgsl"), "SortParams", std::mem::size_of::<super::SortU>(), &fields);
    }

    #[test]
    fn splat_obj_u_matches_wgsl_splat_object() {
        let fields = rust_fields!(super::SplatObjU; model, model_inv, params);
        assert_agree(include_str!("three_splat.wgsl"), "SplatObject", std::mem::size_of::<super::SplatObjU>(), &fields);
    }
}
