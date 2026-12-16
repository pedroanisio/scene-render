//! CPU-only raster policy and lazy pipelines. The reference path has no additional render targets.
use super::*;

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Profile {
    #[default]
    Reference,
    Adaptive,
    Planar,
    Fast,
}

impl Profile {
    pub(crate) fn select(software: bool, value: Option<&str>) -> Self {
        match (software, value) {
            (true, Some("adaptive")) => Self::Adaptive,
            (true, Some("planar")) => Self::Planar,
            (true, Some("fast")) => Self::Fast,
            _ => Self::Reference,
        }
    }

    pub(crate) fn samples(self, requested: u64) -> u64 {
        if self == Self::Fast {
            1
        } else {
            requested
        }
    }

    pub(super) fn enabled(self, scene: &Scene3) -> bool {
        self != Self::Reference
            && scene.ssr
            && !scene.cam.orthographic
            && scene.clip_fix == Mat4::IDENTITY
            && scene.size[0].min(scene.size[1]) >= 64
            && scene.planet_shell.is_none()
    }

    /// Find the largest visible, flat reflective slab. Positions are already relative to the camera origin.
    pub(super) fn plane(self, scene: &Scene3, vp: Mat4) -> Option<f32> {
        if !matches!(self, Self::Planar | Self::Fast) || !self.enabled(scene) {
            return None;
        }
        let mut largest = 0.;
        let mut level = None;
        for d in &scene.draws {
            let mat = &d.material;
            if d.shadow_catcher
                || d.opacity < 1.
                || mat.unlit
                || mat.transmission > 0.
                || mat.roughness > 0.6
                || mat.alpha_mode != AlphaMode::Opaque
                || d.maps[1].is_some()
                || d.maps[5].is_some()
                || !d.in_view(vp)
            {
                continue;
            }
            let MeshSrc::Cached(mesh) = &d.mesh else { continue };
            if mesh.count > 72 {
                continue;
            }
            let (vertices, _) = d.mesh.cpu();
            let points = vertices.iter().map(|v| d.model.transform_point3(Vec3::from_array(v.pos)));
            if let Some((area, y)) = slab(points, scene.cam.eye.y) {
                if area > largest {
                    level = Some(y);
                    largest = area;
                }
            }
        }
        level
    }
}

// A box or quad with a horizontal camera-facing surface. Reject rods, tilted planes,
// tall blocks and the ceiling. Positive Y points down in scene coordinates.
fn slab(points: impl Iterator<Item = Vec3> + Clone, eye_y: f32) -> Option<(f32, f32)> {
    let (lo, hi) = points
        .clone()
        .fold((Vec3::splat(f32::INFINITY), Vec3::splat(f32::NEG_INFINITY)), |(a, b), p| (a.min(p), b.max(p)));
    let span = hi - lo;
    if !span.is_finite() || lo.y <= eye_y || span.x.min(span.z) < 1e-3 || span.y > 0.06 * span.x.min(span.z) {
        return None;
    }
    let epsilon = (span.x.max(span.z) * 1e-5).max(0.0001);
    let mut corners = 0u8;
    for p in points.filter(|p| (p.y - lo.y).abs() <= epsilon) {
        let x = (p.x - hi.x).abs() <= epsilon;
        let z = (p.z - hi.z).abs() <= epsilon;
        if (x || (p.x - lo.x).abs() <= epsilon) && (z || (p.z - lo.z).abs() <= epsilon) {
            corners |= 1 << (u8::from(x) + 2 * u8::from(z));
        }
    }
    (corners == 15).then_some((span.x * span.z, lo.y))
}

pub(super) fn mirror(y: f32) -> Mat4 {
    Mat4::from_translation(Vec3::Y * (2. * y)) * Mat4::from_scale(Vec3::new(1., -1., 1.))
}

#[derive(Debug)]
pub(super) struct Filters {
    pub layout: wgpu::BindGroupLayout,
    pub trace: wgpu::RenderPipeline,
    pub resolve: wgpu::RenderPipeline,
}
impl Filters {
    pub(super) fn new(d: &wgpu::Device) -> Self {
        let m = d.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("three-cpu-ssr"),
            source: wgpu::ShaderSource::Wgsl(
                format!("{}\n{}", ssr_src(), include_str!("../three_cpu_ssr.wgsl")).into(),
            ),
        });
        let unf = wgpu::TextureSampleType::Float { filterable: false };
        let filt = wgpu::SamplerBindingType::Filtering;
        let layout = d.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("three-cpu-ssr"),
            entries: &[
                buf_entry(0, VS_FS, wgpu::BufferBindingType::Uniform, false),
                tex_entry(1, VS_FS, F, D2, false),
                tex_entry(2, VS_FS, unf, D2, false),
                tex_entry(3, VS_FS, unf, D2, false),
                tex_entry(4, VS_FS, F, D2, false),
                smp_entry(5, VS_FS, filt),
                smp_entry(6, VS_FS, filt),
                tex_entry(7, VS_FS, F, D2, false),
            ],
        });
        let pl = d.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("three-cpu-ssr"),
            bind_group_layouts: &[Some(&layout)],
            immediate_size: 0,
        });
        let make = |entry: &'static str| {
            let _creating = crate::gpu::creation_lock();
            d.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
                label: Some(entry),
                layout: Some(&pl),
                vertex: wgpu::VertexState {
                    module: &m,
                    entry_point: Some("vs_ssr"),
                    compilation_options: Default::default(),
                    buffers: &[],
                },
                primitive: Default::default(),
                depth_stencil: None,
                multisample: Default::default(),
                fragment: Some(wgpu::FragmentState {
                    module: &m,
                    entry_point: Some(entry),
                    compilation_options: Default::default(),
                    targets: &[Some(FORMAT.into())],
                }),
                multiview_mask: None,
                cache: None,
            })
        };
        Self { layout, trace: make("fs_cpu_trace"), resolve: make("fs_cpu_resolve") }
    }
}

