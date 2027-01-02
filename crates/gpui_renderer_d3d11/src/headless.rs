use std::rc::Rc;

use anyhow::{Context, Result};
use gpui::{DevicePixels, PlatformAtlas, Scene, Size};
use windows::Win32::Graphics::Direct3D11::D3D11_REQ_TEXTURE2D_U_OR_V_DIMENSION;

use crate::FontRenderingParams;
use crate::directx_devices::DirectXDevices;
use crate::directx_renderer::D3D11Renderer;

/// Headless frames start from opaque black, like the Metal and wgpu headless renderers.
const CLEAR_COLOR: [f32; 4] = [0.0, 0.0, 0.0, 1.0];

/// Renders scenes into an offscreen Direct3D 11 texture, with the same pipelines
/// that draw GPUI windows on Windows.
pub struct D3D11HeadlessRenderer {
    renderer: D3D11Renderer,
    #[cfg(feature = "bench-support")]
    gpu_frame_profiler: profiler::GpuFrameProfiler,
}

impl D3D11HeadlessRenderer {
    /// Creates a renderer on the first adapter that supports GPUI's feature level.
    /// Machines without a GPU get the WARP software adapter.
    pub fn new() -> Result<Self> {
        let devices = DirectXDevices::new().context("Creating DirectX devices")?;
        Self::with_devices(&devices)
    }

    fn with_devices(devices: &DirectXDevices) -> Result<Self> {
        let renderer = D3D11Renderer::new_offscreen(devices, headless_font_rendering_params())
            .context("Creating headless DirectX renderer")?;
        Ok(Self {
            #[cfg(feature = "bench-support")]
            gpu_frame_profiler: profiler::GpuFrameProfiler::new(renderer.device_context().clone()),
            renderer,
        })
    }

    fn render(&mut self, scene: &Scene, size: Size<DevicePixels>) -> Result<()> {
        anyhow::ensure!(
            size.width.0 > 0
                && size.height.0 > 0
                && size.width.0 as u32 <= D3D11_REQ_TEXTURE2D_U_OR_V_DIMENSION
                && size.height.0 as u32 <= D3D11_REQ_TEXTURE2D_U_OR_V_DIMENSION,
            "invalid headless render target size: {size:?}"
        );
        self.renderer.try_resize(size)?;
        self.renderer.render(scene, CLEAR_COLOR)?;
        self.renderer.check_device()
    }

    #[cfg(test)]
    fn render_target(&self) -> Option<windows::Win32::Graphics::Direct3D11::ID3D11Texture2D> {
        self.renderer.render_target()
    }
}

/// Fixed text rendering parameters, so output doesn't depend on the machine's
/// ClearType settings. These match the wgpu renderer's defaults.
fn headless_font_rendering_params() -> FontRenderingParams {
    FontRenderingParams {
        gamma_ratios: gpui::get_gamma_correction_ratios(1.8),
        grayscale_enhanced_contrast: 1.0,
        subpixel_enhanced_contrast: 0.5,
        is_bgr: false,
    }
}

impl gpui::PlatformHeadlessRenderer for D3D11HeadlessRenderer {
    fn render_scene_to_image(
        &mut self,
        scene: &Scene,
        size: Size<DevicePixels>,
    ) -> Result<gpui::BgraImage> {
        self.render(scene, size)?;
        self.renderer
            .read_render_target(gpui::WindowBackgroundAppearance::Opaque)
    }

    fn render_scene(&mut self, scene: &Scene, size: Size<DevicePixels>) -> Result<()> {
        #[cfg(feature = "bench-support")]
        let frame = self.gpu_frame_profiler.begin_frame()?;
        self.render(scene, size)?;
        #[cfg(feature = "bench-support")]
        self.gpu_frame_profiler.end_frame(frame)?;
        // Submit the frame without waiting for it, like presenting a window would.
        self.renderer.flush();
        Ok(())
    }

    fn sprite_atlas(&self) -> Rc<dyn PlatformAtlas> {
        self.renderer.sprite_atlas()
    }

    #[cfg(feature = "bench-support")]
    fn take_gpu_stats(&mut self) -> Result<gpui::GpuStats> {
        let stats = self.gpu_frame_profiler.take_stats()?;
        self.renderer.check_device()?;
        Ok(stats)
    }
}

#[cfg(feature = "bench-support")]
mod profiler {
    use std::collections::VecDeque;
    use std::time::{Duration, Instant};

