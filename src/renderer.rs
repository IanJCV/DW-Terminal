use std::sync::Arc;

use bytemuck::{Pod, Zeroable};
use winit::window::Window;

use crate::font::{ATLAS_SIZE, Upload};

pub const KIND_RECT: u32 = 0;
pub const KIND_MASK: u32 = 1;
pub const KIND_COLOR: u32 = 2;
pub const KIND_CURSOR: u32 = 3;
pub const KIND_OUTLINE: u32 = 4;

#[repr(C)]
#[derive(Clone, Copy, Pod, Zeroable)]
pub struct Instance {
    pub pos: [f32; 2],
    pub size: [f32; 2],
    pub uv: [f32; 4],
    pub color: [f32; 4],
    pub kind: u32,
    pub _pad: [u32; 3],
}

#[repr(C)]
#[derive(Clone, Copy, Pod, Zeroable, Default)]
pub struct Globals {
    pub screen: [f32; 2],
    pub time: f32,
    pub focus: f32,
    pub cursor: [f32; 4],
    pub bg: [f32; 4],
    pub accent: [f32; 4],
    pub accent2: [f32; 4],
    /// Real clock for UI effects; `time` can be frozen with the backdrop.
    pub ui_time: f32,
    pub _pad: [f32; 3],
    /// DirectWrite alpha correction ratios for the system text gamma.
    pub text_ratios: [f32; 4],
    /// x: contrast boost for glyph coverage.
    pub text_contrast: [f32; 4],
}

pub struct Renderer {
    surface: wgpu::Surface<'static>,
    device: wgpu::Device,
    queue: wgpu::Queue,
    config: wgpu::SurfaceConfiguration,
    bg_pipeline: wgpu::RenderPipeline,
    cell_pipeline: wgpu::RenderPipeline,
    bind_group: wgpu::BindGroup,
    globals_buf: wgpu::Buffer,
    atlas: wgpu::Texture,
    instance_buf: wgpu::Buffer,
    instance_cap: usize,
    instance_count: u32,
    /// Instance range drawn under a scissor rect (the scrolling session list).
    clip: Option<(u32, u32, [u32; 4])>,
    window: Arc<Window>,
    /// Dual-source blending is available: glyphs can use subpixel coverage.
    pub subpixel: bool,
}

impl Renderer {
    /// Main thread only: winit hides the raw window handle from other threads.
    pub fn create_surface(window: Arc<Window>) -> (wgpu::Instance, wgpu::Surface<'static>) {
        let mut desc = wgpu::InstanceDescriptor::new_without_display_handle();
        // DX12 only: probing Vulkan and GL costs startup time.
        desc.backends = wgpu::Backends::DX12;
        let instance = wgpu::Instance::new(desc);
        let surface = instance.create_surface(window).expect("create surface");
        crate::log_line("  gpu surface created");
        (instance, surface)
    }

