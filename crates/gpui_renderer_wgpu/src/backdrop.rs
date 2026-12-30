//! Blurs what is already in the frame behind an element (the menus of rustyfiles on Linux).
//! Self-contained: its own shader, pipelines and targets. A frame with a backdrop is drawn offscreen, then copied out.

use crate::wgpu_renderer::FrameQueries;
use gpui::Backdrop;
use wgpu::util::DeviceExt as _;

#[repr(C)]
#[derive(Clone, Copy, Default, bytemuck::Pod, bytemuck::Zeroable)]
struct Params {
    bounds: [f32; 4],
    clip: [f32; 4],
    radii: [f32; 4],
    viewport: [f32; 2],
    direction: [f32; 2],
    sigma: f32,
    opacity: f32,
    pad: [f32; 2],
}

/// The blur is run at a quarter of the frame's resolution.
const SCALE: f32 = 4.;

/// The widest blur, in device pixels. The shader takes a sample for every step of it,
/// so a huge one would stall the GPU.
const MAX_BLUR: f32 = 128.;

/// The offscreen textures, all made for one frame size.
struct Targets {
    size: (u32, u32),
    frame: wgpu::TextureView,
    half: wgpu::TextureView,
    quarter: wgpu::TextureView,
    scratch: wgpu::TextureView,
}

impl Targets {
    fn new(device: &wgpu::Device, format: wgpu::TextureFormat, size: (u32, u32)) -> Self {
        let target = |label: &str, width: u32, height: u32| {
            device
                .create_texture(&wgpu::TextureDescriptor {
                    label: Some(label),
                    size: wgpu::Extent3d {
                        width: width.max(1),
                        height: height.max(1),
                        depth_or_array_layers: 1,
                    },
                    mip_level_count: 1,
                    sample_count: 1,
                    dimension: wgpu::TextureDimension::D2,
                    format,
                    usage: wgpu::TextureUsages::RENDER_ATTACHMENT
                        | wgpu::TextureUsages::TEXTURE_BINDING,
                    view_formats: &[],
                    texture_binding_view_dimension: None,
                })
                .create_view(&Default::default())
        };
        Self {
            size,
            frame: target("backdrop_frame", size.0, size.1),
            half: target("backdrop_half", size.0 / 2, size.1 / 2),
            quarter: target("backdrop_quarter", size.0 / 4, size.1 / 4),
            scratch: target("backdrop_scratch", size.0 / 4, size.1 / 4),
        }
    }
}

pub(crate) struct Backdrops {
    format: wgpu::TextureFormat,
    layout: wgpu::BindGroupLayout,
    sampler: wgpu::Sampler,
    blit: wgpu::RenderPipeline,
    blur: wgpu::RenderPipeline,
    erase: wgpu::RenderPipeline,
    add: wgpu::RenderPipeline,
    targets: Targets,
}

