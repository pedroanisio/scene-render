//! 3D objects in the compositor: every `object3D` under one parent renders
//! together as one 3D pass (shared depth, lights and shadows) at the paint
//! position of the first, and composites as a layer. The pass runs when the
//! compositor reaches that position, so transmissive surfaces refract the
//! layers already drawn behind it.

use super::render_fx::element_props;
use super::*;
use crate::three::{Dof, Draw3, Env3, Light3, LightKind, Maps, MeshSrc, Scene3, SplatDraw, StarInstance, ThreeEngine};
use crate::vector::Attrs;
use glam::{DMat3, DMat4, DVec3, DVec4, Mat4, Vec3};
use sr_3d::aerial::AerialSky;
use sr_3d::atmosphere::effective_sun_irradiance;
use sr_3d::atmosphere::Fog;
use sr_3d::camera::{self, CameraParams, CameraView};
use sr_3d::physical_sky::{atmosphere_options, PhysicalSky, PhysicalSkyOptions};
use sr_3d::space::sun::Observer;
use sr_3d::{AlphaMode, Asset, MaterialParams};

#[path = "render_voxels.rs"]
mod render_voxels;
pub(in crate::render) use render_voxels::VoxelState;

enum LoadedMesh {
    Static(Arc<Result<Asset, String>>),
    Sequence(sr_eval::mesh_sequence::Loaded),
}
impl LoadedMesh {
    fn model(&self) -> Option<&sr_3d::Model> {
        match self {
            Self::Static(a) => match &**a {
                Ok(Asset::Model(m)) => Some(m),
                _ => None,
            },
            Self::Sequence(s) => s.frame.model.as_deref(),
        }
    }
    fn splats(&self) -> Option<&sr_3d::Splats> {
        match self {
            Self::Static(a) => match &**a {
                Ok(Asset::Splats(s)) => Some(s),
                _ => None,
            },
            _ => None,
        }
    }
    fn opacity(&self) -> f32 {
        match self {
            Self::Static(_) => 1.,
            Self::Sequence(s) => s.frame.opacity,
        }
    }
}

/// Replaces the frame camera (360 cube faces, stereo eyes).
#[derive(Clone, Copy, Debug)]
pub struct ViewOverride {
    /// Face rotation applied after the viewport camera's own orientation.
    pub face: Mat4,
    /// Eye offset along the camera's right axis (scene units).
    pub eye_shift: f32,
    /// Horizontal field of view (degrees) of the square face.
    pub fov: f32,
    /// Project frame size: the viewport camera's eye sits where it would for this frame.
    pub frame: [f32; 2],
}

/// The 360 reprojection pipeline.
pub struct SpherePipe {
    pipe: wgpu::RenderPipeline,
    bgl: wgpu::BindGroupLayout,
    smp: wgpu::Sampler,
}

#[repr(C)]
#[derive(Clone, Copy, bytemuck::Pod, bytemuck::Zeroable)]
struct SphereU {
    faces: [[[f32; 4]; 4]; 6],
    mode: [f32; 4],
    region: [f32; 4],
}

/// Face k: face space → viewport camera space (front, right, back, left, up, down).
pub fn face_rotations() -> [Mat4; 6] {
    let r = std::f32::consts::FRAC_PI_2;
    [
        Mat4::IDENTITY,
        Mat4::from_rotation_y(r),
        Mat4::from_rotation_y(2.0 * r),
        Mat4::from_rotation_y(-r),
        Mat4::from_rotation_x(r),
        Mat4::from_rotation_x(-r),
    ]
}

/// Camera extras beyond the view.
pub(super) struct CamExtras {
    pub exposure: f32,
    pub dof: Option<Dof>,
    pub lens_k1: f32,
    /// Screen-space ambient occlusion (radius, intensity) and reflections.
    pub ao: Option<[f32; 2]>,
    pub ssr: bool,
    /// Path tracing (camera renderer="pathtrace").
    pub path: Option<crate::pathtrace::PathOpts>,
    /// The point the camera's view is rebased about ([`origin_about`]): the view takes world positions less it.
    pub origin: DVec3,
    /// What a `scaleBar` measures through the camera, in binary64 (not part of the pass's pixels, not hashed).
    pub bar: BarView,
}

/// A camera's measures for its scale bar (the scale draft, rule 3).
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub(super) struct BarView {
    /// The horizontal focal length in frame pixels: (width / 2) / tan(fov / 2).
    pub focal_px: f64,
    /// The distance from the eye to the camera's target, scene pixels.
    pub target: Option<f64>,
    /// The visible height of an orthographic camera, scene pixels.
    pub ortho_height: f64,
}

impl CamExtras {
    /// Hash resolved values, including depth of field's animated focus target.
    pub(super) fn hash(&self) -> u64 {
        h(&[
            self.exposure.to_bits() as u64,
            self.lens_k1.to_bits() as u64,
            self.ssr as u64,
            self.dof.map_or(0, |d| {
                h(&[
                    1,
                    d.coc_scale.to_bits() as u64,
                    d.focus.to_bits() as u64,
                    d.max_coc.to_bits() as u64,
                    d.blades as u64,
                ])
            }),
            self.ao.map_or(0, |a| h(&[1, a[0].to_bits() as u64, a[1].to_bits() as u64])),
            self.path.map_or(0, |p| h(&[1, p.samples as u64, p.bounces as u64, p.denoise as u64])),
            h(&self.origin.to_array().map(f64::to_bits)),
        ])
    }
}

fn attrs<'a>(n: &'a sr_eval::FrameNode) -> Attrs<'a> {
    Attrs { e: &*n.elem, props: Some(&n.props) }
}

/// A planet ground's inputs for its clouds' shadow: the cloud layer's texture and the shadow's geometry.
type GroundClouds = (Arc<crate::three::TexGpu>, sr_3d::CloudShadow);

/// The planets draft's rule 1: a planet's equatorial radius in scene units and its flattening, from its body's IAU
/// radii through `pixelsPerMeter`, else `radius` and `flattening`.
fn planet_spheroid(ctx: &Ctx, a: &Attrs) -> Result<(f64, f64), sr_3d::planet::PlanetError> {
    match a.opt("body") {
        Some(b) if sr_3d::planet::radii(b as i32).is_ok() => {
            let b = b as i32;
            Ok((sr_3d::planet::scene_radius(b, pixels_per_meter(ctx.p))?, sr_3d::planet::flattening(b)?))
        }
        _ => Ok((f64::from(a.num("radius", 50.0) as f32), a.num("flattening", 0.0))),
    }
}

/// The planets draft's sun among a pass's document lights (rule 3): the physical sky's sun in the scene's axes, else
/// the direction toward the first directional light; none without either.
/// The physical sky is its dome's rotation and its discs' uniforms.
fn planet_sun(lights: &[Light3], physical: Option<(Mat4, [[f32; 4]; 5])>) -> Option<Vec3> {
    if let Some((rotation, u)) = physical {
        return Some(rotation.transform_vector3(Vec3::new(u[3][0], u[3][1], u[3][2])).normalize());
    }
    lights.iter().find(|l| l.kind == LightKind::Directional).map(|l| -l.dir.normalize())
}

/// The planets of a 3D pass whose shadows under a physical sky's sun one of its renderers does not draw, by id: the
/// raster pass's on a ground's specular light, the path tracer's turned off by `cloudShadow="false"`.
#[derive(Default)]
pub(super) struct PlanetShadowNotes {
    specular: Vec<String>,
    unshadowed: Vec<String>,
}

impl PlanetShadowNotes {
    /// The notes of the renderer that draws the pass, the path tracer when `traced`.
    fn take(&mut self, traced: bool) -> Vec<String> {
        let (specular, unshadowed) = (std::mem::take(&mut self.specular), std::mem::take(&mut self.unshadowed));
        if traced {
            unshadowed
                .iter()
                .map(|id| format!("{id}: cloudShadow=\"false\" under a physical sky's sun is not drawn by the path tracer, whose rays toward the sun meet the cloud shell"))
                .collect()
        } else {
            specular
                .iter()
                .map(|id| format!("{id}: the clouds' and rings' shadows of a physical sky's sun on the ground's specular light are not drawn by the raster pass"))
                .collect()
        }
    }
}

/// A planet of the pass that carries an atmosphere shell (the planets draft's rule 6).
pub(super) struct PlanetAir {
    id: String,
    /// Its centre in the pass's world.
    centre: Vec3,
    /// World units per metre.
    metre: f64,
    /// Its equatorial radius and the atmosphere's height, metres.
    radius: f64,
    height: f64,
    /// Rule 3's sun (world) and its irradiance; none, and no irradiance, when only the space's Sun lights it.
    sun: Option<Vec3>,
    irradiance: [f64; 3],
    /// Under a dome with a physical sky, whose atmosphere is the document's one.
    under_physical: bool,
}

fn primitive_kind(n: &FrameNode) -> String {
    let a = attrs(n);
    if n.kind == "particles3D" {
        match a.str("shape").as_deref() {
            Some("mesh") => "mesh",
            Some("billboard") => "plane",
            Some("streak") => "cylinder",
            _ => "sphere",
        }
        .into()
    } else if n.kind == "ocean" {
        "ocean".into()
    } else {
        a.str("primitive").unwrap_or_else(|| "box".into())
    }
}

fn flag(a: &Attrs, name: &str, d: bool) -> bool {
    a.num(name, d as u8 as f64) != 0.0
}

/// 2D affine embedded in 3D (acts on x and y, keeps z).
fn embed(a: &Affine) -> Mat4 {
    embed_d(a).as_mat4()
}

/// [`embed`] in binary64.
fn embed_d(a: &Affine) -> DMat4 {
    let [aa, b, c, d, e, f] = a.0;
    DMat4::from_cols_array(&[aa, b, 0.0, 0.0, c, d, 0.0, 0.0, 0.0, 0.0, 1.0, 0.0, e, f, 0.0, 1.0])
}

/// The scale draft's rule 4, the floating origin: the point a 3D scene seen from `eye` is rebased about before any
/// binary32 arithmetic, the eye rounded to 1024 pixels on each axis (the reference's `lattice_origin(eye, 1024)`). A camera moving within one cell keeps the
/// scene's binary32 positions (and what is cached of them), and a position by the eye keeps a binary32 error of at
/// most 2^-15 pixel (half the spacing at 512). A coordinate that is not finite keeps the document's origin.
pub(super) fn origin_about(eye: DVec3) -> DVec3 {
    const CELL: f64 = 1024.0;
    // a tie goes up, as the reference's lattice_origin rounds
    let axis = |e: f64| if e.is_finite() { (e / CELL + 0.5).floor() * CELL } else { 0.0 };
    DVec3::new(axis(eye.x), axis(eye.y), axis(eye.z))
}

/// A binary64 world matrix less the origin `o`.
fn rebase_d(m: DMat4, o: DVec3) -> DMat4 {
    DMat4::from_cols(m.x_axis, m.y_axis, m.z_axis, m.w_axis - o.extend(0.0) * m.w_axis.w)
}

/// A binary64 world matrix less the origin `o`, in binary32: what the GPU draws.
fn rebase(m: DMat4, o: DVec3) -> Mat4 {
    rebase_d(m, o).as_mat4()
}

/// A picture placed in 2.5D, being drawn into: `k` takes a point of its sheet's space (pixels of `to_sheet`, the space
/// the picture composites into, with z) to the clip space of that target, through the picture's turn and depth and
/// the camera. `threeD` nodes drawn onto the sheet project with [`Plane::within`].
pub(super) struct Plane {
    k: DMat4,
    to_sheet: Affine,
    /// Hash of the placement, for what is cached of the picture.
    pub(super) hash: u64,
}

impl Plane {
    /// Projection of 2.5D nodes drawn in `space` onto this sheet: a point (pixels of `space`, with z) placed with the
    /// picture's turn and depth, seen through the camera, then taken back along the camera's ray onto the sheet
    /// (by the inverse of the homography `k` makes of the sheet's plane), in the clip space of `space`. Composited
    /// through `k`, the sheet then shows the point where the camera sees it. `None` when the sheet is seen edge on.
    fn within(&self, space: &Space) -> Option<Mat4> {
        let to_space = space.xform.then(&self.to_sheet.inverse()?);
        let from_space = self.to_sheet.then(&space.xform.inverse()?);
        let e = |a: &Affine| {
            let [aa, b, c, d, ee, f] = a.0;
            (
                DMat4::from_cols(
                    DVec4::new(aa, b, 0.0, 0.0),
                    DVec4::new(c, d, 0.0, 0.0),
                    DVec4::Z,
                    DVec4::new(ee, f, 0.0, 1.0),
                ),
                DMat3::from_cols(DVec3::new(aa, b, 0.0), DVec3::new(c, d, 0.0), DVec3::new(ee, f, 1.0)),
            )
        };
        let k = self.k;
        // the sheet's plane (z = 0): sheet pixels (x, y, 1) → clip (x, y, w)
        let hom = DMat3::from_cols(
            DVec3::new(k.x_axis.x, k.x_axis.y, k.x_axis.w),
            DVec3::new(k.y_axis.x, k.y_axis.y, k.y_axis.w),
            DVec3::new(k.w_axis.x, k.w_axis.y, k.w_axis.w),
        );
        let det = hom.determinant();
        if !det.is_finite() || det.abs() < 1e-12 * hom.to_cols_array().iter().map(|v| v.abs()).sum::<f64>().powi(3) {
            return None;
        }
        let (tw, th) = (space.size[0] as f64, space.size[1] as f64);
        let to_ndc = DMat3::from_cols(
            DVec3::new(2.0 / tw, 0.0, 0.0),
            DVec3::new(0.0, -2.0 / th, 0.0),
            DVec3::new(-1.0, 1.0, 1.0),
        );
        let back = to_ndc * e(&to_space).1 * hom.inverse();
        // clip (x, y, z, w) → (x', y', 0, w') of `space`
        let lift = DMat4::from_cols(
            DVec4::new(back.x_axis.x, back.x_axis.y, 0.0, back.x_axis.z),
            DVec4::new(back.y_axis.x, back.y_axis.y, 0.0, back.y_axis.z),
            DVec4::ZERO,
            DVec4::new(back.z_axis.x, back.z_axis.y, 0.0, back.z_axis.z),
        );
        Some((lift * k * e(&from_space).0).as_mat4())
    }
}

/// The aerial volume's columns across and up and its slices (the physical-sky draft's rules 10 and 11).
const AERIAL_SIZE: [usize; 3] = [33, 33, 64];
/// A planet's atmosphere shell's march (the planets draft's rule 6): from orbit the air a ray crosses lies thousands of
/// kilometres away, most of its light in the last tens of kilometres above the ground, and near the limb the ground's
/// distance changes fast across the frame: its slices and columns are finer.
const SHELL_AERIAL_SIZE: [usize; 3] = [65, 65, 256];

/// SREP 14's scale: `physics/@pixelsPerMeter`, 100 without a physics element.
fn pixels_per_meter(p: &Program) -> f64 {
    p.scene.physics.as_ref().map_or(100.0, |ph| ph.pixels_per_meter.get())
}

/// A physical sky's rules 10 and 11 as its dome writes them: the march with `aerialPerspective="true"` over an
/// atmosphere of air, and the fog of `fogDensity` and `fogHeight`.
fn aerial_options(a: &Attrs, o: &PhysicalSkyOptions) -> Result<(bool, Option<Fog>), String> {
    let air = o.atmosphere.rayleigh > 0.0;
    let march = flag(a, "aerialPerspective", true) && air;
    let fog = Fog::new(a.num("fogDensity", 0.0), a.num("fogHeight", 100.0)).map_err(|e| e.to_string())?;
    Ok((march, Some(fog)))
}

/// A node's own 3D transform: T(x, y, z) · Rz · Ry · Rx · S.
fn local3(a: &Attrs) -> DMat4 {
    let deg = |n: &str| a.num(n, 0.0).to_radians();
    DMat4::from_translation(DVec3::new(a.num("x", 0.0), a.num("y", 0.0), a.num("z", 0.0)))
        * DMat4::from_rotation_z(deg("rotation"))
        * DMat4::from_rotation_y(deg("rotationY"))
        * DMat4::from_rotation_x(deg("rotationX"))
        * DMat4::from_scale(DVec3::new(a.num("scaleX", 1.0), a.num("scaleY", 1.0), a.num("scaleZ", 1.0)))
}

/// Pose of a camera or light: T(x, y, z) · R_yaw · R_pitch · R_roll.
fn pose3(a: &Attrs) -> DMat4 {
    let deg = |n: &str| a.num(n, 0.0).to_radians();
    DMat4::from_translation(DVec3::new(a.num("x", 0.0), a.num("y", 0.0), a.num("z", 0.0)))
        * DMat4::from_rotation_y(deg("yaw"))
        * DMat4::from_rotation_x(deg("pitch"))
        * DMat4::from_rotation_z(deg("roll"))
}

/// The 3D parent of an element, its influence and the joint of the parent's model the element is attached to:
/// `@parent`, else the target of a `transformConstraint type="parent"`; `@parentJoint` (or the constraint's `@targetJoint`)
/// names the joint.
fn parent3(e: &dyn Element) -> Option<(String, f64, Option<String>)> {
    let joint = |ea: &Attrs| ea.str("parentJoint").filter(|j| !j.is_empty());
    if let Some(AttrValue::Str(pid)) = e.get_attr("parent") {
        return Some((pid.to_string(), 1.0, joint(&Attrs { e, props: None })));
    }
    sr_model::element::children(e).into_iter().find_map(|c| {
        let ca = Attrs { e: c, props: None };
        (c.element_name() == "transformConstraint" && ca.str("type").as_deref() == Some("parent"))
            .then(|| {
                let own = joint(&Attrs { e, props: None });
                let at = ca.str("targetJoint").filter(|j| !j.is_empty()).or(own);
                ca.str("target").map(|t| (t, ca.num("influence", 1.0).clamp(0.0, 1.0), at))
            })
            .flatten()
    })
}

/// The id of the node that the reference `id`, written in `scope` (the referring node's [`sr_eval::FrameNode::scope`]),
/// names: inside an include, a symbol instance or a repeat copy the node's id carries that scope (`inc/hole`) while
/// the reference is written without it (`hole`). `id` as written when no node has it (a light, or nothing), except
/// inside an include: the lights are the including document's, and so are the nodes of that id outside the include.
fn ref_id(g: &FrameGraph, scope: &str, id: &str) -> Option<String> {
    match sr_eval::resolve_in(&g.nodes, scope, id) {
        Some(i) => Some(g.nodes[i].id.to_string()),
        None if sr_eval::inside_include(&g.nodes, scope) => None,
        None => Some(id.to_string()),
    }
}

/// The frame of the joint `name` of the model drawn by object `id`, in the object's own frame (see `FrameNode::joints`).
fn joint_frame(g: &FrameGraph, id: &str, name: &str) -> Option<DMat4> {
    let n = g.nodes.iter().find(|n| &*n.id == id)?;
    let (_, m) = n.joints.as_ref()?.iter().find(|(j, _)| j == name)?;
    Some(DMat4::from_cols_array(m))
}

/// `m` blended with the identity by `w` (constraint influence).
fn toward(m: DMat4, w: f64) -> DMat4 {
    if w >= 1.0 {
        return m;
    }
    let (s, r, t) = m.to_scale_rotation_translation();
    DMat4::from_scale_rotation_translation(DVec3::ONE.lerp(s, w), glam::DQuat::IDENTITY.slerp(r, w), t * w)
}

/// A camera node's pose in binary64 world coordinates: its parameters (but the pose), its parent's frame, its position
/// in that frame and its look-at target.
struct CamPose {
    cp: CameraParams,
    frame: Option<DMat4>,
    position: DVec3,
    target: Option<DVec3>,
}

impl CamPose {
    /// The eye in world coordinates, with the shake's offset.
    fn eye(&self) -> DVec3 {
        let local = self.position + self.cp.offset.as_dvec3();
        self.frame.map_or(local, |f| f.transform_point3(local))
    }

    /// The camera's parameters about the origin `o`: its frame (with its position) or its position, and its target,
    /// less `o` in binary64 and then in binary32.
    fn about(&self, o: DVec3) -> CameraParams {
        let mut cp = self.cp.clone();
        match self.frame {
            Some(f) => {
                cp.frame = Some(rebase(f * DMat4::from_translation(self.position), o));
                cp.position = Some(Vec3::ZERO);
            }
            None => cp.position = Some((self.position - o).as_vec3()),
        }
        cp.target = self.target.map(|t| (t - o).as_vec3());
        cp
    }
}

/// The document's lights.
pub(super) fn doc_lights(p: &Program) -> &[m::Light] {
    p.scene.lights.as_ref().map(|l| &l.lights[..]).unwrap_or(&[])
}

impl Renderer {
    /// A world matrix of the 3D pass being drawn, about its origin.
    fn rebased(&self, m: DMat4) -> Mat4 {
        rebase(m, self.origin3)
    }

    /// A world position of the 3D pass being drawn, about its origin.
    fn rebased_point(&self, p: DVec3) -> Vec3 {
        (p - self.origin3).as_vec3()
    }

    /// A light's resolved transform dependencies, including targets outside the cached subtree.
    /// Resolve them with the drawing path so chained parents, cameras and simulated 3D poses
    /// contribute their actual world transforms rather than only their authored attributes.
    pub(super) fn light_transform_hash(ctx: &Ctx, id: &str) -> Option<u64> {
        let lights = doc_lights(ctx.p);
        let light = lights.iter().find(|l| l.id == id)?;
        let a = Attrs { e: light, props: element_props(ctx.g, id) };
        let world = Self::pose_world(ctx.g, lights, light, &a, 0);
        let mut words: Vec<u64> = world.to_cols_array().iter().map(|v| v.to_bits()).collect();
        for c in sr_model::element::children(light) {
            if c.element_name() != "transformConstraint" {
                continue;
            }
            let ca = Attrs { e: c, props: None };
            let joint = ca.str("targetJoint");
            if let Some(target) =
                ca.str("target").and_then(|t| Self::target_joint_point(ctx.g, lights, &t, joint.as_deref()))
            {
                words.extend(target.to_array().map(f64::to_bits));
            }
        }
        Some(h(&words))
    }

    /// Keeps a `1 / workers` share of the default budgets of the caches that grow with the scene (volumes, path
    /// traced geometry and its storage), for one of `workers` renderers in a process: parallel delivery workers.
    pub fn share_budgets(&mut self, workers: usize) {
        self.budget_share = workers.max(1);
        if let Some(e) = &mut self.three {
            e.share_budgets(self.budget_share);
        }
    }

    /// Bytes of decoded volumes and baked frames kept between frames, at most.
    pub(super) fn volume_cache_budget(&self) -> usize {
        VOLUME_CACHE_BUDGET / self.budget_share
    }

    pub(super) fn three_engine(&mut self) -> &mut ThreeEngine {
        let g = &self.gpu;
        let (samples, share) = (self.raster_samples, self.budget_share);
        self.three.get_or_insert_with(|| {
            let mut engine = ThreeEngine::new_with_samples(
                g.device.clone(),
                g.queue.clone(),
                g.gbuffer_depth,
                g.scalar_target,
                samples,
            );
            engine.software_adapter = g.is_software();
            engine.cpu_profile = self.cpu_profile;
            engine.share_budgets(share);
            Box::new(engine)
        })
    }

    /// World matrix of a 3D object: its parent's full 3D world (an object, camera or light;
    /// a 2D parent contributes its 2D world), else the enclosing 2D world.
    fn world3(g: &FrameGraph, lights: &[m::Light], i: usize, depth: u32) -> DMat4 {
        let n = &g.nodes[i];
        // a rigid body's simulated pose replaces its own transform and parent
        if let Some(m) = &n.pose3 {
            return DMat4::from_cols_array(m);
        }
        let own = local3(&attrs(n));
        if let Some(pw) = Self::parent_world(g, lights, &*n.elem, &n.scope, depth) {
            return pw * own;
        }
        match n.parent {
            // a viewport3D's children are in the viewport's own 3D space (SREP 74 §1)
            Some(p) if g.nodes[p as usize].kind == "viewport3D" => own,
            // Fitting inserts a transform between the instance and its child's local transform.
            Some(p) if g.nodes[p as usize].kind == "instance" && g.nodes[p as usize].content.is_some() => {
                let base = n.local.inverse().map(|inv| n.world.then(&inv)).unwrap_or(g.nodes[p as usize].world);
                embed_d(&base) * own
            }
            Some(p) => embed_d(&g.nodes[p as usize].world) * own,
            None => own,
        }
    }

    /// The frame size, in pixels, of the 3D scene node `j` belongs to: its viewport3D's width × height (SREP 74), else
    /// the document's frame.
    fn frame_of(g: &FrameGraph, j: usize) -> [f32; 2] {
        let size = sr_eval::viewport_of(&g.nodes, j).and_then(|v| g.nodes[v].size).unwrap_or(g.size);
        [size[0] as f32, size[1] as f32]
    }

    /// World matrix of the frame a parented element's own transform is in,
    /// weighted by the parent constraint's influence. The parent is named in `scope`, the element's.
    fn parent_world(g: &FrameGraph, lights: &[m::Light], e: &dyn Element, scope: &str, depth: u32) -> Option<DMat4> {
        if depth >= 32 {
            return None;
        }
        let (pid, w, joint) = parent3(e)?;
        let pid = ref_id(g, scope, &pid)?;
        let mut frame = Self::world_of(g, lights, &pid, depth + 1)?;
        // a joint that cannot be found was reported by the evaluator: the element stays in the object's frame
        if let Some(j) = joint.and_then(|j| joint_frame(g, &pid, &j)) {
            frame *= j;
        }
        Some(toward(frame, w))
    }

    /// World matrix of the node or light `id`: objects, cameras and lights in 3D, other nodes as their 2D world.
    fn world_of(g: &FrameGraph, lights: &[m::Light], id: &str, depth: u32) -> Option<DMat4> {
        if let Some(j) = g.nodes.iter().position(|m| &*m.id == id) {
            let n = &g.nodes[j];
            return Some(match n.kind {
                kind if sr_eval::draws_in_3d(kind) => Self::world3(g, lights, j, depth),
                // the camera as it looks: its pose, look-at target and shake
                "camera" => {
                    let [w, h] = Self::frame_of(g, j);
                    let pose = Self::cam_pose(g, lights, j, depth, [w, h]);
                    let eye = pose.eye();
                    let m = camera::resolve(&pose.about(eye), w, h).view.inverse().as_dmat4();
                    DMat4::from_cols(m.x_axis, m.y_axis, m.z_axis, eye.extend(1.0))
                }
                _ => embed_d(&n.world),
            });
        }
        let l = lights.iter().find(|l| l.id == id)?;
        let a = Attrs { e: l as &dyn Element, props: element_props(g, &l.id) };
        Some(Self::pose_world(g, lights, l, &a, depth))
    }

    /// World matrix of a camera or light: its pose in its parent's frame.
    fn pose_world(g: &FrameGraph, lights: &[m::Light], e: &dyn Element, a: &Attrs, depth: u32) -> DMat4 {
        let own = pose3(a);
        // lights are the document's own, at the top level
        Self::parent_world(g, lights, e, "", depth).map(|p| p * own).unwrap_or(own)
    }

    /// World position of a node for look-at and focus targets.
    fn target_point(g: &FrameGraph, lights: &[m::Light], id: &str) -> Option<DVec3> {
        Self::world_point(g, lights, id, 0)
    }

    /// The position of `id`, or of its joint `joint` when one is named and found.
    fn target_joint_point(g: &FrameGraph, lights: &[m::Light], id: &str, joint: Option<&str>) -> Option<DVec3> {
        match joint.and_then(|j| joint_frame(g, id, j)) {
            Some(frame) => Some((Self::world_of(g, lights, id, 0)? * frame).transform_point3(DVec3::ZERO)),
            None => Self::target_point(g, lights, id),
        }
    }

    fn world_point(g: &FrameGraph, lights: &[m::Light], id: &str, depth: u32) -> Option<DVec3> {
        if let Some(n) =
            g.nodes.iter().find(|m| &*m.id == id).filter(|n| !(sr_eval::draws_in_3d(n.kind) || n.kind == "camera"))
        {
            let p = n.world.apply(n.anchor);
            return Some(DVec3::new(p[0], p[1], n.three_d.map(|t| t[0]).unwrap_or(0.0)));
        }
        Some(Self::world_of(g, lights, id, depth)?.transform_point3(DVec3::ZERO))
    }

    /// Horizontal field of view of a camera node for a `frame`-sized picture: `fov`, or `focalLength` on the sensor
    /// gate (`sensorWidth` for a frame at least as wide as the sensor, else `sensorHeight`).
    fn cam_fov(a: &Attrs, frame: [f32; 2]) -> f32 {
        match a.opt("focalLength") {
            Some(f) => camera::fov_of_lens_in_frame(
                f as f32,
                a.num("sensorWidth", 36.0) as f32,
                a.num("sensorHeight", 24.0) as f32,
                frame[0],
                frame[1],
            ),
            None => a.num("fov", 60.0) as f32,
        }
    }

    /// Camera inputs of camera node `ci`: projection, pose (in its parent's frame when parented),
    /// look-at target and shake.
    fn cam_pose(g: &FrameGraph, lights: &[m::Light], ci: usize, depth: u32, frame: [f32; 2]) -> CamPose {
        let n = &g.nodes[ci];
        let a = attrs(n);
        let mut cp = CameraParams {
            fov: Self::cam_fov(&a, frame),
            orthographic: a.str("projection").as_deref() == Some("orthographic"),
            ortho_height: a.opt("orthoHeight").map(|v| v as f32),
            near: a.num("near", 0.1) as f32,
            far: a.num("far", 10000.0) as f32,
            depth: if a.str("depth").as_deref() == Some("logarithmic") {
                camera::DepthMode::Logarithmic
            } else {
                camera::DepthMode::Reversed
            },
            yaw: a.num("yaw", 0.0) as f32,
            pitch: a.num("pitch", 0.0) as f32,
            roll: a.num("roll", 0.0) as f32,
            ..Default::default()
        };
        // absolute scene position; the defaults put the eye at the frame's top-left corner on z = 0
        let position = DVec3::new(a.num("x", 0.0), a.num("y", 0.0), a.num("z", 0.0));
        // a parented camera's position and angles are in its parent's frame
        let parent = Self::parent_world(g, lights, &*n.elem, &n.scope, depth);
        let target = a
            .str("target")
            .filter(|_| depth < 32)
            .and_then(|t| ref_id(g, &n.scope, &t).and_then(|t| Self::world_point(g, lights, &t, depth + 1)));
        // shake children
        for c in sr_model::element::children(&*n.elem) {
            if c.element_name() != "shake" {
                continue;
            }
            let sa = Attrs { e: c, props: None };
            let t = n.local_time;
            if t < sa.num("start", 0.0) || sa.opt("end").map(|e| t >= e).unwrap_or(false) {
                continue;
            }
            // four fractal channels at frequency · t, with @seed or the project's seed
            let seed = sa.opt("seed").map(|s| s as u64).unwrap_or(g.seed);
            let (f, oct) = (sa.num("frequency", 2.0), sa.num("octaves", 2.0).max(1.0) as u32);
            let noise = [0, 1, 2, 3].map(|k| sr_eval::rng::fractal(seed, k, f * t, oct));
            let (dx, dy, droll, dz) = camera::shake(
                sa.num("amplitude", 10.0) as f32,
                sa.num("rotation", 0.0) as f32,
                sa.num("zoom", 0.0) as f32,
                noise,
            );
            cp.offset += Vec3::new(dx, dy, 0.0);
            cp.roll += droll;
            cp.fov = (cp.fov / dz.max(0.05)).clamp(0.1, 179.0);
        }
        CamPose { cp, frame: parent, position, target }
    }

