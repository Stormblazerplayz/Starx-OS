//! The Starx render graph.
//!
//! Four passes per frame:
//!
//!   1. wallpaper  -> scene            (what the glass will refract)
//!   2. blur H     scene -> ping
//!   3. blur V     ping  -> pong
//!   4. composite  scene + pong -> screen
//!
//! DESIGN.md calls this out as the part that cannot be retrofitted: a simple
//! front-to-back surface blitter has nowhere to put steps 2 and 3, so the graph
//! exists from the first commit even though M2 only draws one panel with it.
//!
//! Shaders load from disk at runtime and reload on save — see `poll_reload`.

use std::sync::Arc;
use std::time::SystemTime;

use wgpu::util::DeviceExt;
use winit::window::Window;

/// Read live so edits apply without recompiling. Absolute path baked at build
/// time; only meaningful on the machine that compiled it, which is the point.
const SHADER_PATH: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/src/shaders.wgsl");

/// Fallback if the source file has moved — keeps a shipped binary working.
const SHADER_BAKED: &str = include_str!("shaders.wgsl");

#[repr(C)]
#[derive(Copy, Clone, bytemuck::Pod, bytemuck::Zeroable)]
struct Uniforms {
    resolution: [f32; 2],
    cursor: [f32; 2],
    panel: [f32; 4],
    direction: [f32; 2],
    _pad: [f32; 2],
}

struct Target {
    view: wgpu::TextureView,
}

impl Target {
    fn new(device: &wgpu::Device, w: u32, h: u32, label: &str) -> Self {
        let tex = device.create_texture(&wgpu::TextureDescriptor {
            label: Some(label),
            size: wgpu::Extent3d {
                width: w.max(1),
                height: h.max(1),
                depth_or_array_layers: 1,
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: wgpu::TextureFormat::Rgba8Unorm,
            usage: wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::TEXTURE_BINDING,
            view_formats: &[],
        });
        Self {
            view: tex.create_view(&wgpu::TextureViewDescriptor::default()),
        }
    }
}

struct Pipelines {
    wallpaper: wgpu::RenderPipeline,
    blur: wgpu::RenderPipeline,
    composite: wgpu::RenderPipeline,
}

struct Layouts {
    wallpaper: wgpu::BindGroupLayout,
    blur: wgpu::BindGroupLayout,
    composite: wgpu::BindGroupLayout,
}

/// Compile the shader source into the three pipelines.
///
/// Wrapped in a validation error scope so a typo in WGSL returns `Err` instead
/// of taking the process down — essential when the file is being edited live.
fn build_pipelines(
    device: &wgpu::Device,
    src: &str,
    surface_format: wgpu::TextureFormat,
    layouts: &Layouts,
) -> Result<Pipelines, String> {
    device.push_error_scope(wgpu::ErrorFilter::Validation);

    let shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
        label: Some("starx shaders"),
        source: wgpu::ShaderSource::Wgsl(src.into()),
    });

    let mk = |label: &str,
              bgl: &wgpu::BindGroupLayout,
              entry: &str,
              fmt: wgpu::TextureFormat| {
        let layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some(label),
            bind_group_layouts: &[bgl],
            push_constant_ranges: &[],
        });
        device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
            label: Some(label),
            layout: Some(&layout),
            vertex: wgpu::VertexState {
                module: &shader,
                entry_point: Some("vs_fullscreen"),
                buffers: &[],
                compilation_options: Default::default(),
            },
            fragment: Some(wgpu::FragmentState {
                module: &shader,
                entry_point: Some(entry),
                targets: &[Some(fmt.into())],
                compilation_options: Default::default(),
            }),
            primitive: wgpu::PrimitiveState::default(),
            depth_stencil: None,
            multisample: wgpu::MultisampleState::default(),
            multiview: None,
            cache: None,
        })
    };

    let off = wgpu::TextureFormat::Rgba8Unorm;
    let pipelines = Pipelines {
        wallpaper: mk("scene", &layouts.wallpaper, "fs_scene", off),
        blur: mk("blur", &layouts.blur, "fs_blur", off),
        composite: mk("composite", &layouts.composite, "fs_composite", surface_format),
    };

    match pollster::block_on(device.pop_error_scope()) {
        Some(err) => Err(err.to_string()),
        None => Ok(pipelines),
    }
}

fn shader_mtime() -> Option<SystemTime> {
    std::fs::metadata(SHADER_PATH).ok()?.modified().ok()
}

pub struct Renderer {
    surface: wgpu::Surface<'static>,
    device: wgpu::Device,
    queue: wgpu::Queue,
    config: wgpu::SurfaceConfiguration,
    info: String,