    use anyhow::{Context, Result};
    use windows::Win32::Foundation::S_OK;
    use windows::Win32::Graphics::Direct3D11::{
        D3D11_ASYNC_GETDATA_DONOTFLUSH, D3D11_QUERY_DATA_PIPELINE_STATISTICS,
        D3D11_QUERY_DATA_TIMESTAMP_DISJOINT, D3D11_QUERY_DESC, D3D11_QUERY_PIPELINE_STATISTICS,
        D3D11_QUERY_TIMESTAMP, D3D11_QUERY_TIMESTAMP_DISJOINT, ID3D11Asynchronous,
        ID3D11DeviceContext, ID3D11Query,
    };
    use windows::core::Interface;

    /// How long `take_stats` waits for the GPU to finish the pending frames.
    const READ_TIMEOUT: Duration = Duration::from_secs(30);

    /// The queries recorded around one frame.
    pub(super) struct FrameQueries {
        /// Makes the timestamps comparable and reports their frequency.
        disjoint: ID3D11Query,
        start: ID3D11Query,
        end: ID3D11Query,
        statistics: ID3D11Query,
    }

    /// One frame's results.
    struct FrameStats {
        frame_time: Option<Duration>,
        vertex_shader_invocations: u64,
        fragment_shader_invocations: u64,
    }

    /// Measures frames submitted by `render_scene` with GPU queries: a start and
    /// end timestamp and the pipeline statistics of each frame.
    ///
    /// Rendering never waits on the GPU. Finished frames are read as later frames
    /// are submitted, and the rest are waited for when stats are taken.
    pub(super) struct GpuFrameProfiler {
        device_context: ID3D11DeviceContext,
        /// Frames whose queries haven't been read yet, in submission order.
        pending: VecDeque<FrameQueries>,
        /// Read queries, reused by later frames.
        free: Vec<FrameQueries>,
        stats: gpui::GpuStats,
    }

    impl GpuFrameProfiler {
        pub(super) fn new(device_context: ID3D11DeviceContext) -> Self {
            Self {
                device_context,
                pending: VecDeque::new(),
                free: Vec::new(),
                stats: gpui::GpuStats::default(),
            }
        }

        pub(super) fn begin_frame(&mut self) -> Result<FrameQueries> {
            let frame = match self.free.pop() {
                Some(frame) => frame,
                None => self.create_frame_queries()?,
            };
            // SAFETY: the queries were created on this context's device, and every
            // `Begin` is paired with an `End` in `end_frame`.
            unsafe {
                self.device_context.Begin(&frame.disjoint);
                self.device_context.End(&frame.start);
                self.device_context.Begin(&frame.statistics);
            }
            Ok(frame)
        }

        pub(super) fn end_frame(&mut self, frame: FrameQueries) -> Result<()> {
            // SAFETY: `begin_frame` began these queries on this context.
            unsafe {
                self.device_context.End(&frame.statistics);
                self.device_context.End(&frame.end);
                self.device_context.End(&frame.disjoint);
            }
            self.pending.push_back(frame);
            // Read what has finished so a long measurement doesn't keep every
            // frame's queries alive.
            while let Some(frame) = self.pending.front() {
                let Some(stats) = self.read_frame(frame, false)? else {
                    break;
                };
                self.record(stats);
            }
            Ok(())
        }

        pub(super) fn take_stats(&mut self) -> Result<gpui::GpuStats> {
            let deadline = Instant::now() + READ_TIMEOUT;
            while let Some(frame) = self.pending.front() {
                // The first wait flushes the context, so the GPU has every frame.
                let stats = loop {
                    if let Some(stats) = self.read_frame(frame, true)? {
                        break stats;
                    }
                    anyhow::ensure!(
                        Instant::now() < deadline,
                        "timed out waiting for GPU frame queries"
                    );
                    std::thread::yield_now();
                };
                self.record(stats);
            }
            Ok(std::mem::take(&mut self.stats))
        }

        fn create_frame_queries(&self) -> Result<FrameQueries> {
            // SAFETY: every device context belongs to a device.
            let device = unsafe { self.device_context.GetDevice() }?;
            let create = |query| -> Result<ID3D11Query> {
                let desc = D3D11_QUERY_DESC {
                    Query: query,
                    MiscFlags: 0,
                };
                let mut query = None;
                // SAFETY: `desc` is a valid query description, and `CreateQuery`
                // writes the new query to `query`.
                unsafe { device.CreateQuery(&desc, Some(&mut query))? };
                query.context("creating GPU frame query")
            };
            Ok(FrameQueries {
                disjoint: create(D3D11_QUERY_TIMESTAMP_DISJOINT)?,
                start: create(D3D11_QUERY_TIMESTAMP)?,
                end: create(D3D11_QUERY_TIMESTAMP)?,
                statistics: create(D3D11_QUERY_PIPELINE_STATISTICS)?,
            })
        }