    /// The frame camera (the active camera node, else the default 2.5D camera).
    pub(super) fn camera3(&self, g: &FrameGraph, p: &Program, frame: [f32; 2]) -> (CameraView, CamExtras, [f32; 2]) {
        self.camera3_of(g, p, frame, g.camera.map(|c| c as usize), self.view_override)
    }

    /// The view of camera node `cam` (else the implicit camera of a `frame`-sized picture), turned to a 360 face by
    /// `view_override` when one is given.
    fn camera3_of(
        &self,
        g: &FrameGraph,
        p: &Program,
        frame: [f32; 2],
        cam: Option<usize>,
        view_override: Option<ViewOverride>,
    ) -> (CameraView, CamExtras, [f32; 2]) {
        let lights = doc_lights(p);
        let mut cp = CameraParams::default();
        let mut ex = CamExtras {
            exposure: 1.0,
            dof: None,
            lens_k1: 0.0,
            ao: None,
            ssr: false,
            path: None,
            origin: DVec3::ZERO,
            bar: BarView::default(),
        };
        let mut focal_mm = camera::lens_of_fov(cp.fov, 36.0);
        let (mut sensor, mut fstop, mut focus, mut blades, mut dof_on, mut focus_target) =
            (36.0f32, 2.8f32, 1000.0f32, 0u32, false, None);
        // the picture the camera frames: a 360 face is rendered as its own square
        let base = view_override.map(|o| o.frame).unwrap_or(frame);
        // whether a focalLength is fitted to the sensor's height (frame narrower than the sensor), and that height
        let (mut vertical, mut sensor_h) = (false, 24.0f32);
        if let Some(ci) = cam {
            let n = &g.nodes[ci];
            let a = attrs(n);
            sensor = a.num("sensorWidth", 36.0) as f32;
            sensor_h = a.num("sensorHeight", 24.0) as f32;
            vertical = a.opt("focalLength").is_some() && camera::vertical_gate(sensor, sensor_h, base[0], base[1]);
            if flag(&a, "ambientOcclusion", false) {
                ex.ao = Some([a.num("aoRadius", 40.0) as f32, a.num("aoIntensity", 1.0) as f32]);
            }
            ex.ssr = flag(&a, "screenSpaceReflections", false);
            if a.str("renderer").as_deref() == Some("pathtrace") {
                ex.path = Some(crate::pathtrace::PathOpts {
                    samples: a.num("pathSamples", 64.0).clamp(1.0, 65536.0) as u32,
                    bounces: a.num("maxBounces", 4.0).clamp(1.0, 64.0) as u32,
                    denoise: flag(&a, "denoise", true),
                    noise: self.path_noise,
                });
            }
            focal_mm = match a.opt("focalLength") {
                Some(f) if vertical => f as f32,
                _ => camera::lens_of_fov(Self::cam_fov(&a, base), sensor),
            };
            let pose = Self::cam_pose(g, lights, ci, 0, base);
            ex.bar.target = pose.target.map(|t| (t - pose.eye()).length());
            ex.origin = origin_about(pose.eye());
            cp = pose.about(ex.origin);
            ex.exposure = 2f32.powf(a.num("exposure", 0.0) as f32);
            ex.lens_k1 = a.num("lensDistortion", 0.0) as f32;
            dof_on = flag(&a, "depthOfField", false);
            fstop = a.num("fStop", 2.8) as f32;
            focus = a.num("focusDistance", 1000.0) as f32;
            blades = a.num("apertureBlades", 0.0) as u32;
            focus_target = a.str("focusTarget").and_then(|t| ref_id(g, &n.scope, &t));
        }
        let mut view = camera::resolve(&cp, base[0], base[1]);
        // as camera::resolve frames it, in binary64
        let fov = f64::from(cp.fov.clamp(0.1, 179.0));
        ex.bar.focal_px = f64::from(base[0]) / 2.0 / (fov.to_radians() / 2.0).tan();
        ex.bar.ortho_height = f64::from(cp.ortho_height.unwrap_or(base[1]).max(1e-3));
        let mut size = frame;
        if let Some(o) = view_override {
            // keep the viewport camera's eye; turn to the face and square the frustum
            let cam_to_world = view.view.inverse();
            let right = cam_to_world.transform_vector3(Vec3::X).normalize_or(Vec3::X);
            let eye = view.eye + right * o.eye_shift;
            let rot =
                Mat4::from_cols(cam_to_world.x_axis, cam_to_world.y_axis, cam_to_world.z_axis, glam::Vec4::W) * o.face;
            let face_view = (Mat4::from_translation(eye) * rot).inverse();
            let side = frame[0].max(1.0);
            let zoom = camera::zoom(side, o.fov);
            let (n, f) = (view.near, view.far);
            let proj = camera::perspective(zoom, side, side, n, f);
            view = CameraView {
                view: face_view,
                proj,
                eye,
                focal_px: zoom,
                near: n,
                far: f,
                orthographic: false,
                depth: view.depth,
            };
            size = [side, side];
        }
        if dof_on && !view.orthographic {
            if let Some(t) = focus_target.and_then(|t| Self::target_point(g, lights, &t)) {
                focus = view.depth_of((t - ex.origin).as_vec3()).max(1.0);
            }
            ex.dof = Some(Dof {
                // the circle of confusion is measured on the sensor gate the lens is fitted to
                coc_scale: if vertical {
                    camera::coc_scale(focal_mm, fstop, sensor_h, size[1])
                } else {
                    camera::coc_scale(focal_mm, fstop, sensor, size[0])
                },
                focus,
                max_coc: (size[0] / 40.0).clamp(4.0, 48.0),
                blades,
            });
        }
        (view, ex, size)
    }

    fn working_color(&self, v: Option<Value>, d: [f64; 4]) -> [f32; 4] {
        let c = match v {
            Some(Value::Color(c)) => self.working.from_literal(c),
            Some(Value::Str(s)) if s.starts_with("token:") => {
                self.tokens.get(&s[6..]).map(|c| self.working.from_literal(*c)).unwrap_or(d)
            }
            _ => d,
        };
        let l = self.working.to_linear([c[0], c[1], c[2]]);
        [l[0] as f32, l[1] as f32, l[2] as f32, c[3] as f32]
    }

    /// Linear sRGB → linear working values.
    fn lin_srgb(&self, c: [f32; 3]) -> [f32; 3] {
        let s = self.working.from_linear_srgb([c[0] as f64, c[1] as f64, c[2] as f64, 1.0]);
        let l = self.working.to_linear([s[0], s[1], s[2]]);
        [l[0] as f32, l[1] as f32, l[2] as f32]
    }

    fn literal_linear(&self, c: [f64; 4]) -> [f64; 4] {
        let s = self.working.from_literal(c);
        let l = self.working.to_linear([s[0], s[1], s[2]]);
        [l[0], l[1], l[2], s[3]]
    }

    fn map_texture(
        &mut self,
        plan: &mut Plan,
        base: &std::path::Path,
        uri: &str,
        srgb: bool,
        owner: &str,
    ) -> Option<Arc<crate::three::TexGpu>> {
        let path = match sr_model::assets::resolve(uri, base) {
            sr_model::assets::Resolved::Local(p) => p,
            sr_model::assets::Resolved::Remote(u) => {
                plan.stats.errors.push(format!("{owner}: remote texture {u} is not fetched while rendering"));
                return None;
            }
        };
        let key = format!("{}|{srgb}", path.display());
        if let Some(t) = self.three_engine().textures.get(&key) {
            return Some(t.clone());
        }
        match sr_media::still::open(&path) {
            Ok(still) => {
                let img = still.image.to_rgba8();
                let t = self.three_engine().upload_rgba8(img.width(), img.height(), img.as_raw(), srgb);
                self.three_engine().textures.insert(key, t.clone());
                Some(t)
            }
            Err(e) => {
                plan.stats.errors.push(format!("{owner}: cannot read texture {}: {e}", path.display()));
                None
            }
        }
    }

    /// A material map read from a generator or image asset named `#id` (SREP 71, Semantics 3). An image asset is its
    /// file. A generator is its picture at its declared size and the frame's time, turned into the 8-bit display-sRGB
    /// pixels an image file has, so that a colour slot decodes it to linear and a data slot reads its code values, as
    /// for a file.
    fn asset_map_texture(
        &mut self,
        plan: &mut Plan,
        ctx: &Ctx,
        doc: u16,
        asset: &str,
        srgb: bool,
        owner: &str,
    ) -> Option<Arc<crate::three::TexGpu>> {
        // an asset of the material's own document, `doc` (an include's own, never the including
        // document's of the same id), with that document's directory for its file
        let found =
            ctx.p.doc_scene(doc).and_then(|s| s.assets.as_ref()?.children.iter().find(|c| c.id() == Some(asset)));
        let Some(a) = found else {
            plan.stats.errors.push(format!("{owner}: material map #{asset} names no asset"));
            return None;
        };
        match a {
            m::AssetsChild::Image(img) => {
                let base = ctx.p.doc_base(doc);
                let (src, _, _) = self.representation(
                    &img.representations,
                    &img.src,
                    img.proxy.as_deref(),
                    img.color_space,
                    img.transfer,
                );
                self.map_texture(plan, &base, src, srgb, owner)
            }
            m::AssetsChild::Generator(gen) => {
                let gen = gen.clone();
                let key = ctx.p.doc_key(doc, &gen.id);
                let (hash, [w, h], texels) = self.generator_texels(plan, ctx.p, ctx.g, &key, &gen);
                let prefix = format!("genmap:{key}|{srgb}|");
                let key = format!("{prefix}{hash:016x}");
                if let Some(t) = self.three_engine().textures.get(&key) {
                    return Some(t.clone());
                }
                let mut rgba = Vec::with_capacity(texels.len() * 4);
                for px in &texels {
                    let a = px[3].clamp(0.0, 1.0);
                    let straight = if a > 0.0 { [px[0] / a, px[1] / a, px[2] / a] } else { [0.0; 3] };
                    let d = self.working.to_display_srgb(straight.map(|v| v as f64));
                    rgba.extend(d.map(|v| (v.clamp(0.0, 1.0) * 255.0).round() as u8));
                    rgba.push((a * 255.0).round() as u8);
                }
                let engine = self.three_engine();
                // an animated generator is a new picture every frame: keep only the current one
                engine.textures.retain(|k, _| !k.starts_with(&prefix));
                let t = engine.upload_rgba8(w, h, &rgba, srgb);
                engine.textures.insert(key, t.clone());
                Some(t)
            }
            other => {
                plan.stats.errors.push(format!(
                    "{owner}: material map #{asset} is a {} asset, not a generator or an image",
                    other.element_name()
                ));
                None
            }
        }
    }

    /// The material `id` of document `doc` (animated values at this frame) with its maps: the material a node of that
    /// document names. An include merges its document's materials under the include's namespace and renames
    /// every reference to them, so a node inside an include finds its own document's material, never the including
    /// document's of the same id; its animated values are keyed `ns/id` ([`sr_eval::Program::doc_key`]) and its map
    /// files are relative to its own document.
    fn document_material(&mut self, plan: &mut Plan, ctx: &Ctx, doc: u16, id: &str) -> Option<(MaterialParams, Maps)> {
        let mat = ctx.p.doc_scene(doc)?.materials.as_ref()?.materials.iter().find(|m| m.id == id)?;
        let a = Attrs { e: mat as &dyn Element, props: element_props(ctx.g, &ctx.p.doc_key(doc, id)) };
        let base = ctx.p.doc_base(doc);
        let col = |r: &Self, n: &str, d: [f64; 4]| r.working_color(a.paint(n), r.literal_linear(d));
        let mut p = MaterialParams {
            base_color: col(self, "baseColor", [1.0; 4]),
            metallic: a.num("metallic", 0.0) as f32,
            roughness: a.num("roughness", 0.5) as f32,
            emissive: {
                let e = col(self, "emissive", [0.0, 0.0, 0.0, 1.0]);
                [e[0], e[1], e[2]]
            },
            emissive_strength: a.num("emissiveStrength", 1.0) as f32,
            opacity: a.num("opacity", 1.0) as f32,
            alpha_mode: match a.str("alphaMode").as_deref() {
                Some("mask") => AlphaMode::Mask,
                Some("blend") => AlphaMode::Blend,
                _ => AlphaMode::Opaque,
            },
            alpha_cutoff: a.num("alphaCutoff", 0.5) as f32,
            double_sided: flag(&a, "doubleSided", false),
            unlit: flag(&a, "unlit", false),
            clearcoat: a.num("clearcoat", 0.0) as f32,
            clearcoat_roughness: a.num("clearcoatRoughness", 0.0) as f32,
            transmission: a.num("transmission", 0.0) as f32,
            ior: a.num("ior", 1.5) as f32,
            thickness: a.num("thickness", 0.0) as f32,
            attenuation_color: {
                let c = col(self, "attenuationColor", [1.0; 4]);
                [c[0], c[1], c[2]]
            },
            attenuation_distance: a.opt("attenuationDistance").map(|v| v as f32).unwrap_or(f32::INFINITY),
            sheen_color: {
                let c = col(self, "sheenColor", [0.0, 0.0, 0.0, 1.0]);
                [c[0], c[1], c[2]]
            },
            sheen_roughness: a.num("sheenRoughness", 0.0) as f32,
            specular: a.num("specular", 1.0) as f32,
            specular_color: {
                let c = col(self, "specularColor", [1.0; 4]);
                [c[0], c[1], c[2]]
            },
            iridescence: a.num("iridescence", 0.0) as f32,
            iridescence_ior: a.num("iridescenceIor", 1.3) as f32,
            anisotropy: a.num("anisotropy", 0.0) as f32,
            anisotropy_rotation: (a.num("anisotropyRotation", 0.0) as f32).to_radians(),
            dispersion: a.num("dispersion", 0.0) as f32,
            normal_scale: a.num("normalScale", 1.0) as f32,
            unevenness: a.num("unevenness", 0.0) as f32,
            unevenness_scale: a.num("unevennessScale", 8.0) as f32,
            unevenness_seed: a.num("unevennessSeed", 0.0) as u32,
            displacement_scale: a.num("displacementScale", 0.0) as f32,
            uv_scale: [a.num("uvScaleX", 1.0) as f32, a.num("uvScaleY", 1.0) as f32],
            subsurface: a.num("subsurface", 0.0) as f32,
            subsurface_color: {
                let c = col(self, "subsurfaceColor", [0.8, 0.8, 0.8, 1.0]);
                [c[0], c[1], c[2]]
            },
            subsurface_radius: a.num("subsurfaceRadius", 10.0) as f32,
            subsurface_radius_scale: a
                .nums("subsurfaceRadiusScale")
                .filter(|v| v.len() == 3)
                .map(|v| [v[0] as f32, v[1] as f32, v[2] as f32])
                .unwrap_or([1.0, 0.5, 0.25]),
            ..Default::default()
        };
        let mut maps: Maps = Default::default();
        for (slot, name, srgb) in [
            (0, "baseColorMap", true),
            (1, "normalMap", false),
            (2, "metallicRoughnessMap", false),
            (3, "occlusionMap", false),
            (4, "emissiveMap", true),
            (5, "displacementMap", false),
        ] {
            if let Some(uri) = a.str(name) {
                maps[slot] = match uri.trim().strip_prefix('#') {
                    // a generator or image asset of the document (SREP 71)
                    Some(asset) => self.asset_map_texture(plan, ctx, doc, asset, srgb, id),
                    None => self.map_texture(plan, &base, &uri, srgb, id),
                };
            }
        }
        if let Some(uri) = a.str("materialX") {
            let path = match sr_model::assets::resolve(&uri, &base) {
                sr_model::assets::Resolved::Local(p) => p,
                sr_model::assets::Resolved::Remote(_) => base.join(&uri),
            };
            let key = path.display().to_string();
            let parsed = self.mtlx.entry(key).or_insert_with(|| Arc::new(sr_3d::mtlx::load(&path))).clone();
            match &*parsed {
                Ok(mx) => {
                    let mut q = mx.params.clone();
                    q.uv_scale = p.uv_scale;
                    q.double_sided = p.double_sided;
                    // MaterialX colours are linear sRGB; bring them into the working primaries
                    for c in [
                        &mut q.base_color[..3],
                        &mut q.emissive[..],
                        &mut q.sheen_color[..],
                        &mut q.attenuation_color[..],
                        &mut q.specular_color[..],
                    ] {
                        let l = self.lin_srgb([c[0], c[1], c[2]]);
                        c.copy_from_slice(&l);
                    }
                    p = q;
                    // MaterialX resolves filenames against its document already.
                    // Joining that directory again duplicates relative prefixes.
                    let dir = std::path::Path::new(".");
                    if let Some(f) = &mx.base_color_map {
                        maps[0] = self.map_texture(plan, dir, &f.display().to_string(), true, id);
                    }
                    if let Some(f) = &mx.normal_map {
                        maps[1] = self.map_texture(plan, dir, &f.display().to_string(), false, id);
                    }
                    if let Some(f) = &mx.roughness_map {
                        // a roughness image drives the green channel of the metallic-roughness slot
                        maps[2] = self.map_texture(plan, dir, &f.display().to_string(), false, id);
                        p.metallic = 0.0;
                    }
                    for (slot, texture) in mx.generated_maps.iter().enumerate() {
                        if let Some(texture) = texture {
                            let key = format!("mtlx:{}:{slot}", path.display());
                            maps[slot] = Some(match self.three_engine().textures.get(&key) {
                                Some(texture) => texture.clone(),
                                None => {
                                    let uploaded = self.three_engine().upload_texture(texture);
                                    self.three_engine().textures.insert(key, uploaded.clone());
                                    uploaded
                                }
                            });
                        }
                    }
                    for w in &mx.warnings {
                        plan.stats.unsupported.push(format!("{id}: {w}"));
                    }
                }
                Err(e) => plan.stats.errors.push(format!("{id}: {e}")),
            }
        }
        Some((p, maps))
    }

    /// The mesh of a clay object, re-extracted when its blobs, finish or boil frame change: the one the evaluator
    /// attached when there is one ([`sr_eval::solid::attach_clay`]), otherwise extracted here.
    fn clay_mesh(&mut self, n: &sr_eval::FrameNode) -> Option<Arc<crate::three::MeshGpu>> {
        let (spec, key) = match &n.clay_mesh {
            Some(made) => (None, made.key),
            None => {
                let spec = sr_eval::solid::clay(n);
                let key = sr_eval::solid::clay_key(&spec, n);
                (Some(spec), key)
            }
        };
        let key = format!("clay|{}|{key:016x}", n.id);
        if let Some(m) = self.three_engine().meshes.get(&key) {
            return Some(m.clone());
        }
        let surface = match (&n.clay_mesh, spec) {
            (Some(made), _) => made.mesh.clone(),
            (None, Some(spec)) => sr_eval::solid::extract_clay(&spec, n),
            (None, None) => unreachable!("a key without an attached mesh comes with its inputs"),
        };
        if surface.1.is_empty() {
            return None;
        }
        let m = self.three_engine().upload_mesh_shared(surface);
        if let Some(old) = self.clay_keys.insert(n.id.clone(), key.clone()) {
            self.three_engine().meshes.remove(&old);
        }
        self.three_engine().meshes.insert(key, m.clone());
        Some(m)
    }

    fn primitive_mesh(
        &mut self,
        plan: &mut Plan,
        ctx: &Ctx,
        n: &sr_eval::FrameNode,
    ) -> Option<Arc<crate::three::MeshGpu>> {
        if n.kind == "ocean" {
            let Some(surface) = &n.sim_ocean else {
                // a failed solver is already reported as an error with its cause
                if !ctx.g.failed(&n.id) {
                    plan.stats.errors.push(format!("{}: ocean evaluation produced no surface", n.id));
                }
                return None;
            };
            if surface.mesh.indices.is_empty() {
                return None;
            }
            let vertex_bytes = surface.mesh.vertices.len() as u64 * std::mem::size_of::<sr_3d::Vertex>() as u64;
            let index_bytes = surface.mesh.indices.len() as u64 * 4;
            let cap = self.gpu.device.limits().max_buffer_size;
            if vertex_bytes > cap || index_bytes > cap {
                plan.stats.errors.push(format!("{}: ocean surface exceeds device buffer limits", n.id));
                return None;
            }
            return Some(self.three_engine().upload_mesh(&surface.mesh.vertices, &surface.mesh.indices));
        }
        let a = attrs(n);
        let kind = primitive_kind(n);
        let r = a.num("radius", 50.0) as f32;
        let segs = a.num("segments", 32.0).clamp(3.0, 512.0) as u32;
        let (w, hh) = (a.opt("width").map(|v| v as f32).unwrap_or(2.0 * r), a.opt("height").map(|v| v as f32));
        let depth = a.num("depth", 10.0) as f32;
        let bevel = a.num("bevel", 0.0) as f32;
        if kind == "clay" {
            return self.clay_mesh(n);
        }
        // a parametric surface or heightfield is the mesh the evaluator sampled at this time (SREP 70), and so is an
        // axes object's axis lines and plot tubes (the plots draft); none when its expressions did not compile, which
        // validation reports
        if matches!(kind.as_str(), "parametric" | "heightfield" | "axes") {
            let pm = n.param_mesh.as_ref()?;
            if pm.mesh.indices.is_empty() {
                return None;
            }
            if let Some((key, m)) = self.three_engine().param_meshes.get(&n.id) {
                if *key == pm.key {
                    return Some(m.clone());
                }
            }
            let m = self.three_engine().upload_mesh(&pm.mesh.vertices, &pm.mesh.indices);
            self.three_engine().param_meshes.insert(n.id.clone(), (pm.key, m.clone()));
            return Some(m);
        }
        let spheroid = (kind == "planet").then(|| planet_spheroid(ctx, &a));
        let key = match kind.as_str() {
            "planet" => format!("planet|{spheroid:?}|{segs}"),
            "text" => format!(
                "text|{}|{:?}|{:?}|{depth}|{bevel}|{}",
                n.text.as_deref().or(a.str("text").as_deref()).unwrap_or(""),
                a.str("font"),
                hh,
                a.num("tracking", 0.0)
            ),
            "extrude" => format!("extrude|{}|{depth}|{bevel}", a.str("path").unwrap_or_default()),
            other => format!("{other}|{r}|{segs}|{w}|{hh:?}|{depth}"),
        };
        if let Some(m) = self.three_engine().meshes.get(&key) {
            return Some(m.clone());
        }
        let prim = match kind.as_str() {
            "sphere" => Ok(sr_3d::prim::sphere(r, segs)),
            "box" => Ok(sr_3d::prim::cuboid(w, hh.unwrap_or(2.0 * r), depth)),
            // a plane is a grid of `segments` × `segments` quads: a displacement map needs its vertices to move
            "plane" => {
                Ok(sr_3d::prim::plane(w, hh.unwrap_or(2.0 * r), a.num("segments", 32.0).clamp(1.0, 1024.0) as u32))
            }
            "cylinder" => Ok(sr_3d::prim::cylinder(r, r, hh.unwrap_or(2.0 * r), segs)),
            "cone" => Ok(sr_3d::prim::cylinder(0.0, r, hh.unwrap_or(2.0 * r), segs)),
            // tube radius: half the height, else 0.35 of the ring radius
            "torus" => Ok(sr_3d::prim::torus(r, hh.map(|h| h * 0.5).unwrap_or(0.35 * r).min(r), segs)),
            "capsule" => Ok(sr_3d::prim::capsule(r, hh.unwrap_or(4.0 * r).max(2.0 * r), segs)),
            "extrude" => a
                .str("path")
                .ok_or_else(|| "extrude without @path".to_string())
                .and_then(|d| sr_3d::prim::path_polygons(&d, 0.25))
                .and_then(|polys| sr_3d::prim::extrude(&polys, depth, bevel)),
            "text" => {
                let text = n.text.as_deref().map(str::to_string).or(a.str("text")).unwrap_or_default();
                let size = hh.unwrap_or(100.0) as f64;
                let mut tc = std::mem::take(&mut self.text);
                let polys = crate::text::outline_polygons(
                    &mut tc,
                    ctx.p,
                    &text,
                    a.str("font").as_deref(),
                    size,
                    a.num("tracking", 0.0),
                    0.25,
                );
                self.text = tc;
                let mut polys: Vec<Vec<glam::Vec2>> = polys
                    .into_iter()
                    .map(|p| p.into_iter().map(|q| glam::Vec2::new(q[0] as f32, q[1] as f32)).collect())
                    .collect();
                // centre the block on the object's origin
                let (lo, hi) = polys
                    .iter()
                    .flatten()
                    .fold((glam::Vec2::splat(f32::MAX), glam::Vec2::splat(f32::MIN)), |(l, h), p| {
                        (l.min(*p), h.max(*p))
                    });
                let c = (lo + hi) * 0.5;
                polys.iter_mut().flatten().for_each(|p| *p -= c);
                sr_3d::prim::extrude(&polys, depth, bevel)
            }
            "planet" => match spheroid {
                Some(Ok((ra, f))) => sr_3d::prim::spheroid(ra as f32, f as f32, segs).map_err(|e| e.to_string()),
                Some(Err(e)) => Err(e.to_string()),
                None => Err("a planet without its spheroid".into()),
            },
            "mesh" => return None,
            other => Err(format!("unknown primitive {other}")),
        };
        match prim {
            Ok(p) => {
                let m = self.three_engine().upload_mesh(&p.vertices, &p.indices);
                self.three_engine().meshes.insert(key, m.clone());
                Some(m)
            }
            Err(e) => {
                plan.stats.errors.push(format!("{}: {e}", n.id));
                None
            }
        }
    }

    fn mesh_asset(&mut self, plan: &mut Plan, ctx: &Ctx, n: &sr_eval::FrameNode) -> Option<(String, LoadedMesh)> {
        match sr_eval::mesh_sequence::sample(ctx.p, n) {
            Ok(Some(sequence)) => {
                if let Some(model) = &sequence.frame.model {
                    let limits = self.gpu.device.limits();
                    if model.primitives.iter().any(|p| {
                        p.vertices.len() as u64 * std::mem::size_of::<sr_3d::Vertex>() as u64 > limits.max_buffer_size
                            || p.indices.len() as u64 * 4 > limits.max_buffer_size
                    }) || model.textures.iter().any(|t| {
                        t.width > limits.max_texture_dimension_2d || t.height > limits.max_texture_dimension_2d
                    }) {
                        plan.stats
                            .errors
                            .push(format!("{}: mesh sequence exceeds device geometry/texture limits", n.id));
                        return None;
                    }
                    for warning in &model.warnings {
                        plan.stats.unsupported.push(format!("{}: {warning}", n.id));
                    }
                }
                let prefix = format!("mesh-sequence:{}|", n.id);
                let key = format!("{prefix}{}|", sequence.key);
                let engine = self.three_engine();
                engine.meshes.retain(|k, _| !k.starts_with(&prefix) || k.starts_with(&key));
                engine.textures.retain(|k, _| !k.starts_with(&prefix) || k.starts_with(&key));
                return Some((key, LoadedMesh::Sequence(sequence)));
            }
            Ok(None) => {}
            Err(e) => {
                plan.stats.errors.push(format!("{}: {e}", n.id));
                return None;
            }
        }
        let a = attrs(n);
        let id = a.str("mesh")?;
        let key = n.asset.as_deref().map(str::to_string).unwrap_or_else(|| id.clone());
        let Some((AssetsChild::Mesh(ma), doc)) = self.asset(ctx.p, &key) else {
            plan.stats.errors.push(format!("{}: mesh asset {id} not found", n.id));
            return None;
        };
        let base = ctx.p.base_dirs.get(doc).cloned().unwrap_or_default();
        let selected =
            sr_model::assets::select_representation(&[], ma.proxy.as_deref(), self.representation.as_deref());
        let path = match sr_model::assets::resolve(selected.map_or(ma.src.as_str(), |s| s.src), &base) {
            sr_model::assets::Resolved::Local(p) => p,
            sr_model::assets::Resolved::Remote(u) => {
                plan.stats.errors.push(format!("{}: remote mesh {u} is not fetched while rendering", n.id));
                return None;
            }
        };
        let key = path.display().to_string();
        let fmt = if selected.is_some() { None } else { ma.format.map(|f| f.to_string()) };
        let asset = self.three_assets.entry(key.clone()).or_insert_with(|| shared_asset(&path, fmt.as_deref())).clone();
        match &*asset {
            Ok(Asset::Model(m)) => {
                for w in &m.warnings {
                    let msg = format!("{id}: {w}");
                    if !plan.stats.unsupported.contains(&msg) {
                        plan.stats.unsupported.push(msg);
                    }
                }
            }
            Ok(Asset::Splats(_)) => {}
            Err(e) => plan.stats.errors.push(format!("{}: {e}", n.id)),
        }
        Some((key, LoadedMesh::Static(asset)))
    }