impl Backdrops {
    pub(crate) fn new(
        device: &wgpu::Device,
        format: wgpu::TextureFormat,
        size: (u32, u32),
        depth: wgpu::TextureFormat,
    ) -> Self {
        let shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("backdrop_shader"),
            source: wgpu::ShaderSource::Wgsl(include_str!("backdrop.wgsl").into()),
        });
        let entry = |binding, ty| wgpu::BindGroupLayoutEntry {
            binding,
            visibility: wgpu::ShaderStages::VERTEX_FRAGMENT,
            ty,
            count: None,
        };
        let layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("backdrop_layout"),
            entries: &[
                entry(
                    0,
                    wgpu::BindingType::Buffer {
                        ty: wgpu::BufferBindingType::Uniform,
                        has_dynamic_offset: false,
                        min_binding_size: None,
                    },
                ),
                entry(
                    1,
                    wgpu::BindingType::Texture {
                        sample_type: wgpu::TextureSampleType::Float { filterable: true },
                        view_dimension: wgpu::TextureViewDimension::D2,
                        multisampled: false,
                    },
                ),
                entry(
                    2,
                    wgpu::BindingType::Sampler(wgpu::SamplerBindingType::Filtering),
                ),
            ],
        });
        let pipeline_layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("backdrop_pipeline_layout"),
            bind_group_layouts: &[Some(&layout)],
            immediate_size: 0,
        });
        // `erase` and `add` are drawn inside the main pass, which has a depth attachment.
        let pipeline = |fs: &str, blend: Option<wgpu::BlendState>, in_main_pass: bool| {
            device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
                label: Some(fs),
                layout: Some(&pipeline_layout),
                vertex: wgpu::VertexState {
                    module: &shader,
                    entry_point: Some("vs_full"),
                    buffers: &[],
                    compilation_options: Default::default(),
                },
                fragment: Some(wgpu::FragmentState {
                    module: &shader,
                    entry_point: Some(fs),
                    targets: &[Some(wgpu::ColorTargetState {
                        format,
                        blend,
                        write_mask: wgpu::ColorWrites::ALL,
                    })],
                    compilation_options: Default::default(),
                }),
                primitive: wgpu::PrimitiveState {
                    topology: wgpu::PrimitiveTopology::TriangleStrip,
                    ..Default::default()
                },
                depth_stencil: in_main_pass.then(|| wgpu::DepthStencilState {
                    format: depth,
                    depth_write_enabled: Some(false),
                    depth_compare: Some(wgpu::CompareFunction::Always),
                    stencil: Default::default(),
                    bias: Default::default(),
                }),
                multisample: Default::default(),
                multiview_mask: None,
                cache: None,
            })
        };
        let blend = |src_factor, dst_factor| {
            let part = wgpu::BlendComponent {
                src_factor,
                dst_factor,
                operation: wgpu::BlendOperation::Add,
            };
            Some(wgpu::BlendState {
                color: part,
                alpha: part,
            })
        };
        Self {
            format,
            targets: Targets::new(device, format, size),
            blit: pipeline("fs_blit", None, false),
            blur: pipeline("fs_blur", None, false),
            erase: pipeline(
                "fs_erase",
                blend(wgpu::BlendFactor::Zero, wgpu::BlendFactor::OneMinusSrcAlpha),
                true,
            ),
            add: pipeline(
                "fs_add",
                blend(wgpu::BlendFactor::One, wgpu::BlendFactor::One),
                true,
            ),
            sampler: device.create_sampler(&wgpu::SamplerDescriptor {
                mag_filter: wgpu::FilterMode::Linear,
                min_filter: wgpu::FilterMode::Linear,
                ..Default::default()
            }),
            layout,
        }
    }

    pub(crate) fn format(&self) -> wgpu::TextureFormat {
        self.format
    }

    /// What the main pass draws into.
    pub(crate) fn frame(&self) -> &wgpu::TextureView {
        &self.targets.frame
    }

    /// Remakes the textures when the frame size changes. The pipelines stay.
    pub(crate) fn resize(&mut self, device: &wgpu::Device, size: (u32, u32)) {
        if self.targets.size != size {
            self.targets = Targets::new(device, self.format, size);
        }
    }

    fn bind(
        &self,
        device: &wgpu::Device,
        source: &wgpu::TextureView,
        params: Params,
    ) -> wgpu::BindGroup {
        let buffer = device.create_buffer_init(&wgpu::util::BufferInitDescriptor {
            label: Some("backdrop_params"),
            contents: bytemuck::bytes_of(&params),
            usage: wgpu::BufferUsages::UNIFORM,
        });
        device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("backdrop_bind_group"),
            layout: &self.layout,
            entries: &[
                wgpu::BindGroupEntry {
                    binding: 0,
                    resource: buffer.as_entire_binding(),
                },
                wgpu::BindGroupEntry {
                    binding: 1,
                    resource: wgpu::BindingResource::TextureView(source),
                },
                wgpu::BindGroupEntry {
                    binding: 2,
                    resource: wgpu::BindingResource::Sampler(&self.sampler),
                },
            ],
        })
    }

    fn full_pass(
        &self,
        device: &wgpu::Device,
        encoder: &mut wgpu::CommandEncoder,
        pipeline: &wgpu::RenderPipeline,
        source: &wgpu::TextureView,
        target: &wgpu::TextureView,
        params: Params,
        queries: &mut Option<&mut (dyn FrameQueries + 'static)>,
    ) {
        let bind = self.bind(device, source, params);
        let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
            label: Some("backdrop_pass"),
            color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                view: target,
                resolve_target: None,
                ops: wgpu::Operations {
                    load: wgpu::LoadOp::Clear(wgpu::Color::TRANSPARENT),
                    store: wgpu::StoreOp::Store,
                },
                depth_slice: None,
            })],
            depth_stencil_attachment: None,
            timestamp_writes: queries
                .as_deref_mut()
                .and_then(|queries| queries.timestamp_writes()),
            ..Default::default()
        });
        if let Some(queries) = queries.as_deref_mut() {
            queries.pass_began(&mut pass);
        }
        pass.set_pipeline(pipeline);
        pass.set_bind_group(0, &bind, &[]);
        pass.draw(0..4, 0..1);
        if let Some(queries) = queries.as_deref_mut() {
            queries.pass_ending(&mut pass);
        }
    }

    /// Blurs the frame as it is now into `quarter`. Call between two halves of the main pass.
    pub(crate) fn blur_frame(
        &self,
        device: &wgpu::Device,
        encoder: &mut wgpu::CommandEncoder,
        blur: f32,
        queries: &mut Option<&mut (dyn FrameQueries + 'static)>,
    ) {
        let targets = &self.targets;
        let plain = Params::default();
        // a blur that is not a number counts as none
        let sigma = if blur.is_nan() {
            0.
        } else {
            blur.clamp(0., MAX_BLUR) / SCALE
        };
        let along = |x, y| Params {
            direction: [x, y],
            sigma,
            ..plain
        };
        for (pipeline, source, target, params) in [
            (&self.blit, &targets.frame, &targets.half, plain),
            (&self.blit, &targets.half, &targets.quarter, plain),
            (
                &self.blur,
                &targets.quarter,
                &targets.scratch,
                along(1., 0.),
            ),
            (
                &self.blur,
                &targets.scratch,
                &targets.quarter,
                along(0., 1.),
            ),
        ] {
            self.full_pass(device, encoder, pipeline, source, target, params, queries);
        }
    }

    /// Lays the blur under one element. The caller restores its own bind group 0 afterwards.
    pub(crate) fn draw(
        &self,
        device: &wgpu::Device,
        pass: &mut wgpu::RenderPass<'_>,
        b: &Backdrop,
    ) {
        let rect = |r: &gpui::Bounds<gpui::ScaledPixels>| {
            [r.origin.x.0, r.origin.y.0, r.size.width.0, r.size.height.0]
        };
        let params = Params {
            bounds: rect(&b.bounds),
            clip: rect(&b.content_mask.bounds),
            radii: [
                b.corner_radii.top_left.0,
                b.corner_radii.top_right.0,
                b.corner_radii.bottom_right.0,
                b.corner_radii.bottom_left.0,
            ],
            viewport: [self.targets.size.0 as f32, self.targets.size.1 as f32],
            opacity: b.opacity,
            ..Params::default()
        };
        let bind = self.bind(device, &self.targets.quarter, params);
        pass.set_bind_group(0, &bind, &[]);
        pass.set_pipeline(&self.erase);
        pass.draw(0..4, 0..1);
        pass.set_pipeline(&self.add);
        pass.draw(0..4, 0..1);
    }

    /// Copies the finished offscreen frame to the surface.
    pub(crate) fn present(
        &self,
        device: &wgpu::Device,
        encoder: &mut wgpu::CommandEncoder,
        target: &wgpu::TextureView,
        queries: &mut Option<&mut (dyn FrameQueries + 'static)>,
    ) {
        self.full_pass(
            device,
            encoder,
            &self.blit,
            &self.targets.frame,
            target,
            Params::default(),
            queries,
        );
    }
}