    pub fn new(
        instance: wgpu::Instance,
        surface: wgpu::Surface<'static>,
        window: Arc<Window>,
        size: winit::dpi::PhysicalSize<u32>,
    ) -> Self {
        let adapter = pollster::block_on(instance.request_adapter(&wgpu::RequestAdapterOptions {
            power_preference: wgpu::PowerPreference::HighPerformance,
            compatible_surface: Some(&surface),
            force_fallback_adapter: false,
            ..Default::default()
        }))
        .expect("no DX12 adapter");
        crate::log_line("  gpu adapter");
        let subpixel = adapter.features().contains(wgpu::Features::DUAL_SOURCE_BLENDING);
        let descriptor = wgpu::DeviceDescriptor {
            required_features: if subpixel {
                wgpu::Features::DUAL_SOURCE_BLENDING
            } else {
                wgpu::Features::empty()
            },
            ..Default::default()
        };
        let (device, queue) = pollster::block_on(adapter.request_device(&descriptor)).expect("request device");
        crate::log_line("  gpu device");

        let caps = surface.get_capabilities(&adapter);
        // Non-sRGB target: blending in gamma space gives the crisp text look of classic terminals.
        let format = caps.formats.iter().copied().find(|f| !f.is_srgb()).unwrap_or(caps.formats[0]);
        let present_mode = if caps.present_modes.contains(&wgpu::PresentMode::Mailbox) {
            wgpu::PresentMode::Mailbox
        } else {
            wgpu::PresentMode::Fifo
        };
        let config = wgpu::SurfaceConfiguration {
            usage: wgpu::TextureUsages::RENDER_ATTACHMENT,
            format,
            width: size.width.max(1),
            height: size.height.max(1),
            present_mode,
            alpha_mode: wgpu::CompositeAlphaMode::Opaque,
            view_formats: vec![],
            desired_maximum_frame_latency: 1,
            color_space: wgpu::SurfaceColorSpace::Auto,
        };
        let shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("shader"),
            source: wgpu::ShaderSource::Wgsl(if subpixel {
                format!(
                    "enable dual_source_blending;\n{}\n{}",
                    include_str!("shader.wgsl"),
                    include_str!("shader_dual.wgsl")
                )
                .into()
            } else {
                include_str!("shader.wgsl").into()
            }),
        });

        let globals_buf = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("globals"),
            size: std::mem::size_of::<Globals>() as u64,
            usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        let atlas = device.create_texture(&wgpu::TextureDescriptor {
            label: Some("atlas"),
            size: wgpu::Extent3d {
                width: ATLAS_SIZE,
                height: ATLAS_SIZE,
                depth_or_array_layers: 1,
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: wgpu::TextureFormat::Rgba8Unorm,
            usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
            view_formats: &[],
        });
        let atlas_view = atlas.create_view(&wgpu::TextureViewDescriptor::default());

        let layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("layout"),
            entries: &[
                wgpu::BindGroupLayoutEntry {
                    binding: 0,
                    visibility: wgpu::ShaderStages::VERTEX_FRAGMENT,
                    ty: wgpu::BindingType::Buffer {
                        ty: wgpu::BufferBindingType::Uniform,
                        has_dynamic_offset: false,
                        min_binding_size: None,
                    },
                    count: None,
                },
                wgpu::BindGroupLayoutEntry {
                    binding: 1,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Texture {
                        sample_type: wgpu::TextureSampleType::Float { filterable: false },
                        view_dimension: wgpu::TextureViewDimension::D2,
                        multisampled: false,
                    },
                    count: None,
                },
            ],
        });
        let bind_group = device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("bind group"),
            layout: &layout,
            entries: &[
                wgpu::BindGroupEntry {
                    binding: 0,
                    resource: globals_buf.as_entire_binding(),
                },
                wgpu::BindGroupEntry {
                    binding: 1,
                    resource: wgpu::BindingResource::TextureView(&atlas_view),
                },
            ],
        });
        let pipeline_layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("pipeline layout"),
            bind_group_layouts: &[Some(&layout)],
            immediate_size: 0,
        });

        // out = color * coverage + dst * (1 - coverage), per channel.
        let dual_blend = wgpu::BlendState {
            color: wgpu::BlendComponent {
                src_factor: wgpu::BlendFactor::Src1,
                dst_factor: wgpu::BlendFactor::OneMinusSrc1,
                operation: wgpu::BlendOperation::Add,
            },
            alpha: wgpu::BlendComponent {
                src_factor: wgpu::BlendFactor::Src1Alpha,
                dst_factor: wgpu::BlendFactor::OneMinusSrc1Alpha,
                operation: wgpu::BlendOperation::Add,
            },
        };
        let dual_target = [Some(wgpu::ColorTargetState {
            format,
            blend: Some(dual_blend),
            write_mask: wgpu::ColorWrites::ALL,
        })];
        let target = [Some(wgpu::ColorTargetState {
            format,
            blend: Some(wgpu::BlendState::ALPHA_BLENDING),
            write_mask: wgpu::ColorWrites::ALL,
        })];
        let bg_pipeline = device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
            label: Some("bg"),
            layout: Some(&pipeline_layout),
            vertex: wgpu::VertexState {
                module: &shader,
                entry_point: Some("vs_bg"),
                buffers: &[],
                compilation_options: Default::default(),
            },
            fragment: Some(wgpu::FragmentState {
                module: &shader,
                entry_point: Some("fs_bg"),
                targets: &target,
                compilation_options: Default::default(),
            }),
            primitive: wgpu::PrimitiveState::default(),
            depth_stencil: None,
            multisample: wgpu::MultisampleState::default(),
            multiview_mask: None,
            cache: None,
        });
        let attrs = wgpu::vertex_attr_array![0 => Float32x2, 1 => Float32x2, 2 => Float32x4, 3 => Float32x4, 4 => Uint32];
        let cell_pipeline = device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
            label: Some("cells"),
            layout: Some(&pipeline_layout),
            vertex: wgpu::VertexState {
                module: &shader,
                entry_point: Some("vs_cell"),
                buffers: &[Some(wgpu::VertexBufferLayout {
                    array_stride: std::mem::size_of::<Instance>() as u64,
                    step_mode: wgpu::VertexStepMode::Instance,
                    attributes: &attrs,
                })],
                compilation_options: Default::default(),
            },
            fragment: Some(wgpu::FragmentState {
                module: &shader,
                entry_point: Some(if subpixel { "fs_cell_dual" } else { "fs_cell" }),
                targets: if subpixel { &dual_target } else { &target },
                compilation_options: Default::default(),
            }),
            primitive: wgpu::PrimitiveState {
                topology: wgpu::PrimitiveTopology::TriangleStrip,
                ..Default::default()
            },
            depth_stencil: None,
            multisample: wgpu::MultisampleState::default(),
            multiview_mask: None,
            cache: None,
        });

        crate::log_line("  gpu pipelines");
        let instance_cap = 16 * 1024;
        let instance_buf = Self::make_instance_buf(&device, instance_cap);
        Self {
            surface,
            device,
            queue,
            config,
            bg_pipeline,
            cell_pipeline,
            bind_group,
            globals_buf,
            atlas,
            instance_buf,
            instance_cap,
            instance_count: 0,
            clip: None,
            window,
            subpixel,
        }
    }

    /// Call on the window thread after the startup swap chain has been detached.
    pub fn configure_initial_surface(&mut self) {
        let size = self.window.inner_size();
        if !self.resize(size.width, size.height) {
            self.surface.configure(&self.device, &self.config);
        }
        crate::log_line("  gpu surface");
    }

    fn make_instance_buf(device: &wgpu::Device, cap: usize) -> wgpu::Buffer {
        device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("instances"),
            size: (cap * std::mem::size_of::<Instance>()) as u64,
            usage: wgpu::BufferUsages::VERTEX | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        })
    }

    /// Returns false when the size is ignored.
    pub fn resize(&mut self, width: u32, height: u32) -> bool {
        // Windows can report a transient bogus size (65535) while the window is created or moved.
        let max = self.device.limits().max_texture_dimension_2d;
        if width == 0 || height == 0 || width > max || height > max {
            return false;
        }
        self.config.width = width;
        self.config.height = height;
        self.surface.configure(&self.device, &self.config);
        true
    }

    pub fn size(&self) -> (f32, f32) {
        (self.config.width as f32, self.config.height as f32)
    }

    pub fn upload_glyphs(&mut self, uploads: &mut Vec<Upload>) {
        for u in uploads.drain(..) {
            self.queue.write_texture(
                wgpu::TexelCopyTextureInfo {
                    texture: &self.atlas,
                    mip_level: 0,
                    origin: wgpu::Origin3d { x: u.x, y: u.y, z: 0 },
                    aspect: wgpu::TextureAspect::All,
                },
                &u.rgba,
                wgpu::TexelCopyBufferLayout {
                    offset: 0,
                    bytes_per_row: Some(u.w * 4),
                    rows_per_image: Some(u.h),
                },
                wgpu::Extent3d {
                    width: u.w,
                    height: u.h,
                    depth_or_array_layers: 1,
                },
            );
        }
    }

    pub fn set_instances(&mut self, instances: &[Instance]) {
        if instances.len() > self.instance_cap {
            self.instance_cap = instances.len().next_power_of_two();
            self.instance_buf = Self::make_instance_buf(&self.device, self.instance_cap);
        }
        self.queue.write_buffer(&self.instance_buf, 0, bytemuck::cast_slice(instances));
        self.instance_count = instances.len() as u32;
    }

    pub fn set_clip(&mut self, clip: Option<(u32, u32, [f32; 4])>) {
        let (w, h) = (self.config.width as f32, self.config.height as f32);
        self.clip = clip.map(|(a, b, r)| {
            let x = r[0].clamp(0.0, w);
            let y = r[1].clamp(0.0, h);
            let rw = (r[0] + r[2]).clamp(x, w) - x;
            let rh = (r[1] + r[3]).clamp(y, h) - y;
            (a, b, [x as u32, y as u32, rw as u32, rh as u32])
        });
    }

    pub fn render(&mut self, globals: &Globals) -> bool {
        self.queue.write_buffer(&self.globals_buf, 0, bytemuck::bytes_of(globals));
        let frame = match self.surface.get_current_texture() {
            wgpu::CurrentSurfaceTexture::Success(frame) => frame,
            wgpu::CurrentSurfaceTexture::Suboptimal(_) | wgpu::CurrentSurfaceTexture::Outdated | wgpu::CurrentSurfaceTexture::Lost => {
                self.surface.configure(&self.device, &self.config);
                self.window.request_redraw();
                return false;
            }
            _ => {
                self.window.request_redraw();
                return false;
            }
        };
        let view = frame.texture.create_view(&wgpu::TextureViewDescriptor::default());
        let mut encoder = self.device.create_command_encoder(&wgpu::CommandEncoderDescriptor { label: None });
        {
            let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                label: None,
                color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                    view: &view,
                    depth_slice: None,
                    resolve_target: None,
                    ops: wgpu::Operations {
                        load: wgpu::LoadOp::Clear(wgpu::Color::BLACK),
                        store: wgpu::StoreOp::Store,
                    },
                })],
                depth_stencil_attachment: None,
                timestamp_writes: None,
                occlusion_query_set: None,
                multiview_mask: None,
            });
            pass.set_bind_group(0, &self.bind_group, &[]);
            pass.set_pipeline(&self.bg_pipeline);
            pass.draw(0..3, 0..1);
            if self.instance_count > 0 {
                pass.set_pipeline(&self.cell_pipeline);
                pass.set_vertex_buffer(0, self.instance_buf.slice(..));
                match self.clip {
                    Some((a, b, r)) if b <= self.instance_count => {
                        pass.draw(0..4, 0..a);
                        pass.set_scissor_rect(r[0], r[1], r[2], r[3]);
                        pass.draw(0..4, a..b);
                        pass.set_scissor_rect(0, 0, self.config.width, self.config.height);
                        pass.draw(0..4, b..self.instance_count);
                    }
                    _ => pass.draw(0..4, 0..self.instance_count),
                }
            }
        }
        self.queue.submit(Some(encoder.finish()));
        self.window.pre_present_notify();
        self.queue.present(frame);
        true
    }
}