    /// Draws of one 3D object.
    /// A missing cache is distinct from a malformed or unreadable cache. Keep
    /// immutable frames shared across instances and bounded by bytes and entries.
    fn volume_cache(
        &mut self,
        path: &std::path::Path,
        format: &str,
    ) -> Result<Option<Arc<sr_volume::Volume>>, sr_volume::Error> {
        let key = (path.to_owned(), format.to_owned());
        if let Some(cached) = self.volumes.asset(&key) {
            return cached.map_err(|e| sr_volume::Error::Io(std::io::Error::other(e)));
        }
        let loaded = (|| {
            let file = match std::fs::File::open(path) {
                Ok(file) => file,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
                Err(e) => {
                    return Err(sr_volume::Error::Io(std::io::Error::new(e.kind(), format!("{}: {e}", path.display()))))
                }
            };
            let cap = self.gpu.device.limits().max_storage_buffer_binding_size.min(128 << 20);
            let limits =
                sr_volume::CacheLimits { max_bytes: cap, max_bricks: (cap / 2060) as usize, ..Default::default() };
            let reader = std::io::BufReader::new(file);
            let decoded = match format {
                "srvol" => sr_volume::Volume::read(reader, limits),
                "openvdb" => sr_volume::openvdb::read(reader, limits),
                _ => Err(sr_volume::Error::Invalid("unsupported volume format")),
            };
            decoded
                .map(|v| Some(Arc::new(v)))
                .map_err(|e| sr_volume::Error::Io(std::io::Error::other(format!("{}: {e}", path.display()))))
        })();
        let bytes = loaded.as_ref().ok().and_then(|v| v.as_ref()).map_or(0, |v| v.bytes());
        let budget = self.volume_cache_budget();
        self.volumes.insert_asset(key, loaded.as_ref().cloned().map_err(ToString::to_string), bytes, budget);
        loaded
    }

    fn baked_volume(
        &mut self,
        path: &std::path::Path,
        sha: &str,
        time: f64,
        interpolation: sr_volume::sequence::Interpolation,
        advect: bool,
    ) -> Result<sr_volume::sequence::TimedFramePair, sr_volume::Error> {
        let cap = self.gpu.device.limits().max_storage_buffer_binding_size.min(128 << 20);
        let limits = sr_volume::bake::BakeLimits {
            frame: sr_volume::CacheLimits { max_bytes: cap, max_bricks: (cap / 2060) as usize, ..Default::default() },
            ..Default::default()
        };
        let key = (path.to_owned(), sha.to_owned());
        let sequence = match self.baked_sequences.get(&key) {
            Some(sequence) => sequence.clone(),
            None => {
                let sequence = Arc::new(sr_volume::bake::BakedSequence::open(path, Some(sha), limits)?);
                // Each manifest is at most 4 MB; keep at most eight resident.
                if self.baked_sequences.len() >= 8 {
                    self.baked_sequences.clear();
                }
                self.baked_sequences.insert(key, sequence.clone());
                sequence
            }
        };
        let budget = self.volume_cache_budget();
        let volumes = &mut self.volumes;
        let load = |frame: &sr_volume::bake::BakedFrame| {
            let key = (sequence.directory().to_owned(), frame.sha256());
            if let Some(volume) = volumes.baked(&key) {
                return Ok(volume);
            }
            let volume = frame.read(sequence.directory(), limits.frame)?;
            let bytes = volume.bytes();
            if bytes > 256 << 20 {
                return Err(sr_volume::Error::Limit("baked frame resident bytes"));
            }
            volumes.insert_baked(key, volume.clone(), bytes, budget);
            Ok(volume)
        };
        if advect {
            sequence.load_timed_with(time, interpolation, 256 << 20, load)
        } else {
            sequence
                .load_with(time, interpolation, 256 << 20, load)
                .map(|frames| sr_volume::sequence::TimedFramePair { frames, elapsed: [0.; 2] })
        }
    }

    fn volume_draw(&mut self, ctx: &Ctx, j: usize, opacity: f32) -> Result<Option<crate::volume::VolumeDraw>, String> {
        use sr_volume::medium::{Bounds, March, Medium, Optical, Phase};
        use sr_volume::sequence::{FramePair, Interpolation, MissingFrame, Sequence, TimedFramePair};
        let n = &ctx.g.nodes[j];
        let a = attrs(n);
        let (timed, label, channel, temperature_channel, bounds, velocity_channels) = if let Some(native) =
            &n.sim_volume
        {
            (
                TimedFramePair {
                    frames: FramePair {
                        first: Some(native.data.clone()),
                        second: Some(native.data.clone()),
                        blend: 0.0,
                    },
                    elapsed: [0.; 2],
                },
                n.id.to_string(),
                "density".to_string(),
                Some("temperature".to_string()),
                None,
                None,
            )
        } else {
            let id = a.str("volume").ok_or("volume primitive requires @volume")?;
            let key = n.asset.as_deref().unwrap_or(&id);
            let Some((AssetsChild::Volume(asset), doc)) = self.asset(ctx.p, key) else {
                return Err(format!("volume asset {id} not found"));
            };
            let a = Attrs { e: asset, props: None };
            let base = ctx.p.base_dirs.get(doc).cloned().unwrap_or_default();
            let mut read = |src: &str| match sr_model::assets::resolve(src, &base) {
                sr_model::assets::Resolved::Local(path) => self.volume_cache(&path, asset.format.as_str()),
                sr_model::assets::Resolved::Remote(_) => {
                    Err(sr_volume::Error::Invalid("remote volume must be resolved before rendering"))
                }
            };
            let advect = asset.interpolation.as_str() == "advect";
            let frames = if asset.format.as_str() == "srvseq" {
                let sha = asset.sha256.as_ref().ok_or("srvseq requires a manifest SHA-256")?.to_string();
                let interpolation =
                    if asset.interpolation.as_str() != "hold" { Interpolation::Linear } else { Interpolation::Hold };
                match sr_model::assets::resolve(&asset.src, &base) {
                    sr_model::assets::Resolved::Local(path) => self
                        .baked_volume(&path, &sha, ctx.g.time, interpolation, advect)
                        .map_err(|e| format!("{}: {e}", path.display()))?,
                    sr_model::assets::Resolved::Remote(_) => {
                        return Err("remote volume bake must be resolved before rendering".into())
                    }
                }
            } else if let (Some(first), Some(last)) = (a.opt("first"), a.opt("last")) {
                let interpolation =
                    if asset.interpolation.as_str() != "hold" { Interpolation::Linear } else { Interpolation::Hold };
                let missing = match asset.missing_frame.as_str() {
                    "hold" => MissingFrame::Hold,
                    "transparent" => MissingFrame::Transparent,
                    _ => MissingFrame::Error,
                };
                let sequence = Sequence::new(
                    first as i64,
                    last as i64,
                    asset.fps.unwrap_or(ctx.p.fps).as_f64(),
                    interpolation,
                    missing,
                )
                .map_err(|e| e.to_string())?;
                let object = attrs(n);
                let time = n.local_time * object.num("animationSpeed", 1.0) + object.num("animationOffset", 0.0);
                let load = |frame| {
                    let src = sr_model::assets::sequence_frame(&asset.src, frame)
                        .ok_or(sr_volume::Error::Invalid("volume sequence src has no valid frame placeholder"))?;
                    read(&src)
                };
                (if advect {
                    sequence.load_timed(time, 256 << 20, load)
                } else {
                    sequence.load(time, 256 << 20, load).map(|frames| TimedFramePair { frames, elapsed: [0.; 2] })
                })
                .map_err(|e| format!("{}: {e}", asset.src))?
            } else {
                let cache = read(&asset.src)
                    .map_err(|e| e.to_string())?
                    .ok_or_else(|| format!("volume {} does not exist", asset.src))?;
                TimedFramePair {
                    frames: FramePair { first: Some(cache.clone()), second: Some(cache), blend: 0.0 },
                    elapsed: [0.; 2],
                }
            };
            let bounds = if a.opt("boundsMinX").is_some() {
                Some(
                    Bounds::new(
                        [a.num("boundsMinX", 0.0), a.num("boundsMinY", 0.0), a.num("boundsMinZ", 0.0)],
                        [a.num("boundsMaxX", 0.0), a.num("boundsMaxY", 0.0), a.num("boundsMaxZ", 0.0)],
                    )
                    .map_err(|e| e.to_string())?,
                )
            } else {
                None
            };
            (
                frames,
                asset.src.clone(),
                a.str("densityGrid").unwrap_or_else(|| "density".into()),
                a.str("temperatureGrid"),
                bounds,
                if advect {
                    Some([
                        a.str("velocityGridX").ok_or("advect requires velocityGridX")?,
                        a.str("velocityGridY").ok_or("advect requires velocityGridY")?,
                        a.str("velocityGridZ").ok_or("advect requires velocityGridZ")?,
                    ])
                } else {
                    None
                },
            )
        };
        let TimedFramePair { frames, elapsed } = timed;
        if frames.first.is_none() && frames.second.is_none() {
            return Ok(None);
        }
        let zero =
            Arc::new(sr_volume::SparseGrid::new(sr_volume::Transform::identity(), 0.0, 0).map_err(|e| e.to_string())?);
        let grid = |frame: &Option<Arc<sr_volume::Volume>>, channel: &str, kind: &str| match frame {
            None => Ok(zero.clone()),
            Some(frame) => {
                frame.shared_grid(channel).ok_or_else(|| format!("volume {} lacks {kind} channel {channel}", label))
            }
        };
        // Validate selected channels even at exact or clamped endpoints.
        let advection = if let Some(channels) = velocity_channels {
            let trace = |frame, dt| {
                let components = [
                    grid(frame, &channels[0], "velocity")?,
                    grid(frame, &channels[1], "velocity")?,
                    grid(frame, &channels[2], "velocity")?,
                ];
                sr_volume::advection::Advection::new(components, dt).map_err(|e| e.to_string())
            };
            Some([trace(&frames.first, elapsed[0])?, trace(&frames.second, elapsed[1])?])
        } else {
            None
        };
        let density = grid(&frames.first, &channel, "density")?;
        let next_density = grid(&frames.second, &channel, "density")?;
        let mut optical = Optical::default();
        let mut march = March { step_size: 1.0, max_steps: 2048 };
        // Declaring a channel is an asset contract even when this instance does
        // not emit thermally. Missing files alone may become transparent.
        let temperature_grids = if let Some(channel) = temperature_channel {
            let first = grid(&frames.first, &channel, "temperature")?;
            let second = grid(&frames.second, &channel, "temperature")?;
            for grid in [&first, &second] {
                if std::iter::once(grid.background())
                    .chain(grid.bricks().flat_map(|(_, v)| v.iter().copied()))
                    .any(|v| v < 0.0)
                {
                    return Err(format!("volume {} has negative kelvin samples in {channel}", label));
                }
            }
            Some((first, second))
        } else {
            None
        };
        let mut temperature = None;
        let mut light_grid = None;
        if let Some(child) = sr_model::element::children(&*n.elem).into_iter().find(|c| c.element_name() == "medium") {
            let key = format!("{}/medium[0]", n.id);
            let props = n.parts.iter().find(|p| *p.key == key).map(|p| &p.props);
            let a = Attrs { e: child, props };
            let white = optical.albedo;
            let albedo =
                self.working_color(a.paint("albedo"), self.literal_linear([white[0], white[1], white[2], 1.0]));
            let emission = self.working_color(a.paint("emissionColor"), self.literal_linear([0.0, 0.0, 0.0, 1.0]));
            optical = Optical {
                density_scale: a.num("densityScale", 1.0),
                extinction: a.num("extinction", 1.0),
                albedo: std::array::from_fn(|i| f64::from(albedo[i])),
                emission: std::array::from_fn(|i| f64::from(emission[i]) * a.num("emissionScale", 0.0)),
                phase: match a.str("phase").as_deref() {
                    None | Some("hg") => Phase::Hg { g: a.num("anisotropy", 0.0) },
                    Some("rayleigh") => Phase::Rayleigh,
                    Some("draine") => Phase::Draine { g: a.num("anisotropy", 0.0), alpha: a.num("phaseAlpha", 1.0) },
                    Some("fog") => Phase::Fog { diameter: a.num("dropletDiameter", 10.0) },
                    Some(other) => return Err(format!("medium phase=\"{other}\" is not a phase function")),
                },
                scatter_bounces: a.num("scatterBounces", 1.0) as u32,
            };
            march = March { step_size: a.num("stepSize", 1.0), max_steps: a.num("maxSteps", 2048.0) as u32 };
            if a.str("lighting").as_deref() == Some("grid") {
                light_grid = Some((
                    a.num("lightGridCell", 1.0) as u32,
                    a.num("lightGridDomeDirections", 64.0) as u32,
                    a.num("lightGridMemoryMiB", 128.0) as u64,
                ));
            }
            if flag(&a, "blackbody", false) {
                let (first, second) = temperature_grids.as_ref().ok_or("blackbody requires temperatureGrid")?;
                temperature =
                    Some((first.clone(), second.clone(), a.num("temperatureScale", 1.0), a.num("emissionScale", 0.0)));
            }
        }
        optical.density_scale *= f64::from(opacity);
        let world = rebase_d(Self::world3(ctx.g, doc_lights(ctx.p), j, 0), self.origin3);
        let transform = sr_volume::Transform::new(world.to_cols_array()).map_err(|e| e.to_string())?;
        let mut medium = Medium::new(density, bounds, transform, optical).map_err(|e| e.to_string())?;
        let mut next_temperature = None;
        if let Some((grid, next, scale, emission_scale)) = temperature {
            medium = medium.with_temperature(grid, scale, emission_scale).map_err(|e| e.to_string())?;
            next_temperature = Some(next);
        }
        let same = matches!((&frames.first,&frames.second),(Some(a),Some(b)) if Arc::ptr_eq(a,b));
        // Content-addressed bakes may share storage for different sample times.
        // Only identical timing, not identical storage, freezes a moving pair.
        let moving = advection.as_ref().is_some_and(|traces| traces.iter().any(|t| t.elapsed() != 0.0));
        if frames.blend > 0.0 && (!same || moving) {
            medium = medium.with_next_frame(next_density, next_temperature, frames.blend).map_err(|e| e.to_string())?;
            if let Some([first, second]) = advection {
                medium = medium.with_advection(first, second).map_err(|e| e.to_string())?;
            }
        }
        let thermal_color = glam::DMat3::from_cols(
            Vec3::from_array(self.lin_srgb([1.0, 0.0, 0.0])).as_dvec3(),
            Vec3::from_array(self.lin_srgb([0.0, 1.0, 0.0])).as_dvec3(),
            Vec3::from_array(self.lin_srgb([0.0, 0.0, 1.0])).as_dvec3(),
        );
        let mut draw = crate::volume::VolumeDraw::new(Arc::new(medium), march)?.with_thermal_color(thermal_color)?;
        if let Some((cell, directions, memory)) = light_grid {
            draw = draw.with_light_grid(cell, directions, memory)?;
        }
        Ok(Some(draw.with_shadows(flag(&attrs(n), "castShadow", true), flag(&attrs(n), "receiveShadow", true))))
    }