    sampler: wgpu::Sampler,

    ub_main: wgpu::Buffer,
    ub_blur_h: wgpu::Buffer,
    ub_blur_v: wgpu::Buffer,

    layouts: Layouts,
    pipes: Pipelines,

    scene: Target,
    ping: Target,
    pong: Target,

    bg_wallpaper: wgpu::BindGroup,
    bg_blur_h: wgpu::BindGroup,
    bg_blur_v: wgpu::BindGroup,
    bg_composite: wgpu::BindGroup,

    cursor: [f32; 2],
    mtime: Option<SystemTime>,
    reloads: u32,
}

impl Renderer {
    pub async fn new(window: Arc<Window>) -> Self {
        let size = window.inner_size();
        let (w, h) = (size.width.max(1), size.height.max(1));

        let instance = wgpu::Instance::new(&wgpu::InstanceDescriptor::default());
        let surface = instance
            .create_surface(window)
            .expect("could not create surface");

        let adapter = instance
            .request_adapter(&wgpu::RequestAdapterOptions {
                power_preference: wgpu::PowerPreference::HighPerformance,
                compatible_surface: Some(&surface),
                force_fallback_adapter: false,
            })
            .await
            .expect("no GPU adapter — is a Vulkan or GL driver installed?");

        let a = adapter.get_info();
        let info = format!("{} ({:?}, {:?})", a.name, a.device_type, a.backend);

        let (device, queue) = adapter
            .request_device(
                &wgpu::DeviceDescriptor {
                    label: Some("starx"),
                    required_features: wgpu::Features::empty(),
                    required_limits: wgpu::Limits::default(),
                    memory_hints: wgpu::MemoryHints::Performance,
                },
                None,
            )
            .await
            .expect("could not acquire device");

        let caps = surface.get_capabilities(&adapter);
        // Deliberately NOT sRGB. The shader writes DESIGN.md's hex values
        // directly; an sRGB surface would gamma-encode them a second time and
        // lift the whole palette about 4x too bright.
        let format = caps
            .formats
            .iter()
            .copied()
            .find(|f| !f.is_srgb())
            .unwrap_or(caps.formats[0]);

        let config = wgpu::SurfaceConfiguration {
            usage: wgpu::TextureUsages::RENDER_ATTACHMENT,
            format,
            width: w,
            height: h,
            present_mode: wgpu::PresentMode::Fifo,
            alpha_mode: caps.alpha_modes[0],
            view_formats: vec![],
            desired_maximum_frame_latency: 2,
        };
        surface.configure(&device, &config);

        let sampler = device.create_sampler(&wgpu::SamplerDescriptor {
            label: Some("linear clamp"),
            address_mode_u: wgpu::AddressMode::ClampToEdge,
            address_mode_v: wgpu::AddressMode::ClampToEdge,
            address_mode_w: wgpu::AddressMode::ClampToEdge,
            mag_filter: wgpu::FilterMode::Linear,
            min_filter: wgpu::FilterMode::Linear,
            ..Default::default()
        });

        let mk_uniform = |label: &str| {
            device.create_buffer_init(&wgpu::util::BufferInitDescriptor {
                label: Some(label),
                contents: bytemuck::bytes_of(&Uniforms {
                    resolution: [w as f32, h as f32],
                    cursor: [w as f32 * 0.5, h as f32 * 0.5],
                    panel: [0.0, 0.0, 0.0, 0.0],
                    direction: [0.0, 0.0],
                    _pad: [0.0, 0.0],
                }),
                usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
            })
        };
        let ub_main = mk_uniform("u_main");
        let ub_blur_h = mk_uniform("u_blur_h");
        let ub_blur_v = mk_uniform("u_blur_v");

        // Each pass declares only what its entry point actually reads. wgpu
        // reflects per-entry-point, so unused globals in shaders.wgsl are fine.
        let uniform_entry = wgpu::BindGroupLayoutEntry {
            binding: 0,
            visibility: wgpu::ShaderStages::FRAGMENT,
            ty: wgpu::BindingType::Buffer {
                ty: wgpu::BufferBindingType::Uniform,
                has_dynamic_offset: false,
                min_binding_size: None,
            },
            count: None,
        };
        let tex_entry = |binding: u32| wgpu::BindGroupLayoutEntry {
            binding,
            visibility: wgpu::ShaderStages::FRAGMENT,
            ty: wgpu::BindingType::Texture {
                sample_type: wgpu::TextureSampleType::Float { filterable: true },
                view_dimension: wgpu::TextureViewDimension::D2,
                multisampled: false,
            },
            count: None,
        };
        let smp_entry = wgpu::BindGroupLayoutEntry {
            binding: 2,
            visibility: wgpu::ShaderStages::FRAGMENT,
            ty: wgpu::BindingType::Sampler(wgpu::SamplerBindingType::Filtering),
            count: None,
        };

        let layouts = Layouts {
            wallpaper: device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
                label: Some("bgl wallpaper"),
                entries: &[uniform_entry],
            }),
            blur: device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
                label: Some("bgl blur"),
                entries: &[uniform_entry, tex_entry(1), smp_entry],
            }),
            composite: device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
                label: Some("bgl composite"),
                entries: &[uniform_entry, tex_entry(1), smp_entry, tex_entry(3)],
            }),
        };

        let src = std::fs::read_to_string(SHADER_PATH).unwrap_or_else(|_| SHADER_BAKED.to_string());
        let pipes = build_pipelines(&device, &src, format, &layouts)
            .expect("shaders failed to compile on startup");

        let scene = Target::new(&device, w, h, "scene");
        let ping = Target::new(&device, w, h, "ping");
        let pong = Target::new(&device, w, h, "pong");

        let (bg_wallpaper, bg_blur_h, bg_blur_v, bg_composite) = Self::make_bind_groups(
            &device, &layouts, &ub_main, &ub_blur_h, &ub_blur_v, &sampler, &scene, &ping, &pong,
        );

        Self {
            surface,
            device,
            queue,
            config,
            info,
            sampler,
            ub_main,
            ub_blur_h,
            ub_blur_v,
            layouts,
            pipes,
            scene,
            ping,
            pong,
            bg_wallpaper,
            bg_blur_h,
            bg_blur_v,
            bg_composite,
            cursor: [w as f32 * 0.5, h as f32 * 0.5],
            mtime: shader_mtime(),
            reloads: 0,
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn make_bind_groups(
        device: &wgpu::Device,
        layouts: &Layouts,
        ub_main: &wgpu::Buffer,
        ub_blur_h: &wgpu::Buffer,
        ub_blur_v: &wgpu::Buffer,
        sampler: &wgpu::Sampler,
        scene: &Target,
        ping: &Target,
        pong: &Target,
    ) -> (
        wgpu::BindGroup,
        wgpu::BindGroup,
        wgpu::BindGroup,
        wgpu::BindGroup,
    ) {
        let bg_wallpaper = device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("bg wallpaper"),
            layout: &layouts.wallpaper,
            entries: &[wgpu::BindGroupEntry {
                binding: 0,
                resource: ub_main.as_entire_binding(),
            }],
        });

        let blur_bg = |label: &str, ub: &wgpu::Buffer, src: &Target| {
            device.create_bind_group(&wgpu::BindGroupDescriptor {
                label: Some(label),
                layout: &layouts.blur,
                entries: &[
                    wgpu::BindGroupEntry {
                        binding: 0,
                        resource: ub.as_entire_binding(),
                    },
                    wgpu::BindGroupEntry {
                        binding: 1,
                        resource: wgpu::BindingResource::TextureView(&src.view),
                    },
                    wgpu::BindGroupEntry {
                        binding: 2,
                        resource: wgpu::BindingResource::Sampler(sampler),
                    },
                ],
            })
        };

        let bg_composite = device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("bg composite"),
            layout: &layouts.composite,
            entries: &[
                wgpu::BindGroupEntry {
                    binding: 0,
                    resource: ub_main.as_entire_binding(),
                },
                wgpu::BindGroupEntry {
                    binding: 1,
                    resource: wgpu::BindingResource::TextureView(&pong.view),
                },
                wgpu::BindGroupEntry {
                    binding: 2,
                    resource: wgpu::BindingResource::Sampler(sampler),
                },
                wgpu::BindGroupEntry {
                    binding: 3,
                    resource: wgpu::BindingResource::TextureView(&scene.view),
                },
            ],
        });

        (
            bg_wallpaper,
            blur_bg("bg blur h", ub_blur_h, scene),
            blur_bg("bg blur v", ub_blur_v, ping),
            bg_composite,
        )
    }

    pub fn adapter_info(&self) -> &str {
        &self.info
    }

    pub fn set_cursor(&mut self, x: f32, y: f32) {
        self.cursor = [x, y];
    }

    /// Poll the shader file's mtime and rebuild if it changed.
    ///
    /// Polling rather than inotify because WSL2 reaches /mnt/c through 9p, which
    /// does not deliver filesystem events at all — a watcher would sit silent
    /// forever. Returns true if a redraw is warranted.
    pub fn poll_reload(&mut self) -> bool {
        let current = shader_mtime();
        if current == self.mtime {
            return false;
        }
        self.mtime = current;

        let Ok(src) = std::fs::read_to_string(SHADER_PATH) else {
            return false;
        };

        match build_pipelines(&self.device, &src, self.config.format, &self.layouts) {
            Ok(p) => {
                self.pipes = p;
                self.reloads += 1;
                println!("[starx] shaders reloaded ({})", self.reloads);
                true
            }
            Err(e) => {
                // Keep the previous pipelines — the window stays live so you can
                // see the error and fix it without restarting.
                eprintln!("\n[starx] shader error, keeping previous:\n{e}\n");
                false
            }
        }
    }

    pub fn resize(&mut self, w: u32, h: u32) {
        if w == 0 || h == 0 {
            return;
        }
        self.config.width = w;
        self.config.height = h;
        self.surface.configure(&self.device, &self.config);

        self.scene = Target::new(&self.device, w, h, "scene");
        self.ping = Target::new(&self.device, w, h, "ping");
        self.pong = Target::new(&self.device, w, h, "pong");

        let (a, b, c, d) = Self::make_bind_groups(
            &self.device,
            &self.layouts,
            &self.ub_main,
            &self.ub_blur_h,
            &self.ub_blur_v,
            &self.sampler,
            &self.scene,
            &self.ping,
            &self.pong,
        );
        self.bg_wallpaper = a;
        self.bg_blur_h = b;
        self.bg_blur_v = c;
        self.bg_composite = d;
    }

    pub fn render(&mut self) {
        let (w, h) = (self.config.width as f32, self.config.height as f32);

        // gap.edge is 24px, so the panel is clamped to stay off the edges.
        let (pw, ph) = (360.0_f32.min(w - 48.0), 220.0_f32.min(h - 48.0));
        let px = (self.cursor[0] - pw * 0.5).clamp(24.0, (w - pw - 24.0).max(24.0));
        let py = (self.cursor[1] - ph * 0.5).clamp(24.0, (h - ph - 24.0).max(24.0));

        let base = Uniforms {
            resolution: [w, h],
            cursor: self.cursor,
            panel: [px, py, pw, ph],
            direction: [0.0, 0.0],
            _pad: [0.0, 0.0],
        };
        self.queue
            .write_buffer(&self.ub_main, 0, bytemuck::bytes_of(&base));
        self.queue.write_buffer(
            &self.ub_blur_h,
            0,
            bytemuck::bytes_of(&Uniforms {
                direction: [1.0, 0.0],
                ..base
            }),
        );
        self.queue.write_buffer(
            &self.ub_blur_v,
            0,
            bytemuck::bytes_of(&Uniforms {
                direction: [0.0, 1.0],
                ..base
            }),
        );

        let frame = match self.surface.get_current_texture() {
            Ok(f) => f,
            Err(wgpu::SurfaceError::Outdated | wgpu::SurfaceError::Lost) => {
                self.surface.configure(&self.device, &self.config);
                return;
            }
            Err(e) => {
                eprintln!("[starx] surface error: {e:?}");
                return;
            }
        };
        let screen = frame
            .texture
            .create_view(&wgpu::TextureViewDescriptor::default());

        let mut enc = self
            .device
            .create_command_encoder(&wgpu::CommandEncoderDescriptor {
                label: Some("frame"),
            });

        {
            let mut pass = |target: &wgpu::TextureView,
                            pipeline: &wgpu::RenderPipeline,
                            bind: &wgpu::BindGroup,
                            label: &str| {
                let mut rp = enc.begin_render_pass(&wgpu::RenderPassDescriptor {
                    label: Some(label),
                    color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                        view: target,
                        resolve_target: None,
                        ops: wgpu::Operations {
                            load: wgpu::LoadOp::Clear(wgpu::Color::BLACK),
                            store: wgpu::StoreOp::Store,
                        },
                    })],
                    depth_stencil_attachment: None,
                    timestamp_writes: None,
                    occlusion_query_set: None,
                });
                rp.set_pipeline(pipeline);
                rp.set_bind_group(0, bind, &[]);
                rp.draw(0..3, 0..1);
            };

            pass(&self.scene.view, &self.pipes.wallpaper, &self.bg_wallpaper, "wallpaper");
            pass(&self.ping.view, &self.pipes.blur, &self.bg_blur_h, "blur h");
            pass(&self.pong.view, &self.pipes.blur, &self.bg_blur_v, "blur v");
            pass(&screen, &self.pipes.composite, &self.bg_composite, "composite");
        }

        self.queue.submit(Some(enc.finish()));
        frame.present();
    }
}