        /// Adds the oldest pending frame's stats and recycles its queries.
        fn record(&mut self, stats: FrameStats) {
            if let Some(frame_time) = stats.frame_time {
                self.stats.frame_times.push(frame_time);
            }
            self.stats
                .vertex_shader_invocations
                .push(stats.vertex_shader_invocations);
            self.stats
                .fragment_shader_invocations
                .push(stats.fragment_shader_invocations);
            let frame = self.pending.pop_front().unwrap();
            self.free.push(frame);
        }

        /// Returns a frame's stats, or `None` if the GPU hasn't finished the frame
        /// yet. `flush` submits pending work to the GPU so that a frame being
        /// waited on can finish.
        fn read_frame(&self, frame: &FrameQueries, flush: bool) -> Result<Option<FrameStats>> {
            // The disjoint query ends last, so once it's ready the others are too.
            let Some(disjoint) =
                self.query_data::<D3D11_QUERY_DATA_TIMESTAMP_DISJOINT>(&frame.disjoint, flush)?
            else {
                return Ok(None);
            };
            let start = self.query_data::<u64>(&frame.start, flush)?;
            let end = self.query_data::<u64>(&frame.end, flush)?;
            let statistics =
                self.query_data::<D3D11_QUERY_DATA_PIPELINE_STATISTICS>(&frame.statistics, flush)?;
            let (Some(start), Some(end), Some(statistics)) = (start, end, statistics) else {
                return Ok(None);
            };

            // A disjoint frame's timestamps aren't comparable, for example because
            // the GPU clock changed, so only its invocation counts are kept.
            let frame_time = (!disjoint.Disjoint.as_bool()
                && disjoint.Frequency > 0
                && end >= start)
                .then(|| Duration::from_secs_f64((end - start) as f64 / disjoint.Frequency as f64));
            Ok(Some(FrameStats {
                frame_time,
                vertex_shader_invocations: statistics.VSInvocations,
                fragment_shader_invocations: statistics.PSInvocations,
            }))
        }