    /// Draws of one 3D object.
    #[allow(clippy::too_many_arguments)]
    fn object_draws(
        &mut self,
        plan: &mut Plan,
        ctx: &Ctx,
        j: usize,
        opacity: f32,
        draws: &mut Vec<Draw3>,
        splats: &mut Vec<SplatDraw>,
    ) {
        let g = ctx.g;
        let n = &g.nodes[j];
        if let Some(fracture) = &n.fracture {
            self.fracture_draws3(plan, ctx, j, fracture, opacity, draws);
            return;
        }
        let world = self.rebased(Self::world3(g, doc_lights(ctx.p), j, 0));
        let draw_start = draws.len();
        let splat_start = splats.len();
        self.object_draws_at(plan, ctx, j, n, world, opacity, draws, splats);
        let deformation = (|| -> Result<(), String> {
            let Some(crater) = sr_eval::crater::at(n)? else { return Ok(()) };
            if splats.len() != splat_start {
                return Err("craters require triangle surfaces, not Gaussian splats".into());
            }
            if crater.progress == 0. {
                return Ok(());
            }
            let bytes = draws[draw_start..]
                .iter()
                .try_fold(0usize, |total, draw| {
                    draw.mesh
                        .cpu()
                        .0
                        .len()
                        .checked_mul(std::mem::size_of::<sr_3d::Vertex>())
                        .and_then(|b| total.checked_add(b))
                })
                .ok_or("crater vertex memory overflow")?;
            if bytes > crater.max_bytes {
                return Err("crater draw vertices exceed memory budget".into());
            }
            let inverse = world.as_dmat4().inverse();
            for draw in &mut draws[draw_start..] {
                let transform = inverse * draw.model.as_dmat4();
                let vertices =
                    crater.kernel.deform_in(draw.mesh.cpu().0, transform, crater.progress, crater.max_bytes)?;
                let mesh = match &draw.mesh {
                    MeshSrc::Cached(mesh) | MeshSrc::Deformed(_, mesh) => mesh.clone(),
                };
                draw.mesh = MeshSrc::Deformed(vertices, mesh);
            }
            Ok(())
        })();
        if let Err(error) = deformation {
            draws.truncate(draw_start);
            splats.truncate(splat_start);
            plan.stats.errors.push(format!("{}: {error}", n.id));
        }
        if n.kind == "ocean" {
            if let Some(sea) = &n.sim_ocean {
                let config =
                    sr_model::element::children(&*n.elem).into_iter().find(|e| e.element_name() == "whitewater");
                for (i, mesh) in sea.whitewater_mesh.iter().enumerate() {
                    if mesh.indices.is_empty() {
                        continue;
                    }
                    let cap = self.gpu.device.limits().max_buffer_size;
                    if mesh.vertices.len() as u64 * std::mem::size_of::<sr_3d::Vertex>() as u64 > cap
                        || mesh.indices.len() as u64 * 4 > cap
                    {
                        plan.stats.errors.push(format!("{}: whitewater exceeds device buffer limits", n.id));
                        continue;
                    }
                    let id = config
                        .and_then(|c| c.get_attr(if i == 0 { "foamMaterial" } else { "sprayMaterial" }))
                        .map(|v| v.to_string());
                    let material = match id {
                        Some(id) => match self.document_material(plan, ctx, n.doc, &id) {
                            Some(m) => m,
                            None => {
                                plan.stats.errors.push(format!("{}: whitewater material {id} not found", n.id));
                                continue;
                            }
                        },
                        None => (
                            MaterialParams {
                                base_color: [1.; 4],
                                roughness: if i == 0 { 0.8 } else { 0.12 },
                                transmission: if i == 0 { 0. } else { 0.6 },
                                ior: 1.333,
                                double_sided: true,
                                ..Default::default()
                            },
                            Maps::default(),
                        ),
                    };
                    draws.push(Draw3 {
                        mesh: MeshSrc::Cached(self.three_engine().upload_mesh(&mesh.vertices, &mesh.indices)),
                        model: world,
                        material: material.0,
                        maps: material.1,
                        opacity,
                        cast_shadow: flag(&attrs(n), "castShadow", true),
                        receive_shadow: flag(&attrs(n), "receiveShadow", true),
                        shadow_catcher: false,
                    });
                }
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    /// Applies the `<joint>` children of object `n` to the model's local transforms: each joint's rotation offsets, then
    /// each look-at (ordered by depth in the model's hierarchy). Unknown joints and targets are reported.
    fn pose_joints(
        &mut self,
        plan: &mut Plan,
        ctx: &Ctx,
        n: &FrameNode,
        model: &sr_3d::Model,
        locals: &mut [sr_3d::Trs],
        world: Mat4,
    ) {
        struct Aim {
            node: usize,
            target: String,
            axis: Vec3,
            influence: f32,
            max_angle: f32,
        }
        let mut aims: Vec<Aim> = Vec::new();
        let report = |plan: &mut Plan, msg: String| {
            if !plan.stats.unsupported.contains(&msg) {
                plan.stats.unsupported.push(msg);
            }
        };
        for (k, c) in
            sr_model::element::children(&*n.elem).into_iter().filter(|c| c.element_name() == "joint").enumerate()
        {
            let ca = Attrs { e: c, props: None };
            let Some(name) = ca.str("name") else { continue };
            let Some(node) = model.nodes.iter().position(|x| x.name == name) else {
                let names: Vec<&str> = model.nodes.iter().map(|x| x.name.as_str()).filter(|x| !x.is_empty()).collect();
                report(plan, format!("{}: joint {name} is no node of the model (it has: {})", n.id, names.join(", ")));
                continue;
            };
            let key = format!("{}/joint[{k}]", n.id);
            let props = n.parts.iter().find(|p| *p.key == key).map(|p| &p.props);
            let value = |attr: &str| {
                props.and_then(|p| p.get(attr)).and_then(sr_eval::Value::as_num).unwrap_or_else(|| ca.num(attr, 0.0))
                    as f32
            };
            let turn = sr_3d::anim::euler_degrees(value("rotationX"), value("rotationY"), value("rotation"));
            sr_3d::anim::pose_joint(locals, node, turn);
            if let Some(target) = ca.str("lookAt") {
                let axis = match ca.str("lookAxis").as_deref() {
                    Some("x") => Vec3::X,
                    Some("minus-x") => Vec3::NEG_X,
                    Some("y") => Vec3::Y,
                    Some("minus-y") => Vec3::NEG_Y,
                    Some("minus-z") => Vec3::NEG_Z,
                    _ => Vec3::Z,
                };
                let influence = ca.num("influence", 1.0) as f32;
                let max_angle = (ca.num("maxAngle", 180.0) as f32).to_radians();
                aims.push(Aim { node, target, axis, influence, max_angle });
            }
        }
        if aims.is_empty() {
            return;
        }
        let depth = |mut k: usize| {
            let mut d = 0;
            while let Some(p) = model.nodes[k].parent {
                k = p;
                d += 1;
            }
            d
        };
        aims.sort_by_key(|a| depth(a.node));
        // model space to scene space: the object's world, the axis conversion and, with `node`, the selection
        let select = match n.elem.get_attr("node").map(|v| v.to_string()) {
            Some(name) => {
                model.nodes.iter().position(|x| x.name == name).map(|k| model.world_matrices(locals)[k].inverse())
            }
            None => None,
        }
        .unwrap_or(Mat4::IDENTITY);
        let to_scene = world * model.basis * select;
        let lights = doc_lights(ctx.p);
        for aim in aims {
            match ref_id(ctx.g, &n.scope, &aim.target).and_then(|t| Self::target_point(ctx.g, lights, &t)) {
                Some(t) => {
                    let target = to_scene.inverse().transform_point3(self.rebased_point(t));
                    sr_3d::anim::look_at(model, locals, aim.node, target, aim.axis, aim.influence, aim.max_angle);
                }
                None => report(plan, format!("{}: joint look-at target {} not found", n.id, aim.target)),
            }
        }
    }

    /// A planet's emission (the planets draft's rule 3): the Sun's limb darkening with limbDarkening="solar", else
    /// the night mask of its emissive map toward the pass's sun or its space's Sun, from its body when the ephemeris
    /// places it; none without a sun, a map or nightLights, and none on the Sun (body 10) itself.
    fn planet_emission(
        &self,
        ctx: &Ctx,
        n: &FrameNode,
        a: &Attrs,
        maps: &Maps,
    ) -> Result<Option<sr_3d::PlanetEmission>, String> {
        if a.str("limbDarkening").as_deref() == Some("solar") {
            let mut alpha = [0.0; 3];
            for (o, nm) in alpha.iter_mut().zip(sr_3d::planet::CHANNEL_WAVELENGTHS_NM) {
                *o = sr_3d::planet::limb_alpha(nm).map_err(|e| e.0)? as f32;
            }
            return Ok(Some(sr_3d::PlanetEmission { night: None, limb: Some(alpha) }));
        }
        let body = a.opt("body").map(|b| b as i32);
        if !flag(a, "nightLights", true) || maps[4].is_none() || body == Some(10) {
            return Ok(None);
        }
        let sun = self.planet_sun_of(ctx, n, a)?;
        Ok(sun.map(|d| sr_3d::PlanetEmission { night: Some((d, a.num("twilight", 6.0) as f32)), limb: None }))
    }

    /// The planets draft's sun of planet `n` (rule 3): the pass's sun, else the space's Sun seen from its body when the
    /// ephemeris places it, or from the space's origin; none without either.
    fn planet_sun_of(&self, ctx: &Ctx, n: &FrameNode, a: &Attrs) -> Result<Option<[f32; 3]>, String> {
        if let Some((d, _)) = self.planet_sun {
            return Ok(Some(d.to_array()));
        }
        match ctx.p.skies.get(n.doc as usize) {
            Some(Some(Ok(sky))) => {
                let body = a.opt("body").map(|b| b as i32);
                let from = body.filter(|_| a.str("positionFrom").as_deref() == Some("ephemeris"));
                Ok(sky.sun_direction(from, ctx.g.time)?.map(|d| d.map(|v| v as f32)))
            }
            Some(Some(Err(e))) => Err(e.clone()),
            _ => Ok(None),
        }
    }

    /// A planet's atmosphere shell as `n` asks for it (the planets draft's rule 6): the physical sky's atmosphere about
    /// its centre, of its equatorial radius and `atmosphereHeight`, lit by rule 3's sun with the first directional
    /// light's colour × intensity, or by nothing (its transmittance alone) when the sun is the space's.
    fn planet_air(&self, ctx: &Ctx, n: &FrameNode, a: &Attrs, world: Mat4) -> Result<PlanetAir, String> {
        let (radius, _) = planet_spheroid(ctx, a).map_err(|e| e.to_string())?;
        let ppm = pixels_per_meter(ctx.p);
        let sun = self.planet_sun_of(ctx, n, a)?;
        let light = self.planet_sun_light.filter(|_| self.planet_sun.is_some_and(|(_, physical)| !physical));
        let (sun, irradiance) = match (sun, light) {
            (Some(s), Some(c)) => (Some(Vec3::from(s)), [c.x as f64, c.y as f64, c.z as f64]),
            _ => (None, [0.0; 3]),
        };
        Ok(PlanetAir {
            id: n.id.to_string(),
            centre: world.w_axis.truncate(),
            metre: ppm * f64::from(world.x_axis.truncate().length()),
            radius: radius / ppm,
            height: a.num("atmosphereHeight", 100_000.0),
            sun,
            irradiance,
            under_physical: self.planet_sun.is_some_and(|(_, physical)| physical),
        })
    }

    /// The atmosphere shell of the pass's first planet that has one, seen from `cam` (rule 6): its table for the rays
    /// that meet no surface and its march over the camera's rays to the surfaces. Shells the pass does not draw are
    /// reported.
    fn planet_shell3(
        &mut self,
        plan: &mut Plan,
        cam: &CameraView,
        clip_fix: Mat4,
    ) -> Option<Arc<crate::three::PlanetShellGpu>> {
        let airs = std::mem::take(&mut self.planet_airs);
        let mut note = |id: &str, m: &str| {
            let m = format!("{id}: {m}");
            if !plan.stats.unsupported.contains(&m) {
                plan.stats.unsupported.push(m);
            }
        };
        let mut drawn = None;
        for air in &airs {
            if air.under_physical {
                note(&air.id, "the atmosphere shell under a dome with sky=\"physical\" is not drawn");
            } else if drawn.is_some() {
                note(&air.id, "the atmosphere shell is drawn for the first planet that has one alone");
            } else {
                drawn = Some(air);
            }
        }
        let air = drawn?;
        let vp = clip_fix * cam.view_proj();
        let inv = vp.inverse();
        // reverse-Z: the near plane at depth 1, the far plane at 0
        let at = |u: f64, v: f64, z: f32| inv.project_point3(Vec3::new(2.0 * u as f32 - 1.0, 2.0 * v as f32 - 1.0, z));
        let k = air.metre;
        let (r, top) = (air.radius, air.radius + air.height);
        // an orthographic camera's rays leave its near plane along its axis: the frame's centre on that plane
        let view = (at(0.5, 0.5, 0.0) - at(0.5, 0.5, 1.0)).normalize().as_dvec3();
        let near = ((at(0.5, 0.5, 1.0) - air.centre).as_dvec3() / k).to_array();
        // metres along the axis from the near plane to the plane where the air begins
        let start = -glam::DVec3::from(near).dot(view) - top;
        if cam.orthographic && start <= 0.0 {
            note(
                &air.id,
                "the atmosphere shell is not drawn through an orthographic camera whose rays start in its air",
            );
            return None;
        }
        let observer = if cam.orthographic { near } else { ((cam.eye - air.centre).as_dvec3() / k).to_array() };
        let key =
            format!("{vp:?} {:?} {k} {} {} {:?} {:?}", air.centre, air.radius, air.height, air.sun, air.irradiance);
        if let Some((_, g)) = self.planet_shell.as_ref().filter(|(k, _)| *k == key) {
            return Some(g.clone());
        }
        let result = (|| {
            let sun = air.sun.map(|s| s.as_dvec3().normalize().to_array());
            let corners = [(0.0, 0.0), (1.0, 0.0), (0.0, 1.0), (1.0, 1.0)];
            let (shell, start, depth) = if cam.orthographic {
                let shell = sr_3d::planet_shell::PlanetShell::parallel(
                    r,
                    air.height,
                    observer,
                    view.to_array(),
                    sun,
                    air.irradiance,
                )
                .map_err(|e| e.to_string())?;
                // each ray marches from where it enters the air to the far plane or the air's far side: no ray stays in
                // the air longer than the chord the top cuts along the ground's tangent, twice
                let far =
                    corners.iter().map(|&(u, v)| f64::from(at(u, v, 0.0).distance(at(u, v, 1.0)))).fold(0.0, f64::max)
                        / k;
                (shell, start, (far - start).min(2.0 * (top * top - r * r).sqrt()))
            } else {
                let shell = sr_3d::planet_shell::PlanetShell::new(r, air.height, observer, sun, air.irradiance)
                    .map_err(|e| e.to_string())?;
                // the march reaches the far plane or the farthest point of the air, whichever is nearer: no ray stays
                // in the air longer than the ground's tangent and the chord the top cuts along it
                let far =
                    corners.iter().map(|&(u, v)| f64::from(at(u, v, 0.0).distance(cam.eye))).fold(0.0, f64::max) / k;
                let d = glam::DVec3::from(observer).length();
                let across = (d * d - r * r).max(0.0).sqrt() + (top * top - r * r).sqrt();
                (shell, 0.0, far.min(across))
            };
            let ray = |u: f64, v: f64| {
                if cam.orthographic {
                    // as the shaders' shell_entry: past the plane tangent to the top, to the top's sphere
                    let o = (at(u, v, 1.0) - air.centre).as_dvec3() / k;
                    let rho = (o - view * o.dot(view)).length();
                    let entry = start + top - ((top - rho) * (top + rho)).max(0.0).sqrt();
                    ((o + view * entry).to_array(), view.to_array())
                } else {
                    (observer, (at(u, v, 0.5) - cam.eye).normalize().as_dvec3().to_array())
                }
            };
            let volume = shell.volume(&ray, depth, SHELL_AERIAL_SIZE).map_err(|e| e.to_string())?;
            let ortho = f32::from(u8::from(cam.orthographic));
            let uniforms = [[1.0, k as f32, start as f32, depth as f32], [0.0, 100.0, 0.0, ortho]];
            Ok::<_, String>(self.three_engine().upload_planet_shell(&shell.table(), uniforms, &volume))
        })();
        match result {
            Ok(g) => {
                self.planet_shell = Some((key, g.clone()));
                Some(g)
            }
            Err(e) => {
                plan.stats.errors.push(format!("{}: {e}", air.id));
                None
            }
        }
    }

    /// A planet's cloud layer (the planets draft's rule 4): the body's spheroid scaled by 1 + `cloudHeight`
    /// drawn with `cloudMap`, alpha-blended and lit as a white diffuse surface, turned eastward by its drift, and, with
    /// `cloudShadow`, its texture and the ground's shadow inputs toward `sun`; none without a `cloudMap`.
    /// A planet's ring (the planets draft's rule 5): the annulus from `ringInner` to `ringOuter` equatorial radii in
    /// its equatorial plane, both faces drawn with `ringMap`'s strip across its radius, alpha-blended and lit as a
    /// diffuse surface on the Sun's side, cut where the planet stands toward `sun`; with its texture and the ground's
    /// inputs for the ring's shadow. None without a `ringMap`.
    #[allow(clippy::too_many_arguments)]
    fn planet_rings(
        &mut self,
        plan: &mut Plan,
        ctx: &Ctx,
        n: &FrameNode,
        a: &Attrs,
        world: Mat4,
        opacity: f32,
        receive: bool,
        sun: Option<[f32; 3]>,
    ) -> Option<(Draw3, Arc<crate::three::TexGpu>, sr_3d::PlanetRings)> {
        let uri = a.str("ringMap")?;
        let texture = match uri.trim().strip_prefix('#') {
            Some(asset) => self.asset_map_texture(plan, ctx, n.doc, asset, true, &n.id),
            None => self.map_texture(plan, &ctx.p.doc_base(n.doc), &uri, true, &n.id),
        }?;
        let (radius, flattening) = match planet_spheroid(ctx, a) {
            Ok(rf) => rf,
            Err(e) => {
                plan.stats.errors.push(format!("{}: {e}", n.id));
                return None;
            }
        };
        let (inner, outer) = (radius * a.num("ringInner", 1.239), radius * a.num("ringOuter", 2.269));
        let segs = a.num("segments", 32.0).clamp(3.0, 512.0) as u32 * 2;
        let key = format!("planet-ring|{inner}|{outer}|{segs}");
        let mesh = match self.three_engine().meshes.get(&key) {
            Some(m) => m.clone(),
            None => match sr_3d::prim::annulus(inner as f32, outer as f32, segs) {
                Ok(p) => {
                    let m = self.three_engine().upload_mesh(&p.vertices, &p.indices);
                    self.three_engine().meshes.insert(key, m.clone());
                    m
                }
                Err(e) => {
                    plan.stats.errors.push(format!("{}: {e}", n.id));
                    return None;
                }
            },
        };
        let (scale, rotation, centre) = world.to_scale_rotation_translation();
        let to_body = glam::Mat3::from_quat(rotation).transpose();
        let rings = |on_ring| sr_3d::PlanetRings {
            sun: sun.unwrap_or([0.0; 3]),
            centre: centre.to_array(),
            radius: radius as f32 * scale.x,
            flattening: flattening as f32,
            inner: inner as f32 * scale.x,
            outer: outer as f32 * scale.x,
            to_body: [to_body.row(0), to_body.row(1), to_body.row(2)].map(|r| r.to_array()),
            on_ring,
        };
        let mut maps: Maps = Default::default();
        maps[7] = Some(texture.clone());
        let draw = Draw3 {
            mesh: MeshSrc::Cached(mesh),
            model: world,
            material: MaterialParams {
                roughness: 1.0,
                specular: 0.0,
                alpha_mode: AlphaMode::Blend,
                double_sided: true,
                rings: Some(rings(true)),
                ..Default::default()
            },
            maps,
            opacity,
            // its shadow is the ground's to draw (`rings`)
            cast_shadow: false,
            receive_shadow: receive,
            shadow_catcher: false,
        };
        Some((draw, texture, rings(false)))
    }

    #[allow(clippy::too_many_arguments)]
    fn planet_clouds(
        &mut self,
        plan: &mut Plan,
        ctx: &Ctx,
        n: &FrameNode,
        a: &Attrs,
        world: Mat4,
        opacity: f32,
        receive: bool,
        sun: Option<[f32; 3]>,
    ) -> Option<(Draw3, Option<GroundClouds>)> {
        let uri = a.str("cloudMap")?;
        let texture = match uri.trim().strip_prefix('#') {
            Some(asset) => self.asset_map_texture(plan, ctx, n.doc, asset, true, &n.id),
            None => self.map_texture(plan, &ctx.p.doc_base(n.doc), &uri, true, &n.id),
        }?;
        let (radius, flattening) = match planet_spheroid(ctx, a) {
            Ok((r, f)) => (r * (1.0 + a.num("cloudHeight", 0.004)), f),
            Err(e) => {
                plan.stats.errors.push(format!("{}: {e}", n.id));
                return None;
            }
        };
        let segs = a.num("segments", 32.0).clamp(3.0, 512.0) as u32;
        let key = format!("planet-shell|{radius}|{flattening}|{segs}");
        let mesh = match self.three_engine().meshes.get(&key) {
            Some(m) => m.clone(),
            None => match sr_3d::prim::spheroid(radius as f32, flattening as f32, segs) {
                Ok(p) => {
                    let m = self.three_engine().upload_mesh(&p.vertices, &p.indices);
                    self.three_engine().meshes.insert(key, m.clone());
                    m
                }
                Err(e) => {
                    plan.stats.errors.push(format!("{}: {e}", n.id));
                    return None;
                }
            },
        };
        // eastward about the body's pole, the scene's −y
        let drift = sr_3d::planet::cloud_longitude(ctx.g.time, a.num("cloudRotation", 0.0)).to_radians() as f32;
        let turn = glam::Mat3::from_axis_angle(Vec3::NEG_Y, drift);
        let shadow = flag(a, "cloudShadow", true);
        let mut maps: Maps = Default::default();
        maps[0] = Some(texture.clone());
        let shell = Draw3 {
            mesh: MeshSrc::Cached(mesh),
            model: world * Mat4::from_mat3(turn),
            material: MaterialParams {
                roughness: 1.0,
                specular: 0.0,
                alpha_mode: AlphaMode::Blend,
                ..Default::default()
            },
            maps,
            opacity,
            // its shadow is the ground's to draw (`cloud_shadow`)
            cast_shadow: false,
            receive_shadow: receive,
            shadow_catcher: false,
        };
        let ground = shadow.then_some(sun).flatten().map(|sun| {
            let (scale, rotation, centre) = world.to_scale_rotation_translation();
            let to_layer = (glam::Mat3::from_quat(rotation) * turn).transpose();
            let rows = [to_layer.row(0), to_layer.row(1), to_layer.row(2)].map(|r| r.to_array());
            let cloud = sr_3d::CloudShadow {
                sun,
                centre: centre.to_array(),
                radius: radius as f32 * scale.x,
                flattening: flattening as f32,
                to_layer: rows,
            };
            (texture, cloud)
        });
        Some((shell, ground))
    }

    /// The draw of an object's trail: its ribbon in `frame`, unlit and blended, in the trail's colour or `base`.
    fn trail_draw(
        &mut self,
        n: &FrameNode,
        tr: &sr_eval::TrailFrame,
        frame: Mat4,
        base: [f32; 4],
        opacity: f32,
        draws: &mut Vec<Draw3>,
    ) {
        if tr.mesh.mesh.indices.is_empty() {
            return;
        }
        let key: Arc<str> = format!("{}#trail", n.id).into();
        let mesh = match self.three_engine().param_meshes.get(&key) {
            Some((k, m)) if *k == tr.mesh.key => m.clone(),
            _ => {
                let m = self.three_engine().upload_mesh(&tr.mesh.mesh.vertices, &tr.mesh.mesh.indices);
                self.three_engine().param_meshes.insert(key, (tr.mesh.key, m.clone()));
                m
            }
        };
        let material = MaterialParams {
            base_color: tr.color.unwrap_or(base),
            unlit: true,
            alpha_mode: sr_3d::AlphaMode::Blend,
            double_sided: true,
            ..Default::default()
        };
        draws.push(Draw3 {
            mesh: MeshSrc::Cached(mesh),
            model: frame,
            material,
            maps: Maps::default(),
            opacity,
            cast_shadow: false,
            receive_shadow: false,
            shadow_catcher: false,
        });
    }

    #[allow(clippy::too_many_arguments)]
    fn object_draws_at(
        &mut self,
        plan: &mut Plan,
        ctx: &Ctx,
        j: usize,
        n: &FrameNode,
        world: Mat4,
        opacity: f32,
        draws: &mut Vec<Draw3>,
        splats: &mut Vec<SplatDraw>,
    ) {
        let a = attrs(n);
        let (cast, receive) = (flag(&a, "castShadow", true), flag(&a, "receiveShadow", true));
        // a shadow catcher draws only the darkening of the casters and casts no shadow itself
        let catcher = flag(&a, "shadowCatcher", false);
        let cast = cast && !catcher;
        let doc_mat = match a.str("material") {
            Some(id) => {
                let m = self.document_material(plan, ctx, n.doc, &id);
                if m.is_none() {
                    plan.stats.errors.push(format!("{}: material {id} not found", n.id));
                }
                m
            }
            None => None,
        };
        // the orbits draft's trail (rule 5): its ribbon in the frame the object's own transform is in, unlit in the
        // trail's colour or the object's base colour, faded by its vertices' alpha
        if let Some(tr) = &n.trail {
            let base = doc_mat.as_ref().map_or([0.8, 0.8, 0.8, 1.0], |(m, _)| m.base_color);
            let frame = Self::world3(ctx.g, doc_lights(ctx.p), j, 0) * local3(&a).inverse();
            let frame = self.rebased(frame * DMat4::from_translation(DVec3::from_array(tr.anchor)));
            self.trail_draw(n, tr, frame, base, opacity, draws);
        }
        let default_mat = || {
            let material = if n.kind == "ocean" {
                MaterialParams {
                    base_color: [1.0; 4],
                    roughness: 0.05,
                    transmission: 1.0,
                    ior: 1.333,
                    double_sided: true,
                    ..Default::default()
                }
            } else {
                MaterialParams { base_color: [0.8, 0.8, 0.8, 1.0], ..Default::default() }
            };
            (material, Maps::default())
        };
        if matches!(primitive_kind(n).as_str(), "map" | "globe") {
            self.map3d_draws(plan, ctx, j, world, opacity, doc_mat, cast, receive, draws);
            return;
        }
        if primitive_kind(n) == "voxels" {
            self.voxel_draws(plan, ctx, n, world, opacity, (cast, receive, catcher), draws);
            return;
        }
        if primitive_kind(n) != "mesh" {
            if let Some(mesh) = self.primitive_mesh(plan, ctx, n) {
                let (mut material, maps) = doc_mat.unwrap_or_else(default_mat);
                if n.kind == "ocean" {
                    // whitewater foam in the albedo mode is the coverage the surface's vertices carry: the water mixes toward it
                    let config =
                        sr_model::element::children(&*n.elem).into_iter().find(|e| e.element_name() == "whitewater");
                    if let Some(c) =
                        config.filter(|c| c.get_attr("foamMode").is_some_and(|v| v.to_string() == "albedo"))
                    {
                        let shines = material.unlit
                            || (material.emissive_strength > 0.0 && material.emissive.iter().any(|c| *c > 0.0));
                        if material.alpha_mode != sr_3d::AlphaMode::Opaque {
                            plan.stats.errors.push(format!(
                                "{}: whitewater foamMode=\"albedo\" needs a water material with an opaque alpha mode; the ocean is not drawn",
                                n.id
                            ));
                            // the share of foam rides in the alpha of the vertices: drawn as it is, the water would be as
                            // transparent as the foam is absent
                            return;
                        }
                        if shines {
                            // the shading that takes the foam is the lit surface's: an unlit water draws its own colour and an emissive
                            // one adds its emission to the foam's samples, so there the foam would show only in the denoiser's guide
                            plan.stats.errors.push(format!(
                                "{}: whitewater foamMode=\"albedo\" needs a lit water material without emission: an unlit or emissive one is not drawn with the foam; the ocean is not drawn",
                                n.id
                            ));
                            return;
                        }
                        let a = Attrs { e: c, props: None };
                        material.foam_mix = Some(sr_3d::FoamMix {
                            albedo: a.num("foamAlbedo", 0.9) as f32,
                            roughness: a.num("foamRoughness", 0.8) as f32,
                        });
                    }
                }
                let mut maps = maps;
                let (mut shell, mut ring) = (None, None);
                if n.kind == "object3D" && primitive_kind(n) == "planet" {
                    match self.planet_emission(ctx, n, &a, &maps) {
                        Ok(p) => material.planet = p,
                        Err(e) => plan.stats.errors.push(format!("{}: {e}", n.id)),
                    }
                    let sun = if a.str("cloudMap").is_some() || a.str("ringMap").is_some() {
                        self.planet_sun_of(ctx, n, &a).unwrap_or_else(|e| {
                            plan.stats.errors.push(format!("{}: {e}", n.id));
                            None
                        })
                    } else {
                        None
                    };
                    if let Some((draw, ground)) = self.planet_clouds(plan, ctx, n, &a, world, opacity, receive, sun) {
                        if let Some((texture, cloud)) = ground {
                            if maps[3].is_some() {
                                let m = format!(
                                    "{}: the clouds' shadow on a ground with an occlusionMap is not drawn by the raster pass",
                                    n.id
                                );
                                if !plan.stats.unsupported.contains(&m) {
                                    plan.stats.unsupported.push(m);
                                }
                            }
                            maps[6] = Some(texture);
                            material.cloud_shadow = Some(cloud);
                        }
                        shell = Some(draw);
                    }
                    if let Some((draw, texture, ground)) =
                        self.planet_rings(plan, ctx, n, &a, world, opacity, receive, sun)
                    {
                        maps[7] = Some(texture);
                        material.rings = Some(ground);
                        ring = Some(draw);
                    }
                    if self.planet_sun.is_some_and(|(_, physical)| physical) {
                        // in the raster pass a physical sky's sun lights through the bake, whose diffuse light holds
                        // it apart and whose specular mips do not; the path tracer's rays meet the shell
                        let shaded = material.cloud_shadow.is_some() || material.rings.is_some();
                        if shaded && material.specular > 0.0 {
                            self.planet_shadow_notes.specular.push(n.id.to_string());
                        }
                        if a.str("cloudMap").is_some() && !flag(&a, "cloudShadow", true) {
                            self.planet_shadow_notes.unshadowed.push(n.id.to_string());
                        }
                    }
                    if a.str("atmosphere").as_deref() == Some("earth") {
                        match self.planet_air(ctx, n, &a, world) {
                            Ok(air) => self.planet_airs.push(air),
                            Err(e) => plan.stats.errors.push(format!("{}: {e}", n.id)),
                        }
                    }
                }
                draws.push(Draw3 {
                    mesh: MeshSrc::Cached(mesh),
                    model: world,
                    material,
                    maps,
                    opacity,
                    cast_shadow: cast,
                    receive_shadow: receive,
                    shadow_catcher: catcher,
                });
                draws.extend(shell);
                draws.extend(ring);
            }
            // the tubes of an axes object's plots with a material of their own (the plots draft)
            for (id, pm) in &n.param_parts {
                let Some((material, maps)) = self.document_material(plan, ctx, n.doc, id) else {
                    plan.stats.errors.push(format!("{}: material {id} not found", n.id));
                    continue;
                };
                if pm.mesh.indices.is_empty() {
                    continue;
                }
                let key: Arc<str> = format!("{}#{id}", n.id).into();
                let mesh = match self.three_engine().param_meshes.get(&key) {
                    Some((k, m)) if *k == pm.key => m.clone(),
                    _ => {
                        let m = self.three_engine().upload_mesh(&pm.mesh.vertices, &pm.mesh.indices);
                        self.three_engine().param_meshes.insert(key, (pm.key, m.clone()));
                        m
                    }
                };
                draws.push(Draw3 {
                    mesh: MeshSrc::Cached(mesh),
                    model: world,
                    material,
                    maps,
                    opacity,
                    cast_shadow: cast,
                    receive_shadow: receive,
                    shadow_catcher: catcher,
                });
            }
            return;
        }
        let Some((key, asset)) = self.mesh_asset(plan, ctx, n) else { return };
        let opacity = opacity * asset.opacity();
        if let Some(s) = asset.splats() {
            let gpu = match self.three_engine().splat_cache.get(&key) {
                Some(g) => g.clone(),
                None => {
                    let g = self.three_engine().upload_splats(s);
                    self.three_engine().splat_cache.insert(key.clone(), g.clone());
                    g
                }
            };
            if let Some(m) = crate::three::splat_note(s.len() as u64, gpu.n as u64) {
                let m = format!("{}: {m}", n.id);
                if !plan.stats.unsupported.contains(&m) {
                    plan.stats.unsupported.push(m);
                }
            }
            splats.push(SplatDraw { gpu, model: world * s.basis, opacity });
        }
        if let Some(model) = asset.model() {
            // animation clip at the object's local time, blended toward a second clip by @animationBlend
            let find = |c: &str| {
                model
                    .animations
                    .iter()
                    .find(|x| x.name == c)
                    .or_else(|| c.parse::<usize>().ok().and_then(|k| model.animations.get(k)))
            };
            let named = |attr: &str, plan: &mut Plan| {
                let want = a.str(attr)?;
                let clip = find(&want);
                if clip.is_none() {
                    if attr == "animationClipTo" {
                        // SREP 42 Semantics 4: reported, and the object blends toward the rest pose; the frame is drawn
                        let m = format!("{}: animationClipTo: {}", n.id, sr_3d::anim::unknown_clip_to_rest(&want));
                        if !plan.stats.unsupported.contains(&m) {
                            plan.stats.unsupported.push(m);
                        }
                    } else {
                        plan.stats.errors.push(format!("{}: animation clip {want} not found", n.id));
                    }
                }
                clip
            };
            let clip = named("animationClip", plan);
            let clip_to = named("animationClipTo", plan);
            let at = |clip: Option<&sr_3d::Animation>, offset: f64| {
                let t = (n.local_time * a.num("animationSpeed", 1.0) + offset) as f32;
                clip.map(|c| if c.duration > 0.0 { t.rem_euclid(c.duration) } else { 0.0 }).unwrap_or(0.0)
            };
            let blend = a.num("animationBlend", 0.0).clamp(0.0, 1.0) as f32;
            let (mut locals, weights) = sr_3d::anim::pose_blend(
                model,
                clip,
                at(clip, a.num("animationOffset", 0.0)),
                clip_to,
                at(clip_to, a.num("animationOffsetTo", 0.0)),
                blend,
            );
            // `<joint>`: pose offsets in the joint's own axes, then look-at, parents before children
            self.pose_joints(plan, ctx, n, model, &mut locals, world);
            let morph: Option<Vec<f32>> = a.nums("morphWeights").map(|v| v.iter().map(|x| *x as f32).collect());
            let variant = a.str("materialVariant");
            // `node`: only that node and what is under it, placed at the object's origin
            let selected = match a.str("node") {
                Some(name) => match model.nodes.iter().position(|x| x.name == name) {
                    Some(k) => Some((k, model.world_matrices(&locals)[k].inverse())),
                    None => {
                        plan.stats.errors.push(format!("{}: node {name} not found in the model", n.id));
                        return;
                    }
                },
                None => None,
            };
            let under = |mut k: usize, root: usize| loop {
                if k == root {
                    break true;
                }
                match model.nodes[k].parent {
                    Some(p) => k = p,
                    None => break false,
                }
            };
            // `materialOverride`: imported material name -> document material id
            let overrides: Vec<(String, String)> = a
                .str("materialOverride")
                .map(|s| {
                    s.split_whitespace()
                        .filter_map(|pair| pair.split_once(':'))
                        .map(|(old, new)| (old.to_string(), new.to_string()))
                        .collect()
                })
                .unwrap_or_default();
            // an imported name that matches no material of the model has no effect: say so, with the names there are
            for (old, _) in &overrides {
                if !model.materials.iter().any(|m| &m.name == old) {
                    let names: Vec<&str> = model.materials.iter().map(|m| m.name.as_str()).collect();
                    let msg = format!(
                        "{}: materialOverride names {old}, which is no material of the model (it has: {})",
                        n.id,
                        if names.is_empty() { "none".to_string() } else { names.join(", ") }
                    );
                    if !plan.stats.unsupported.contains(&msg) {
                        plan.stats.unsupported.push(msg);
                    }
                }
            }
            // `<morph name weight>`: the named targets take their weights over the clip's and over `morphWeights`
            let (weights, morph) = {
                let mut named: Vec<(String, f32)> = Vec::new();
                for (k, c) in sr_model::element::children(&*n.elem)
                    .into_iter()
                    .filter(|c| c.element_name() == "morph")
                    .enumerate()
                {
                    let ca = Attrs { e: c, props: None };
                    let Some(name) = ca.str("name") else { continue };
                    let key = format!("{}/morph[{k}]", n.id);
                    let value = n
                        .parts
                        .iter()
                        .find(|p| *p.key == key)
                        .and_then(|p| p.props.get("weight"))
                        .and_then(sr_eval::Value::as_num)
                        .unwrap_or_else(|| ca.num("weight", 0.0));
                    named.push((name, value as f32));
                }
                if named.is_empty() {
                    (weights, morph)
                } else {
                    let mut by_node = weights;
                    for (ni, w) in by_node.iter_mut().enumerate() {
                        if let Some(over) = &morph {
                            *w = over.clone();
                        }
                        for (name, value) in &named {
                            if let Some(slot) = model.nodes[ni].morph_names.iter().position(|x| x == name) {
                                if slot < w.len() {
                                    w[slot] = *value;
                                }
                            }
                        }
                    }
                    for (name, _) in &named {
                        if !model.nodes.iter().any(|nd| nd.morph_names.iter().any(|x| x == name)) {
                            let known: Vec<&str> =
                                model.nodes.iter().flat_map(|nd| nd.morph_names.iter().map(String::as_str)).collect();
                            let msg = if known.is_empty() {
                                format!("{}: morph {name} cannot be set: the model has no named morph targets", n.id)
                            } else {
                                format!(
                                    "{}: morph {name} names no morph target of the model (it has: {})",
                                    n.id,
                                    known.join(", ")
                                )
                            };
                            if !plan.stats.unsupported.contains(&msg) {
                                plan.stats.unsupported.push(msg);
                            }
                        }
                    }
                    (by_node, None)
                }
            };
            for item in sr_3d::anim::draw_list(model, &locals, &weights, morph.as_deref()) {
                if selected.as_ref().is_some_and(|(root, _)| !under(item.node, *root)) {
                    continue;
                }
                let prim = &model.primitives[item.prim];
                let mi = variant
                    .as_ref()
                    .and_then(|v| prim.variants.iter().find(|(name, _)| name == v).map(|(_, m)| *m))
                    .or(prim.material);
                // @material replaces every material; a pair of @materialOverride replaces the ones it names
                let item_mat = match &doc_mat {
                    Some(m) => Some(m.clone()),
                    None => {
                        let name = mi.and_then(|k| model.materials.get(k)).map(|m| m.name.as_str());
                        match overrides.iter().find(|(old, _)| Some(old.as_str()) == name) {
                            Some((_, id)) => {
                                let m = self.document_material(plan, ctx, n.doc, id);
                                if m.is_none() {
                                    let e = format!("{}: material {id} not found", n.id);
                                    if !plan.stats.errors.contains(&e) {
                                        plan.stats.errors.push(e);
                                    }
                                }
                                m
                            }
                            None => None,
                        }
                    }
                };
                let imported = if item_mat.is_none() { mi.and_then(|k| model.materials.get(k)) } else { None };
                let mkey = format!("{key}#{}#material{:?}", item.prim, imported.map(|_| mi));
                let mesh = match self.three_engine().meshes.get(&mkey) {
                    Some(m) => m.clone(),
                    None => {
                        let mut vertices = prim.vertices.clone();
                        if let Some(material) = imported {
                            material.apply_texture_coordinates(prim, &mut vertices);
                        }
                        let m = self.three_engine().upload_mesh_owned(vertices, prim.indices.clone());
                        self.three_engine().meshes.insert(mkey, m.clone());
                        m
                    }
                };
                let (material, maps) = match &item_mat {
                    Some((p, m)) => (p.clone(), m.clone()),
                    None => {
                        let mi = variant
                            .as_ref()
                            .and_then(|v| prim.variants.iter().find(|(name, _)| name == v).map(|(_, m)| *m))
                            .or(prim.material);
                        match mi.and_then(|k| model.materials.get(k).map(|m| (k, m))) {
                            Some((k, im)) => {
                                let mut p = im.params.clone();
                                // imported colours are linear sRGB
                                for c in [
                                    &mut p.base_color[..3],
                                    &mut p.emissive[..],
                                    &mut p.sheen_color[..],
                                    &mut p.attenuation_color[..],
                                    &mut p.specular_color[..],
                                ] {
                                    let l = self.lin_srgb([c[0], c[1], c[2]]);
                                    c.copy_from_slice(&l);
                                }
                                let mut maps = Maps::default();
                                for (slot, t) in [
                                    (0, im.maps.base_color),
                                    (1, im.maps.normal),
                                    (2, im.maps.metallic_roughness),
                                    (3, im.maps.occlusion),
                                    (4, im.maps.emissive),
                                ] {
                                    if let Some(ti) = t {
                                        let tkey = format!("{key}#tex{ti}");
                                        maps[slot] = Some(match self.three_engine().textures.get(&tkey) {
                                            Some(t) => t.clone(),
                                            None => {
                                                let tx = &model.textures[ti];
                                                let up = self.three_engine().upload_texture(tx);
                                                self.three_engine().textures.insert(tkey, up.clone());
                                                up
                                            }
                                        });
                                    }
                                }
                                let _ = k;
                                (p, maps)
                            }
                            None => default_mat(),
                        }
                    }
                };
                let src = match item.vertices {
                    Some(mut vs) => {
                        if let Some(material) = imported {
                            material.apply_texture_coordinates(prim, &mut vs);
                        }
                        MeshSrc::Deformed(vs, mesh)
                    }
                    None => MeshSrc::Cached(mesh),
                };
                draws.push(Draw3 {
                    mesh: src,
                    model: world
                        * model.basis
                        * selected.as_ref().map_or(Mat4::IDENTITY, |(_, inv)| *inv)
                        * item.matrix,
                    material,
                    maps,
                    opacity,
                    cast_shadow: cast,
                    receive_shadow: receive,
                    shadow_catcher: catcher,
                });
            }
        }
    }

    fn fracture_draws3(
        &mut self,
        plan: &mut Plan,
        ctx: &Ctx,
        j: usize,
        fracture: &sr_eval::fracture::SimFracture,
        opacity: f32,
        draws: &mut Vec<Draw3>,
    ) {
        let n = &ctx.g.nodes[j];
        let a = attrs(n);
        let mut exterior = a.str("material").and_then(|id| self.document_material(plan, ctx, n.doc, &id));
        let Some(interior) = self.document_material(plan, ctx, n.doc, &fracture.geometry.interior_material) else {
            plan.stats.errors.push(format!("{}: fracture interior material missing", n.id));
            return;
        };
        let (cast, receive) = (flag(&a, "castShadow", true), flag(&a, "receiveShadow", true));
        if primitive_kind(n) == "globe" {
            let mut templates = Vec::new();
            self.map3d_draws(plan, ctx, j, Mat4::IDENTITY, opacity, exterior, cast, receive, &mut templates);
            let Some(template) = templates.into_iter().next() else { return };
            exterior = Some((template.material, template.maps));
        }
        for (index, piece) in fracture.geometry.pieces.iter().enumerate() {
            if !fracture.enabled[index] {
                continue;
            }
            let pose = fracture.poses[index];
            let model = self.rebased(DMat4::from_rotation_translation(
                glam::DQuat::from_array(pose.rot),
                DVec3::from_array(pose.pos),
            ));
            if !model.is_finite() {
                plan.stats.errors.push(format!("{}: fracture pose exceeds render precision", n.id));
                return;
            }
            for (batch, surface) in piece.surfaces.iter().enumerate() {
                let key = format!("fracture:{}:{index}:{batch}", fracture.geometry.key);
                let mesh = if let Some(mesh) = self.three_engine().meshes.get(&key) {
                    mesh.clone()
                } else {
                    let mesh = self.three_engine().upload_mesh(&surface.mesh.vertices, &surface.mesh.indices);
                    self.three_engine().meshes.insert(key, mesh.clone());
                    mesh
                };
                let (material, maps) = if surface.material == sr_3d::fracture::SurfaceMaterial::Interior {
                    interior.clone()
                } else if let Some(material) = &exterior {
                    material.clone()
                } else if let Some((asset, im)) = fracture
                    .geometry
                    .model
                    .as_ref()
                    .and_then(|asset| Some(asset).zip(surface.mesh.material.and_then(|k| asset.materials.get(k))))
                {
                    let mut material = im.params.clone();
                    for c in [
                        &mut material.base_color[..3],
                        &mut material.emissive[..],
                        &mut material.sheen_color[..],
                        &mut material.attenuation_color[..],
                        &mut material.specular_color[..],
                    ] {
                        c.copy_from_slice(&self.lin_srgb([c[0], c[1], c[2]]));
                    }
                    let mut maps = Maps::default();
                    for (slot, texture) in [
                        (0, im.maps.base_color),
                        (1, im.maps.normal),
                        (2, im.maps.metallic_roughness),
                        (3, im.maps.occlusion),
                        (4, im.maps.emissive),
                    ] {
                        if let Some(texture) = texture {
                            let key = format!("fracture:{}:texture{texture}", fracture.geometry.key);
                            let tex = if let Some(tex) = self.three_engine().textures.get(&key) {
                                tex.clone()
                            } else {
                                let tex = self.three_engine().upload_texture(&asset.textures[texture]);
                                self.three_engine().textures.insert(key, tex.clone());
                                tex
                            };
                            maps[slot] = Some(tex);
                        }
                    }
                    (material, maps)
                } else {
                    (MaterialParams { base_color: [0.8, 0.8, 0.8, 1.], ..Default::default() }, Maps::default())
                };
                draws.push(Draw3 {
                    mesh: MeshSrc::Cached(mesh),
                    model,
                    material,
                    maps,
                    opacity,
                    cast_shadow: cast,
                    receive_shadow: receive,
                    shadow_catcher: false,
                });
            }
        }
    }

    /// Shared prototype meshes, placed from each particle's world-space state.
    fn particle_draws3(
        &mut self,
        plan: &mut Plan,
        ctx: &Ctx,
        j: usize,
        cam: &CameraView,
        opacity: f32,
        draws: &mut Vec<Draw3>,
    ) {
        let n = &ctx.g.nodes[j];
        let Some(particles) = &n.particles3d else {
            return;
        };
        if particles.frame.particles.is_empty() {
            return;
        }
        let a = attrs(n);
        let shape = a.str("shape").unwrap_or_else(|| "sphere".into());
        let mut prototype = n.clone();
        prototype
            .props
            .0
            .retain(|(k, _)| !matches!(&**k, "primitive" | "radius" | "width" | "height" | "depth" | "segments"));
        for (key, value) in [
            ("radius", 0.5),
            ("width", 1.),
            ("height", 1.),
            ("depth", 1.),
            ("segments", if shape == "billboard" { 1. } else { a.num("segments", 12.).max(3.) }),
        ] {
            prototype.props.0.push((key.into(), Value::Num(value)));
        }
        let mut templates = Vec::new();
        let mut splats = Vec::new();
        self.object_draws_at(plan, ctx, j, &prototype, Mat4::IDENTITY, 1., &mut templates, &mut splats);
        if !splats.is_empty() {
            plan.stats
                .errors
                .push(format!("{}: particle prototypes require triangle meshes, not Gaussian splats", n.id));
            return;
        }
        let count = templates.len().checked_mul(particles.frame.particles.len());
        let budget = (a.num("maxMemoryMiB", 256.) as usize).saturating_mul(1 << 20);
        if count.and_then(|n| n.checked_mul(std::mem::size_of::<Draw3>())).is_none_or(|b| b > budget) {
            plan.stats.errors.push(format!("{}: particle render instances exceed memory budget", n.id));
            return;
        }
        // Rest-pose skinning/morph geometry is uploaded once, never copied for
        // every particle. Ordinary meshes already share their immutable buffers.
        for t in &mut templates {
            if let MeshSrc::Deformed(_, _) = &t.mesh {
                let (v, i) = t.mesh.cpu();
                t.mesh = MeshSrc::Cached(self.three_engine().upload_mesh(v, i));
            }
        }
        if let Some(sprite) = a.str("sprite") {
            let ns = ctx
                .p
                .nodes
                .iter()
                .find(|p| p.id == n.id)
                .and_then(|p| p.doc.checked_sub(1))
                .and_then(|d| ctx.p.includes.get(d as usize))
                .map(|d| &*d.0)
                .unwrap_or("");
            let key = sr_eval::sim::asset_key(&ctx.p.assets, ns, &sprite);
            let Some((AssetsChild::Image(img), doc)) = self.asset(ctx.p, &key) else {
                plan.stats.errors.push(format!("{}: sprite image {sprite} not found", n.id));
                return;
            };
            let img = img.clone();
            let base = ctx.p.base_dirs.get(doc).cloned().unwrap_or_default();
            let (src, cs, tf) = self.representation(
                &img.representations,
                &img.src,
                img.proxy.as_deref(),
                img.color_space,
                img.transfer,
            );
            let path = match sr_model::assets::resolve(src, &base) {
                sr_model::assets::Resolved::Local(path) => path,
                sr_model::assets::Resolved::Remote(uri) => {
                    plan.stats
                        .errors
                        .push(format!("{}: remote particle sprite {uri} is not fetched while rendering", n.id));
                    return;
                }
            };
            let texture_key =
                format!("particle-sprite|{}|{}|{}|{}|{}", path.display(), cs, tf, img.alpha, img.color_profile);
            let texture = if let Some(texture) = self.three_engine().textures.get(&texture_key) {
                texture.clone()
            } else {
                let decoded = match resources::decode_image(
                    &path,
                    cs,
                    tf,
                    img.alpha,
                    img.color_profile == m::ColorProfile::Embedded,
                    &self.working,
                    self.max_texture,
                ) {
                    Ok(decoded) => decoded,
                    Err(error) => {
                        plan.stats.errors.push(format!("{}: cannot decode particle sprite: {error}", n.id));
                        return;
                    }
                };
                if let Some(note) = decoded.note {
                    plan.stats.unsupported.push(format!("{}: {note}", n.id));
                }
                let (width, height, pixels) = &decoded.levels[0];
                // Surface maps are straight RGBA8. Decode through the image
                // asset's color/alpha policy, then encode linear working RGB
                // with sRGB transfer for the surface texture sampler.
                let rgba: Vec<u8> = pixels
                    .iter()
                    .flat_map(|p| {
                        let alpha = p[3] as f64;
                        let rgb = if alpha > 0. {
                            self.working.to_linear([p[0] as f64 / alpha, p[1] as f64 / alpha, p[2] as f64 / alpha])
                        } else {
                            [0.; 3]
                        };
                        let rgb = rgb.map(|v| (color::encode(m::Transfer::Srgb, v.clamp(0., 1.)) * 255.).round() as u8);
                        [rgb[0], rgb[1], rgb[2], (alpha.clamp(0., 1.) * 255.).round() as u8]
                    })
                    .collect();
                let texture = self.three_engine().upload_rgba8(*width, *height, &rgba, true);
                self.three_engine().textures.insert(texture_key, texture.clone());
                texture
            };
            for t in &mut templates {
                t.maps[0] = Some(texture.clone());
                t.material.alpha_mode = AlphaMode::Blend;
            }
        }
        let color = self.working_color(a.paint("color"), self.literal_linear([1.; 4]));
        let end_color = if a.paint("colorEnd").is_some() {
            self.working_color(a.paint("colorEnd"), self.literal_linear([1.; 4]))
        } else {
            color
        };
        let view = cam.view.inverse();
        let right = view.x_axis.truncate();
        let down = view.y_axis.truncate();
        let forward = view.z_axis.truncate();
        for particle in &particles.frame.particles {
            let u = (particle.age(particles.frame.time) / particle.lifetime).clamp(0., 1.);
            let size0 = a.num("size", 1.);
            let size1 = a.num("sizeEnd", size0);
            let size = (size0 + (size1 - size0) * particles.size_curve.apply(u)).max(0.) as f32;
            let color_u = particles.color_curve.apply(u).clamp(0., 1.) as f32;
            let color: [f32; 4] = std::array::from_fn(|k| color[k] + (end_color[k] - color[k]) * color_u);
            let alpha = opacity * (1. + (a.num("opacityEnd", 1.) as f32 - 1.) * color_u);
            if size == 0. || alpha <= 0. || color[3] <= 0. {
                continue;
            }
            let matrix = match particle.transform(particles.frame.time) {
                Ok(m) => self.rebased(DMat4::from_cols_array(&m.columns())),
                Err(e) => {
                    plan.stats.errors.push(format!("{}: {e}", n.id));
                    return;
                }
            };
            let position = self.rebased_point(DVec3::from_array(particle.position));
            let lengths = Vec3::new(
                matrix.x_axis.truncate().length(),
                matrix.y_axis.truncate().length(),
                matrix.z_axis.truncate().length(),
            ) * size;
            let model = if shape == "billboard" {
                let x = matrix.x_axis.truncate();
                let angle = x.dot(down).atan2(x.dot(right));
                let (sin, cos) = angle.sin_cos();
                Mat4::from_cols(
                    ((right * cos + down * sin) * lengths.x).extend(0.),
                    ((down * cos - right * sin) * lengths.y).extend(0.),
                    forward.extend(0.),
                    position.extend(1.),
                )
            } else if shape == "streak" {
                let velocity = Vec3::from_array(particle.velocity.map(|v| v as f32));
                let direction = velocity.try_normalize().unwrap_or(Vec3::Y);
                let length =
                    if velocity.length_squared() > 0. { (a.num("trail", 1.) as f32).max(lengths.y) } else { lengths.y };
                Mat4::from_scale_rotation_translation(
                    Vec3::new(lengths.x, length, lengths.z),
                    glam::Quat::from_rotation_arc(Vec3::Y, direction),
                    position - direction * ((length - lengths.y) * 0.5),
                )
            } else {
                matrix * Mat4::from_scale(Vec3::splat(size))
            };
            if !model.is_finite() || !model.determinant().is_finite() || model.determinant() == 0. {
                plan.stats.errors.push(format!("{}: particle instance exceeds render precision", n.id));
                return;
            }
            for t in &templates {
                let MeshSrc::Cached(mesh) = &t.mesh else { unreachable!("shared particle prototype") };
                let mut material = t.material.clone();
                for (a, b) in material.base_color.iter_mut().zip(color) {
                    *a *= b;
                }
                if shape == "billboard" {
                    material.double_sided = true;
                }
                if material.base_color[3] < 1. || alpha < 1. {
                    material.alpha_mode = AlphaMode::Blend;
                }
                draws.push(Draw3 {
                    mesh: MeshSrc::Cached(mesh.clone()),
                    model: model * t.model,
                    material,
                    maps: t.maps.clone(),
                    opacity: alpha,
                    cast_shadow: t.cast_shadow,
                    receive_shadow: t.receive_shadow,
                    shadow_catcher: false,
                });
            }
        }
    }

    /// Lights of the document at this frame (dome lights become the environment).
    /// The document's lights as the 3D pass uses them, or only those named in `only` (a viewport3D's `lights`).
    fn lights3(&mut self, plan: &mut Plan, ctx: &Ctx, only: Option<&[String]>) -> (Vec<Light3>, Option<Env3>) {
        let mut out = Vec::new();
        let mut env = None;
        let Some(ls) = ctx.p.scene.lights.as_ref() else {
            return (out, env);
        };
        let base = Self::base_dir(ctx.p);
        for l in &ls.lights {
            if only.is_some_and(|ids| !ids.contains(&l.id)) {
                continue;
            }
            let a = Attrs { e: l as &dyn Element, props: element_props(ctx.g, &l.id) };
            let kind = a.str("type").unwrap_or_default();
            let mut color = self.working_color(a.paint("color"), self.literal_linear([1.0; 4]));
            if let Some(k) = a.opt("colorTemperature") {
                let t = sr_3d::light::kelvin_to_rgb(k);
                let w = self.lin_srgb(t);
                for c in 0..3 {
                    color[c] *= w[c] as f32;
                }
            }
            let scale = a.num("intensity", 1.0) as f32 * 2f32.powf(a.num("exposure", 0.0) as f32);
            // pose in the parent's frame when parented
            let world = self.rebased(Self::pose_world(ctx.g, &ls.lights, l, &a, 0));
            let dir = world.transform_vector3(Vec3::Z).normalize();
            let right = world.transform_vector3(Vec3::X).normalize();
            if kind == "dome" && a.str("sky").as_deref() == Some("gradient") {
                // a procedural sky (SREP 71): baked for image-based lighting; drawn and path traced from its formula
                let sky = self.dome_sky(&a);
                let key = format!("sky:{:?}", sky.uniforms());
                let e = match self.three_engine().envs.get(&key) {
                    Some(e) => e.clone(),
                    None => {
                        // one gradient sky is kept: a keyed sun is a new sky each frame
                        let lit = sky.equirect(SKY_BAKE_WIDTH);
                        let e = self.three_engine().upload_sky(&sky.gradient_image(SKY_BAKE_WIDTH), &lit, &sky.discs());
                        let envs = &mut self.three_engine().envs;
                        envs.retain(|k, _| !k.starts_with("sky:"));
                        envs.insert(key, e.clone());
                        e
                    }
                };
                env = Some(Env3 {
                    env: e,
                    intensity: scale * color[1].max(color[0]).max(color[2]),
                    rotation: Mat4::from_quat(world.to_scale_rotation_translation().1),
                    visible: flag(&a, "environmentVisible", false),
                    sky: Some(sky),
                    physical: None,
                    aerial: None,
                });
                continue;
            }
            if kind == "dome" && a.str("sky").as_deref() == Some("physical") {
                // a physical sky (the physical-sky draft): lit by its sky and the discs' power; the visible image is the
                // sky alone and the background draws the discs from their formula
                match self.physical_sky(&a, pixels_per_meter(ctx.p)) {
                    Ok((sky, e)) => {
                        env = Some(Env3 {
                            env: e,
                            intensity: scale * color[1].max(color[0]).max(color[2]),
                            rotation: Mat4::from_quat(world.to_scale_rotation_translation().1),
                            visible: flag(&a, "environmentVisible", false),
                            sky: None,
                            physical: Some(sky.uniforms()),
                            aerial: None,
                        })
                    }
                    Err(e) => plan.stats.errors.push(format!("{}: {e}", l.id)),
                }
                continue;
            }
            if kind == "dome" {
                let Some(uri) = a.str("environment") else {
                    // a dome without an image lights uniformly, like an ambient light
                    out.push(self.light(
                        LightKind::Ambient,
                        &a,
                        Vec3::from_slice(&color[..3]) * scale,
                        dir,
                        right,
                        None,
                    ));
                    continue;
                };
                let path = match sr_model::assets::resolve(&uri, &base) {
                    sr_model::assets::Resolved::Local(p) => p,
                    sr_model::assets::Resolved::Remote(_) => base.join(&uri),
                };
                let key = path.display().to_string();
                let gpu = match self.three_engine().envs.get(&key) {
                    Some(e) => Some(e.clone()),
                    None => match sr_3d::env::load(&path) {
                        Ok(eq) => {
                            let e = self.three_engine().upload_env(&eq);
                            self.three_engine().envs.insert(key, e.clone());
                            Some(e)
                        }
                        Err(e) => {
                            plan.stats.errors.push(format!("{}: {e}", l.id));
                            None
                        }
                    },
                };
                if let Some(e) = gpu {
                    env = Some(Env3 {
                        env: e,
                        intensity: scale * color[1].max(color[0]).max(color[2]),
                        rotation: Mat4::from_quat(world.to_scale_rotation_translation().1),
                        visible: flag(&a, "environmentVisible", false),
                        sky: None,
                        physical: None,
                        aerial: None,
                    });
                }
                continue;
            }
            let k = match kind.as_str() {
                "ambient" => LightKind::Ambient,
                "directional" => LightKind::Directional,
                "point" => LightKind::Point,
                "spot" => LightKind::Spot,
                "rect-area" => LightKind::Rect,
                "disk-area" => LightKind::Disk,
                _ => LightKind::Sphere,
            };
            let ies = match a.str("ies") {
                Some(uri) => {
                    let path = match sr_model::assets::resolve(&uri, &base) {
                        sr_model::assets::Resolved::Local(p) => p,
                        sr_model::assets::Resolved::Remote(_) => base.join(&uri),
                    };
                    let key = path.display().to_string();
                    let parsed = self
                        .ies
                        .entry(key)
                        .or_insert_with(|| {
                            std::fs::read_to_string(&path)
                                .map_err(|e| e.to_string())
                                .and_then(|t| sr_3d::light::Ies::parse(&t))
                                .map(|i| ThreeEngine::bake_ies(&i))
                        })
                        .clone();
                    match parsed {
                        Ok(t) => Some(t),
                        Err(e) => {
                            plan.stats.errors.push(format!("{}: IES {}: {e}", l.id, path.display()));
                            None
                        }
                    }
                }
                None => None,
            };
            let mut lt = self.light(k, &a, Vec3::from_slice(&color[..3]) * scale, dir, right, ies);
            lt.pos = world.transform_point3(Vec3::ZERO);
            Self::constrain_light(plan, ctx.g, &ls.lights, l as &dyn Element, &l.id, self.origin3, &mut lt);
            out.push(lt);
        }
        (out, env)
    }

    /// The procedural sky of a dome light at this frame (SREP 71, Semantics 2), in linear working values.
    fn dome_sky(&self, a: &Attrs) -> sr_3d::sky::Sky {
        let c3 = |name: &str, d: u32| {
            let lit = [(d >> 16) & 255, (d >> 8) & 255, d & 255].map(|v| v as f64 / 255.0);
            let c = self.working_color(a.paint(name), self.literal_linear([lit[0], lit[1], lit[2], 1.0]));
            [c[0], c[1], c[2]]
        };
        let sun = c3("sunColor", 0xFFFFFF).map(|c| c * a.num("sunIntensity", 0.0) as f32);
        sr_3d::sky::Sky::new(
            c3("skyZenith", 0x3A6EA5),
            c3("skyHorizon", 0xC8D8E8),
            c3("skyGround", 0x4A4038),
            a.num("skyExponent", 0.5) as f32,
            a.num("sunAzimuth", 0.0),
            a.num("sunElevation", 45.0),
            a.num("sunSize", 0.53),
            sun,
        )
    }

    /// A dome's physical sky at this frame and its lighting image (the physical-sky draft), with its aerial perspective
    /// and fog kept in the slot for the pass's camera: the last frame's when the document gives the same options and
    /// scene scale (`pixels_per_meter`).
    fn physical_sky(
        &mut self,
        a: &Attrs,
        pixels_per_meter: f64,
    ) -> Result<(Arc<PhysicalSky>, Arc<crate::three::EnvGpu>), String> {
        let o = self.physical_options(a)?;
        let (march, fog) = aerial_options(a, &o)?;
        let key = format!("{o:?} {march} {fog:?} {pixels_per_meter}");
        if let Some(slot) = &self.physical_sky {
            if slot.key == key {
                return Ok((slot.sky.clone(), slot.env.clone()));
            }
        }
        let (sky, s, sun) = PhysicalSky::from_document_parts(&o).map_err(|e| e.to_string())?;
        let aerial = AerialSky::new(s, o.observer.altitude, sun, march, fog, pixels_per_meter)
            .map_err(|e| e.to_string())?
            .map(Arc::new);
        let sky = Arc::new(sky);
        let e = self.three_engine().upload_sky(
            &sky.visible(SKY_BAKE_WIDTH),
            &sky.visible(PHYSICAL_SEEN_WIDTH),
            &sky.discs(),
        );
        self.physical_sky = Some(PhysicalSkySlot { key, sky: sky.clone(), env: e.clone(), aerial, camera: None });
        Ok((sky, e))
    }

    /// The physical sky's aerial perspective and fog through `cam` (rules 10 and 11), its volume over the camera's rays
    /// from the near plane to the far plane in the dome's axes (`to_world`, the dome's environment → world rotation):
    /// the last upload when the camera and the dome are the same, none without a physical sky or with nothing to apply.
    fn aerial3(
        &mut self,
        cam: &CameraView,
        clip_fix: Mat4,
        to_world: Mat4,
    ) -> Result<Option<Arc<crate::three::AerialGpu>>, String> {
        let Some(sky) = self.physical_sky.as_ref().and_then(|s| s.aerial.clone()) else {
            return Ok(None);
        };
        let vp = clip_fix * cam.view_proj();
        let key = format!("{vp:?} {to_world:?} {:?}", self.origin3);
        if let Some((k, g)) = self.physical_sky.as_ref().and_then(|s| s.camera.as_ref()) {
            if *k == key {
                return Ok(Some(g.clone()));
            }
        }
        let (inv, to_env) = (vp.inverse(), to_world.transpose());
        // the camera's view is rebased (the scale draft's rule 4): the air's altitudes are the world's
        let shift = to_env.as_dmat4().transform_vector3(self.origin3);
        // reverse-Z: the near plane at depth 1, the far plane at 0
        let at = |u: f64, v: f64, z: f32| inv.project_point3(Vec3::new(2.0 * u as f32 - 1.0, 2.0 * v as f32 - 1.0, z));
        // a ray leaves the eye, or the near plane through an orthographic camera, whose rays share no point
        let origin = |u: f64, v: f64| if cam.orthographic { at(u, v, 1.0) } else { cam.eye };
        let ray = |u: f64, v: f64| {
            let o = origin(u, v);
            let d = to_env.transform_vector3((at(u, v, 0.5) - o).normalize());
            ((to_env.transform_point3(o).as_dvec3() + shift).to_array(), d.to_array().map(f64::from))
        };
        let corners = [(0.0, 0.0), (1.0, 0.0), (0.0, 1.0), (1.0, 1.0)];
        let depth = corners.iter().map(|&(u, v)| at(u, v, 0.0).distance(origin(u, v)) as f64).fold(0.0, f64::max);
        let volume = sky.volume(&ray, depth, AERIAL_SIZE).map_err(|e| e.to_string())?;
        let nodes = sky.horizon().nodes();
        let k = sky.uniforms(1.0)[0][1] as f64;
        let mut uniforms = sky.uniforms(depth / k);
        uniforms[0][2] = (f64::from(uniforms[0][2]) - shift.y / k) as f32;
        uniforms[1][3] = f32::from(u8::from(cam.orthographic));
        let g = self.three_engine().upload_aerial(uniforms, volume.as_ref(), nodes);
        if let Some(slot) = self.physical_sky.as_mut() {
            slot.camera = Some((key, g.clone()));
        }
        Ok(Some(g))
    }

    /// A dome's physical sky as its attributes write it at this frame, colours in linear working values: an absent
    /// `sunIntensity` reads as 1, and `sunColor` tints the disc alone.
    fn physical_options(&self, a: &Attrs) -> Result<PhysicalSkyOptions, String> {
        let c3 = |name: &str| {
            let c = self.working_color(a.paint(name), self.literal_linear([1.0; 4]));
            [c[0] as f64, c[1] as f64, c[2] as f64]
        };
        let date = a.str("date").ok_or("sky: sky=\"physical\" has no date")?;
        let observer = Observer {
            latitude: a.num("latitude", 0.0),
            longitude: a.num("longitude", 0.0),
            altitude: a.num("altitude", 0.0),
            pressure: a.num("pressure", 1013.25),
            temperature: a.num("temperature", 10.0),
            delta_t: a.opt("deltaT"),
        };
        let irradiance =
            effective_sun_irradiance(c3("sunIrradiance"), a.opt("sunIntensity")).map_err(|e| e.to_string())?;
        let atmosphere = atmosphere_options(
            a.str("atmosphere").as_deref() != Some("none"),
            a.num("aerosol", 1.0),
            a.num("ozone", 1.0),
            a.num("planetRadius", 6_360_000.0),
            a.num("atmosphereHeight", 100_000.0),
            a.num("groundAlbedo", 0.3),
            irradiance,
        );
        Ok(PhysicalSkyOptions {
            date,
            observer,
            atmosphere,
            sun_size: a.num("sunSize", 0.53),
            sun_color: c3("sunColor"),
            moon: flag(a, "moon", true),
            moon_intensity: a.num("moonIntensity", 1.0),
        })
    }

    /// The visible procedural sky of a frame that has no 3D pass to draw it (SREP 71): an empty composition under a
    /// dome with `sky="gradient"` and `environmentVisible="true"`. The sky is evaluated per pixel along the frame
    /// camera's rays, as the 3D pass's background is, scaled by the dome's intensity and the camera's exposure, and
    /// stored in the working representation. With its cache key. Lens distortion and depth of field, which have no
    /// effect on a sky at infinity but its distortion, are not applied here.
    pub(super) fn sky_background(
        &mut self,
        plan: &mut Plan,
        ctx: &Ctx,
        space: &Space,
    ) -> Option<(Arc<resources::Tex>, u64)> {
        let g = ctx.g;
        if (0..g.nodes.len()).any(|j| sr_eval::draws_in_3d(g.nodes[j].kind) && visible3(g, j)) {
            return None;
        }
        let ls = ctx.p.scene.lights.as_ref()?;
        let l = ls
            .lights
            .iter()
            .find(|l| l.r#type == m::LightKind::Dome && matches!(l.sky, m::Sky::Gradient | m::Sky::Physical))?;
        let a = Attrs { e: l as &dyn Element, props: element_props(g, &l.id) };
        if !flag(&a, "environmentVisible", false) {
            return None;
        }
        let sky = if l.sky == m::Sky::Physical {
            match self.physical_sky(&a, pixels_per_meter(ctx.p)) {
                Ok((sky, _)) => {
                    let key = self.physical_sky.as_ref().map_or("", |s| s.key.as_str());
                    let mut f = std::hash::DefaultHasher::new();
                    std::hash::Hash::hash(key, &mut f);
                    DomeSky::Physical(sky, std::hash::Hasher::finish(&f))
                }
                Err(e) => {
                    plan.stats.errors.push(format!("{}: {e}", l.id));
                    return None;
                }
            }
        } else {
            DomeSky::Gradient(self.dome_sky(&a))
        };
        let intensity = self.dome_gain(&a);
        let world = Self::pose_world(g, &ls.lights, l, &a, 0).as_mat4();
        let to_env = Mat4::from_quat(world.to_scale_rotation_translation().1).transpose();
        let (cam, ex, cam_size) = self.camera3(g, ctx.p, [g.size[0] as f32, g.size[1] as f32]);
        let vp = Self::clip_fix(&space.xform, space.size, cam_size) * cam.view_proj();
        let inv = vp.inverse();
        let [w, hgt] = space.size;
        let key = h(&[
            sky.key(),
            h(&inv.to_cols_array().map(|v| v.to_bits() as u64)),
            h(&to_env.to_cols_array().map(|v| v.to_bits() as u64)),
            (intensity * ex.exposure).to_bits() as u64,
            ((w as u64) << 32) | hgt as u64,
            self.working.linear as u64,
        ]);
        if let Some((k, t)) = &self.sky_bg {
            if *k == key {
                return Some((t.clone(), key));
            }
        }
        let gain = intensity * ex.exposure;
        let axis = cam.view.inverse().transform_vector3(Vec3::Z);
        let mut px = Vec::with_capacity((w * hgt) as usize);
        for y in 0..hgt {
            for x in 0..w {
                let ndc = glam::Vec4::new(
                    2.0 * (x as f32 + 0.5) / w as f32 - 1.0,
                    1.0 - 2.0 * (y as f32 + 0.5) / hgt as f32,
                    0.0001,
                    1.0,
                );
                let far = inv * ndc;
                // an orthographic camera's every ray is its axis
                let dir = if cam.orthographic { axis } else { far.truncate() / far.w - cam.eye };
                let d = to_env.transform_vector3(dir).normalize_or_zero();
                let c = sky.radiance(d) * gain;
                let st = self.working.store([c.x as f64, c.y as f64, c.z as f64, 1.0]);
                px.push([st[0] as f32, st[1] as f32, st[2] as f32, 1.0]);
            }
        }
        let decoded = resources::Decoded::single(w, hgt, px);
        let t = Arc::new(resources::upload(&self.gpu.device, &self.gpu.queue, &self.bgl1, &decoded, "sky"));
        self.sky_bg = Some((key, t.clone()));
        Some((t, key))
    }

    /// The gain a dome light gives its sky and its star field: `intensity` · 2^`exposure` times the brightest channel
    /// of its colour (SREP 71; the star-fields draft, rule 3).
    fn dome_gain(&self, a: &Attrs) -> f32 {
        let mut color = self.working_color(a.paint("color"), self.literal_linear([1.0; 4]));
        if let Some(k) = a.opt("colorTemperature") {
            let w = self.lin_srgb(sr_3d::light::kelvin_to_rgb(k));
            for c in 0..3 {
                color[c] *= w[c];
            }
        }
        let scale = a.num("intensity", 1.0) as f32 * 2f32.powf(a.num("exposure", 0.0) as f32);
        scale * color[1].max(color[0]).max(color[2])
    }

    /// The star field of the dome light a pass draws (the star-fields draft, rules 2 to 6): each star's world
    /// direction, its flux in the working primaries times the dome's gain and `exposure`, and its disc's radius in
    /// rendered pixels (`pointSize` output pixels across, its flux kept per output pixel under supersampling); and,
    /// with `constellations` and a `view` (the clip transform and the rendered size), rule 5's labels or boundaries as
    /// a coverage mask with their grey. The epoch is the space's at this frame, else the field's `epoch`. Empty
    /// without a field or when it cannot be read, which is reported.
    pub(super) fn star_field3(
        &mut self,
        plan: &mut Plan,
        ctx: &Ctx,
        only: Option<&[String]>,
        exposure: f32,
        view: Option<(Mat4, [u32; 2])>,
    ) -> StarDraw {
        let Some(ls) = ctx.p.scene.lights.as_ref() else { return StarDraw::default() };
        let Some((l, f)) = ls.lights.iter().filter(|l| !only.is_some_and(|ids| !ids.contains(&l.id))).find_map(|l| {
            l.children.iter().find_map(|c| match c {
                m::LightChild::StarField(f) => Some((l, f)),
                _ => None,
            })
        }) else {
            return StarDraw::default();
        };
        let fail = |plan: &mut Plan, e: String| {
            let e = format!("{}: starField: {e}", l.id);
            if !plan.stats.errors.contains(&e) {
                plan.stats.errors.push(e);
            }
            StarDraw::default()
        };
        let Some(asset) = ctx.p.scene.assets.iter().flat_map(|a| &a.children).find_map(|c| match c {
            m::AssetsChild::Catalogue(c) if c.id == f.catalogue => Some(c),
            _ => None,
        }) else {
            return fail(plan, format!("{:?} names no catalogue asset (SF2)", f.catalogue));
        };
        let path = match sr_model::assets::resolve(&asset.src, &Self::base_dir(ctx.p)) {
            sr_model::assets::Resolved::Local(p) => p,
            sr_model::assets::Resolved::Remote(scheme) => {
                return fail(plan, format!("{} is remote ({scheme}) and is read from a local file", asset.src))
            }
        };
        let (limit, zero) = (f.limit_magnitude, f.magnitude_zero.get());
        let key = (path.clone(), limit.to_bits(), zero.to_bits());
        let field = match self.star_fields.get(&key) {
            Some(field) => field.clone(),
            None => {
                let read = sr_3d::space::stars::load_catalogue(&path, Some(&asset.digest))
                    .and_then(|cat| sr_3d::stars::Field::new(&cat, limit, zero));
                match read {
                    Ok(field) => {
                        let field = Arc::new(field);
                        self.star_fields.insert(key, field.clone());
                        field
                    }
                    Err(e) => return fail(plan, e.to_string()),
                }
            }
        };
        let (years, axes) = match ctx.p.skies.first() {
            Some(Some(Ok(sky))) => match sky.star_frame(ctx.g.time) {
                Ok(frame) => frame,
                Err(e) => return fail(plan, e),
            },
            Some(Some(Err(e))) => return fail(plan, e.clone()),
            _ => (f.epoch - 2000.0, sr_3d::stars::SCENE_FROM_ICRF_AXES),
        };
        let stars = match field.at(years, f.proper_motion, &axes) {
            Ok(stars) => stars,
            Err(e) => return fail(plan, e.to_string()),
        };
        let a = Attrs { e: l as &dyn Element, props: element_props(ctx.g, &l.id) };
        // under a physical sky each star is dimmed by the transmittance toward it, and the ground hides those below
        // the horizon (rule 6); the dome's directions are the sky's
        let sky = if l.sky == m::Sky::Physical {
            match self.physical_sky(&a, pixels_per_meter(ctx.p)) {
                Ok((sky, _)) => Some(sky),
                Err(e) => return fail(plan, e),
            }
        } else {
            None
        };
        let ss = self.star_scale as f32;
        let dome = self.dome_gain(&a) * exposure;
        let gain = dome * ss * ss;
        let world = Self::pose_world(ctx.g, &ls.lights, l, &a, 0).as_mat4();
        let rotation = Mat4::from_quat(world.to_scale_rotation_translation().1);
        let turn = |d: [f64; 3]| rotation.transform_vector3(Vec3::from(d.map(|v| v as f32)));
        let radius = f.point_size.get() as f32 / 2.0 * ss;
        let mut drawn = Vec::with_capacity(stars.len());
        for s in &stars {
            let t = match sky.as_ref().map(|sky| sky.transmittance(s.direction)) {
                None => [1.0; 3],
                Some(Ok(t)) => t,
                Some(Err(e)) => return fail(plan, e.to_string()),
            };
            let dir = turn(s.direction);
            let c = self.lin_srgb(s.colour.map(|v| v as f32));
            let c: [f32; 3] = std::array::from_fn(|k| c[k] * (s.flux * t[k]) as f32 * gain);
            drawn.push(StarInstance { dir: [dir.x, dir.y, dir.z, 0.0], rgb: [c[0], c[1], c[2], radius] });
        }
        let stars = drawn;
        let overlay = match (f.constellations, view) {
            (m::Constellations::None, _) | (_, None) => None,
            (kind, Some((vp, size))) => {
                let labels = match kind {
                    m::Constellations::Labels => match field.labels(years, f.proper_motion, &axes) {
                        Ok(labels) => labels.into_iter().map(|(a, d)| (a, turn(d))).collect(),
                        Err(e) => return fail(plan, e.to_string()),
                    },
                    _ => Vec::new(),
                };
                let lines: Vec<Vec<Vec3>> = match kind {
                    m::Constellations::Boundaries => sr_3d::stars::boundaries()
                        .iter()
                        .map(|l| l.iter().map(|d| turn(sr_3d::space::mat_apply(&axes, *d))).collect())
                        .collect(),
                    _ => Vec::new(),
                };
                let marks = crate::star_overlay::Marks { labels: &labels, lines: &lines };
                let mask = crate::star_overlay::coverage(self.text.lib(), &marks, &vp, size, ss as f64);
                Some((mask, self.lin_srgb([crate::star_overlay::GREY * dome; 3])))
            }
        };
        StarDraw { stars, overlay }
    }

    /// The star field of a frame that has no 3D pass to draw it (the star-fields draft, rule 6): the stars through
    /// the frame camera, splatted into a texture of the space with no coverage (they add to whatever is under them)
    /// in the working representation, with its cache key.
    pub(super) fn stars_background(
        &mut self,
        plan: &mut Plan,
        ctx: &Ctx,
        space: &Space,
    ) -> Option<(Arc<resources::Tex>, u64)> {
        let g = ctx.g;
        if (0..g.nodes.len()).any(|j| sr_eval::draws_in_3d(g.nodes[j].kind) && visible3(g, j)) {
            return None;
        }
        let (cam, ex, cam_size) = self.camera3(g, ctx.p, [g.size[0] as f32, g.size[1] as f32]);
        let vp = Self::clip_fix(&space.xform, space.size, cam_size) * cam.view_proj();
        let view = (!cam.orthographic).then_some((vp, space.size));
        let StarDraw { stars, overlay } = self.star_field3(plan, ctx, None, ex.exposure, view);
        if stars.is_empty() && overlay.is_none() {
            return None;
        }
        if cam.orthographic {
            let m = "a star field is not drawn through an orthographic camera".to_string();
            if !plan.stats.unsupported.contains(&m) {
                plan.stats.unsupported.push(m);
            }
            return None;
        }
        let [w, hgt] = space.size;
        let key = h(&[
            h(&stars.iter().flat_map(|s| s.dir.iter().chain(&s.rgb)).map(|v| v.to_bits() as u64).collect::<Vec<_>>()),
            overlay.as_ref().map_or(0, |(mask, grey)| {
                let words: Vec<u64> = mask
                    .chunks(8)
                    .map(|c| c.iter().enumerate().fold(0u64, |w, (i, &b)| w | (b as u64) << (8 * i)))
                    .collect();
                h(&[h(&words), h(&grey.map(|v| v.to_bits() as u64))])
            }),
            h(&vp.to_cols_array().map(|v| v.to_bits() as u64)),
            ((w as u64) << 32) | hgt as u64,
            self.working.linear as u64,
            0x57a5,
        ]);
        if let Some((k, t)) = &self.stars_bg {
            if *k == key {
                return Some((t.clone(), key));
            }
        }
        let points: Vec<sr_3d::stars::Point> = stars
            .iter()
            .filter_map(|s| {
                let c = vp * glam::Vec4::new(s.dir[0], s.dir[1], s.dir[2], 0.0);
                (c.w > 0.0).then(|| sr_3d::stars::Point {
                    pixel: [(c.x / c.w + 1.0) as f64 * 0.5 * w as f64, (1.0 - c.y / c.w) as f64 * 0.5 * hgt as f64],
                    rgb: [s.rgb[0], s.rgb[1], s.rgb[2]],
                })
            })
            .collect();
        let mut buf = vec![[0f32; 3]; (w * hgt) as usize];
        if let Some(s) = stars.first() {
            sr_3d::stars::splat(&mut buf, space.size, &points, 2.0 * s.rgb[3] as f64);
        }
        // rule 5's labels or boundaries add their grey where they cover
        if let Some((mask, grey)) = &overlay {
            for (c, &m) in buf.iter_mut().zip(mask) {
                let k = m as f32 / 255.0;
                for (c, g) in c.iter_mut().zip(grey) {
                    *c += g * k;
                }
            }
        }
        let px = buf
            .iter()
            .map(|c| {
                let st = self.working.store([c[0] as f64, c[1] as f64, c[2] as f64, 0.0]);
                [st[0] as f32, st[1] as f32, st[2] as f32, 0.0]
            })
            .collect();
        let decoded = resources::Decoded::single(w, hgt, px);
        let t = Arc::new(resources::upload(&self.gpu.device, &self.gpu.queue, &self.bgl1, &decoded, "stars"));
        self.stars_bg = Some((key, t.clone()));
        Some((t, key))
    }

    /// Applies a light's transform constraints: look-at aims it, copy-position moves it to the
    /// target (plus offset), follow-path rides a path, distance clamps its range. `parent` is part
    /// of the light's pose (`pose_world`).
    fn constrain_light(
        plan: &mut Plan,
        g: &FrameGraph,
        lights: &[m::Light],
        e: &dyn Element,
        id: &str,
        origin: DVec3,
        lt: &mut Light3,
    ) {
        for c in sr_model::element::children(e) {
            if c.element_name() != "transformConstraint" {
                continue;
            }
            let ca = Attrs { e: c, props: None };
            let kind = ca.str("type").unwrap_or_default();
            let w = ca.num("influence", 1.0).clamp(0.0, 1.0) as f32;
            let joint = ca.str("targetJoint");
            let target = ca
                .str("target")
                .and_then(|t| Self::target_joint_point(g, lights, &t, joint.as_deref()))
                .map(|t| (t - origin).as_vec3());
            let off = Vec3::new(ca.num("offsetX", 0.0) as f32, ca.num("offsetY", 0.0) as f32, 0.0);
            match (kind.as_str(), target) {
                ("look-at", Some(t)) => {
                    let want = (t - lt.pos).normalize_or(lt.dir);
                    let dir = lt.dir.lerp(want, w).normalize_or(want);
                    let up = if dir.y.abs() > 0.99 { Vec3::Z } else { Vec3::Y };
                    lt.right = up.cross(dir).normalize_or(Vec3::X) * -1.0;
                    lt.dir = dir;
                }
                ("parent", Some(_)) => {}
                ("copy-position" | "copy-transform", Some(t)) => lt.pos = lt.pos.lerp(t + off, w),
                ("distance", Some(t)) => {
                    let d = lt.pos - t;
                    let len = d.length();
                    let lo = ca.num("minDistance", 0.0) as f32;
                    let hi = ca.opt("maxDistance").map(|v| v as f32).unwrap_or(f32::MAX);
                    if len > 1e-6 {
                        lt.pos = lt.pos.lerp(t + d / len * len.clamp(lo, hi), w);
                    }
                }
                ("follow-path", _) => match ca.str("path").map(|d| sr_eval::path::MotionPath::parse(&d)) {
                    Some(Ok(mp)) => {
                        let (q, _) = mp.sample(ca.num("progress", 0.0).clamp(0.0, 1.0), true);
                        let at = Vec3::new((q[0] - origin.x) as f32, (q[1] - origin.y) as f32, lt.pos.z) + off;
                        lt.pos = lt.pos.lerp(at, w);
                    }
                    _ => plan.stats.errors.push(format!("{id}: follow-path constraint needs a valid @path")),
                },
                ("look-at" | "parent" | "copy-position" | "copy-transform" | "distance", None) => {
                    plan.stats.errors.push(format!("{id}: {kind} constraint target not found"))
                }
                (other, _) => {
                    let m = format!("{id}: {other} constraints do not apply to lights");
                    if !plan.stats.unsupported.contains(&m) {
                        plan.stats.unsupported.push(m);
                    }
                }
            }
        }
    }

    fn light(
        &self,
        kind: LightKind,
        a: &Attrs,
        color: Vec3,
        dir: Vec3,
        right: Vec3,
        ies: Option<Arc<Vec<f32>>>,
    ) -> Light3 {
        let outer = (a.num("spotAngle", 45.0) as f32 * 0.5).to_radians();
        let inner =
            a.opt("innerConeAngle").map(|v| (v as f32 * 0.5).to_radians()).unwrap_or(outer * 0.8).min(outer - 1e-3);
        let w = a.opt("width").map(|v| v as f32).unwrap_or(50.0);
        let hgt = a.opt("height").map(|v| v as f32).unwrap_or(w);
        let r = a.opt("radius").map(|v| v as f32).unwrap_or(if kind == LightKind::Disk { w * 0.5 } else { 10.0 });
        Light3 {
            contact: if flag(a, "contactShadows", false) { a.num("contactShadowLength", 20.0) as f32 } else { 0.0 },
            kind,
            pos: Vec3::new(a.num("x", 0.0) as f32, a.num("y", 0.0) as f32, a.num("z", 0.0) as f32),
            dir,
            right,
            color,
            range: a.opt("range").map(|v| v as f32).unwrap_or(0.0),
            falloff: a.num("falloff", 2.0) as f32,
            cos_outer: outer.cos(),
            cos_inner: inner.max(0.0).cos(),
            cast_shadow: flag(a, "castShadow", false),
            softness: a.num("shadowSoftness", 0.0) as f32,
            bias: a.num("shadowBias", 0.0005) as f32,
            map_size: a.num("shadowMapSize", 2048.0) as u32,
            size: [w, hgt, r],
            ies,
            affects_diffuse: flag(a, "affectsDiffuse", true),
            affects_specular: flag(a, "affectsSpecular", true),
        }
    }

    fn sphere_pipe(&mut self) -> &SpherePipe {
        let d = self.gpu.device.clone();
        let format = self.format;
        self.sphere.get_or_insert_with(|| {
            let module = d.create_shader_module(wgpu::ShaderModuleDescriptor {
                label: Some("sphere"),
                source: wgpu::ShaderSource::Wgsl(crate::three::sphere_src().into()),
            });
            let fs = wgpu::ShaderStages::FRAGMENT;
            let bgl = d.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
                label: Some("sphere"),
                entries: &[
                    wgpu::BindGroupLayoutEntry {
                        binding: 0,
                        visibility: fs,
                        ty: wgpu::BindingType::Buffer {
                            ty: wgpu::BufferBindingType::Uniform,
                            has_dynamic_offset: false,
                            min_binding_size: None,
                        },
                        count: None,
                    },
                    wgpu::BindGroupLayoutEntry {
                        binding: 1,
                        visibility: fs,
                        ty: wgpu::BindingType::Texture {
                            sample_type: wgpu::TextureSampleType::Float { filterable: true },
                            view_dimension: wgpu::TextureViewDimension::D2Array,
                            multisampled: false,
                        },
                        count: None,
                    },
                    wgpu::BindGroupLayoutEntry {
                        binding: 2,
                        visibility: fs,
                        ty: wgpu::BindingType::Sampler(wgpu::SamplerBindingType::Filtering),
                        count: None,
                    },
                ],
            });
            let layout = d.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
                label: Some("sphere"),
                bind_group_layouts: &[Some(&bgl)],
                immediate_size: 0,
            });
            let pipe = {
                let _creation = crate::gpu::creation_lock();
                d.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
                    label: Some("sphere"),
                    layout: Some(&layout),
                    vertex: wgpu::VertexState {
                        module: &module,
                        entry_point: Some("vs_main"),
                        compilation_options: Default::default(),
                        buffers: &[],
                    },
                    primitive: Default::default(),
                    depth_stencil: None,
                    multisample: Default::default(),
                    fragment: Some(wgpu::FragmentState {
                        module: &module,
                        entry_point: Some("fs_main"),
                        compilation_options: Default::default(),
                        targets: &[Some(format.into())],
                    }),
                    multiview_mask: None,
                    cache: None,
                })
            };
            let smp = d.create_sampler(&wgpu::SamplerDescriptor {
                mag_filter: wgpu::FilterMode::Linear,
                min_filter: wgpu::FilterMode::Linear,
                ..Default::default()
            });
            SpherePipe { pipe, bgl, smp }
        })
    }

    /// Renders a `scene360` frame: six cube faces per eye from the viewport camera,
    /// reprojected into the layout. 2D content outside isolated groups is placed
    /// in space like 2.5D layers at its own depth.
    pub(super) fn render_360(
        &mut self,
        g: &FrameGraph,
        p: &Program,
        mut provider: Option<super::SubProvider<'_>>,
    ) -> Frame {
        let s = p.scene.scene360.as_ref().expect("scene360");
        let (w, hgt) = (s.width.clamp(16, 16384) as f32, s.height.clamp(16, 16384) as f32);
        let ipd = s.interpupillary.get() as f32 * 100.0;
        let eyes: Vec<(f32, [f32; 4])> = match s.stereo {
            m::Stereo::Mono => vec![(0.0, [0.0, 0.0, w, hgt])],
            m::Stereo::TopBottom => {
                vec![(-ipd * 0.5, [0.0, 0.0, w, hgt * 0.5]), (ipd * 0.5, [0.0, hgt * 0.5, w, hgt * 0.5])]
            }
            m::Stereo::LeftRight => {
                vec![(-ipd * 0.5, [0.0, 0.0, w * 0.5, hgt]), (ipd * 0.5, [w * 0.5, 0.0, w * 0.5, hgt])]
            }
        };
        let (rw, rh) = (eyes[0].1[2], eyes[0].1[3]);
        let mode = match s.layout {
            m::Scene360Layout::Equirectangular => 0.0,
            m::Scene360Layout::Cubemap => 1.0,
            m::Scene360Layout::Eac => 2.0,
            m::Scene360Layout::Fisheye180 => 3.0,
        };
        let side = match mode as u32 {
            0 => rw / 4.0,
            1 | 2 => (rw / 3.0).max(rh / 2.0),
            _ => rw.min(rh) / 2.0,
        }
        .ceil()
        .clamp(16.0, 4096.0) as u32;
        // the face graph: square frames, the viewport camera, 2D content placed in space
        let mut gf = g.clone();
        gf.size = [side as f64, side as f64];
        let mut problems = Vec::new();
        if let Some(vc) = &s.viewport_camera {
            // a camera inside a viewport3D never views the document's scene (SREP 74 §2)
            match (0..gf.nodes.len()).find(|&k| {
                &*gf.nodes[k].id == vc.as_str()
                    && gf.nodes[k].kind == "camera"
                    && sr_eval::viewport_of(&gf.nodes, k).is_none()
            }) {
                Some(k) => gf.camera = Some(k as u32),
                None => problems.push(format!("scene360: viewport camera {vc} is not a camera")),
            }
        }
        let mut has_kids = vec![false; gf.nodes.len()];
        for n in &gf.nodes {
            if let Some(pi) = n.parent {
                has_kids[pi as usize] = true;
            }
        }
        let mut blocked = vec![false; gf.nodes.len()];
        // a container with a threeD of its own is placed as one picture: its children draw flat onto it
        let own3: Vec<bool> = gf.nodes.iter().map(|n| n.three_d.is_some()).collect();
        let mut floated = std::collections::HashSet::new();
        for k in 0..gf.nodes.len() {
            let under_iso = gf.nodes[k]
                .parent
                .map(|pi| {
                    let (pn, kids) = (&gf.nodes[pi as usize], has_kids[pi as usize]);
                    blocked[pi as usize] || Self::isolated_flat(pn, kids, true) || (own3[pi as usize] && kids)
                })
                .unwrap_or(false);
            blocked[k] = under_iso;
            let n = &mut gf.nodes[k];
            if !under_iso && n.three_d.is_none() && !matches!(n.kind, "object3D" | "camera") {
                n.three_d = Some([0.0, 0.0, 0.0]);
                floated.insert(n.id.clone());
            }
        }
        let d = self.gpu.device.clone();
        // the faces come back at the quality tier's size (half a side at draft)
        let scale = Tier::of(self.quality.unwrap_or(p.scene.project.quality)).scale;
        let fside = (side as f64 * scale).round().max(1.0) as u32;
        let faces = d.create_texture(&wgpu::TextureDescriptor {
            label: Some("360-faces"),
            size: wgpu::Extent3d { width: fside, height: fside, depth_or_array_layers: 6 * eyes.len() as u32 },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            // the frames are copied in: the working format
            format: self.format,
            usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
            view_formats: &[],
        });
        let rots = face_rotations();
        let mut stats = RenderStats::default();
        let outer_floated = std::mem::replace(&mut self.floated, floated);
        for (e, (shift, _)) in eyes.iter().enumerate() {
            for (k, rot) in rots.iter().enumerate() {
                self.view_override = Some(ViewOverride {
                    face: *rot,
                    eye_shift: *shift,
                    fov: 90.0,
                    frame: [g.size[0] as f32, g.size[1] as f32],
                });
                let f = self.render_from(&gf, p, provider.as_mut().map(|pv| pv.reborrow()));
                let mut enc = d.create_command_encoder(&Default::default());
                enc.copy_texture_to_texture(
                    wgpu::TexelCopyTextureInfo {
                        texture: &f.texture.tex,
                        mip_level: 0,
                        origin: wgpu::Origin3d::ZERO,
                        aspect: wgpu::TextureAspect::All,
                    },
                    wgpu::TexelCopyTextureInfo {
                        texture: &faces,
                        mip_level: 0,
                        origin: wgpu::Origin3d { x: 0, y: 0, z: (e * 6 + k) as u32 },
                        aspect: wgpu::TextureAspect::All,
                    },
                    wgpu::Extent3d {
                        width: fside.min(f.texture.size[0]),
                        height: fside.min(f.texture.size[1]),
                        depth_or_array_layers: 1,
                    },
                );
                crate::gpu::submit(&self.gpu.queue, [enc.finish()]);
                self.submitted();
                let fs = f.stats;
                stats.draws += fs.draws;
                stats.targets += fs.targets;
                stats.fx_passes += fs.fx_passes;
                stats.objects3d += fs.objects3d;
                stats.triangles += fs.triangles;
                stats.splats += fs.splats;
                stats.video_frames += fs.video_frames;
                stats.subframes += fs.subframes;
                stats.decode_wait += fs.decode_wait;
                stats.vector_seconds += fs.vector_seconds;
                stats.sim_rigid_seconds += fs.sim_rigid_seconds;
                stats.sim_ocean_seconds += fs.sim_ocean_seconds;
                stats.sim_smoke_seconds += fs.sim_smoke_seconds;
                stats.sim_particles_seconds += fs.sim_particles_seconds;
                stats.draw_prep_seconds += fs.draw_prep_seconds;
                stats.volume_prep_seconds += fs.volume_prep_seconds;
                stats.pt_assemble_seconds += fs.pt_assemble_seconds;
                stats.pt_bvh_seconds += fs.pt_bvh_seconds;
                stats.pt_pack_seconds += fs.pt_pack_seconds;
                for m in fs.unsupported {
                    if !stats.unsupported.contains(&m) {
                        stats.unsupported.push(m);
                    }
                }
                for m in fs.errors {
                    if !stats.errors.contains(&m) {
                        stats.errors.push(m);
                    }
                }
            }
        }
        self.view_override = None;
        self.floated = outer_floated;
        stats.unsupported.extend(problems);
        let out = Arc::new(resources::create_as(&d, &self.bgl1, self.format, [w as u32, hgt as u32], 1, "360"));
        let sp = self.sphere_pipe();
        let mut enc = d.create_command_encoder(&Default::default());
        {
            let mut ubytes = Vec::new();
            for (_, region) in &eyes {
                let u =
                    SphereU { faces: rots.map(|r| r.to_cols_array_2d()), mode: [mode, 0.0, 0.0, 0.0], region: *region };
                let mut b = bytemuck::bytes_of(&u).to_vec();
                b.resize(b.len().div_ceil(256) * 256, 0);
                ubytes.push(b);
            }
            let binds: Vec<(wgpu::BindGroup, wgpu::Buffer)> = ubytes
                .iter()
                .enumerate()
                .map(|(e, b)| {
                    use wgpu::util::DeviceExt;
                    let buf = d.create_buffer_init(&wgpu::util::BufferInitDescriptor {
                        label: Some("360"),
                        contents: b,
                        usage: wgpu::BufferUsages::UNIFORM,
                    });
                    let view = faces.create_view(&wgpu::TextureViewDescriptor {
                        dimension: Some(wgpu::TextureViewDimension::D2Array),
                        base_array_layer: (e * 6) as u32,
                        array_layer_count: Some(6),
                        ..Default::default()
                    });
                    let bg = d.create_bind_group(&wgpu::BindGroupDescriptor {
                        label: Some("360"),
                        layout: &sp.bgl,
                        entries: &[
                            wgpu::BindGroupEntry { binding: 0, resource: buf.as_entire_binding() },
                            wgpu::BindGroupEntry { binding: 1, resource: wgpu::BindingResource::TextureView(&view) },
                            wgpu::BindGroupEntry { binding: 2, resource: wgpu::BindingResource::Sampler(&sp.smp) },
                        ],
                    });
                    (bg, buf)
                })
                .collect();
            let mut rp = enc.begin_render_pass(&wgpu::RenderPassDescriptor {
                label: Some("360"),
                color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                    view: &out.view,
                    resolve_target: None,
                    depth_slice: None,
                    ops: wgpu::Operations {
                        load: wgpu::LoadOp::Clear(wgpu::Color::TRANSPARENT),
                        store: wgpu::StoreOp::Store,
                    },
                })],
                depth_stencil_attachment: None,
                timestamp_writes: None,
                occlusion_query_set: None,
                multiview_mask: None,
            });
            rp.set_pipeline(&sp.pipe);
            for ((bg, _), (_, region)) in binds.iter().zip(&eyes) {
                rp.set_viewport(region[0], region[1], region[2], region[3], 0.0, 1.0);
                rp.set_bind_group(0, bg, &[]);
                rp.draw(0..3, 0..1);
            }
        }
        crate::gpu::submit(&self.gpu.queue, [enc.finish()]);
        self.submitted();
        stats.targets += 1;
        Frame { texture: out, stats }
    }

    /// Frame clip space → this target's clip space, where `to_target` maps the camera's frame pixels to target pixels
    /// (the space's transform, after a viewport's world for a viewport3D's scene).
    fn clip_fix(to_target: &Affine, size: [u32; 2], cam_size: [f32; 2]) -> Mat4 {
        let (tw, th) = (size[0] as f32, size[1] as f32);
        let to_px = Mat4::from_cols_array(&[
            cam_size[0] * 0.5,
            0.0,
            0.0,
            0.0,
            0.0,
            -cam_size[1] * 0.5,
            0.0,
            0.0,
            0.0,
            0.0,
            1.0,
            0.0,
            cam_size[0] * 0.5,
            cam_size[1] * 0.5,
            0.0,
            1.0,
        ]);
        let to_ndc = Mat4::from_cols_array(&[
            2.0 / tw,
            0.0,
            0.0,
            0.0,
            0.0,
            -2.0 / th,
            0.0,
            0.0,
            0.0,
            0.0,
            1.0,
            0.0,
            -1.0,
            1.0,
            0.0,
            1.0,
        ]);
        to_ndc * embed(to_target) * to_px
    }

    /// Projection of 2.5D layers: target pixels (with z) → target clip space through the frame camera. Inside a
    /// picture placed in 2.5D (`planes`), a point goes where the camera sees it after the picture's own turn and
    /// depth, taken back onto the picture, so that the picture's placement puts it there once more: the camera sees
    /// it once.
    pub(super) fn proj25(&self, g: &FrameGraph, p: &Program, space: &Space) -> Mat4 {
        if let Some(m) = self.planes.last().and_then(|pl| pl.within(space)) {
            return m;
        }
        let (cam, ex, cam_size) = self.camera3(g, p, [g.size[0] as f32, g.size[1] as f32]);
        let back = space.xform.inverse().map(|a| embed_d(&a)).unwrap_or(DMat4::IDENTITY);
        Self::clip_fix(&space.xform, space.size, cam_size) * cam.view_proj() * rebase(back, ex.origin)
    }

    /// How node `i` (a container with `threeD`) places its picture in `space`: see [`Plane`].
    pub(super) fn plane_of(&self, ctx: &Ctx, i: usize, space: &Space) -> Plane {
        let n = &ctx.g.nodes[i];
        let [z, rx, ry] = n.three_d.unwrap_or([0.0; 3]);
        let pivot = space.xform.then(&n.world).apply(n.anchor);
        // the turn of `project_25` as a matrix: about the pivot by rotationX then rotationY, then to depth zDepth
        let (sx, cx) = (libm::sin(rx.to_radians()), libm::cos(rx.to_radians()));
        let (sy, cy) = (libm::sin(ry.to_radians()), libm::cos(ry.to_radians()));
        let turn_x = DMat4::from_cols(
            DVec4::new(1.0, 0.0, 0.0, 0.0),
            DVec4::new(0.0, cx, -sx, 0.0),
            DVec4::new(0.0, sx, cx, 0.0),
            DVec4::W,
        );
        let turn_y = DMat4::from_cols(DVec4::new(cy, 0.0, sy, 0.0), DVec4::Y, DVec4::new(-sy, 0.0, cy, 0.0), DVec4::W);
        let placed = DMat4::from_translation(DVec3::new(pivot[0], pivot[1], z))
            * turn_y
            * turn_x
            * DMat4::from_translation(DVec3::new(-pivot[0], -pivot[1], 0.0));
        let k = self.proj25(ctx.g, ctx.p, space).as_dmat4() * placed;
        let hash = h(&[h(&k.to_cols_array().map(f64::to_bits)), h(&space.xform.0.map(hf))]);
        Plane { k, to_sheet: space.xform, hash }
    }

    /// Project text-space xyz through the layer camera, then back onto the layer's flat plane.
    /// The compositor projects that plane once more, giving the same screen point as the 3D glyph.
    pub(super) fn text_projection(
        &self,
        ctx: &Ctx,
        n: &FrameNode,
        space: &Space,
        to_local: &Xf,
    ) -> Option<[[f64; 4]; 3]> {
        let projection = if n.three_d.is_some() {
            let i = ctx.g.nodes.iter().position(|node| node.id == n.id)?;
            self.plane_of(ctx, i, space).k
        } else if !self.planes.is_empty() {
            self.proj25(ctx.g, ctx.p, space).as_dmat4()
        } else {
            // Ordinary 2D text has no layer camera: use the engine's implicit 60-degree view.
            let frame = ctx.g.size.map(|v| v as f32);
            let cam = camera::resolve(&CameraParams::default(), frame[0], frame[1]);
            (Self::clip_fix(&space.xform, space.size, frame)
                * cam.view_proj()
                * space.xform.inverse().map(|a| embed(&a)).unwrap_or(Mat4::IDENTITY))
            .as_dmat4()
        };
        let k = projection * embed(&space.xform.then(&n.world).then(&Affine(to_local.0))).as_dmat4();
        let column = |v: DVec4| DVec3::new(v.x, v.y, v.w);
        let hom = DMat3::from_cols(column(k.x_axis), column(k.y_axis), column(k.w_axis));
        let det = hom.determinant();
        if !det.is_finite() || det.abs() < 1e-15 {
            return None;
        }
        let back = hom.inverse();
        let columns = [k.x_axis, k.y_axis, k.z_axis, k.w_axis].map(|v| back * column(v));
        Some(std::array::from_fn(|r| std::array::from_fn(|c| columns[c][r])))
    }

    /// Whether a node below node `i` is placed in 2.5D (and so depends on the plane `i` is placed in).
    pub(super) fn places_inside(ctx: &Ctx, i: usize) -> bool {
        let mut stack = ctx.kids[i].clone();
        while let Some(k) = stack.pop() {
            if ctx.g.nodes[k].three_d.is_some() || Self::glyph_depth(&ctx.g.nodes[k]) {
                return true;
            }
            stack.extend_from_slice(&ctx.kids[k]);
        }
        false
    }

    /// The 3D objects of node `i`'s block, which render together in one pass (one depth buffer, one
    /// environment dome): the run of its siblings, in paint order, that no drawn 2D sibling interrupts
    /// (cameras and 2.5D nodes belong to the 3D content and do not end a block). Blocks
    /// composite in document order like other nodes. Motion blur accumulates a whole pass over the
    /// shutter, driven by its first member: rendering blurred objects one pass each would repaint the dome
    /// over the objects drawn before them.
    /// Rule 3 of the scale draft: camera `ci`'s `scaleBar`, measured through the camera framing `frame` pixels
    /// (`surface`: the nearest surface under its centre over the passes it saw), drawn over `space` through
    /// `to_target` in the pending vector batch of `cmds`, and recorded in the stats.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn scale_bar3(
        &mut self,
        plan: &mut Plan,
        ctx: &Ctx,
        space: &Space,
        cmds: &mut Vec<Cmd>,
        ci: usize,
        frame: [f32; 2],
        to_target: Affine,
        surface: Option<f64>,
    ) {
        use crate::scale_bar::{self as sb, Measured};
        let g = ctx.g;
        let n = &g.nodes[ci];
        let Some(e) = sb::bar_of(&*n.elem) else { return };
        let fail = |plan: &mut Plan, m: String| {
            let m = format!("{}: {m}", n.id);
            if !plan.stats.errors.contains(&m) {
                plan.stats.errors.push(m);
            }
        };
        if self.view_override.is_some() {
            let m = format!("{}: a scale bar is not drawn in a 360 face", n.id);
            if !plan.stats.unsupported.contains(&m) {
                plan.stats.unsupported.push(m);
            }
            return;
        }
        let spec = match sb::spec(e) {
            Ok(s) => s,
            Err(err) => return fail(plan, err.to_string()),
        };
        let (cam, ex, _) = self.camera3_of(g, ctx.p, frame, Some(ci), None);
        let ppm = pixels_per_meter(ctx.p);
        let (measured, depth, bar) = if cam.orthographic {
            let oh = ex.bar.ortho_height;
            (Measured::OrthoHeight, oh, sb::orthographic(&spec, oh, f64::from(frame[1]), ppm))
        } else {
            let (m, d) = sb::measure(&spec, ex.bar.target, || surface, f64::from(cam.far));
            (m, d, sb::perspective(&spec, d, ex.bar.focal_px, ppm))
        };
        let bar = match bar {
            Ok(b) => b,
            Err(err) => return fail(plan, err.to_string()),
        };
        plan.stats.scale_bars.push(sb::Drawn {
            camera: n.id.to_string(),
            measured,
            depth,
            pixels: bar.pixels,
            label: bar.label.clone(),
        });
        let frame = [f64::from(frame[0]), f64::from(frame[1])];
        let white = sr_vector::Paint::Solid { rgba: [1.0; 4], srgb: false };
        let colour = Attrs { e, props: None }.paint("color");
        let paint = match colour {
            Some(v) => self.vector_paint(plan, ctx.p, g, &v, sb::rect(&spec, &bar, frame), "scaleBar"),
            None => Some(white),
        };
        // a transparent bar draws nothing
        let Some(paint) = paint else { return };
        let hash = sr_eval::rng::hash_str(&format!("{spec:?} {bar:?} {paint:?} {frame:?} {:?}", to_target.0));
        let scene = match sb::scene(self.text.lib(), &spec, &bar, frame, paint) {
            Ok(s) => s.transformed(&Xf(to_target.0)),
            Err(err) => return fail(plan, err.to_string()),
        };
        let key = cmds as *const Vec<Cmd> as usize;
        match plan.vbatches.iter_mut().find(|b| b.key == key) {
            Some(b) => {
                b.scene.extend(scene);
                b.hash = h(&[b.hash, hash]);
            }
            None => plan.vbatches.push(VBatch {
                key,
                space: *space,
                scene,
                hash: h(&[hash, space.size[0] as u64, space.size[1] as u64]),
                first: format!("{}/scaleBar", n.id),
            }),
        }
    }

    /// The nearest surface of `draws` under the frame centre of camera `ci` seen through `cam`, when its
    /// `scaleBar` measures it (no `distance`, no target, a perspective camera).
    fn bar_surface(
        g: &FrameGraph,
        ci: Option<usize>,
        cam: &CameraView,
        ex: &CamExtras,
        draws: &[Draw3],
    ) -> Option<f64> {
        let e = crate::scale_bar::bar_of(&*g.nodes[ci?].elem)?;
        let spec = crate::scale_bar::spec(e).ok()?;
        if spec.distance.is_some() || ex.bar.target.is_some() || cam.orthographic {
            return None;
        }
        let axis = cam.view.inverse().transform_vector3(Vec3::Z).as_dvec3().normalize();
        let meshes = draws.iter().map(|d| {
            let (v, i) = d.mesh.cpu();
            (d.model, v, i)
        });
        crate::scale_bar::centre_surface(cam.eye.as_dvec3(), axis, f64::from(cam.near), f64::from(cam.far), meshes)
    }

    pub(super) fn three_members(g: &FrameGraph, i: usize) -> Vec<usize> {
        let parent = g.nodes[i].parent;
        let mut run = Vec::new();
        let mut found = false;
        for (j, m) in g.nodes.iter().enumerate().filter(|(_, m)| m.parent == parent) {
            let three = sr_eval::draws_in_3d(m.kind) || m.kind == "camera" || m.three_d.is_some();
            if !three && m.draw {
                // a drawn 2D sibling ends the block
                if found {
                    break;
                }
                run.clear();
                continue;
            }
            if sr_eval::draws_in_3d(m.kind) && visible3(g, j) {
                run.push(j);
            }
            found |= j == i;
        }
        run
    }

    /// The black hole pass of a camera with `geodesics="true"`: the hole, its disk and the camera's
    /// view as a [`crate::geodesic::GeodesicScene`]. `Ok(None)` when no camera asks for it (a black
    /// hole is then not drawn, which is noted); an error when the pass cannot be drawn as asked.
    #[allow(clippy::too_many_arguments)]
    fn geodesic_scene(
        g: &FrameGraph,
        p: &Program,
        camera: Option<usize>,
        members: &[usize],
        cam: &CameraView,
        ex: &CamExtras,
        size: [u32; 2],
        cam_size: [f32; 2],
        unsupported: &mut Vec<String>,
    ) -> Result<Option<crate::geodesic::GeodesicScene>, String> {
        use crate::geodesic::{Disk, GeodesicScene, Pattern};
        let wants = camera.is_some_and(|ci| flag(&attrs(&g.nodes[ci]), "geodesics", false));
        let holes: Vec<usize> = members.iter().copied().filter(|j| g.nodes[*j].kind == "blackHole").collect();
        let Some(&hole) = holes.first() else {
            return if wants { Err("camera geodesics=\"true\" needs a blackHole".into()) } else { Ok(None) };
        };
        if !wants {
            unsupported
                .push(format!("{}: a blackHole is drawn only by a camera with geodesics=\"true\"", g.nodes[hole].id));
            return Ok(None);
        }
        if holes.len() > 1 {
            return Err(format!("{}: a scene has one blackHole", g.nodes[holes[1]].id));
        }
        if let Some(other) = members.iter().find(|j| !matches!(g.nodes[**j].kind, "blackHole" | "accretionDisk")) {
            let n = &g.nodes[*other];
            return Err(format!(
                "{}: a camera with geodesics=\"true\" draws a black hole and its disk only; the {} is not drawn",
                n.id, n.kind
            ));
        }
        let lights = doc_lights(p);
        let h = &g.nodes[hole];
        let a = attrs(h);
        let mass = a.num("mass", 1.0) as f32;
        if !(mass > 0.0 && mass.is_finite()) {
            return Err(format!("{}: mass must be positive", h.id));
        }
        let centre = (Self::world3(g, lights, hole, 0).transform_point3(DVec3::ZERO) - ex.origin).as_vec3();
        let distance = (cam.eye - centre).length();
        if distance <= 3.0 * mass {
            return Err(format!(
                "{}: the camera is {distance} from the hole, within 3 mass ({}) where no observer is at rest",
                h.id,
                3.0 * mass
            ));
        }
        let mut time_scale = 1.0;
        let mut seed = 0u32;
        let disk = members
            .iter()
            .copied()
            .filter(|j| g.nodes[*j].kind == "accretionDisk")
            // the hole as the disk names it, in the disk's scope (an included document's ids carry the include's)
            .find(|j| {
                attrs(&g.nodes[*j])
                    .str("blackHole")
                    .is_none_or(|id| sr_eval::resolve_in(&g.nodes, &g.nodes[*j].scope, &id) == Some(hole))
            })
            .map(|j| {
                let d = &g.nodes[j];
                let a = attrs(d);
                time_scale = a.num("timeScale", 1.0) as f32;
                seed = a.num("seed", 0.0) as u32;
                let axis = Self::world3(g, lights, j, 0).transform_vector3(DVec3::NEG_Y).as_vec3();
                Disk {
                    inner: a.num("innerRadius", 6.0 * mass as f64) as f32,
                    outer: a.num("outerRadius", 0.0) as f32,
                    peak_kelvin: a.num("temperatureScale", 0.0) as f32,
                    intensity: a.num("intensity", 1.0) as f32,
                    contrast: a.num("contrast", 0.5) as f32,
                    pattern: match a.str("angularPattern").as_deref() {
                        Some("none") => Pattern::None,
                        Some("spiral") => Pattern::Spiral,
                        _ => Pattern::Clumps,
                    },
                    seed,
                    axis,
                    time: 0.0,
                }
            });
        let disk = match disk {
            Some(mut d) => {
                if !(d.outer > d.inner && d.inner >= 6.0 * mass - 1e-4 * mass && d.peak_kelvin > 0.0) {
                    return Err(format!(
                        "{}: the disk needs innerRadius of at least 6 mass, outerRadius beyond it and a positive temperatureScale",
                        h.id
                    ));
                }
                d.time = (g.time as f32) * time_scale;
                Some(d)
            }
            None => None,
        };
        let to_world = cam.view.inverse();
        let scale = if cam_size[0] > 0.0 { size[0] as f32 / cam_size[0] } else { 1.0 };
        let camera_node = &g.nodes[camera.expect("geodesics needs a camera")];
        let requested = attrs(camera_node).num("pathSamples", 64.0);
        if requested > 4096.0 {
            unsupported.push(format!(
                "W14: {}: geodesic pathSamples {requested} exceeds 4096; using 4096 samples per pixel",
                camera_node.id
            ));
        }
        let samples = (requested as u32).clamp(1, 4096);
        Ok(Some(GeodesicScene {
            size,
            eye: cam.eye,
            right: to_world.transform_vector3(Vec3::X),
            down: to_world.transform_vector3(Vec3::Y),
            forward: to_world.transform_vector3(Vec3::Z),
            focal_px: cam.focal_px * scale,
            hole: centre,
            mass,
            disk,
            samples,
            star_seed: seed,
            exposure: ex.exposure,
            encode_srgb: false,
        }))
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn three_run(
        &mut self,
        plan: &mut Plan,
        ctx: &Ctx,
        i: usize,
        space: &Space,
        iso_op: f64,
        cmds: &mut Vec<Cmd>,
        root_hash: u64,
    ) {
        let g = ctx.g;
        let n = &g.nodes[i];
        let members = Self::three_members(g, i);
        if members.first() != Some(&i) || !visible3(g, i) {
            return;
        }
        // SREP 74: the scene of a viewport3D has the viewport's frame, its own camera and the lights it names, and is
        // drawn in the viewport's space; a 360 face turns the document's camera only
        let vp = sr_eval::viewport_of(&g.nodes, i);
        let (frame, camera, view_override, to_target, only) = match vp {
            Some(v) => {
                let only = match g.nodes[v].elem.get_attr("lights") {
                    Some(AttrValue::Tokens(ids)) => Some(ids),
                    _ => None,
                };
                (Self::frame_of(g, i), sr_eval::viewport_camera(g, v), None, space.xform.then(&g.nodes[v].world), only)
            }
            None => (
                [g.size[0] as f32, g.size[1] as f32],
                g.camera.map(|c| c as usize),
                self.view_override,
                space.xform,
                None,
            ),
        };
        let (cam, ex, cam_size) = self.camera3_of(g, ctx.p, frame, camera, view_override);
        // every position this pass draws is rebased about the origin its camera's view is
        self.origin3 = ex.origin;
        let geodesic = match Self::geodesic_scene(
            g,
            ctx.p,
            camera,
            &members,
            &cam,
            &ex,
            space.size,
            cam_size,
            &mut plan.stats.unsupported,
        ) {
            Ok(scene) => scene,
            Err(e) => {
                plan.stats.errors.push(e);
                return;
            }
        };
        let (mut lights, mut env) = self.lights3(plan, ctx, only.as_deref());
        let physical = env.as_ref().and_then(|e| Some((e.rotation, e.physical?)));
        self.planet_sun = planet_sun(&lights, physical).map(|d| (d, physical.is_some()));
        self.planet_sun_light = lights.iter().find(|l| l.kind == LightKind::Directional).map(|l| l.color);
        self.planet_airs.clear();
        self.planet_shadow_notes = Default::default();
        if lights.is_empty()
            && env.is_none()
            && ctx.p.scene.lights.as_ref().map(|l| l.lights.is_empty()).unwrap_or(true)
        {
            // no lights in the document: neutral rig, ambient 0.35
            // (a uniform environment, so metals reflect it) and a directional key from the upper left
            // front whose irradiance π · 0.65 brings a white Lambertian surface facing it to 1
            let base = Light3 {
                contact: 0.0,
                kind: LightKind::Directional,
                pos: Vec3::ZERO,
                dir: Vec3::new(0.45, 0.7, 0.55).normalize(),
                right: Vec3::X,
                color: Vec3::splat(std::f32::consts::PI * 0.65),
                range: 0.0,
                falloff: 2.0,
                cos_outer: 0.0,
                cos_inner: 0.0,
                cast_shadow: false,
                softness: 0.0,
                bias: 0.0005,
                map_size: 1024,
                size: [0.0; 3],
                ies: None,
                affects_diffuse: true,
                affects_specular: true,
            };
            lights.push(Light3 { kind: LightKind::Ambient, color: Vec3::splat(0.35), ..base.clone() });
            lights.push(base);
        }
        let mut draws = Vec::new();
        let mut splats = Vec::new();
        let mut volumes = Vec::new();
        for &j in &members {
            if matches!(g.nodes[j].kind, "blackHole" | "accretionDisk") {
                continue;
            }
            let opacity = if iso_op > 0.0 { (g.nodes[j].world_opacity / iso_op) as f32 } else { 0.0 };
            if opacity <= 0.0 {
                continue;
            }
            if g.nodes[j].kind == "particles3D" {
                let clock = std::time::Instant::now();
                self.particle_draws3(plan, ctx, j, &cam, opacity.min(1.0), &mut draws);
                plan.stats.draw_prep_seconds += clock.elapsed().as_secs_f64();
            } else if attrs(&g.nodes[j]).str("primitive").as_deref() == Some("volume") {
                if volumes.len() >= 64 {
                    plan.stats.errors.push(format!("{}: a 3D pass supports at most 64 volume domains", n.id));
                    return;
                }
                let clock = std::time::Instant::now();
                let drawn = self.volume_draw(ctx, j, opacity.min(1.0));
                plan.stats.volume_prep_seconds += clock.elapsed().as_secs_f64();
                match drawn {
                    Ok(Some(volume)) => {
                        let cap = self.gpu.device.limits().max_storage_buffer_binding_size;
                        let bytes =
                            crate::volume::bytes(&volumes) + crate::volume::bytes(std::slice::from_ref(&volume));
                        if bytes > cap {
                            plan.stats.errors.push(format!(
                                "{}: volume grids exceed the device's {} MiB scene binding",
                                n.id,
                                cap >> 20
                            ));
                            return;
                        }
                        if let Some(note) = volume.light_grid_note() {
                            let note = format!("{}: {note}", g.nodes[j].id);
                            if !plan.stats.unsupported.contains(&note) {
                                plan.stats.unsupported.push(note);
                            }
                        }
                        volumes.push(volume);
                    }
                    Ok(None) => {}
                    // a failed simulation is already reported as an error with its cause
                    Err(_) if g.failed(&g.nodes[j].id) => {}
                    Err(error) => plan.stats.errors.push(format!("{}: {error}", g.nodes[j].id)),
                }
            } else {
                let clock = std::time::Instant::now();
                let first = draws.len();
                self.object_draws(plan, ctx, j, opacity.min(1.0), &mut draws, &mut splats);
                plan.stats.draw_prep_seconds += clock.elapsed().as_secs_f64();
                note_view_and_environment(plan, &g.nodes[j], &draws[first..], &cam, env.is_some());
            }
        }
        // the post pass applies the camera's exposure to the stars as to the rest of the pass
        let clip_fix = Self::clip_fix(&to_target, space.size, cam_size);
        if let Some(e) = env.as_mut().filter(|e| e.physical.is_some()) {
            match self.aerial3(&cam, clip_fix, e.rotation) {
                Ok(g) => e.aerial = g,
                Err(error) => plan.stats.errors.push(format!("{}: {error}", n.id)),
            }
        }
        let planet_shell = self.planet_shell3(plan, &cam, clip_fix);
        let view = (!cam.orthographic).then(|| (clip_fix * cam.view_proj(), space.size));
        let StarDraw { stars, overlay: star_overlay } = self.star_field3(plan, ctx, only.as_deref(), 1.0, view);
        let star_overlay = star_overlay.map(|(coverage, grey)| crate::three::StarOverlay { coverage, grey });
        if !stars.is_empty() {
            let mut note = |m: &str| {
                let m = format!("{}: {m}", n.id);
                if !plan.stats.unsupported.contains(&m) {
                    plan.stats.unsupported.push(m);
                }
            };
            if cam.orthographic {
                note("a star field is not drawn through an orthographic camera");
            }
            if ex.path.is_some() || geodesic.is_some() {
                note("a star field is drawn by the raster renderer only");
            }
        }
        // the scale draft's rule 3: a viewport's camera has this pass alone and draws its bar over it; the document's
        // camera draws its bar over the frame, at the nearest surface of all its passes
        let surface = Self::bar_surface(g, camera, &cam, &ex, &draws);
        let viewport_bar = |r: &mut Self, plan: &mut Plan, cmds: &mut Vec<Cmd>| {
            if let (Some(_), Some(c)) = (vp, camera) {
                r.scale_bar3(plan, ctx, space, cmds, c, frame, to_target, surface);
            }
        };
        if vp.is_none() {
            plan.bar_surface = match (plan.bar_surface, surface) {
                (Some(a), Some(b)) => Some(a.min(b)),
                (a, b) => a.or(b),
            };
        }
        if draws.is_empty()
            && splats.is_empty()
            && volumes.is_empty()
            && geodesic.is_none()
            && stars.is_empty()
            && star_overlay.is_none()
            && !env.as_ref().map(|e| e.visible).unwrap_or(false)
        {
            viewport_bar(self, plan, cmds);
            return;
        }
        plan.stats.objects3d += draws.len();
        plan.stats.triangles += draws.iter().map(|d| d.mesh_triangles()).sum::<u64>();
        plan.stats.splats += splats.iter().map(|s| s.gpu.n as u64).sum::<u64>();
        let scene = Scene3 {
            cam,
            clip_fix,
            size: space.size,
            exposure: ex.exposure,
            dof: ex.dof,
            lens_k1: ex.lens_k1,
            draws,
            lights,
            env,
            stars,
            star_overlay,
            splats,
            volumes,
            encode_srgb: !self.working.linear,
            ao: ex.ao,
            ssr: ex.ssr,
            path: None,
            planet_shell,
            geodesic: geodesic.map(|mut scene| {
                scene.encode_srgb = !self.working.linear;
                scene
            }),
        };
        let mut scene = scene;
        let limits = self.gpu.device.limits();
        // Surface/medium depth and shadows are evaluated together. Raster-authored
        // passes containing media use the transport pipeline with deterministic samples.
        let mut path_limit: Option<String> = None;
        let transport = ex.path.or_else(|| {
            (!scene.volumes.is_empty()).then_some(crate::pathtrace::PathOpts {
                samples: 4,
                bounces: 2,
                denoise: true,
                noise: None,
            })
        });
        if let Some(opts) = transport {
            if let Some(m) = crate::pathtrace::limit_note(&scene, &limits) {
                if !scene.volumes.is_empty() {
                    plan.stats.errors.push(format!("{}: volume pass cannot render: {m}", n.id));
                    return;
                }
                plan.stats.unsupported.push(format!("{}: {m}", n.id));
                path_limit = Some(m);
            } else {
                plan.stats
                    .unsupported
                    .extend(crate::pathtrace::notes(&scene).into_iter().map(|m| format!("{}: {m}", n.id)));
                scene.path = Some(opts);
            }
        }
        if scene.path.is_none() && scene.geodesic.is_none() {
            plan.stats.unsupported.extend(self.raster_warning.iter().map(|m| format!("{}: {m}", n.id)));
        }
        for m in self.planet_shadow_notes.take(scene.path.is_some()) {
            if !plan.stats.unsupported.contains(&m) {
                plan.stats.unsupported.push(m);
            }
        }
        if scene.path.is_none() && scene.draws.iter().any(|d| d.material.foam_mix.is_some()) {
            // the foam is mixed into the water by the path tracer's shading; the raster renderer has no such mix
            plan.stats.errors.push(foam_needs_the_path_tracer(&n.id, ex.path.is_some(), path_limit.as_deref()));
            return;
        }
        if scene.path.is_none() {
            let lost =
                crate::three::shadow_note(&scene.lights, !scene.cam.orthographic, limits.max_texture_array_layers);
            plan.stats.unsupported.extend(lost.map(|m| format!("{}: {m}", n.id)));
        }
        // Mesh upload normally creates this lazily, but a volume-only pass has no mesh.
        self.three_engine();
        self.flush_vec(plan, cmds);
        let snapshot = scene.reads_backdrop().then(|| self.temp(plan, space.size));
        // the 3D renderer draws at f16 whatever the working precision (SREP 72): its target is f16 then, and is
        // composited, not copied, into the working textures
        let out = if self.format == resources::FORMAT {
            self.temp(plan, space.size)
        } else {
            let t = self.pool.get_as(&self.gpu.device, &self.bgl1, resources::FORMAT, space.size);
            plan.fx_temps.push(t.clone());
            t
        };
        let ids: String = members.iter().map(|j| &*g.nodes[*j].id).collect::<Vec<_>>().join(" ");
        let hash = h(&[root_hash, ctx.elements, sr_eval::rng::hash_str(&ids), hf(g.time), hf(iso_op), 0x3d3d]);
        let (w, hgt) = (space.size[0] as f64, space.size[1] as f64);
        self.bare.insert(n.id.clone());
        self.composite(plan, ctx, i, space, 1.0, out.clone(), [0.0, 0.0, w, hgt], cmds, hash);
        self.bare.remove(&n.id);
        if let Some(c) = cmds.last_mut() {
            c.pre = Some(Box::new(AdjPre { snapshot, passes: Vec::new(), three: Some(Box::new((scene, out))) }));
        }
        viewport_bar(self, plan, cmds);
    }
}