pub(super) fn planar_pipeline(d: &wgpu::Device, kit: &Kit) -> wgpu::RenderPipeline {
    let _creating = crate::gpu::creation_lock();
    d.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
        label: Some("three-planar"),
        layout: Some(&kit.main_layout),
        vertex: wgpu::VertexState {
            module: &kit.main_mod,
            entry_point: Some("vs_planar"),
            compilation_options: Default::default(),
            buffers: &[Some(vertex_layout())],
        },
        primitive: wgpu::PrimitiveState { front_face: wgpu::FrontFace::Cw, ..Default::default() },
        depth_stencil: Some(wgpu::DepthStencilState {
            format: wgpu::TextureFormat::Depth32Float,
            depth_write_enabled: Some(true),
            depth_compare: Some(wgpu::CompareFunction::GreaterEqual),
            stencil: Default::default(),
            bias: Default::default(),
        }),
        multisample: Default::default(),
        fragment: Some(wgpu::FragmentState {
            module: &kit.main_mod,
            entry_point: Some("fs_planar"),
            compilation_options: Default::default(),
            targets: &[Some(FORMAT.into())],
        }),
        multiview_mask: None,
        cache: None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn policy_is_explicit_and_software_only() {
        for key in ["adaptive", "planar", "fast", "unknown"] {
            assert_eq!(Profile::select(false, Some(key)), Profile::Reference);
        }
        assert_eq!(Profile::select(true, None), Profile::Reference);
        assert_eq!(Profile::select(true, Some("unknown")), Profile::Reference);
        assert_eq!(Profile::select(true, Some("fast")).samples(4), 1);
        assert_eq!(Profile::select(true, Some("planar")).samples(4), 4);
        assert_eq!(Profile::select(true, Some("adaptive")), Profile::Adaptive);
    }
    #[test]
    fn flat_receivers_and_reflection() {
        let plane =
            [Vec3::new(-10., 2., 0.), Vec3::new(10., 2., 0.), Vec3::new(-10., 2., 30.), Vec3::new(10., 2., 30.)];
        assert_eq!(slab(plane.into_iter(), -10.), Some((600., 2.)));
        assert_eq!(slab(plane.into_iter(), 3.), None);
        let mut tilt = plane;
        tilt[0].y += 0.1;
        assert_eq!(slab(tilt.into_iter(), -10.), None);
        let m = mirror(2.);
        assert_eq!(m.transform_point3(plane[1]), plane[1]);
        assert_eq!(m.transform_point3(Vec3::ZERO), 4. * Vec3::Y);
        assert_eq!(m * m, Mat4::IDENTITY);
    }

    #[test]
    fn planar_renders_on_odd_targets_and_falls_back_without_a_receiver() {
        let gpu = sr_testkit::require_gpu!(
            crate::gpu::test_gpu(),
            "planar_renders_on_odd_targets_and_falls_back_without_a_receiver"
        );
        let mut engine =
            ThreeEngine::new_with(gpu.device.clone(), gpu.queue.clone(), gpu.gbuffer_depth, gpu.scalar_target);
        engine.software_adapter = true;
        let shape = |dims: [f32; 3], y: f32, unlit: bool| {
            let mesh = sr_3d::prim::cuboid(dims[0], dims[1], dims[2]);
            Draw3 {
                mesh: MeshSrc::Cached(engine.upload_mesh(&mesh.vertices, &mesh.indices)),
                model: Mat4::from_translation(Vec3::Y * y),
                material: MaterialParams {
                    base_color: [1., 0.1, 0.1, 1.],
                    roughness: 0.2,
                    metallic: 0.65,
                    unlit,
                    ..Default::default()
                },
                maps: Default::default(),
                opacity: 1.,
                cast_shadow: false,
                receive_shadow: false,
                shadow_catcher: false,
            }
        };
        let cam = sr_3d::camera::resolve(
            &sr_3d::camera::CameraParams {
                position: Some(Vec3::new(0., -35., -90.)),
                target: Some(Vec3::ZERO),
                ..Default::default()
            },
            129.,
            97.,
        );
        let mut scene = Scene3 {
            cam,
            clip_fix: Mat4::IDENTITY,
            size: [129, 97],
            exposure: 1.,
            dof: None,
            lens_k1: 0.,
            draws: vec![shape([180., 2., 160.], 1., false), shape([22., 16., 11.], -14., true)],
            lights: vec![],
            env: None,
            stars: vec![],
            star_overlay: None,
            splats: vec![],
            volumes: vec![],
            encode_srgb: false,
            ao: None,
            ssr: true,
            path: None,
            geodesic: None,
            planet_shell: None,
        };
        assert_eq!(Profile::Planar.plane(&scene, cam.view_proj()), Some(0.));
        engine.cpu_profile = Profile::Planar;
        let planar = engine.render_now(&scene, None);
        assert!(planar.iter().flatten().all(|v| v.is_finite()));
        assert!(planar[129 * 51..].iter().any(|p| p[0] > 0.01 && p[0] > p[1] * 2.));
        scene.draws.remove(0);
        assert_eq!(Profile::Planar.plane(&scene, cam.view_proj()), None);
        let fallback = engine.render_now(&scene, None);
        engine.cpu_profile = Profile::Adaptive;
        assert_eq!(fallback, engine.render_now(&scene, None));
        scene.ssr = false;
        let off = engine.render_now(&scene, None);
        engine.cpu_profile = Profile::Reference;
        assert_eq!(off, engine.render_now(&scene, None));
    }
}