        /// Returns a query's result, or `None` while the GPU is still working on it.
        fn query_data<T: Default>(&self, query: &ID3D11Query, flush: bool) -> Result<Option<T>> {
            let mut data = T::default();
            let flags = if flush {
                0
            } else {
                D3D11_ASYNC_GETDATA_DONOTFLUSH.0 as u32
            };
            let query: ID3D11Asynchronous = query.cast()?;
            // SAFETY: `data` is a `T`, the result type of this query, and lives
            // for the whole call. The wrapper in `windows` maps `S_FALSE` (not
            // ready yet) to `Ok`, so this calls through the vtable to see it.
            let result = unsafe {
                (Interface::vtable(&self.device_context).GetData)(
                    Interface::as_raw(&self.device_context),
                    query.as_raw(),
                    (&raw mut data).cast(),
                    std::mem::size_of::<T>() as u32,
                    flags,
                )
            };
            result.ok().context("reading GPU frame query")?;
            Ok((result == S_OK).then_some(data))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui::PlatformHeadlessRenderer;
    use windows::Win32::Graphics::Dxgi::{CreateDXGIFactory1, IDXGIFactory1};
    use windows::core::{GUID, IUnknown, Interface};

    fn device_size(width: i32, height: i32) -> Size<DevicePixels> {
        Size {
            width: DevicePixels(width),
            height: DevicePixels(height),
        }
    }

    fn solid_quad(x: f32, y: f32, width: f32, height: f32, color: gpui::Hsla) -> gpui::Quad {
        use gpui::{BorderStyle, Bounds, ContentMask, Corners, Edges, Point, Quad};

        let bounds = Bounds {
            origin: Point {
                x: x.into(),
                y: y.into(),
            },
            size: Size {
                width: width.into(),
                height: height.into(),
            },
        };
        Quad {
            order: 0,
            border_style: BorderStyle::Solid,
            bounds,
            content_mask: ContentMask { bounds },
            background: color.into(),
            border_color: color,
            corner_radii: Corners::default(),
            border_widths: Edges::default(),
        }
    }

    /// A picture of `count` random shapes, some of them see-through, on a full background.
    fn random_shapes(random: &mut impl FnMut(u32) -> f32, count: usize) -> Vec<gpui::Primitive> {
        let mut shapes = vec![solid_quad(0., 0., 160., 120., gpui::white()).into()];
        shapes.extend((0..count).map(|_| random_shape(random)));
        shapes
    }

    fn random_shape(random: &mut impl FnMut(u32) -> f32) -> gpui::Primitive {
        use gpui::{Corners, Edges, Shadow, Underline};

        let color = gpui::hsla(random(100) / 100., 0.8, 0.5, 0.3 + random(8) / 10.);
        let (x, y) = (
            random(150) - 10. + random(4) / 4.,
            random(110) - 10. + random(4) / 4.,
        );
        let mut quad = solid_quad(x, y, 4. + random(50), 4. + random(40), color);
        quad.content_mask = gpui::ContentMask {
            bounds: solid_quad(random(40), random(30), 100., 80., color).bounds,
        };
        match random(5) as u32 {
            0 => Underline {
                order: 0,
                wave_thickness: 2f32.into(),
                bounds: gpui::Bounds {
                    size: Size {
                        width: quad.bounds.size.width,
                        height: 6f32.into(),
                    },
                    ..quad.bounds
                },
                content_mask: quad.content_mask,
                color,
                thickness: 2f32.into(),
                wavy: (random(2) > 0.).into(),
            }
            .into(),
            1 => {
                let blur = 1. + random(6);
                Shadow {
                    order: 0,
                    blur_radius: blur.into(),
                    bounds: quad.bounds.dilate((blur * 3.).into()),
                    corner_radii: Corners::all(3f32.into()),
                    content_mask: quad.content_mask,
                    color,
                    shape_bounds: quad.bounds,
                    shape_corner_radii: Corners::all(3f32.into()),
                    inset: false.into(),
                    pad: 0,
                }
                .into()
            }
            kind => {
                quad.corner_radii = Corners::all((kind as f32 * 2. - 4.).into());
                quad.border_widths = Edges::all((random(3)).into());
                quad.border_color = gpui::black();
                quad.into()
            }
        }
    }

    /// Hundreds of small changes to a picture, each drawn into a buffer that is three frames old, as a
    /// window's are: every frame has to be the one that drawing everything gives, pixel for pixel.
    #[test]
    fn drawing_only_what_changed_gives_the_same_frames() -> Result<()> {
        let devices = DirectXDevices::create(true)?;
        let size = device_size(160, 120);
        let mut whole = D3D11Renderer::new_offscreen(&devices, headless_font_rendering_params())?;
        let mut partial = D3D11Renderer::new_offscreen(&devices, headless_font_rendering_params())?;
        whole.try_resize(size)?;
        partial.try_resize(size)?;
        let target = partial.render_target().expect("a target");
        let mut description = windows::Win32::Graphics::Direct3D11::D3D11_TEXTURE2D_DESC::default();
        // SAFETY: the textures are of the devices above and of one size and format.
        let buffers = unsafe {
            target.GetDesc(&mut description);
            (0..3)
                .map(|_| {
                    let mut buffer = None;
                    devices
                        .device
                        .CreateTexture2D(&description, None, Some(&mut buffer))?;
                    buffer.context("no texture")
                })
                .collect::<Result<Vec<_>>>()?
        };

        let mut seed = 0x2545_f491_4f6c_dd1du64;
        let mut random = move |below: u32| {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            ((seed >> 20) % u64::from(below)) as f32
        };
        let mut shapes = random_shapes(&mut random, 14);
        let (mut drawn, frames) = (0, 400);
        for frame in 0..frames {
            match random(6) as u32 {
                0 if shapes.len() > 2 => {
                    shapes.remove(1 + random(shapes.len() as u32 - 1) as usize);
                }
                1 => shapes.push(random_shape(&mut random)),
                2 | 3 => {
                    let at = 1 + random(shapes.len() as u32 - 1) as usize;
                    shapes[at] = random_shape(&mut random);
                }
                4 if frame % 50 == 0 => shapes = random_shapes(&mut random, 14),
                // (the same picture again)
                _ => {}
            }
            let mut scene = Scene::default();
            for shape in &shapes {
                scene.insert_primitive(shape.clone());
            }
            scene.finish();
            let clear = if frame < 300 {
                CLEAR_COLOR
            } else {
                [0.2, 0.1, 0., 1.]
            };

            let buffer = &buffers[frame % 3];
            // SAFETY: as above.
            unsafe { devices.device_context.CopyResource(&target, buffer) };
            drawn += partial.render_as_next_buffer(&scene, clear)?;
            unsafe { devices.device_context.CopyResource(buffer, &target) };
            whole.render(&scene, clear)?;

            let background = gpui::WindowBackgroundAppearance::Opaque;
            let (got, wanted) = (
                partial.read_render_target(background)?,
                whole.read_render_target(background)?,
            );
            let wrong = got
                .pixels()
                .iter()
                .zip(wanted.pixels())
                .filter(|(a, b)| a != b)
                .count();
            assert_eq!(wrong, 0, "frame {frame}: {wrong} pixels differ");
        }
        let all = frames as u32 * 160 * 120;
        assert!(
            drawn < all / 2,
            "{drawn} of {all} pixels were drawn: little was saved"
        );
        Ok(())
    }

    /// Draws the frames of a window: whole ones, or, with `buffers`, only what each one changes, into
    /// a buffer that is three frames old.
    struct WindowFrames {
        renderer: D3D11Renderer,
        context: windows::Win32::Graphics::Direct3D11::ID3D11DeviceContext,
        buffers: Vec<windows::Win32::Graphics::Direct3D11::ID3D11Texture2D>,
        frame: usize,
        drawn: Rc<std::cell::Cell<u64>>,
    }

    impl WindowFrames {
        fn new(
            size: Size<DevicePixels>,
            partial: bool,
            drawn: Rc<std::cell::Cell<u64>>,
        ) -> Result<Self> {
            let devices = DirectXDevices::create(true)?;
            let mut renderer =
                D3D11Renderer::new_offscreen(&devices, headless_font_rendering_params())?;
            renderer.try_resize(size)?;
            let target = renderer.render_target().context("no target")?;
            let mut description =
                windows::Win32::Graphics::Direct3D11::D3D11_TEXTURE2D_DESC::default();
            // SAFETY: the description is the target's own, of the same device.
            let buffers = unsafe {
                target.GetDesc(&mut description);
                (0..if partial { 3 } else { 0 })
                    .map(|_| {
                        let mut buffer = None;
                        devices
                            .device
                            .CreateTexture2D(&description, None, Some(&mut buffer))?;
                        buffer.context("no texture")
                    })
                    .collect::<Result<Vec<_>>>()?
            };
            Ok(Self {
                renderer,
                context: devices.device_context.clone(),
                buffers,
                frame: 0,
                drawn,
            })
        }
    }

    impl PlatformHeadlessRenderer for WindowFrames {
        fn render_scene_to_image(
            &mut self,
            scene: &Scene,
            _: Size<DevicePixels>,
        ) -> Result<gpui::BgraImage> {
            if self.buffers.is_empty() {
                self.renderer.render(scene, CLEAR_COLOR)?;
            } else {
                let target = self.renderer.render_target().context("no target")?;
                let buffer = &self.buffers[self.frame % 3];
                // SAFETY: the textures are of one device, size and format.
                unsafe { self.context.CopyResource(&target, buffer) };
                let drawn = self.renderer.render_as_next_buffer(scene, CLEAR_COLOR)?;
                unsafe { self.context.CopyResource(buffer, &target) };
                self.drawn.set(self.drawn.get() + u64::from(drawn));
            }
            self.frame += 1;
            self.renderer
                .read_render_target(gpui::WindowBackgroundAppearance::Opaque)
        }

        // (a frame counts once, when its picture is taken)
        fn render_scene(&mut self, _: &Scene, _: Size<DevicePixels>) -> Result<()> {
            Ok(())
        }

        fn sprite_atlas(&self) -> Rc<dyn PlatformAtlas> {
            self.renderer.sprite_atlas()
        }
    }

    /// Paints one thing of every kind but text, which needs a font, around the middle of the window.
    fn paint_some_of_everything(
        window: &mut gpui::Window,
        cx: &gpui::App,
        image: &std::sync::Arc<gpui::RenderImage>,
    ) {
        use gpui::{Bounds, ContentMask, Corners, point, px, size};

        let at = |x: f32, y: f32, width: f32, height: f32| {
            Bounds::new(point(px(x), px(y)), size(px(width), px(height)))
        };
        let shadow = |inset| gpui::BoxShadow {
            color: gpui::black(),
            offset: point(px(1.), px(2.)),
            blur_radius: px(4.),
            spread_radius: px(0.),
            inset,
        };
        let (card, round) = (at(50.3, 40.6, 60., 40.), Corners::all(px(7.)));
        window.paint_drop_shadows(card, round, &[shadow(false)]);
        window.paint_quad(
            gpui::fill(card, gpui::blue())
                .corner_radii(round)
                .border_widths(px(1.))
                .border_color(gpui::red()),
        );
        window.paint_inset_shadows(card, round, &[shadow(true)]);
        window.with_content_mask(
            Some(ContentMask {
                bounds: at(54., 44., 20., 14.),
            }),
            |window| window.paint_quad(gpui::fill(at(50., 40., 40., 40.), gpui::green())),
        );
        for (y, wavy) in [(62., false), (66., true)] {
            window.paint_underline(
                point(px(54.), px(y)),
                px(30.),
                &gpui::UnderlineStyle {
                    thickness: px(1.),
                    color: Some(gpui::white()),
                    wavy,
                },
            );
        }
        for mut path in [
            gpui::PathBuilder::fill(),
            gpui::PathBuilder::stroke(px(1.5)),
        ] {
            path.move_to(point(px(78.), px(70.)));
            path.curve_to(point(px(116.), px(64.)), point(px(96.), px(20.)));
            path.line_to(point(px(90.), px(88.)));
            path.close();
            window.paint_path(path.build().unwrap(), gpui::hsla(0.15, 0.9, 0.5, 0.6));
        }
        let picture = at(76., 46., 12., 12.);
        window
            .paint_image(
                picture,
                picture,
                Corners::all(px(3.)),
                image.clone(),
                0,
                false,
            )
            .unwrap();
        let svg = br#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 8 8"><path d="M0 0h8L4 8z"/></svg>"#;
        let center = point(px(98.), px(50.)).scale(window.scale_factor());
        let turned = gpui::TransformationMatrix::unit()
            .translate(center)
            .rotate(gpui::radians(0.6))
            .translate(point(-center.x, -center.y));
        for (x, transformation) in [(58., gpui::TransformationMatrix::unit()), (92., turned)] {
            window
                .paint_svg(
                    at(x, 44., 12., 12.),
                    "triangle".into(),
                    Some(svg),
                    transformation,
                    gpui::white(),
                    cx,
                )
                .unwrap();
        }
    }

    type Transform = std::cell::Cell<Option<gpui::PaintTransform>>;

    struct Zoomed(Rc<Transform>, std::sync::Arc<gpui::RenderImage>);

    impl gpui::Render for Zoomed {
        fn render(
            &mut self,
            _: &mut gpui::Window,
            _: &mut gpui::Context<Self>,
        ) -> impl gpui::IntoElement {
            use gpui::Styled as _;

            let (transform, image) = (self.0.get(), self.1.clone());
            gpui::canvas(
                |_, _, _| {},
                move |bounds, _, window, cx| {
                    window.paint_quad(gpui::fill(bounds, gpui::white()));
                    if let Some(transform) = transform {
                        let paint = |window: &mut gpui::Window| {
                            paint_some_of_everything(window, cx, &image)
                        };
                        let region = window.capture_paint(paint).1;
                        assert!(window.paint_snapshot(&region, transform));
                    }
                },
            )
            .size_full()
        }
    }

    /// The pictures of a window whose region goes through `steps`, and how many pixels were drawn.
    fn frames_of(
        steps: &[Option<gpui::PaintTransform>],
        partial: bool,
    ) -> Result<(Vec<gpui::BgraImage>, u64)> {
        use gpui::{AppContext as _, px};

        let drawn = Rc::new(std::cell::Cell::new(0));
        // (a test window has two device pixels to one)
        let mut cx = gpui::TestAppContext::builder()
            .with_renderer_factory({
                let drawn = drawn.clone();
                move || {
                    let frames = WindowFrames::new(device_size(320, 240), partial, drawn.clone())?;
                    Ok(Some(Box::new(frames)))
                }
            })
            .build();
        let transform = Rc::new(Transform::new(None));
        let pixels = (0..8 * 8)
            .flat_map(|at| [at * 4, 255 - at * 4, 90, 255])
            .collect();
        let image = gpui::ImageFrame::from_bgra(8, 8, pixels, std::time::Duration::ZERO)?;
        let image = std::sync::Arc::new(gpui::RenderImage::from_frames([image]));
        let window = cx.open_headless_window(gpui::size(px(160.), px(120.)), {
            let transform = transform.clone();
            move |_, cx| cx.new(|_| Zoomed(transform, image))
        })?;
        let pictures = steps
            .iter()
            .map(|&step| {
                transform.set(step);
                cx.update_window(window.into(), |_, window, _| window.refresh())?;
                cx.capture_screenshot(window.into())
            })
            .collect::<Result<Vec<_>>>()?;
        cx.quit();
        cx.run_until_parked();
        Ok((pictures, drawn.get()))
    }

    /// A region that zooms, moves, fades, stays and goes ([`gpui::Window::paint_snapshot`]), in frames
    /// that draw only what they change: each has to be the one that drawing everything gives.
    #[test]
    fn a_transformed_region_is_the_same_when_only_what_changed_is_drawn() -> Result<()> {
        use gpui::{PaintTransform, point, px};

        let mut seed = 0x2545_f491_4f6c_dd1du64;
        let mut random = move |below: u32| {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            ((seed >> 20) % u64::from(below)) as f32
        };
        let middle = PaintTransform {
            origin: point(px(80.), px(60.)),
            ..Default::default()
        };
        // a zoom in and out, as a folder opens, then anything after anything
        let mut steps: Vec<_> = (0..40)
            .map(|step| {
                let scale = 0.35 + step as f32 * 0.04;
                let opacity = (step as f32 / 20.).min(1.);
                Some(PaintTransform {
                    scale,
                    opacity,
                    ..middle
                })
            })
            .collect();
        for _ in 0..120 {
            let last = *steps.last().unwrap();
            let mut next = last.unwrap_or(middle);
            steps.push(match random(7) as u32 {
                0 => None,
                1 => last,
                2 => {
                    next.opacity = random(11) / 10.;
                    Some(next)
                }
                3 => {
                    next.offset = point(px(random(120) - 60.), px(random(90) - 45.));
                    Some(next)
                }
                4 => {
                    next.scale = 1.;
                    Some(next)
                }
                _ => {
                    next.scale = 0.1 + random(250) / 100.;
                    next.origin = point(px(random(160)), px(random(120)));
                    Some(next)
                }
            });
        }

        let (wanted, _) = frames_of(&steps, false)?;
        let (got, drawn) = frames_of(&steps, true)?;
        for (frame, (got, wanted)) in got.iter().zip(&wanted).enumerate() {
            let wrong = got
                .pixels()
                .iter()
                .zip(wanted.pixels())
                .filter(|(a, b)| a != b)
                .count();
            assert_eq!(
                wrong, 0,
                "frame {frame}: {wrong} pixels differ, {:?}",
                steps[frame]
            );
        }
        let all = steps.len() as u64 * 320 * 240;
        assert!(drawn < all * 9 / 10, "{drawn} of {all} pixels were drawn");
        // (the region is there to see)
        assert_ne!(wanted[30].pixels(), wanted[39].pixels());
        Ok(())
    }

    #[test]
    fn a_scene_is_drawn_on_the_software_rasterizer() -> Result<()> {
        let devices = DirectXDevices::create(true)?;
        anyhow::ensure!(devices.software);
        let mut renderer = D3D11HeadlessRenderer::with_devices(&devices)?;

        let mut scene = Scene::default();
        scene.insert_primitive(solid_quad(0.0, 0.0, 16.0, 16.0, gpui::red()));
        scene.finish();
        let image = renderer.render_scene_to_image(&scene, device_size(16, 16))?;
        // BGRA: the quad is red, not the clear color.
        let pixel = image.pixels()[8 * 16 + 8];
        anyhow::ensure!(
            pixel[2] > 200 && pixel[1] < 50 && pixel[0] < 50,
            "pixel {pixel:?}"
        );
        Ok(())
    }

    #[test]
    fn renderer_restores_rasterizer_after_another_renderer_drops() -> Result<()> {
        let devices = DirectXDevices::new()?;
        let mut renderer =
            D3D11Renderer::new_offscreen(&devices, headless_font_rendering_params())?;
        let mut other = D3D11Renderer::new_offscreen(&devices, headless_font_rendering_params())?;
        let scene = Scene::default();
        renderer.render(&scene, CLEAR_COLOR)?;
        // SAFETY: both renderers share this live immediate context on the test thread.
        let rasterizer = || unsafe { devices.device_context.RSGetState() };
        let expected = rasterizer().expect("first frame should bind a rasterizer");

        other.render(&scene, CLEAR_COLOR)?;
        drop(other);
        assert!(rasterizer().is_err(), "expected the default rasterizer");

        renderer.render(&scene, CLEAR_COLOR)?;
        assert_eq!(
            rasterizer().expect("next frame should rebind the rasterizer"),
            expected
        );
        Ok(())
    }

    #[test]
    fn dropping_a_renderer_destroys_its_target_view_without_another_frame() -> Result<()> {
        const MARKER: GUID = GUID::from_u128(0x6d0f4b0e_39d5_4a53_9d0c_0b7f0f6a3920);

        let devices = DirectXDevices::new()?;
        let mut renderer =
            D3D11Renderer::new_offscreen(&devices, headless_font_rendering_params())?;
        renderer.render(&Scene::default(), CLEAR_COLOR)?;

        // The view holds a reference to its private data until D3D11 destroys it.
        // SAFETY: the call has no preconditions.
        let marker: IUnknown = unsafe { CreateDXGIFactory1::<IDXGIFactory1>() }?.cast()?;
        let reference_count = || {
            let reference = std::mem::ManuallyDrop::new(marker.clone());
            // SAFETY: this releases the reference that `clone` just added.
            unsafe { (Interface::vtable(&*reference).Release)(Interface::as_raw(&*reference)) }
        };
        let unmarked = reference_count();
        // SAFETY: the slice provides one output slot and the view retains the marker.
        unsafe {
            let mut targets = [None];
            devices
                .device_context
                .OMGetRenderTargets(Some(&mut targets), None);
            let [target] = targets;
            let target = target.expect("render should bind a target view");
            target.SetPrivateDataInterface(&MARKER, &marker)?;
        }
        assert!(reference_count() > unmarked);

        drop(renderer);
        assert_eq!(reference_count(), unmarked);
        Ok(())
    }

    #[test]
    fn headless_renderer_reuses_target_for_same_size() -> Result<()> {
        let mut renderer = D3D11HeadlessRenderer::new()?;

        renderer.render_scene(&Scene::default(), device_size(16, 16))?;
        let first = renderer.render_target();
        assert!(first.is_some());

        renderer.render_scene(&Scene::default(), device_size(16, 16))?;
        assert_eq!(renderer.render_target(), first);

        renderer.render_scene(&Scene::default(), device_size(16, 17))?;
        assert_ne!(renderer.render_target(), first);
        Ok(())
    }

    #[test]
    fn a_surface_past_the_direct3d_limit_stays_at_the_limit() -> Result<()> {
        let mut renderer = D3D11HeadlessRenderer::new()?;

        // (`render_scene` refuses such a size; a window's resize goes straight to `try_resize`)
        renderer.renderer.try_resize(device_size(20000, 16))?;
        let mut desc = windows::Win32::Graphics::Direct3D11::D3D11_TEXTURE2D_DESC::default();
        unsafe {
            renderer
                .render_target()
                .expect("a target")
                .GetDesc(&mut desc)
        };
        assert_eq!((desc.Width, desc.Height), (16384, 16));
        Ok(())
    }

    #[cfg(feature = "bench-support")]
    #[test]
    fn headless_renderer_measures_each_rendered_frame_on_the_gpu() -> Result<()> {
        let mut renderer = D3D11HeadlessRenderer::new()?;

        let mut quad_scene = Scene::default();
        quad_scene.insert_primitive(solid_quad(0.0, 0.0, 32.0, 32.0, gpui::red()));
        quad_scene.finish();

        let mut two_quad_scene = Scene::default();
        two_quad_scene.insert_primitive(solid_quad(0.0, 0.0, 32.0, 32.0, gpui::red()));
        two_quad_scene.insert_primitive(solid_quad(0.0, 0.0, 16.0, 16.0, gpui::blue()));
        two_quad_scene.finish();

        let frame_count = 9;
        for frame in 0..frame_count {
            let scene = if frame % 2 == 0 {
                &quad_scene
            } else {
                &two_quad_scene
            };
            renderer.render_scene(scene, device_size(32, 32))?;
        }
        // Readback frames aren't measured.
        renderer.render_scene_to_image(&quad_scene, device_size(32, 32))?;

        let stats = renderer.take_gpu_stats()?;
        // Frames whose timestamps were disjoint have no time.
        assert!(stats.frame_times.len() <= frame_count);
        assert_eq!(stats.vertex_shader_invocations.len(), frame_count);
        assert_eq!(stats.fragment_shader_invocations.len(), frame_count);
        // Invocations are deterministic, and drawing another quad runs more shaders.
        for (frame, invocations) in stats.vertex_shader_invocations.iter().enumerate() {
            assert_eq!(invocations, &stats.vertex_shader_invocations[frame % 2]);
        }
        if let [quad_frame, two_quad_frame, ..] = stats.vertex_shader_invocations.as_slice() {
            assert!(two_quad_frame > quad_frame && *quad_frame > 0);
        }

        let stats = renderer.take_gpu_stats()?;
        assert!(stats.frame_times.is_empty());
        assert!(stats.vertex_shader_invocations.is_empty());
        Ok(())
    }
}