/// A dome's star field ready to draw: its stars and, with constellations, rule 5's overlay (a coverage mask over the
/// rendered frame, one byte a pixel, and its grey in the working primaries).
#[derive(Default)]
pub(super) struct StarDraw {
    pub stars: Vec<StarInstance>,
    pub overlay: Option<(Vec<u8>, [f32; 3])>,
}

impl Renderer {
    /// A colour value in the compositor's stored working representation.
    fn stored(&self, v: Option<&Value>, d: [f64; 4]) -> [f64; 4] {
        match v {
            Some(Value::Color(c)) => self.working.from_literal(*c),
            Some(Value::Str(s)) if s.starts_with("token:") => {
                self.tokens.get(&s[6..]).map(|c| self.working.from_literal(*c)).unwrap_or(d)
            }
            _ => d,
        }
    }

    /// Draws an emitter's particles into an offscreen and composites it as the emitter's layer.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn emit_particles(
        &mut self,
        plan: &mut Plan,
        ctx: &Ctx,
        i: usize,
        space: &Space,
        op: f64,
        cmds: &mut Vec<Cmd>,
        root_hash: u64,
    ) {
        let n = &ctx.g.nodes[i];
        let Some(pf) = n.particles.clone() else { return };
        let white = self.working.from_literal([1.0; 4]);
        let c0 = self.stored(pf.color0.as_ref(), white);
        let c1 = pf.color1.as_ref().map(|v| self.stored(Some(v), c0)).unwrap_or(c0);
        // The sprite is a sheet from an image asset (the cell is the particle's), or the picture of a video at the emitter's time
        // or of a generator at its time, or an image sequence: each particle takes the frame its age gives (`age * fps`, looping
        // through the sequence at its asset frame rate).
        let mut sprite = None;
        let mut sequence: Option<(m::ImageSequenceAsset, std::path::PathBuf)> = None;
        if let Some(key) = pf.sprite.as_deref() {
            match self.asset(ctx.p, key) {
                Some((AssetsChild::Image(img), doc)) => {
                    let base = ctx.p.base_dirs.get(doc).cloned().unwrap_or_default();
                    let (src, cs, tf) = self.representation(
                        &img.representations,
                        &img.src,
                        img.proxy.as_deref(),
                        img.color_space,
                        img.transfer,
                    );
                    if let sr_model::assets::Resolved::Local(path) = sr_model::assets::resolve(src, &base) {
                        if let Some(t) = self.image(
                            path,
                            cs,
                            tf,
                            img.alpha,
                            img.color_profile == sr_model::model::ColorProfile::Embedded,
                        ) {
                            sprite = Some((key.to_string(), t.view.clone()));
                            plan.fx_temps.push(t);
                        }
                    }
                }
                Some((AssetsChild::ImageSequence(s), doc)) => {
                    sequence = Some((s.clone(), ctx.p.base_dirs.get(doc).cloned().unwrap_or_default()));
                }
                Some((AssetsChild::Video(_), _)) => {
                    // the layer's own path draws it, at the time the emitter is at
                    let mut at = n.clone();
                    at.asset = Some(key.into());
                    at.source_time = Some(n.source_time.unwrap_or(n.local_time).max(0.0));
                    if let Some(t) = self.layer_source(plan, ctx.p, ctx.g, &at) {
                        sprite = Some((key.to_string(), t.view.clone()));
                        plan.fx_temps.push(t);
                    }
                }
                Some((AssetsChild::Generator(gen), _)) => {
                    let time = n.local_time.max(0.0);
                    let mut sampled = ctx.g.clone();
                    sampled.time = time;
                    sampled.elements = sr_eval::eval::elements_at(ctx.p, time);
                    let gen = gen.clone();
                    let t = self.generator_texture(plan, ctx.p, &sampled, key, &gen);
                    sprite = Some((key.to_string(), t.view.clone()));
                    plan.fx_temps.push(t);
                }
                _ => plan
                    .stats
                    .errors
                    .push(format!("{}: sprite {key} is not an image, image sequence, video or generator asset", n.id)),
            }
        }
        // the frame of the sequence each particle shows, and its picture
        let mut sequence_views: std::collections::BTreeMap<i64, Option<(String, wgpu::TextureView)>> =
            Default::default();
        let mut particle_frame: Vec<i64> = Vec::new();
        if let Some((s, base)) = &sequence {
            let count = ((s.last - s.first) / s.step as i64).max(0) + 1;
            let fps = s.fps.as_f64();
            particle_frame = (0..pf.pos.len())
                .map(|k| {
                    let age = pf.age.get(k).copied().unwrap_or(0.0).max(0.0);
                    ((age * fps + 1e-9).floor() as i64).rem_euclid(count)
                })
                .collect();
            let wanted: std::collections::BTreeSet<i64> = particle_frame.iter().copied().collect();
            for k in wanted {
                let view = self.sequence_at(plan, base, s, k, &n.id).map(|t| {
                    let view = t.view.clone();
                    plan.fx_temps.push(t);
                    (s.id.to_string(), view)
                });
                sequence_views.insert(k, view);
            }
        }
        let xf = space.xform;
        let scale = Xf(xf.0).max_scale();
        let turn = xf.0[1].atan2(xf.0[0]);
        let shape = match pf.shape {
            sr_eval::sim::ParticleShape::Disc => 0.0,
            sr_eval::sim::ParticleShape::Square => 1.0,
            sr_eval::sim::ParticleShape::Sprite if sprite.is_some() || sequence.is_some() => 2.0,
            sr_eval::sim::ParticleShape::Sprite => 0.0,
            sr_eval::sim::ParticleShape::Streak => 3.0,
        };
        let (cols, rows) = (pf.cols.max(1), pf.rows.max(1));
        let mut insts = Vec::with_capacity(pf.pos.len() * if pf.trail > 0.0 && shape != 3.0 { 2 } else { 1 });
        // the sequence frame each instance is drawn with (the instances of one particle share it)
        let mut tags: Vec<i64> = Vec::new();
        let mut current = 0;
        for k in 0..pf.pos.len() {
            tags.resize(insts.len(), current);
            current = particle_frame.get(k).copied().unwrap_or(0);
            let t = pf.color_t[k] as f64;
            let a = pf.alpha[k] as f64;
            let c: [f32; 4] = std::array::from_fn(|ch| (c0[ch] + (c1[ch] - c0[ch]) * t) as f32);
            // premultiply by the colour's own alpha and the particle's opacity
            let alpha = (c[3] as f64 * a) as f32;
            let col = [c[0] * alpha, c[1] * alpha, c[2] * alpha, alpha];
            let p = xf.apply([pf.pos[k][0] as f64, pf.pos[k][1] as f64]);
            let v = [pf.vel[k][0] as f64 * scale, pf.vel[k][1] as f64 * scale];
            let speed = (v[0] * v[0] + v[1] * v[1]).sqrt();
            let size = pf.size[k] as f64 * scale;
            let heading = v[1].atan2(v[0]);
            if shape == 3.0 {
                let len = (speed * if pf.trail > 0.0 { pf.trail } else { 1.0 / 30.0 }).max(size);
                let back = (len - size) * 0.5;
                insts.push(crate::particles::Inst {
                    centre_half: [
                        (p[0] - heading.cos() * back) as f32,
                        (p[1] - heading.sin() * back) as f32,
                        (len * 0.5) as f32,
                        (size * 0.5) as f32,
                    ],
                    rot_shape: [heading as f32, 3.0, 0.0, 0.0],
                    color: col,
                    cell: [0.0; 4],
                });
                continue;
            }
            if pf.trail > 0.0 && speed > 0.0 {
                let len = speed * pf.trail;
                insts.push(crate::particles::Inst {
                    centre_half: [
                        (p[0] - heading.cos() * len * 0.5) as f32,
                        (p[1] - heading.sin() * len * 0.5) as f32,
                        (len * 0.5).max(size * 0.5) as f32,
                        (size * 0.4) as f32,
                    ],
                    rot_shape: [heading as f32, 3.0, 0.0, 0.0],
                    color: col.map(|x| x * 0.5),
                    cell: [0.0; 4],
                });
            }
            // a particle whose frame of the sequence is not there (`missingFrame`) shows no sprite
            if sequence.is_some() && sequence_views.get(&current).is_none_or(Option::is_none) {
                continue;
            }
            let cell = pf.frame[k];
            let (cx, cy) = ((cell % cols) as f32, (cell / cols % rows) as f32);
            insts.push(crate::particles::Inst {
                centre_half: [p[0] as f32, p[1] as f32, (size * 0.5) as f32, (size * 0.5) as f32],
                rot_shape: [((pf.rot[k] as f64).to_radians() + turn) as f32, shape as f32, 0.0, 0.0],
                color: col,
                cell: [cx / cols as f32, cy / rows as f32, (cx + 1.0) / cols as f32, (cy + 1.0) / rows as f32],
            });
        }
        tags.resize(insts.len(), current);
        let mut job = crate::particles::ParticleJob { insts, sprite, more: Vec::new() };
        if sequence.is_some() {
            // Batch only adjacent equal frames. Sorting by frame would change the
            // compositing order of overlapping translucent particles.
            let mut last = None;
            for (inst, tag) in std::mem::take(&mut job.insts).into_iter().zip(tags) {
                if last == Some(tag) {
                    if let Some(batch) = job.more.last_mut() {
                        batch.insts.push(inst);
                    } else {
                        job.insts.push(inst);
                    }
                } else {
                    let view = sequence_views.get(&tag).cloned().flatten();
                    if last.is_none() {
                        job.insts.push(inst);
                        job.sprite = view;
                    } else {
                        job.more.push(crate::particles::ParticleBatch { insts: vec![inst], sprite: view });
                    }
                    last = Some(tag);
                }
            }
        }
        let tex = self.temp(plan, space.size);
        plan.jobs.push(Job {
            target: tex.clone(),
            clear: true,
            cmds: Vec::new(),
            root: false,
            fx: Vec::new(),
            flow: None,
            draw: false,
            parts: Some(Box::new(job)),
        });
        let (w, hgt) = (space.size[0] as f64, space.size[1] as f64);
        // the cloud is drawn in target pixels: a node placed in 2.5D carries that sheet through the frame camera
        self.frame_three = n.three_d.map(|t| (t, n.anchor, self.proj25(ctx.g, ctx.p, space)));
        let placed = self.frame_three.map(|(t, a, m)| {
            let cols = m.to_cols_array().map(|v| v.to_bits() as u64);
            h(&[hf(t[0]), hf(t[1]), hf(t[2]), hf(a[0]), hf(a[1]), h(&cols)])
        });
        let hash = h(&[
            root_hash,
            sr_eval::rng::hash_str(&n.id),
            hf(ctx.g.time),
            pf.pos.len() as u64,
            placed.unwrap_or(0),
            0x5a17,
        ]);
        self.composite(plan, ctx, i, space, op, tex, [0.0, 0.0, w, hgt], cmds, hash);
        self.frame_three = None;
    }
}

/// Width of the image a procedural sky is baked into for image-based lighting (the lighting chain is at most 512 wide).
const SKY_BAKE_WIDTH: u32 = 512;
/// Width of a physical sky's visible image: the sky-view table's 128 elevations over a quarter turn spread over 512 rows.
const PHYSICAL_SEEN_WIDTH: u32 = 2048;

/// A dome's sky as the background draws it per pixel: SREP 71's gradient or the physical-sky draft's.
enum DomeSky {
    Gradient(sr_3d::sky::Sky),
    /// The sky and a hash of the options it is built from.
    Physical(Arc<PhysicalSky>, u64),
}

impl DomeSky {
    fn radiance(&self, d: Vec3) -> Vec3 {
        match self {
            DomeSky::Gradient(s) => s.radiance(d),
            DomeSky::Physical(s, _) => s.radiance(d),
        }
    }

    /// A hash of the sky: a gradient's uniforms, a physical sky's options.
    fn key(&self) -> u64 {
        match self {
            DomeSky::Gradient(s) => h(&s.uniforms().iter().flatten().map(|v| v.to_bits() as u64).collect::<Vec<_>>()),
            DomeSky::Physical(_, key) => *key,
        }
    }
}

fn visible3(g: &FrameGraph, j: usize) -> bool {
    g.nodes[j].draw && flag(&attrs(&g.nodes[j]), "visible", true)
}

/// Why a pass with foam mixed into the water's albedo cannot be drawn without the path tracer: the camera is not path traced, or it
/// asks for it and the scene is over a limit of the path tracer (`limit`), which is then the reason to act on.
/// What the render report needs of an `object3D`'s mesh draws this frame: whether any reaches into the camera's view,
/// and, in a pass without an environment image, its most metallic draw when that is at least
/// [`crate::three::METALLIC_NEEDS_ENVIRONMENT`]. Only measured: nothing here changes what is drawn.
fn note_view_and_environment(plan: &mut Plan, n: &FrameNode, draws: &[Draw3], cam: &CameraView, environment: bool) {
    if n.kind != "object3D" || draws.is_empty() {
        return;
    }
    let view_proj = cam.view_proj();
    plan.stats.objects3d_in_view.push((n.id.to_string(), draws.iter().any(|d| d.in_view(view_proj))));
    if environment {
        return;
    }
    let most = draws.iter().filter_map(Draw3::metallic).fold(f32::NEG_INFINITY, f32::max);
    if most >= crate::three::METALLIC_NEEDS_ENVIRONMENT {
        plan.stats.metal_without_environment.push((n.id.to_string(), most));
    }
}

fn foam_needs_the_path_tracer(id: &str, camera_asks: bool, limit: Option<&str>) -> String {
    match (camera_asks, limit) {
        (true, Some(limit)) => format!(
            "{id}: whitewater foamMode=\"albedo\" is drawn only by the path tracer, which cannot render this pass ({limit}), and the raster renderer does not draw it"
        ),
        _ => format!(
            "{id}: whitewater foamMode=\"albedo\" is drawn only by the path tracer (the camera's renderer=\"pathtrace\"); the raster renderer does not draw it, and the 3D pass is not drawn"
        ),
    }
}

#[cfg(test)]
mod scope_tests {
    use super::*;

    #[test]
    fn a_planets_sun_is_the_physical_skys_then_the_first_directional_lights() {
        let light = |kind, dir: Vec3| Light3 {
            kind,
            pos: Vec3::ZERO,
            dir,
            right: Vec3::X,
            color: Vec3::ONE,
            range: 0.0,
            falloff: 2.0,
            cos_outer: 0.0,
            cos_inner: 0.0,
            cast_shadow: false,
            softness: 0.0,
            bias: 0.0,
            map_size: 0,
            size: [0.0; 3],
            ies: None,
            affects_diffuse: true,
            affects_specular: true,
            contact: 0.0,
        };
        let lights = [
            light(LightKind::Ambient, Vec3::Y),
            light(LightKind::Point, Vec3::Y),
            light(LightKind::Directional, Vec3::new(0.0, 0.0, 2.0)),
            light(LightKind::Directional, Vec3::X),
        ];
        // toward the light, against its travel, from the first directional one
        assert_eq!(planet_sun(&lights, None), Some(Vec3::new(0.0, 0.0, -1.0)));
        assert_eq!(planet_sun(&lights[..2], None), None);
        // the physical sky's sun in the dome's axes, turned into the scene's
        let mut u = [[0.0; 4]; 5];
        u[3] = [0.0, 0.0, 2.0, 0.9999];
        let quarter = Mat4::from_rotation_y(std::f32::consts::FRAC_PI_2);
        let sun = planet_sun(&lights, Some((quarter, u))).unwrap();
        assert!((sun - Vec3::X).length() < 1e-6, "{sun}");
    }

    #[test]
    fn the_refusal_of_foam_without_the_path_tracer_names_the_limit_when_the_camera_asked_for_it() {
        let raster = foam_needs_the_path_tracer("sea", false, None);
        assert!(raster.contains("renderer=\"pathtrace\""), "{raster}");
        let over = foam_needs_the_path_tracer("sea", true, Some("3 GiB of triangles exceed the storage binding"));
        assert!(over.contains("cannot render this pass") && over.contains("3 GiB of triangles"), "{over}");
        assert!(!over.contains("renderer=\"pathtrace\""), "the camera already asks for it: {over}");
    }

    #[test]
    fn a6_native_3d_child_uses_the_fitted_symbol_space() {
        let xml = r#"<scene version="1.2"><project width="128" height="128" fps="10" duration="1"/><symbols><symbol id="s" width="100" height="50"><object3D id="o" primitive="box" x="10" y="5"/></symbol></symbols><composition><instance id="i" symbol="s" fit="contain" boxWidth="200" boxHeight="200"/></composition></scene>"#;
        let d = sr_model::load_str(xml, &sr_model::LoadOptions::without_assets()).unwrap();
        let g = sr_eval::Evaluator::new(&d, &Default::default()).unwrap().evaluate(0.0);
        let i = g.nodes.iter().position(|n| &*n.id == "i/o").unwrap();
        let world = Renderer::world3(&g, &[], i, 0).as_mat4();
        assert_eq!(world.transform_point3(Vec3::ZERO), Vec3::new(20.0, 60.0, 0.0));
        assert_eq!(world.transform_vector3(Vec3::X), Vec3::new(2.0, 0.0, 0.0));
    }

    #[test]
    fn a6_geodesic_sample_count_uses_the_schema_default_and_reports_runtime_clamping() {
        for (attr, keys, t, expected, warned) in [
            ("", "", 0.0, 64, false),
            (r#"pathSamples="16""#, "", 0.0, 16, false),
            (r#"pathSamples="4096""#, "", 0.0, 4096, false),
            (r#"pathSamples="5000""#, "", 0.0, 4096, true),
            (
                "",
                r#"<animate property="pathSamples"><key time="0" value="16"/><key time="1" value="5000"/></animate>"#,
                1.0,
                4096,
                true,
            ),
        ] {
            let xml = format!(
                r#"<scene version="1.3"><project width="64" height="64" fps="10" duration="2"/><composition><camera id="c" geodesics="true" z="-60" {attr}>{keys}</camera><blackHole id="b" mass="1"/></composition></scene>"#
            );
            let doc = sr_model::load_str(&xml, &sr_model::LoadOptions::without_assets()).unwrap();
            let ev = sr_eval::Evaluator::new(&doc, &Default::default()).unwrap();
            let g = ev.evaluate(t);
            let ci = g.nodes.iter().position(|n| &*n.id == "c").unwrap();
            let bi = g.nodes.iter().position(|n| &*n.id == "b").unwrap();
            let cp = Renderer::cam_pose(&g, &[], ci, 0, [64.0; 2]).about(DVec3::ZERO);
            let cam = camera::resolve(&cp, 64.0, 64.0);
            let ex = CamExtras {
                exposure: 1.0,
                dof: None,
                lens_k1: 0.0,
                ao: None,
                ssr: false,
                path: None,
                origin: DVec3::ZERO,
                bar: BarView::default(),
            };
            let mut warnings = Vec::new();
            let scene = Renderer::geodesic_scene(
                &g,
                ev.program(),
                Some(ci),
                &[bi],
                &cam,
                &ex,
                [64; 2],
                [64.0; 2],
                &mut warnings,
            )
            .unwrap()
            .unwrap();
            assert_eq!(scene.samples, expected);
            assert_eq!(warnings.iter().any(|w| w.contains("W14")), warned, "{warnings:?}");
        }
    }

    /// `sensorHeight` is the vertical gate: a frame narrower than the sensor takes its vertical field of view from it
    /// (P4-02); a frame at least as wide keeps the horizontal gate and ignores the sensor height.
    #[test]
    fn a6_sensor_height_gates_a_narrow_frame() {
        let fov_in = |sensor_h: &str, frame: [f32; 2]| {
            let xml = format!(
                r#"<scene version="1.2"><project width="32" height="32" fps="10" duration="1"/><composition>
                <camera id="cam" focalLength="50" sensorHeight="{sensor_h}"/></composition></scene>"#
            );
            let doc = sr_model::load_str(&xml, &sr_model::LoadOptions::without_assets()).unwrap();
            let g = sr_eval::Evaluator::new(&doc, &Default::default()).unwrap().evaluate(0.0);
            let ci = g.nodes.iter().position(|n| &*n.id == "cam").unwrap();
            Renderer::cam_pose(&g, &[], ci, 0, frame).cp.fov
        };
        let wide = fov_in("24", [1920.0, 1080.0]);
        assert_eq!(wide, camera::fov_of_lens(50.0, 36.0));
        assert_eq!(fov_in("30", [1920.0, 1080.0]), wide, "sensorHeight must not matter for a wide frame");
        let portrait = fov_in("24", [1080.0, 1920.0]);
        let vfov = 2.0 * ((1920.0f32 / 1080.0) * (portrait.to_radians() * 0.5).tan()).atan().to_degrees();
        assert!((vfov - camera::fov_of_lens(50.0, 24.0)).abs() < 1e-3, "{vfov}");
        assert_ne!(fov_in("30", [1080.0, 1920.0]), portrait);
    }

    /// A `<motionPath>` moves a camera and an object3D like any other node. In v0.1.4 the 3D renderer read their
    /// position from the `x` and `y` attributes only, so the path was ignored with no error (Inova probe A: the
    /// eye stayed at x = 0, y = 0).
    #[test]
    fn a_motion_path_moves_a_camera_and_an_object() {
        let xml = r#"<scene version="1.2"><project width="32" height="32" fps="10" duration="4"/><composition>
          <camera id="cam" z="-500"><motionPath path="M0 0 L100 50" start="0" end="2"/></camera>
          <object3D id="box" primitive="box" z="10"><motionPath path="M10 20 L30 60" start="0" end="2"/></object3D>
          <object3D id="offset" primitive="box" x="5" y="7"><motionPath path="M0 0 L10 0" start="0" end="2" additive="true"/></object3D>
          </composition></scene>"#;
        let doc = sr_model::load_str(xml, &sr_model::LoadOptions::without_assets()).unwrap();
        let ev = sr_eval::Evaluator::new(&doc, &Default::default()).unwrap();
        for (t, cam, abs, add) in [
            (0.0, [0.0, 0.0], [10.0, 20.0], [5.0, 7.0]),
            (1.0, [50.0, 25.0], [20.0, 40.0], [10.0, 7.0]),
            (3.0, [100.0, 50.0], [30.0, 60.0], [15.0, 7.0]),
        ] {
            let g = ev.evaluate(t);
            let at = |id: &str| g.nodes.iter().position(|n| &*n.id == id).unwrap();
            let eye = Renderer::cam_pose(&g, &[], at("cam"), 0, [32.0, 32.0]).about(DVec3::ZERO).position.unwrap();
            assert!((eye - Vec3::new(cam[0], cam[1], -500.0)).length() < 1e-3, "camera at {t} s: {eye:?}");
            for (id, want, z) in [("box", abs, 10.0), ("offset", add, 0.0)] {
                let p = Renderer::world3(&g, &[], at(id), 0).as_mat4().transform_point3(Vec3::ZERO);
                assert!((p - Vec3::new(want[0], want[1], z)).length() < 1e-3, "{id} at {t} s: {p:?}");
            }
        }
        // autoOrient turns an object3D to the path's tangent: straight down the frame, its x axis points down
        let xml = r#"<scene version="1.2"><project width="32" height="32" fps="10" duration="2"/><composition>
          <object3D id="box" primitive="box"><motionPath path="M0 0 L0 100" autoOrient="true"/></object3D>
          </composition></scene>"#;
        let doc = sr_model::load_str(xml, &sr_model::LoadOptions::without_assets()).unwrap();
        let g = sr_eval::Evaluator::new(&doc, &Default::default()).unwrap().evaluate(1.0);
        let i = g.nodes.iter().position(|n| &*n.id == "box").unwrap();
        let axis = Renderer::world3(&g, &[], i, 0).as_mat4().transform_vector3(Vec3::X);
        assert!((axis - Vec3::Y).length() < 1e-4, "{axis:?}");
    }

    #[test]
    fn instantiated_three_dimensional_parents_resolve_per_instance() {
        for weight in [1.0_f32, 0.5] {
            let link = if weight == 1.0 { r#"parent="carrier""# } else { "" };
            let constraint = if weight == 1.0 {
                ""
            } else {
                r#"<transformConstraint type="parent" target="carrier" influence="0.5"/>"#
            };
            let xml = format!(
                r#"<scene version="1.2"><project width="32" height="32" fps="10" duration="1"/>
              <symbols><symbol id="assembly" width="32" height="32">
              <object3D id="carrier" primitive="box" x="5" rotationY="90"/>
              <object3D id="child" primitive="box" x="1" y="2" z="3" {link}>{constraint}</object3D>
              </symbol></symbols><composition><instance id="a" symbol="assembly"/><instance id="b" symbol="assembly" x="100"/></composition></scene>"#
            );
            let doc = sr_model::load_str(&xml, &sr_model::LoadOptions::without_assets()).unwrap();
            let graph = sr_eval::Evaluator::new(&doc, &Default::default()).unwrap().evaluate(0.0);
            for (id, offset) in [("a/child", 0.0), ("b/child", 100.0)] {
                let i = graph.nodes.iter().position(|n| &*n.id == id).unwrap();
                let actual = Renderer::world3(&graph, &[], i, 0).as_mat4().transform_point3(Vec3::ZERO);
                let parent = DMat4::from_translation(DVec3::new(5.0 + offset, 0.0, 0.0))
                    * DMat4::from_rotation_y(std::f64::consts::FRAC_PI_2);
                let expected = toward(parent, f64::from(weight)).transform_point3(DVec3::new(1.0, 2.0, 3.0)).as_vec3();
                assert!((actual - expected).length() < 1e-4, "{id}, weight={weight}: {actual:?} != {expected:?}");
            }
        }
    }
}

/// Decoded volumes and baked frames a renderer alone keeps between frames.
const VOLUME_CACHE_BUDGET: usize = 256 << 20;
/// Decoded volumes, and baked frames, kept at most, each kind apart.
const VOLUME_CACHE_ENTRIES: usize = 64;

type VolumeKey = (std::path::PathBuf, String);

/// Decoded volumes and baked frames kept between frames under one byte budget. When one does not fit, or a kind
/// holds [`VOLUME_CACHE_ENTRIES`], the least recently used entries go first, not the whole cache.
#[derive(Default)]
pub(super) struct VolumeCache {
    assets: HashMap<VolumeKey, (CachedVolume, usize, u64)>,
    baked: HashMap<VolumeKey, (Arc<sr_volume::Volume>, usize, u64)>,
    bytes: usize,
    clock: u64,
}

impl VolumeCache {
    fn tick(&mut self) -> u64 {
        self.clock += 1;
        self.clock
    }

    /// The decoded volume (or the failure to decode it) at `key`, now the most recently used.
    pub fn asset(&mut self, key: &VolumeKey) -> Option<CachedVolume> {
        let now = self.tick();
        let (v, _, used) = self.assets.get_mut(key)?;
        *used = now;
        Some(v.clone())
    }

    /// The baked frame at `key`, now the most recently used.
    pub fn baked(&mut self, key: &VolumeKey) -> Option<Arc<sr_volume::Volume>> {
        let now = self.tick();
        let (v, _, used) = self.baked.get_mut(key)?;
        *used = now;
        Some(v.clone())
    }

    /// Keeps `volume`, holding `bytes`, under `key`, dropping the least recently used entries until it fits
    /// `budget`. One that does not fit alone is not kept.
    pub fn insert_asset(&mut self, key: VolumeKey, volume: CachedVolume, bytes: usize, budget: usize) {
        if let Some((_, old, _)) = self.assets.remove(&key) {
            self.bytes -= old;
        }
        if !self.make_room(bytes, budget, false) {
            return;
        }
        let now = self.tick();
        self.bytes += bytes;
        self.assets.insert(key, (volume, bytes, now));
    }

    /// As [`Self::insert_asset`], for a baked frame.
    pub fn insert_baked(&mut self, key: VolumeKey, volume: Arc<sr_volume::Volume>, bytes: usize, budget: usize) {
        if let Some((_, old, _)) = self.baked.remove(&key) {
            self.bytes -= old;
        }
        if !self.make_room(bytes, budget, true) {
            return;
        }
        let now = self.tick();
        self.bytes += bytes;
        self.baked.insert(key, (volume, bytes, now));
    }

    /// Drops the least recently used entries until `bytes` more fit `budget` and the kind (`baked` or not) has
    /// room for one more; false when `bytes` alone exceed the budget.
    fn make_room(&mut self, bytes: usize, budget: usize, baked: bool) -> bool {
        if bytes > budget {
            return false;
        }
        loop {
            let over = self.bytes.saturating_add(bytes) > budget;
            let full = if baked { self.baked.len() } else { self.assets.len() } >= VOLUME_CACHE_ENTRIES;
            if !over && !full {
                return true;
            }
            let oldest_asset = self.assets.iter().map(|(k, (_, b, used))| (*used, *b, k.clone())).min();
            let oldest_baked = self.baked.iter().map(|(k, (_, b, used))| (*used, *b, k.clone())).min();
            // the kind that is full gives up an entry; over the budget, whichever holds the oldest
            let from_baked = match (over, baked, &oldest_asset, &oldest_baked) {
                (false, b, _, _) => b,
                (true, _, Some(a), Some(f)) => f < a,
                (true, _, None, Some(_)) => true,
                (true, _, Some(_), None) => false,
                (true, _, None, None) => return false,
            };
            let dropped = if from_baked {
                oldest_baked.and_then(|(_, _, k)| self.baked.remove(&k)).map(|(_, b, _)| b)
            } else {
                oldest_asset.and_then(|(_, _, k)| self.assets.remove(&k)).map(|(_, b, _)| b)
            };
            let Some(b) = dropped else { return false };
            self.bytes -= b;
        }
    }

    /// Entries of both kinds.
    #[cfg(test)]
    pub fn len(&self) -> usize {
        self.assets.len() + self.baked.len()
    }

    /// Bytes of every entry kept.
    #[cfg(test)]
    pub fn bytes(&self) -> usize {
        self.bytes
    }
}

/// What an imported asset was read from: each file's path with its length and modification time (`None` when missing).
type AssetStamp = Vec<(std::path::PathBuf, Option<(u64, Option<std::time::SystemTime>)>)>;
type SharedAssets = HashMap<(std::path::PathBuf, Option<String>, AssetStamp), std::sync::Weak<Result<Asset, String>>>;
static SHARED_ASSETS: std::sync::Mutex<Option<SharedAssets>> = std::sync::Mutex::new(None);

/// The 3D asset at `path` imported as `fmt`, shared by every renderer in the process (each delivery worker has its
/// own) while any holds it: imported anew once it or a file it reads changes length or modification time.
fn shared_asset(path: &std::path::Path, fmt: Option<&str>) -> Arc<Result<Asset, String>> {
    let stamp = |p: &std::path::Path| std::fs::metadata(p).ok().map(|m| (m.len(), m.modified().ok()));
    let mut files = vec![path.to_path_buf()];
    files.extend(sr_3d::import::dependencies(path).unwrap_or_default());
    let key = (path.to_path_buf(), fmt.map(str::to_string), files.iter().map(|f| (f.clone(), stamp(f))).collect());
    let mut shared = SHARED_ASSETS.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    let shared = shared.get_or_insert_with(HashMap::new);
    if let Some(asset) = shared.get(&key).and_then(std::sync::Weak::upgrade) {
        return asset;
    }
    let asset = Arc::new(sr_3d::import::load(path, fmt));
    shared.retain(|_, w| w.strong_count() > 0);
    shared.insert(key, Arc::downgrade(&asset));
    asset
}

#[cfg(test)]
mod wgsl_layout_tests {
    //! The Rust structs bound to WGSL structs have their layout (`crate::wgsl_layout`).
    use crate::wgsl_layout::{assert_agree, rust_fields};

    #[test]
    fn sphere_u_matches_wgsl_params() {
        let fields = rust_fields!(super::SphereU; faces, mode, region);
        assert_agree(include_str!("sphere.wgsl"), "Params", std::mem::size_of::<super::SphereU>(), &fields);
    }
}

#[cfg(test)]
mod volume_cache_tests {
    use super::VolumeCache;
    use std::path::PathBuf;
    use std::sync::Arc;

    fn key(s: &str) -> (PathBuf, String) {
        (PathBuf::from(s), "srvol".into())
    }

    #[test]
    fn a_volume_over_the_budget_drops_the_least_recently_used_ones_not_all() {
        let mut c = VolumeCache::default();
        c.insert_asset(key("a"), Ok(None), 40, 100);
        c.insert_asset(key("b"), Ok(None), 40, 100);
        assert!(c.asset(&key("a")).is_some(), "a is now more recent than b");
        c.insert_asset(key("c"), Ok(None), 40, 100);
        assert!(c.asset(&key("b")).is_none(), "the least recently used volume went");
        assert!(c.asset(&key("a")).is_some() && c.asset(&key("c")).is_some(), "the others stayed");
        assert_eq!((c.len(), c.bytes()), (2, 80));
        // a baked frame shares the budget: it pushes out the least recently used volume, a
        let frame = Arc::new(sr_volume::Volume::new());
        c.insert_baked(key("f"), frame.clone(), 40, 100);
        assert!(c.asset(&key("a")).is_none() && c.asset(&key("c")).is_some());
        assert!(c.baked(&key("f")).is_some_and(|f| Arc::ptr_eq(&f, &frame)));
        assert_eq!((c.len(), c.bytes()), (2, 80));
        // a volume that does not fit alone is not kept, and pushes nothing out
        c.insert_asset(key("huge"), Ok(None), 101, 100);
        assert!(c.asset(&key("huge")).is_none());
        assert_eq!((c.len(), c.bytes()), (2, 80));
    }

    #[test]
    fn each_kind_keeps_at_most_sixty_four_entries() {
        let mut c = VolumeCache::default();
        c.insert_asset(key("first"), Ok(None), 0, 100);
        for i in 0..64 {
            c.insert_asset(key(&format!("v{i}")), Ok(None), 0, 100);
        }
        assert_eq!(c.len(), 64);
        assert!(c.asset(&key("first")).is_none(), "the sixty-fifth volume pushed out the oldest");
        assert!(c.asset(&key("v0")).is_some() && c.asset(&key("v63")).is_some());
        // the baked frames count apart from the volumes
        let frame = Arc::new(sr_volume::Volume::new());
        for i in 0..64 {
            c.insert_baked(key(&format!("f{i}")), frame.clone(), 0, 100);
        }
        assert_eq!(c.len(), 128);
        assert!(c.asset(&key("v0")).is_some(), "a frame does not push out a volume while both fit");
    }
}

#[cfg(test)]
mod shared_asset_tests {
    use super::shared_asset;
    use std::sync::Arc;

    #[test]
    fn renderers_share_an_imported_asset_until_a_file_it_reads_changes() {
        let d = std::env::temp_dir().join(format!("sr-gpu-shared-asset-{}", std::process::id()));
        std::fs::create_dir_all(&d).unwrap();
        let obj = d.join("tri.obj");
        std::fs::write(&obj, "mtllib tri.mtl\nv 0 0 0\nv 1 0 0\nv 0 1 0\nusemtl red\nf 1 2 3\n").unwrap();
        std::fs::write(d.join("tri.mtl"), "newmtl red\nKd 1 0 0\n").unwrap();
        let a = shared_asset(&obj, None);
        assert!(matches!(&*a, Ok(sr_3d::Asset::Model(_))), "{:?}", a.as_ref().as_ref().err());
        assert!(Arc::ptr_eq(&a, &shared_asset(&obj, None)), "each delivery worker's renderer holds the same asset");
        assert!(!Arc::ptr_eq(&a, &shared_asset(&obj, Some("obj"))), "another format is another import");
        // a material file the model reads changes: imported anew
        std::fs::write(d.join("tri.mtl"), "newmtl red\nKd 0 1 0\n# longer\n").unwrap();
        let b = shared_asset(&obj, None);
        assert!(!Arc::ptr_eq(&a, &b));
        drop((a, b));
        let _ = std::fs::remove_dir_all(&d);
    }
}

#[cfg(test)]
mod origin_tests {
    use super::*;

    #[test]
    fn the_origin_is_the_eye_rounded_to_1024_pixels_on_each_axis() {
        assert_eq!(origin_about(DVec3::ZERO), DVec3::ZERO);
        assert_eq!(origin_about(DVec3::new(511.0, -511.0, 0.4)), DVec3::ZERO);
        assert_eq!(origin_about(DVec3::new(513.0, -513.0, 1536.0)), DVec3::new(1024.0, -1024.0, 2048.0));
        assert_eq!(origin_about(DVec3::new(3e9 + 100.0, 0.0, -7e12)), DVec3::new(3_000_000_512.0, 0.0, -7e12));
    }

    #[test]
    fn a_tie_goes_up_as_the_reference_s_lattice_origin_rounds() {
        // scale_reference.lattice_origin: floor(x / cell + 0.5) * cell
        assert_eq!(origin_about(DVec3::new(512.0, -512.0, -1536.0)), DVec3::new(1024.0, 0.0, -1024.0));
        // the draft's table row: lattice_origin((2 ** 40 + 300, 700, -600), 1024)
        let row = origin_about(DVec3::new(2f64.powi(40) + 300.0, 700.0, -600.0));
        assert_eq!(row, DVec3::new(1_099_511_627_776.0, 1024.0, -1024.0));
    }

    #[test]
    fn an_axis_that_is_not_finite_keeps_the_document_s_origin() {
        let o = origin_about(DVec3::new(f64::NAN, f64::INFINITY, 5000.0));
        assert_eq!(o, DVec3::new(0.0, 0.0, 5120.0));
        assert_eq!(origin_about(DVec3::splat(f64::NEG_INFINITY)), DVec3::ZERO);
    }

    #[test]
    fn rebasing_moves_a_matrix_s_translation_and_keeps_its_turn_and_scale() {
        let m = DMat4::from_scale_rotation_translation(
            DVec3::new(2.0, 3.0, 4.0),
            glam::DQuat::from_rotation_y(0.7),
            DVec3::new(3e9 + 0.25, -1.5, 7.0),
        );
        let o = origin_about(DVec3::new(3e9, 0.0, 0.0));
        let r = rebase_d(m, o);
        assert_eq!((r.x_axis, r.y_axis, r.z_axis), (m.x_axis, m.y_axis, m.z_axis));
        assert_eq!(r.w_axis, (m.w_axis.truncate() - o).extend(1.0));
        // in binary32 the quarter pixel survives, which it does not about the document's origin
        assert_eq!(rebase(m, o).w_axis.x, (3e9 + 0.25 - o.x) as f32);
        assert_ne!(f64::from(m.as_mat4().w_axis.x) - 3e9, 0.25);
    }

    #[test]
    fn rebasing_a_projective_matrix_scales_the_origin_by_its_w() {
        let mut m = DMat4::IDENTITY;
        m.w_axis = glam::DVec4::new(10.0, 20.0, 30.0, 2.0);
        let r = rebase_d(m, DVec3::new(1.0, 2.0, 3.0));
        assert_eq!(r.w_axis, glam::DVec4::new(8.0, 16.0, 24.0, 2.0));
    }
}
