use std::{
    ops::Range,
    rc::Rc,
    slice,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU32, Ordering},
    },
    time::Duration,
};

use anyhow::{Context, Result};
use gpui::{
    AtlasTextureId, DevicePixels, GpuSpecs, MonochromeSprite, PaintSurface, PaintedPath, PathCurve,
    PathPaint, PathTile, PlatformAtlas, PolychromeSprite, PrimitiveBatch, Quad, Scene, SceneChange,
    SceneChanges, Shadow, Size, SubpixelSprite, Underline, WindowBackgroundAppearance, quad_depth,
    quad_depth_scale,
};
use gpui_util::ResultExt;
#[cfg(any(test, feature = "headless-renderer"))]
use windows::Win32::Graphics::Direct3D11::{
    D3D11_CPU_ACCESS_READ, D3D11_MAP_READ, D3D11_MAPPED_SUBRESOURCE, D3D11_USAGE_STAGING,
};
#[cfg(debug_assertions)]
use windows::Win32::Graphics::Direct3D11::{D3D11_RLDO_DETAIL, ID3D11Debug};
use windows::{
    Win32::{
        Foundation::{CloseHandle, HANDLE, HWND, RECT, S_OK, WAIT_OBJECT_0},
        Graphics::{
            Direct3D::{D3D_PRIMITIVE_TOPOLOGY, D3D_PRIMITIVE_TOPOLOGY_TRIANGLESTRIP},
            Direct3D11::{
                D3D11_BIND_CONSTANT_BUFFER, D3D11_BIND_DEPTH_STENCIL, D3D11_BIND_RENDER_TARGET,
                D3D11_BIND_SHADER_RESOURCE, D3D11_BLEND_DESC, D3D11_BLEND_INV_SRC_ALPHA,
                D3D11_BLEND_INV_SRC1_COLOR, D3D11_BLEND_ONE, D3D11_BLEND_OP_ADD,
                D3D11_BLEND_SRC_ALPHA, D3D11_BLEND_SRC1_COLOR, D3D11_BLEND_ZERO, D3D11_BUFFER_DESC,
                D3D11_CLEAR_DEPTH, D3D11_COLOR_WRITE_ENABLE_ALL, D3D11_COLOR_WRITE_ENABLE_ALPHA,
                D3D11_COMPARISON_ALWAYS, D3D11_COMPARISON_GREATER, D3D11_CPU_ACCESS_WRITE,
                D3D11_CULL_NONE, D3D11_DEFAULT_STENCIL_READ_MASK, D3D11_DEFAULT_STENCIL_WRITE_MASK,
                D3D11_DEPTH_STENCIL_DESC, D3D11_DEPTH_STENCILOP_DESC, D3D11_DEPTH_WRITE_MASK,
                D3D11_DEPTH_WRITE_MASK_ALL, D3D11_DEPTH_WRITE_MASK_ZERO,
                D3D11_FEATURE_D3D11_OPTIONS, D3D11_FEATURE_DATA_D3D11_OPTIONS, D3D11_FILL_SOLID,
                D3D11_FILTER_MIN_MAG_MIP_LINEAR, D3D11_FLOAT32_MAX, D3D11_MAP_WRITE_DISCARD,
                D3D11_RASTERIZER_DESC, D3D11_RESOURCE_MISC_BUFFER_STRUCTURED, D3D11_SAMPLER_DESC,
                D3D11_STENCIL_OP_KEEP, D3D11_TEXTURE_ADDRESS_CLAMP, D3D11_TEXTURE2D_DESC,
                D3D11_USAGE_DEFAULT, D3D11_USAGE_DYNAMIC, D3D11_VIEWPORT, ID3D11BlendState,
                ID3D11Buffer, ID3D11DepthStencilState, ID3D11DepthStencilView, ID3D11Device,
                ID3D11DeviceContext, ID3D11DeviceContext1, ID3D11PixelShader,
                ID3D11RasterizerState, ID3D11RenderTargetView, ID3D11SamplerState,
                ID3D11ShaderResourceView, ID3D11Texture2D, ID3D11VertexShader,
                ID3DUserDefinedAnnotation,
            },
            DirectComposition::{
                DCompositionCreateDevice, IDCompositionDevice, IDCompositionTarget,
                IDCompositionVisual,
            },
            Dxgi::{
                Common::{
                    DXGI_ALPHA_MODE_IGNORE, DXGI_ALPHA_MODE_PREMULTIPLIED, DXGI_FORMAT,
                    DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_FORMAT_D32_FLOAT, DXGI_SAMPLE_DESC,
                },
                DXGI_ADAPTER_FLAG_SOFTWARE, DXGI_PRESENT, DXGI_PRESENT_PARAMETERS,
                DXGI_SCALING_NONE, DXGI_SCALING_STRETCH, DXGI_SWAP_CHAIN_DESC1,
                DXGI_SWAP_CHAIN_FLAG, DXGI_SWAP_CHAIN_FLAG_FRAME_LATENCY_WAITABLE_OBJECT,
                DXGI_SWAP_EFFECT_FLIP_SEQUENTIAL, DXGI_USAGE_RENDER_TARGET_OUTPUT, IDXGIAdapter1,
                IDXGIDevice, IDXGIFactory6, IDXGISwapChain1, IDXGISwapChain2,
            },
        },
        System::Threading::WaitForSingleObject,
    },
    core::{HSTRING, Interface},
};

use crate::FontRenderingParams;
use crate::directx_atlas::DirectXAtlas;
use crate::directx_devices::{DirectXDevices, try_to_recover_from_device_lost};
use crate::directx_renderer::shader_resources::{ShaderModule, ShaderStage, shader_bytes};

const RENDER_TARGET_FORMAT: DXGI_FORMAT = DXGI_FORMAT_B8G8R8A8_UNORM;
const MAX_INSTANCE_BUFFER_SIZE: usize = 256 * 1024 * 1024;

/// Where a renderer's frames go.
#[derive(Clone, Copy)]
enum RenderTargetKind {
    /// A swap chain presented to a window, through DirectComposition unless
    /// `disable_direct_composition` is set.
    Window {
        hwnd: HWND,
        disable_direct_composition: bool,
    },
    /// A texture that is read back or discarded, never presented.
    #[cfg(any(test, feature = "headless-renderer"))]
    Offscreen,
}

impl RenderTargetKind {
    fn uses_direct_composition(&self) -> bool {
        matches!(
            self,
            RenderTargetKind::Window {
                disable_direct_composition: false,
                ..
            }
        )
    }
}

/// Renders GPUI scenes into a window using Direct3D 11.
pub struct D3D11Renderer {
    target: RenderTargetKind,
    atlas: Rc<DirectXAtlas>,
    resources: Option<DirectXResources>,
    globals: DirectXGlobalElements,
    pipelines: DirectXRenderPipelines,
    direct_composition: Option<DirectComposition>,
    font_rendering_params: FontRenderingParams,
    invalidate_devices: Arc<AtomicBool>,

    width: u32,
    height: u32,
    /// The window is being resized step by step, see [`Self::set_resizing`].
    resizing: bool,
    /// When the window last took another size.
    resized_at: std::time::Instant,

    /// Whether we want to skip drwaing due to device lost events.
    ///
    /// In that case we want to discard the first frame that we draw as we got reset in the middle of a frame
    /// meaning we lost all the allocated gpu textures and scene resources.
    skip_draws: bool,

    /// The window still shows the frames of the devices it left (a planned move to the card or to
    /// WARP, see `switch_devices`): its visual keeps the old swap chain as its content until the
    /// first frame of the new devices is complete, then takes the new one.
    commit_pending: bool,
    /// What the window's visual still shows during a move: the old swap chain, with the devices
    /// and the rest it needs, kept until the visual has the new one.
    retired: Option<(DirectXRendererDevices, DirectXResources)>,

    /// While WARP draws the first frames and the card's devices are still being made (the fast
    /// start), frames after the first are not drawn, see [`FrameHold`].
    hold: Option<FrameHold>,
    /// Frames drawn on the current devices, and the size of the last of them.
    frames_drawn: u32,
    drawn_size: (u32, u32),

    /// Declared last because dropping it flushes the context, which has to happen
    /// after the fields above release their resources (see `Drop for DirectXRendererDevices`).
    devices: Option<DirectXRendererDevices>,
}

/// What the fast start does about the frames between the first and the move to the card. WARP
/// draws on the CPU, on every core, and a program that is still loading draws a frame at every
/// vblank of its first tenth of a second; the card takes over before they would show, so they are
/// not drawn. The window is asked for frames meanwhile
/// (`is_holding_frames`) and draws what it missed in one forced frame when the hold is over.
struct FrameHold {
    until: std::time::Instant,
    /// A frame was left undrawn.
    skipped: bool,
}

/// Direct3D objects
pub(crate) struct DirectXRendererDevices {
    pub(crate) adapter: IDXGIAdapter1,
    pub(crate) dxgi_factory: IDXGIFactory6,
    pub(crate) device: ID3D11Device,
    pub(crate) device_context: ID3D11DeviceContext,
    device_context1: Option<ID3D11DeviceContext1>,
    /// A part of a target can be cleared (`ClearView`), which drawing only what changed needs.
    clears_parts: bool,
    annotation: Option<ID3DUserDefinedAnnotation>,
}

struct DirectXResources {
    // Direct3D rendering objects
    /// `None` for offscreen renderers, which draw into a plain texture.
    swap_chain: Option<IDXGISwapChain1>,
    /// Signalled when the swap chain can take a frame without queueing it behind another (see
    /// `FrameLatency`).
    frame_latency: Option<FrameLatency>,
    render_target: Option<ID3D11Texture2D>,
    render_target_view: Option<ID3D11RenderTargetView>,
    depth_stencil_texture: ID3D11Texture2D,
    depth_stencil_view: Option<ID3D11DepthStencilView>,

    // Cached viewport
    viewport: D3D11_VIEWPORT,
    /// The size of the buffers, see [`D3D11Renderer::set_resizing`].
    surface: (u32, u32),

    /// What the buffers above still hold of the frames before.
    partial: PartialRedraw,
}

/// Lets a frame draw only what it changes. The whole window was filled again for every blink of a
/// caret and every step of a selection box, which costs a card little, but WARP, and a weak card with
/// a large screen, most of their time (rustyfiles #4488).
///
/// The swap chain is flip-sequential: a buffer comes back with the frame it held, `BUFFER_COUNT`
/// frames old. Drawing everything that changed since then, and nothing else, makes it the new frame.
struct PartialRedraw {
    scene: SceneChanges,
    clear_color: [f32; 4],
    atlas_removals: u64,
    /// What each of the frames that the next buffer has missed changed.
    missed: [SceneChange; BUFFER_COUNT - 1],
}

impl PartialRedraw {
    fn new() -> Self {
        Self {
            scene: SceneChanges::default(),
            clear_color: [0.; 4],
            atlas_removals: 0,
            missed: [SceneChange::Everything; BUFFER_COUNT - 1],
        }
    }

    /// The buffers may hold anything now: the next frames are drawn whole.
    fn forget(&mut self) {
        self.scene.forget();
        self.missed = [SceneChange::Everything; BUFFER_COUNT - 1];
    }

    /// What `scene` changes of the frame before it, and what has to be drawn to bring the next buffer
    /// to it.
    fn plan(
        &mut self,
        scene: &Scene,
        clear_color: [f32; 4],
        atlas_removals: u64,
    ) -> (SceneChange, SceneChange) {
        if self.clear_color != clear_color || self.atlas_removals != atlas_removals {
            self.scene.forget();
            self.clear_color = clear_color;
            self.atlas_removals = atlas_removals;
        }
        let change = self.scene.note(scene);
        let draw = self
            .missed
            .iter()
            .fold(change, |all, &missed| both(all, missed));
        (change, draw)
    }

    /// The frame with this `change` is on its way to the screen and the next buffer is the current one.
    fn presented(&mut self, change: SceneChange) {
        self.missed.rotate_left(1);
        self.missed[BUFFER_COUNT - 2] = change;
    }
}

/// The part that `a` and `b` change together.
fn both(a: SceneChange, b: SceneChange) -> SceneChange {
    match (a, b) {
        (SceneChange::Everything, _) | (_, SceneChange::Everything) => SceneChange::Everything,
        (SceneChange::Nothing, other) | (other, SceneChange::Nothing) => other,
        (SceneChange::Within(a), SceneChange::Within(b)) => SceneChange::Within(a.union(&b)),
    }
}

/// `change` in whole pixels of a surface of this size, with a margin for what is smoothed over an
/// edge; `None` is the whole surface.
fn pixels_of(change: SceneChange, width: u32, height: u32) -> Option<RECT> {
    let (width, height) = (width as i32, height as i32);
    match change {
        SceneChange::Everything => None,
        SceneChange::Nothing => Some(RECT::default()),
        SceneChange::Within(bounds) => {
            const MARGIN: f32 = 2.;
            let corner = bounds.bottom_right();
            Some(RECT {
                left: ((bounds.origin.x.0 - MARGIN).floor() as i32).clamp(0, width),
                top: ((bounds.origin.y.0 - MARGIN).floor() as i32).clamp(0, height),
                right: ((corner.x.0 + MARGIN).ceil() as i32).clamp(0, width),
                bottom: ((corner.y.0 + MARGIN).ceil() as i32).clamp(0, height),
            })
        }
    }
}

fn is_empty(area: &RECT) -> bool {
    area.right <= area.left || area.bottom <= area.top
}

/// `GPUI_FULL_REDRAW=1` draws every frame whole, to compare.
fn full_redraw_wanted() -> bool {
    static WANTED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *WANTED.get_or_init(|| std::env::var("GPUI_FULL_REDRAW").is_ok_and(|value| value == "1"))
}

struct DirectXRenderPipelines {
    shadow_pipeline: PipelineState<Shadow>,
    quad_pipeline: PipelineState<Quad>,
    opaque_quad_pipeline: OpaqueQuadPipeline,
    path_tile_pipeline: PipelineState<PathTile>,
    path_curves: StructuredBuffer<PathCurve>,
    path_paints: StructuredBuffer<PathPaint>,
    underline_pipeline: PipelineState<Underline>,
    mono_sprites: PipelineState<MonochromeSprite>,
    subpixel_sprites: PipelineState<SubpixelSprite>,
    poly_sprites: PipelineState<PolychromeSprite>,
}

struct DirectXGlobalElements {
    rasterizer: ID3D11RasterizerState,
    global_params_buffer: Option<ID3D11Buffer>,
    batch_params_buffer: Option<ID3D11Buffer>,
    sampler: Option<ID3D11SamplerState>,
}

struct Annotation<'a>(&'a ID3DUserDefinedAnnotation);

impl<'a> Annotation<'a> {
    fn new(annotation: &'a ID3DUserDefinedAnnotation, label: HSTRING) -> Self {
        unsafe { annotation.BeginEvent(&label) };
        Self(annotation)
    }
}

impl Drop for Annotation<'_> {
    fn drop(&mut self) {
        unsafe { self.0.EndEvent() };
    }
}

struct DirectComposition {
    comp_device: IDCompositionDevice,
    comp_target: IDCompositionTarget,
    comp_visual: IDCompositionVisual,
}

impl DirectXRendererDevices {
    pub(crate) fn new(directx_devices: &DirectXDevices) -> Result<Self> {
        let DirectXDevices {
            adapter,
            dxgi_factory,
            device,
            device_context,
            ..
        } = directx_devices;
        let annotation = device_context.cast().ok();
        let device_context1: Option<ID3D11DeviceContext1> = device_context.cast().ok();
        let clears_parts = device_context1.is_some() && can_clear_parts(device);

        Ok(Self {
            adapter: adapter.clone(),
            dxgi_factory: dxgi_factory.clone(),
            device: device.clone(),
            device_context: device_context.clone(),
            device_context1,
            clears_parts,
            annotation,
        })
    }
}

impl Drop for DirectXRendererDevices {
    /// Lets D3D11 destroy the renderer's resources. The context keeps whatever it
    /// has bound alive, and only destroys released objects at the next flush or
    /// present, which may never come if no other window draws.
    fn drop(&mut self) {
        // SAFETY: the immediate context is still alive and each renderer binds
        // its own pipeline state before drawing on this shared context.
        unsafe {
            self.device_context.ClearState();
            self.device_context.Flush();
        }
    }
}

impl D3D11Renderer {
    pub(crate) fn new(
        hwnd: HWND,
        directx_devices: &DirectXDevices,
        disable_direct_composition: bool,
        font_rendering_params: FontRenderingParams,
        invalidate_devices: Arc<AtomicBool>,
    ) -> Result<Self> {
        if disable_direct_composition {
            log::info!("Direct Composition is disabled.");
        }
        Self::with_target(
            RenderTargetKind::Window {
                hwnd,
                disable_direct_composition,
            },
            directx_devices,
            font_rendering_params,
            invalidate_devices,
        )
    }

    /// Creates a renderer that draws into an offscreen texture instead of a window.
    #[cfg(any(test, feature = "headless-renderer"))]
    pub(crate) fn new_offscreen(
        directx_devices: &DirectXDevices,
        font_rendering_params: FontRenderingParams,
    ) -> Result<Self> {
        Self::with_target(
            RenderTargetKind::Offscreen,
            directx_devices,
            font_rendering_params,
            Arc::new(AtomicBool::new(false)),
        )
    }

    fn with_target(
        target: RenderTargetKind,
        directx_devices: &DirectXDevices,
        font_rendering_params: FontRenderingParams,
        invalidate_devices: Arc<AtomicBool>,
    ) -> Result<Self> {
        crate::start_trace::mark_once("renderer begins");
        let devices =
            DirectXRendererDevices::new(directx_devices).context("Creating DirectX devices")?;
        let atlas = Rc::new(DirectXAtlas::new(&devices.device, &devices.device_context));

        let resources =
            DirectXResources::new(&devices, 1, 1, target).context("Creating DirectX resources")?;
        crate::start_trace::mark_once("swap chain made");
        let globals = DirectXGlobalElements::new(&devices.device)
            .context("Creating DirectX global elements")?;
        let pipelines = DirectXRenderPipelines::new(&devices.device)
            .context("Creating DirectX render pipelines")?;
        crate::start_trace::mark_once("pipelines made");
        let direct_composition = create_direct_composition(&resources, target)?;
        crate::start_trace::mark_once("renderer made");

        Ok(Self {
            target,
            atlas,
            resources: Some(resources),
            globals,
            pipelines,
            direct_composition,
            font_rendering_params,
            invalidate_devices,
            width: 1,
            height: 1,
            resizing: false,
            resized_at: std::time::Instant::now(),
            skip_draws: false,
            commit_pending: false,
            retired: None,
            hold: None,
            frames_drawn: 0,
            drawn_size: (0, 0),
            devices: Some(devices),
        })
    }

    /// Returns the atlas used to store sprites for this renderer.
    pub fn sprite_atlas(&self) -> Rc<dyn PlatformAtlas> {
        self.atlas.clone()
    }

    #[cfg(feature = "bench-support")]
    pub(crate) fn device_context(&self) -> &ID3D11DeviceContext {
        &self
            .devices
            .as_ref()
            .expect("offscreen renderers keep their devices")
            .device_context
    }

    /// Submits recorded commands to the GPU without waiting for them.
    #[cfg(any(test, feature = "headless-renderer"))]
    pub(crate) fn flush(&self) {
        if let Some(devices) = &self.devices {
            unsafe { devices.device_context.Flush() };
        }
    }

    /// Fails if the device was removed, which offscreen renderers don't recover from.
    #[cfg(any(test, feature = "headless-renderer"))]
    pub(crate) fn check_device(&self) -> Result<()> {
        let devices = self.devices.as_ref().context("devices missing")?;
        unsafe { devices.device.GetDeviceRemovedReason() }
            .context("DirectX device was lost during headless rendering")
    }

    #[cfg(test)]
    pub(crate) fn render_target(&self) -> Option<ID3D11Texture2D> {
        self.resources.as_ref()?.render_target.clone()
    }

    fn pre_draw(&self, clear_color: &[f32; 4], depth_scale: f32, area: Option<RECT>) -> Result<()> {
        let resources = self.resources.as_ref().expect("resources missing");
        let device_context = &self
            .devices
            .as_ref()
            .expect("devices missing")
            .device_context;
        let FontRenderingParams {
            gamma_ratios,
            grayscale_enhanced_contrast,
            subpixel_enhanced_contrast,
            is_bgr,
        } = self.font_rendering_params;
        update_buffer(
            device_context,
            self.globals.global_params_buffer.as_ref().unwrap(),
            &[GlobalParams {
                gamma_ratios,
                viewport_size: [resources.viewport.Width, resources.viewport.Height],
                grayscale_enhanced_contrast,
                subpixel_enhanced_contrast,
                is_bgr: is_bgr as u32,
                depth_scale,
                _pad: [0; 2],
            }],
        )?;
        unsafe {
            let target = resources
                .render_target_view
                .as_ref()
                .context("missing render target view")?;
            match area {
                Some(area) => self
                    .devices
                    .as_ref()
                    .and_then(|devices| devices.device_context1.as_ref())
                    .context("a part of the target cannot be cleared")?
                    .ClearView(target, clear_color, Some(&[area])),
                None => device_context.ClearRenderTargetView(target, clear_color),
            }
            // The room past the window while it is resized: a window that grows shows it until its
            // next frame, and an opaque one is cleared to white.
            let (width, height) = (self.width as i32, self.height as i32);
            let (surface_width, surface_height) =
                (resources.surface.0 as i32, resources.surface.1 as i32);
            if area.is_none()
                && (width, height) != (surface_width, surface_height)
                && let Some(context) = self
                    .devices
                    .as_ref()
                    .and_then(|devices| devices.device_context1.as_ref())
            {
                let room = [
                    RECT {
                        left: width,
                        top: 0,
                        right: surface_width,
                        bottom: surface_height,
                    },
                    RECT {
                        left: 0,
                        top: height,
                        right: width,
                        bottom: surface_height,
                    },
                ];
                for part in room.iter().filter(|part| !is_empty(part)) {
                    context.ClearView(target, &[0.; 4], Some(slice::from_ref(part)));
                }
            }
            device_context.ClearDepthStencilView(
                resources
                    .depth_stencil_view
                    .as_ref()
                    .context("missing depth stencil view")?,
                D3D11_CLEAR_DEPTH.0,
                0.0,
                0,
            );
            device_context.OMSetRenderTargets(
                Some(slice::from_ref(&resources.render_target_view)),
                resources.depth_stencil_view.as_ref(),
            );
            device_context.RSSetState(&self.globals.rasterizer);
            device_context.RSSetScissorRects(Some(&[area.unwrap_or(RECT {
                left: 0,
                top: 0,
                right: resources.viewport.Width as i32,
                bottom: resources.viewport.Height as i32,
            })]));
            device_context.RSSetViewports(Some(slice::from_ref(&resources.viewport)));
            device_context
                .VSSetConstantBuffers(0, Some(slice::from_ref(&self.globals.global_params_buffer)));
            device_context
                .VSSetConstantBuffers(1, Some(slice::from_ref(&self.globals.batch_params_buffer)));
            device_context
                .PSSetConstantBuffers(0, Some(slice::from_ref(&self.globals.global_params_buffer)));
        }
        Ok(())
    }

    fn discard_depth_buffer(&self) -> Option<()> {
        let context1 = self.devices.as_ref()?.device_context1.as_ref()?;
        let depth_stencil_view = self.resources.as_ref()?.depth_stencil_view.as_ref()?;
        unsafe { context1.DiscardView(depth_stencil_view) };
        Some(())
    }

    /// Presents the frame that was drawn. `dirty`: only this part of it differs from the one before
    /// (`None`: all of it may), which saves the compositor the rest.
    #[inline]
    fn present(&mut self, dirty: Option<RECT>) -> Result<()> {
        let resources = self.resources.as_ref().context("resources missing")?;
        let swap_chain = resources
            .swap_chain
            .as_ref()
            .context("offscreen renderers have no swap chain to present")?;
        // A frame the swap chain has room for is shown at the next vblank (sync interval 1), so
        // each vblank shows exactly one frame. With sync interval 0 the compositor showed whichever
        // frame was newest when it composed: frames drawn just after a vblank came in late or two
        // at a time, a third of them were never shown (PresentMon: 152 of 485 while scrolling at
        // 180 Hz) and the ones shown stayed up for one to four vblanks, which looks like stutter.
        // Without room (the window is not being composed, or a frame came out of turn) it is
        // presented as before rather than waiting for one.
        let sync_interval = match &resources.frame_latency {
            Some(frame_latency) if frame_latency.wait() => 1,
            _ => 0,
        };
        let result = match dirty {
            Some(dirty) => {
                // (there has to be a rectangle: one unchanged pixel stands for "nothing")
                let mut dirty = if is_empty(&dirty) {
                    RECT {
                        left: 0,
                        top: 0,
                        right: 1,
                        bottom: 1,
                    }
                } else {
                    dirty
                };
                let parameters = DXGI_PRESENT_PARAMETERS {
                    DirtyRectsCount: 1,
                    pDirtyRects: &mut dirty,
                    ..Default::default()
                };
                unsafe { swap_chain.Present1(sync_interval, DXGI_PRESENT(0), &parameters) }
            }
            None => unsafe { swap_chain.Present(sync_interval, DXGI_PRESENT(0)) },
        };
        // A status instead of a plain yes (the window is covered, say) leaves it open whether the
        // buffers went round.
        if result != S_OK
            && let Some(resources) = self.resources.as_mut()
        {
            resources.partial.forget();
        }
        result.ok().context("Presenting swap chain failed")
    }

    pub(crate) fn handle_device_lost(&mut self, directx_devices: &DirectXDevices) -> Result<()> {
        try_to_recover_from_device_lost(|| {
            self.handle_device_lost_impl(directx_devices)
                .context("D3D11Renderer handling device lost")
        })
    }

    fn handle_device_lost_impl(&mut self, directx_devices: &DirectXDevices) -> Result<()> {
        let target = self.target;

        #[cfg(debug_assertions)]
        let old_device = self.devices.as_ref().map(|devices| devices.device.clone());
        #[cfg(debug_assertions)]
        if let Some(device) = &old_device {
            report_live_objects(device)
                .context("Failed to report live objects after device lost")
                .log_err();
        }

        self.resources.take();
        self.direct_composition.take();
        self.devices.take();

        #[cfg(debug_assertions)]
        if let Some(device) = old_device {
            report_live_objects(&device)
                .context("Failed to report live objects after device lost")
                .log_err();
        }

        let devices =
            DirectXRendererDevices::new(directx_devices).context("Recreating DirectX devices")?;
        let resources = DirectXResources::new(&devices, self.width, self.height, target)
            .context("Creating DirectX resources")?;
        let globals = DirectXGlobalElements::new(&devices.device)
            .context("Creating DirectXGlobalElements")?;
        let pipelines = DirectXRenderPipelines::new(&devices.device)
            .context("Creating DirectXRenderPipelines")?;

        let direct_composition = create_direct_composition(&resources, target)?;

        self.atlas
            .handle_device_lost(&devices.device, &devices.device_context);

        unsafe {
            devices.device_context.OMSetRenderTargets(
                Some(slice::from_ref(&resources.render_target_view)),
                resources.depth_stencil_view.as_ref(),
            );
        }
        self.devices = Some(devices);
        self.resources = Some(resources);
        self.globals = globals;
        self.pipelines = pipelines;
        self.direct_composition = direct_composition;
        self.skip_draws = true;
        // (a move that was waiting for its first frame is over: everything is new)
        self.retired = None;
        self.commit_pending = false;
        Ok(())
    }

    /// Moves this renderer to `directx_devices`, which replace working ones on purpose (the
    /// interface moves between the graphics card and WARP), without a flicker: everything of the
    /// new devices is made first (a failure leaves the renderer as it was, on its old devices, and
    /// is not an error: the window just stays), then the window's
    /// visual keeps showing the last frame of the old swap chain until the first frame of the
    /// new devices has been presented and the card is done with it (`commit_new_swap_chain`, from
    /// `draw`). A destructive recovery is the way out where the window has no visual to hold the
    /// old frame (DirectComposition off).
    pub(crate) fn switch_devices(&mut self, directx_devices: &DirectXDevices) -> Result<()> {
        if !self.target.uses_direct_composition() || self.direct_composition.is_none() {
            return self.handle_device_lost(directx_devices);
        }
        let built = (|| -> Result<_> {
            let devices = DirectXRendererDevices::new(directx_devices)
                .context("Creating DirectX devices for the move")?;
            let resources = DirectXResources::new(&devices, self.width, self.height, self.target)
                .context("Creating DirectX resources for the move")?;
            let globals = DirectXGlobalElements::new(&devices.device)
                .context("Creating DirectXGlobalElements for the move")?;
            let pipelines = DirectXRenderPipelines::new(&devices.device)
                .context("Creating DirectXRenderPipelines for the move")?;
            Ok((devices, resources, globals, pipelines))
        })();
        let (devices, resources, globals, pipelines) = match built {
            Ok(built) => built,
            // The renderer is as it was (nothing of it was touched) and its devices work: a move
            // that cannot be made leaves the window on them. Recovering on the new devices
            // instead retried for half a second and then ended the program, for a move nobody
            // needed (out of memory for one large window, say).
            Err(err) => {
                log::warn!("the move to the other devices failed ({err:#}); the window stays");
                return Ok(());
            }
        };
        crate::start_trace::mark("move: swap chain and pipelines made");
        // The glyphs and images of the old device are not on the new one: its atlas starts empty
        // and the forced frame that follows fills it again.
        self.atlas
            .handle_device_lost(&devices.device, &devices.device_context);
        unsafe {
            devices.device_context.OMSetRenderTargets(
                Some(slice::from_ref(&resources.render_target_view)),
                resources.depth_stencil_view.as_ref(),
            );
            if let Some(old) = &self.devices {
                old.device_context.OMSetRenderTargets(None, None);
                old.device_context.ClearState();
                old.device_context.Flush();
            }
        }
        // The old swap chain is not let go here: the visual shows its last frame until it is given
        // the new one, and the old devices and resources stay alive until then (a move that
        // follows another one finds nothing left to keep and drops what was kept).
        let old_devices = self.devices.replace(devices);
        let old_resources = self.resources.replace(resources);
        if let (Some(devices), Some(resources)) = (old_devices, old_resources) {
            self.retired = Some((devices, resources));
        }
        self.globals = globals;
        self.pipelines = pipelines;
        self.skip_draws = false;
        self.commit_pending = true;
        // (the hold was for these devices to be replaced: they are)
        self.hold = None;
        self.frames_drawn = 0;
        Ok(())
    }

    /// The devices of this renderer are to be replaced soon (the fast start: WARP's, with the card's
    /// being made): frames after the first are left undrawn for at most `wait`.
    pub(crate) fn hold_frames_for_upgrade(&mut self, wait: Duration) {
        self.hold = Some(FrameHold {
            until: std::time::Instant::now() + wait,
            skipped: false,
        });
    }

    /// Whether frames are being left undrawn: the window has to go on asking for frames, so that
    /// the first one after the hold is drawn (`take_hold_ended`).
    pub fn is_holding_frames(&self) -> bool {
        self.hold
            .as_ref()
            .is_some_and(|hold| hold.skipped && std::time::Instant::now() < hold.until)
    }

    /// True once when a hold that left frames undrawn is over without the devices having been
    /// replaced: the next frame has to be a forced one, the core thinks the missed ones were shown.
    pub fn take_hold_ended(&mut self) -> bool {
        let over = self
            .hold
            .as_ref()
            .is_some_and(|hold| std::time::Instant::now() >= hold.until);
        if !over {
            return false;
        }
        self.hold.take().is_some_and(|hold| hold.skipped)
    }

    /// Gives the window's visual the swap chain of the new devices, once the frame just presented
    /// on it is complete: before that the swap chain shows nothing, and the window would flash.
    fn commit_new_swap_chain(&mut self) -> Result<()> {
        let devices = self.devices.as_ref().context("devices missing")?;
        wait_until_idle(&devices.device, &devices.device_context);
        let swap_chain = self
            .resources
            .as_ref()
            .and_then(|resources| resources.swap_chain.as_ref())
            .context("the swap chain is missing")?;
        self.direct_composition
            .as_mut()
            .context("the window has no DirectComposition visual")?
            .replace_swap_chain(swap_chain)?;
        self.retired = None;
        self.commit_pending = false;
        crate::start_trace::mark("move: the new swap chain is shown");
        crate::hybrid::note_commit();
        Ok(())
    }

    /// Renders and presents a scene unless drawing is paused after device recovery.
    pub fn draw(
        &mut self,
        scene: &Scene,
        background_appearance: WindowBackgroundAppearance,
    ) -> Result<()> {
        if self.skip_draws {
            // skip drawing this frame, we just recovered from a device lost event
            // and so likely do not have the textures anymore that are required for drawing
            return Ok(());
        }
        crate::start_trace::mark_once("first frame draw begins");
        if self.commit_pending {
            crate::start_trace::mark("move: first frame draw begins");
        }
        let size = (self.width, self.height);
        if let Some(hold) = &mut self.hold {
            if self.frames_drawn > 0
                && size == self.drawn_size
                && std::time::Instant::now() < hold.until
            {
                hold.skipped = true;
                return Ok(());
            }
        }
        // (every frame is timed for the last frame's figure; the policy reads the times only
        // while it is on)
        let started = std::time::Instant::now();
        let watching = crate::hybrid::watching_frames();
        let clear_color = clear_color(background_appearance);
        let partial = !full_redraw_wanted()
            && self
                .devices
                .as_ref()
                .is_some_and(|devices| devices.clears_parts);
        let removals = self.atlas.removals();
        let (size_x, size_y) = size;
        let resources = self.resources.as_mut().context("resources missing")?;
        let (change, draw) = if partial {
            resources.partial.plan(scene, clear_color, removals)
        } else {
            (SceneChange::Everything, SceneChange::Everything)
        };
        let drawn = self
            .render_part(scene, clear_color, pixels_of(draw, size_x, size_y))
            .and_then(|()| {
                if let Some(resources) = self.resources.as_mut() {
                    resources.partial.presented(change);
                }
                self.present(pixels_of(change, size_x, size_y))
            });
        if drawn.is_err()
            && let Some(resources) = self.resources.as_mut()
        {
            resources.partial.forget();
        }
        drawn?;
        crate::start_trace::mark_once("first frame present returns");
        crate::hybrid::note_first_frame();
        self.frames_drawn += 1;
        self.drawn_size = size;
        if watching {
            crate::hybrid::note_frame_presented();
        }
        if self.commit_pending {
            self.commit_new_swap_chain()?;
        } else {
            let elapsed = started.elapsed();
            crate::hybrid::note_frame_time(elapsed);
            if watching {
                crate::hybrid::record_frame(elapsed);
            }
        }
        Ok(())
    }

    /// Clear the render target to `clear_color` and encode every
    /// primitive batch of `scene` into it, without presenting. Shared by
    /// [`draw`](Self::draw) (which then presents) and
    /// [`render_to_image`](Self::render_to_image) (which reads the target back
    /// instead), so the two cannot drift.
    pub(crate) fn render(&mut self, scene: &Scene, clear_color: [f32; 4]) -> Result<()> {
        if let Some(resources) = self.resources.as_mut() {
            resources.partial.forget();
        }
        self.render_part(scene, clear_color, None)
    }

    /// [`render`](Self::render), only inside `area` (`None`: everywhere). The rest of the target keeps
    /// what it has.
    fn render_part(
        &mut self,
        scene: &Scene,
        clear_color: [f32; 4],
        area: Option<RECT>,
    ) -> Result<()> {
        if area.as_ref().is_some_and(is_empty) {
            return Ok(());
        }
        let depth_scale = quad_depth_scale(scene.quads.len());
        self.pre_draw(&clear_color, depth_scale, area)?;
        self.upload_scene_buffers(scene)?;

        let annotation = self
            .devices
            .as_ref()
            .and_then(|devices| devices.annotation.clone())
            .filter(|annotation| unsafe { annotation.GetStatus().as_bool() });

        if !scene.quads.is_empty() {
            let _annotation = annotation.as_ref().map(|annotation| {
                Annotation::new(
                    annotation,
                    HSTRING::from(format!("opaque quads ({})", scene.quads.len())),
                )
            });
            self.draw_opaque_quads(scene.quads.len())?;
        }

        let mut quad_cursor: u32 = 0;
        let mut path_tile_cursor = 0;
        for batch in scene.batches() {
            let _annotation = annotation
                .as_ref()
                .map(|annotation| Annotation::new(annotation, HSTRING::from(batch.label())));

            // Quad shaders assign each quad its own depth.
            // In every other batch type, the depth is fixed to the position of the quad cursor.
            if matches!(&batch, PrimitiveBatch::Quads(_)) {
                self.set_viewport_depth_range(0.0, 1.0)?;
            } else {
                let depth = quad_depth(quad_cursor, depth_scale);
                self.set_viewport_depth_range(depth, depth)?;
            }

            match batch {
                PrimitiveBatch::Shadows(range) => self.draw_shadows(range.start, range.len()),
                PrimitiveBatch::Quads(range) => {
                    quad_cursor += range.len() as u32;
                    self.draw_quads(range.start, range.len())
                }
                PrimitiveBatch::Paths(range) => {
                    let tiles_start = path_tile_cursor;
                    path_tile_cursor += scene.paths[range]
                        .iter()
                        .map(PaintedPath::tile_count)
                        .sum::<usize>();
                    self.draw_paths(tiles_start..path_tile_cursor)
                }
                PrimitiveBatch::Underlines(range) => self.draw_underlines(range.start, range.len()),
                PrimitiveBatch::MonochromeSprites { texture_id, range } => {
                    self.draw_monochrome_sprites(texture_id, range.start, range.len())
                }
                PrimitiveBatch::SubpixelSprites { texture_id, range } => {
                    self.draw_subpixel_sprites(texture_id, range.start, range.len())
                }
                PrimitiveBatch::PolychromeSprites { texture_id, range } => {
                    self.draw_polychrome_sprites(texture_id, range.start, range.len())
                }
                PrimitiveBatch::Surfaces(range) => self.draw_surfaces(&scene.surfaces[range]),
                // Native views are only composited on macOS.
                PrimitiveBatch::NativeViews(_) => Ok(()),
            }
            .with_context(|| {
                format!(
                    "scene too large:\
                    {} paths, {} shadows, {} quads, {} underlines, {} mono, {} subpixel, {} poly, {} surfaces",
                    scene.paths.len(),
                    scene.shadows.len(),
                    scene.quads.len(),
                    scene.underlines.len(),
                    scene.monochrome_sprites.len(),
                    scene.subpixel_sprites.len(),
                    scene.polychrome_sprites.len(),
                    scene.surfaces.len(),
                )
            })?;
        }
        self.discard_depth_buffer();
        Ok(())
    }

    /// Draws `scene` into the target the way [`draw`](Self::draw) draws into the next buffer of a
    /// window, without presenting it. Returns how many pixels it drew over.
    #[cfg(test)]
    pub(crate) fn render_as_next_buffer(
        &mut self,
        scene: &Scene,
        clear_color: [f32; 4],
    ) -> Result<u32> {
        let removals = self.atlas.removals();
        let resources = self.resources.as_mut().context("resources missing")?;
        let (change, draw) = resources.partial.plan(scene, clear_color, removals);
        resources.partial.presented(change);
        let area = pixels_of(draw, self.width, self.height);
        self.render_part(scene, clear_color, area)?;
        Ok(area.map_or(self.width * self.height, |area| {
            ((area.right - area.left) * (area.bottom - area.top)) as u32
        }))
    }

    /// Render `scene` to an offscreen CPU image **without presenting** so
    /// the window need never be shown or visible (the macOS headless path
    /// goes through MetalRenderer; this is the Windows analogue). Draws into
    /// the existing render target, copies it into a `D3D11_USAGE_STAGING`
    /// texture, and reads back its BGRA pixels.
    #[cfg(feature = "test-support")]
    pub fn render_to_image(
        &mut self,
        scene: &Scene,
        background_appearance: WindowBackgroundAppearance,
    ) -> Result<gpui::BgraImage> {
        // A pending device-lost recovery (`skip_draws`) leaves the atlas holding
        // tile references from the previous device; drawing before the forced
        // re-render rebuilds them panics in `DirectXAtlasTextures::texture`.
        anyhow::ensure!(
            !self.skip_draws,
            "render_to_image unavailable while recovering from a lost device"
        );
        self.render(scene, clear_color(background_appearance))?;
        self.read_render_target(background_appearance)
    }

    /// Copies the render target into a CPU-readable texture and returns it as BGRA.
    #[cfg(any(test, feature = "headless-renderer"))]
    pub(crate) fn read_render_target(
        &self,
        background: WindowBackgroundAppearance,
    ) -> Result<gpui::BgraImage> {
        let devices = self.devices.as_ref().context("devices missing")?;
        let device = &devices.device;
        let context = &devices.device_context;
        let resources = self.resources.as_ref().context("resources missing")?;
        let render_target = resources
            .render_target
            .as_ref()
            .context("render target missing")?;

        // A CPU-readable copy of the render target.
        let mut desc = D3D11_TEXTURE2D_DESC::default();
        unsafe { render_target.GetDesc(&mut desc) };
        let width = desc.Width;
        let height = desc.Height;
        let staging_desc = D3D11_TEXTURE2D_DESC {
            Usage: D3D11_USAGE_STAGING,
            BindFlags: 0,
            CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
            MiscFlags: 0,
            MipLevels: 1,
            ArraySize: 1,
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            ..desc
        };
        let mut staging: Option<ID3D11Texture2D> = None;
        unsafe { device.CreateTexture2D(&staging_desc, None, Some(&mut staging))? };
        let staging = staging.context("creating staging texture")?;
        unsafe { context.CopyResource(&staging, render_target) };

        let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
        unsafe { context.Map(&staging, 0, D3D11_MAP_READ, 0, Some(&mut mapped))? };
        let row_bytes = (width as usize) * 4;
        let mut pixels = vec![0u8; row_bytes * height as usize];
        // SAFETY: `Map` succeeded, so `pData` points at `RowPitch * height`
        // readable bytes for as long as the mapping is held, and `RowPitch >=
        // row_bytes` (it only ever adds trailing padding). `pixels` is sized
        // `row_bytes * height`, so every copy stays in bounds on both sides,
        // and the regions cannot overlap (`pixels` is a fresh allocation).
        unsafe {
            let src = mapped.pData as *const u8;
            for row in 0..height as usize {
                let s = src.add(row * mapped.RowPitch as usize);
                let d = pixels.as_mut_ptr().add(row * row_bytes);
                std::ptr::copy_nonoverlapping(s, d, row_bytes);
            }
            context.Unmap(&staging, 0);
        }
        if background == WindowBackgroundAppearance::Opaque {
            gpui::BgraImage::from_bgra(width, height, pixels)
        } else {
            gpui::BgraImage::from_premultiplied_bgra(width, height, pixels)
        }
    }

    fn set_viewport_depth_range(&self, minimum_depth: f32, maximum_depth: f32) -> Result<()> {
        let devices = self.devices.as_ref().context("devices missing")?;
        let resources = self.resources.as_ref().context("resources missing")?;
        // Equal endpoints collapse every shader depth to the same value.
        let viewport = D3D11_VIEWPORT {
            MinDepth: minimum_depth,
            MaxDepth: maximum_depth,
            ..resources.viewport
        };
        unsafe {
            devices
                .device_context
                .RSSetViewports(Some(slice::from_ref(&viewport)))
        };
        Ok(())
    }

    fn draw_opaque_quads(&self, quad_count: usize) -> Result<()> {
        let devices = self.devices.as_ref().context("devices missing")?;
        self.pipelines.opaque_quad_pipeline.draw(
            &devices.device_context,
            &self.pipelines.quad_pipeline,
            self.globals
                .batch_params_buffer
                .as_ref()
                .context("batch params buffer missing")?,
            quad_count as u32,
        )
    }

    /// The size of the swap chain, in device pixels: that of the window, or a little more while the
    /// window is being resized.
    pub fn swap_chain_size(&self) -> (u32, u32) {
        self.resources
            .as_ref()
            .map_or((self.width, self.height), |resources| resources.surface)
    }

    /// Says that the window begins (or ends) being resized step by step.
    ///
    /// New buffers for every step cost `ResizeBuffers` and, more the larger the window is, the first
    /// present of each. So meanwhile they have some room to spare and stay as long as the window fits
    /// in (see [`surface_for`]); the window cuts off what reaches past it, and the room is left
    /// transparent. [`Self::fit_window`] gives the room back.
    pub fn set_resizing(&mut self, resizing: bool) {
        self.resizing = resizing
            && self.target.uses_direct_composition()
            && self
                .devices
                .as_ref()
                .is_some_and(|devices| devices.clears_parts);
    }

    fn has_room_to_spare(&self) -> bool {
        self.swap_chain_size() != (self.width, self.height)
    }

    /// Makes the buffers as large as the window again. Returns whether they were larger: a frame has
    /// to be drawn into the new ones then.
    pub fn fit_window(&mut self) -> bool {
        if !self.has_room_to_spare() {
            return false;
        }
        let resizing = std::mem::take(&mut self.resizing);
        self.resize(gpui::size(
            DevicePixels(self.width as i32),
            DevicePixels(self.height as i32),
        ));
        self.resizing = resizing;
        // The new buffers are empty: a frame of the same size is not skipped (see `hold`).
        self.drawn_size = (0, 0);
        true
    }

    /// Whether the window has kept its size for a while, although it is still being resized: the
    /// edge is held, or the end was never told.
    pub fn rests(&self) -> bool {
        self.resized_at.elapsed() >= RESIZE_REST
    }

    /// Resizes the render target, requesting device recovery if the resize fails.
    pub fn resize(&mut self, new_size: Size<DevicePixels>) {
        if let Err(error) = self.try_resize(new_size) {
            log::error!("Failed to resize renderer, invalidating devices: {error}");
            // The vsync thread must recreate the devices because the window lost its render target.
            self.invalidate_devices.store(true, Ordering::Release);
        }
    }

    pub(crate) fn try_resize(&mut self, new_size: Size<DevicePixels>) -> Result<()> {
        // Direct3D 11 makes no surface longer than 16384 px on a side: a window stretched past that
        // (two tall monitors, a window dragged larger) failed ResizeBuffers, and the rebuild with
        // the same size failed again and ended the app (rustyfiles #2394). Past the limit the
        // surface stays at the limit and the rest of the window is not drawn.
        let width = new_size.width.0.clamp(1, MAX_SIDE as i32) as u32;
        let height = new_size.height.0.clamp(1, MAX_SIDE as i32) as u32;
        if self.width == width
            && self.height == height
            && (self.resizing || !self.has_room_to_spare())
        {
            return Ok(());
        }
        self.width = width;
        self.height = height;
        self.resized_at = std::time::Instant::now();

        let devices = self.devices.as_ref().context("devices missing")?;
        let resources = self.resources.as_mut().context("resources missing")?;
        let surface = surface_for((width, height), resources.surface, self.resizing);
        if surface == resources.surface {
            resources.show_part(width, height);
            return Ok(());
        }

        // Clear the render target before resizing
        unsafe { devices.device_context.OMSetRenderTargets(None, None) };
        resources.render_target.take();
        resources.render_target_view.take();

        // Resizing the swap chain requires a call to the underlying DXGI adapter, which can return the device removed error.
        // The app might have moved to a monitor that's attached to a different graphics device.
        // When a graphics device is removed or reset, the desktop resolution often changes, resulting in a window size change.
        // But here we just return the error, because we are handling device lost scenarios elsewhere.
        if let Some(swap_chain) = &resources.swap_chain {
            unsafe {
                swap_chain
                    .ResizeBuffers(
                        BUFFER_COUNT as u32,
                        surface.0,
                        surface.1,
                        RENDER_TARGET_FORMAT,
                        SWAP_CHAIN_FLAGS,
                    )
                    .context("Failed to resize swap chain")?;
            }
        }

        resources.recreate_resources(devices, surface.0, surface.1)?;
        resources.show_part(width, height);

        unsafe {
            devices.device_context.OMSetRenderTargets(
                Some(slice::from_ref(&resources.render_target_view)),
                resources.depth_stencil_view.as_ref(),
            );
        }

        Ok(())
    }

    fn upload_scene_buffers(&mut self, scene: &Scene) -> Result<()> {
        let devices = self.devices.as_ref().context("devices missing")?;

        if !scene.shadows.is_empty() {
            self.pipelines.shadow_pipeline.update_buffer(
                &devices.device,
                &devices.device_context,
                &scene.shadows,
            )?;
        }

        if !scene.quads.is_empty() {
            self.pipelines.quad_pipeline.update_buffer(
                &devices.device,
                &devices.device_context,
                &scene.quads,
            )?;
        }

        if !scene.paths.is_empty() {
            let mut paints = Vec::with_capacity(scene.paths.len());
            let mut curves = Vec::new();
            let mut tiles = Vec::new();
            for path in &scene.paths {
                path.append_to(&mut paints, &mut curves, &mut tiles);
            }

            self.pipelines.path_tile_pipeline.update_buffer(
                &devices.device,
                &devices.device_context,
                &tiles,
            )?;
            self.pipelines
                .path_curves
                .write(&devices.device, &devices.device_context, &curves)?;
            self.pipelines
                .path_paints
                .write(&devices.device, &devices.device_context, &paints)?;
            let buffers = [
                self.pipelines.path_curves.view.clone(),
                self.pipelines.path_paints.view.clone(),
            ];
            unsafe {
                devices
                    .device_context
                    .VSSetShaderResources(2, Some(&buffers));
                devices
                    .device_context
                    .PSSetShaderResources(2, Some(&buffers));
            }
        }

        if !scene.underlines.is_empty() {
            self.pipelines.underline_pipeline.update_buffer(
                &devices.device,
                &devices.device_context,
                &scene.underlines,
            )?;
        }

        if !scene.monochrome_sprites.is_empty() {
            self.pipelines.mono_sprites.update_buffer(
                &devices.device,
                &devices.device_context,
                &scene.monochrome_sprites,
            )?;
        }

        if !scene.subpixel_sprites.is_empty() {
            self.pipelines.subpixel_sprites.update_buffer(
                &devices.device,
                &devices.device_context,
                &scene.subpixel_sprites,
            )?;
        }

        if !scene.polychrome_sprites.is_empty() {
            self.pipelines.poly_sprites.update_buffer(
                &devices.device,
                &devices.device_context,
                &scene.polychrome_sprites,
            )?;
        }

        Ok(())
    }

    fn draw_shadows(&mut self, start: usize, len: usize) -> Result<()> {
        if len == 0 {
            return Ok(());
        }
        let devices = self.devices.as_ref().context("devices missing")?;
        self.pipelines.shadow_pipeline.draw_range(
            &devices.device_context,
            self.globals
                .batch_params_buffer
                .as_ref()
                .context("batch params buffer missing")?,
            start as u32,
            len as u32,
        )
    }

    fn draw_quads(&mut self, start: usize, len: usize) -> Result<()> {
        if len == 0 {
            return Ok(());
        }
        let devices = self.devices.as_ref().context("devices missing")?;
        self.pipelines.quad_pipeline.draw_range(
            &devices.device_context,
            self.globals
                .batch_params_buffer
                .as_ref()
                .context("batch params buffer missing")?,
            start as u32,
            len as u32,
        )
    }

    fn draw_paths(&mut self, tile_range: Range<usize>) -> Result<()> {
        if tile_range.is_empty() {
            return Ok(());
        }
        let devices = self.devices.as_ref().context("devices missing")?;
        self.pipelines.path_tile_pipeline.draw_range(
            &devices.device_context,
            self.globals
                .batch_params_buffer
                .as_ref()
                .context("batch params buffer missing")?,
            tile_range.start as u32,
            tile_range.len() as u32,
        )
    }

    fn draw_underlines(&mut self, start: usize, len: usize) -> Result<()> {
        if len == 0 {
            return Ok(());
        }
        let devices = self.devices.as_ref().context("devices missing")?;
        self.pipelines.underline_pipeline.draw_range(
            &devices.device_context,
            self.globals
                .batch_params_buffer
                .as_ref()
                .context("batch params buffer missing")?,
            start as u32,
            len as u32,
        )
    }

    fn draw_monochrome_sprites(
        &mut self,
        texture_id: AtlasTextureId,
        start: usize,
        len: usize,
    ) -> Result<()> {
        if len == 0 {
            return Ok(());
        }
        let devices = self.devices.as_ref().context("devices missing")?;
        let Some(texture_view) = self.atlas.get_texture_view(texture_id) else {
            return Ok(());
        };
        self.pipelines.mono_sprites.draw_range_with_texture(
            &devices.device_context,
            &texture_view,
            self.globals
                .batch_params_buffer
                .as_ref()
                .context("batch params buffer missing")?,
            slice::from_ref(&self.globals.sampler),
            start as u32,
            len as u32,
        )
    }

    fn draw_subpixel_sprites(
        &mut self,
        texture_id: AtlasTextureId,
        start: usize,
        len: usize,
    ) -> Result<()> {
        if len == 0 {
            return Ok(());
        }
        let devices = self.devices.as_ref().context("devices missing")?;
        let Some(texture_view) = self.atlas.get_texture_view(texture_id) else {
            return Ok(());
        };
        self.pipelines.subpixel_sprites.draw_range_with_texture(
            &devices.device_context,
            &texture_view,
            self.globals
                .batch_params_buffer
                .as_ref()
                .context("batch params buffer missing")?,
            slice::from_ref(&self.globals.sampler),
            start as u32,
            len as u32,
        )
    }

    fn draw_polychrome_sprites(
        &mut self,
        texture_id: AtlasTextureId,
        start: usize,
        len: usize,
    ) -> Result<()> {
        if len == 0 {
            return Ok(());
        }
        let devices = self.devices.as_ref().context("devices missing")?;
        let Some(texture_view) = self.atlas.get_texture_view(texture_id) else {
            return Ok(());
        };
        self.pipelines.poly_sprites.draw_range_with_texture(
            &devices.device_context,
            &texture_view,
            self.globals
                .batch_params_buffer
                .as_ref()
                .context("batch params buffer missing")?,
            slice::from_ref(&self.globals.sampler),
            start as u32,
            len as u32,
        )
    }

    fn draw_surfaces(&mut self, surfaces: &[PaintSurface]) -> Result<()> {
        if surfaces.is_empty() {
            return Ok(());
        }
        Ok(())
    }

    /// Returns the specifications of the GPU used by this renderer.
    pub fn gpu_specs(&self) -> Result<GpuSpecs> {
        let devices = self.devices.as_ref().context("devices missing")?;
        let desc = unsafe { devices.adapter.GetDesc1() }?;
        let is_software_emulated = (desc.Flags & DXGI_ADAPTER_FLAG_SOFTWARE.0 as u32) != 0;
        let device_name = String::from_utf16_lossy(&desc.Description)
            .trim_matches(char::from(0))
            .to_string();
        let driver_name = match desc.VendorId {
            0x10DE => "NVIDIA Corporation".to_string(),
            0x1002 => "AMD Corporation".to_string(),
            0x8086 => "Intel Corporation".to_string(),
            id => format!("Unknown Vendor (ID: {:#X})", id),
        };
        let driver_version = unsafe { devices.adapter.CheckInterfaceSupport(&IDXGIDevice::IID) }
            .map(|version| {
                format!(
                    "{}.{}.{}.{}",
                    version >> 48,
                    (version >> 32) & 0xFFFF,
                    (version >> 16) & 0xFFFF,
                    version & 0xFFFF
                )
            })
            .context("Failed to get gpu driver info")
            .log_err()
            .unwrap_or("Unknown Driver".to_string());
        Ok(GpuSpecs {
            is_software_emulated,
            device_name,
            driver_name,
            driver_info: driver_version,
        })
    }

    /// Resumes drawing after the scene has been rebuilt with the recovered device.
    pub fn mark_drawable(&mut self) {
        self.skip_draws = false;
    }

    /// Whether this renderer draws with `devices` (the same COM device).
    pub(crate) fn uses_devices(&self, devices: &DirectXDevices) -> bool {
        use windows::core::Interface as _;
        self.devices
            .as_ref()
            .is_some_and(|own| own.device.as_raw() == devices.device.as_raw())
    }
}

impl DirectXResources {
    fn new(
        devices: &DirectXRendererDevices,
        width: u32,
        height: u32,
        target: RenderTargetKind,
    ) -> Result<Self> {
        let swap_chain = match target {
            RenderTargetKind::Window {
                hwnd,
                disable_direct_composition: true,
            } => Some(create_swap_chain(
                &devices.dxgi_factory,
                &devices.device,
                hwnd,
                width,
                height,
            )?),
            RenderTargetKind::Window {
                disable_direct_composition: false,
                ..
            } => Some(create_swap_chain_for_composition(
                &devices.dxgi_factory,
                &devices.device,
                width,
                height,
            )?),
            #[cfg(any(test, feature = "headless-renderer"))]
            RenderTargetKind::Offscreen => None,
        };

        let (
            render_target,
            render_target_view,
            depth_stencil_texture,
            depth_stencil_view,
            viewport,
        ) = create_resources(devices, swap_chain.as_ref(), width, height)?;

        let frame_latency = swap_chain.as_ref().and_then(FrameLatency::new);
        Ok(Self {
            swap_chain,
            frame_latency,
            render_target: Some(render_target),
            render_target_view,
            depth_stencil_texture,
            depth_stencil_view,
            viewport,
            surface: (width, height),
            partial: PartialRedraw::new(),
        })
    }

    /// Draws into the top left `width` x `height` pixels of the buffers from now on.
    fn show_part(&mut self, width: u32, height: u32) {
        self.viewport.Width = width as f32;
        self.viewport.Height = height as f32;
        self.partial.forget();
    }

    #[inline]
    fn recreate_resources(
        &mut self,
        devices: &DirectXRendererDevices,
        width: u32,
        height: u32,
    ) -> Result<()> {
        let (
            render_target,
            render_target_view,
            depth_stencil_texture,
            depth_stencil_view,
            viewport,
        ) = create_resources(devices, self.swap_chain.as_ref(), width, height)?;
        self.render_target = Some(render_target);
        self.render_target_view = render_target_view;
        self.depth_stencil_texture = depth_stencil_texture;
        self.depth_stencil_view = depth_stencil_view;
        self.viewport = viewport;
        self.surface = (width, height);
        self.partial.forget();
        Ok(())
    }
}

impl DirectXRenderPipelines {
    fn new(device: &ID3D11Device) -> Result<Self> {
        let shadow_pipeline = PipelineState::new(
            device,
            "shadow_pipeline",
            ShaderModule::Shadow,
            4,
            create_blend_state(device)?,
        )?;
        let quad_pipeline = PipelineState::new(
            device,
            "quad_pipeline",
            ShaderModule::Quad,
            64,
            create_blend_state(device)?,
        )?;
        let path_tile_pipeline = PipelineState::new(
            device,
            "path_tile_pipeline",
            ShaderModule::PathTile,
            64,
            create_blend_state(device)?,
        )?;
        let path_curves = StructuredBuffer::new(device, "path_curves", 256)?;
        let path_paints = StructuredBuffer::new(device, "path_paints", 64)?;
        let underline_pipeline = PipelineState::new(
            device,
            "underline_pipeline",
            ShaderModule::Underline,
            4,
            create_blend_state(device)?,
        )?;
        let mono_sprites = PipelineState::new(
            device,
            "monochrome_sprite_pipeline",
            ShaderModule::MonochromeSprite,
            512,
            create_blend_state(device)?,
        )?;
        let subpixel_sprites = PipelineState::new(
            device,
            "subpixel_sprite_pipeline",
            ShaderModule::SubpixelSprite,
            512,
            create_blend_state_for_subpixel_rendering(device)?,
        )?;
        let poly_sprites = PipelineState::new(
            device,
            "polychrome_sprite_pipeline",
            ShaderModule::PolychromeSprite,
            16,
            create_blend_state(device)?,
        )?;
        let opaque_quad_pipeline = OpaqueQuadPipeline::new(device)?;

        Ok(Self {
            shadow_pipeline,
            quad_pipeline,
            opaque_quad_pipeline,
            path_tile_pipeline,
            path_curves,
            path_paints,
            underline_pipeline,
            mono_sprites,
            subpixel_sprites,
            poly_sprites,
        })
    }
}

impl DirectComposition {
    /// Made with no device of its own: it only holds the window's visual, and a visual can be
    /// given the swap chain of any device. A device would keep the old devices alive after the
    /// interface moved to others.
    fn new(hwnd: HWND) -> Result<Self> {
        let comp_device = get_comp_device()?;
        // The window's content is its TOPMOST composition target. A window can have two targets,
        // one above and one below its child windows, and the application draws its own glass
        // backdrop on the lower one: with the content on the lower target that one was taken, the
        // glass could not be made ("window already composed") and the window fell back to Mica.
        let comp_target = unsafe { comp_device.CreateTargetForHwnd(hwnd, true) }?;
        let comp_visual = unsafe { comp_device.CreateVisual() }?;

        Ok(Self {
            comp_device,
            comp_target,
            comp_visual,
        })
    }

    /// Shows `swap_chain` in place of the one the window shows now, without a frame in between.
    /// A visual that is given a swap chain shows nothing until the compositor has taken the
    /// swap chain's surface over (about a frame, and longer when it comes from another graphics
    /// adapter, as with a move between the card and WARP), and giving the old visual the new
    /// swap chain made the window disappear for that frame. The new swap chain is put on a visual
    /// of its own above the old one, which stays until that has been shown, and only then is it
    /// the window's one visual.
    fn replace_swap_chain(&mut self, swap_chain: &IDXGISwapChain1) -> Result<()> {
        unsafe {
            let next = self.comp_device.CreateVisual()?;
            next.SetContent(swap_chain)?;
            self.comp_visual
                .AddVisual(&next, true, None::<&IDCompositionVisual>)?;
            self.comp_device.Commit()?;
            self.comp_device.WaitForCommitCompletion()?;
            // (a visual that has a parent cannot be a root: it is taken off the old one in the same
            // commit)
            self.comp_visual.RemoveVisual(&next)?;
            self.comp_target.SetRoot(&next)?;
            self.comp_device.Commit()?;
            self.comp_device.WaitForCommitCompletion()?;
            self.comp_visual = next;
        }
        Ok(())
    }

    fn set_swap_chain(&self, swap_chain: &IDXGISwapChain1) -> Result<()> {
        unsafe {
            self.comp_visual.SetContent(swap_chain)?;
            self.comp_target.SetRoot(&self.comp_visual)?;
            self.comp_device.Commit()?;
        }
        Ok(())
    }
}

impl DirectXGlobalElements {
    fn new(device: &ID3D11Device) -> Result<Self> {
        let global_params_buffer = create_constant_buffer::<GlobalParams>(device)?;
        let batch_params_buffer = create_constant_buffer::<BatchParams>(device)?;

        let sampler = unsafe {
            let desc = D3D11_SAMPLER_DESC {
                Filter: D3D11_FILTER_MIN_MAG_MIP_LINEAR,
                AddressU: D3D11_TEXTURE_ADDRESS_CLAMP,
                AddressV: D3D11_TEXTURE_ADDRESS_CLAMP,
                AddressW: D3D11_TEXTURE_ADDRESS_CLAMP,
                MipLODBias: 0.0,
                MaxAnisotropy: 1,
                ComparisonFunc: D3D11_COMPARISON_ALWAYS,
                BorderColor: [0.0; 4],
                MinLOD: 0.0,
                MaxLOD: D3D11_FLOAT32_MAX,
            };
            let mut output = None;
            device.CreateSamplerState(&desc, Some(&mut output))?;
            output
        };

        Ok(Self {
            rasterizer: create_rasterizer_state(device)?,
            global_params_buffer,
            batch_params_buffer,
            sampler,
        })
    }
}

#[derive(Debug, Default)]
#[repr(C)]
struct GlobalParams {
    gamma_ratios: [f32; 4],
    viewport_size: [f32; 2],
    grayscale_enhanced_contrast: f32,
    subpixel_enhanced_contrast: f32,
    is_bgr: u32,
    depth_scale: f32,
    _pad: [u32; 2],
}

#[derive(Clone, Copy, Debug, Default)]
#[repr(C, align(16))]
struct BatchParams {
    start_index: u32,
    _padding: [u32; 3],
}

struct StructuredBuffer<T> {
    label: &'static str,
    buffer: ID3D11Buffer,
    capacity: usize,
    view: Option<ID3D11ShaderResourceView>,
    _marker: std::marker::PhantomData<T>,
}

impl<T> StructuredBuffer<T> {
    fn new(device: &ID3D11Device, label: &'static str, capacity: usize) -> Result<Self> {
        let buffer = create_buffer(device, std::mem::size_of::<T>(), capacity)?;
        let view = create_buffer_view(device, &buffer)?;
        Ok(StructuredBuffer {
            label,
            buffer,
            capacity,
            view,
            _marker: std::marker::PhantomData,
        })
    }

    fn write(
        &mut self,
        device: &ID3D11Device,
        device_context: &ID3D11DeviceContext,
        data: &[T],
    ) -> Result<()> {
        self.ensure_capacity(device, data.len())?;
        update_buffer(device_context, &self.buffer, data)
    }

    fn ensure_capacity(&mut self, device: &ID3D11Device, len: usize) -> Result<()> {
        if self.capacity < len {
            let element_size = std::mem::size_of::<T>().max(1);
            let required_size = len.checked_mul(element_size);
            anyhow::ensure!(
                required_size.is_some_and(|size| size <= MAX_INSTANCE_BUFFER_SIZE),
                "{} buffer needs {len} elements of {element_size} bytes, above the maximum of {MAX_INSTANCE_BUFFER_SIZE} bytes",
                self.label
            );
            let new_capacity = len
                .next_power_of_two()
                .min(MAX_INSTANCE_BUFFER_SIZE / element_size);
            log::debug!(
                "Updating {} buffer size from {} to {}",
                self.label,
                self.capacity,
                new_capacity
            );
            let buffer = create_buffer(device, std::mem::size_of::<T>(), new_capacity)?;
            let view = create_buffer_view(device, &buffer)?;
            self.buffer = buffer;
            self.view = view;
            self.capacity = new_capacity;
        }
        Ok(())
    }
}

struct PipelineState<T> {
    vertex: ID3D11VertexShader,
    fragment: ID3D11PixelShader,
    instances: StructuredBuffer<T>,
    blend_state: ID3D11BlendState,
    depth_stencil_state: ID3D11DepthStencilState,
}

impl<T> PipelineState<T> {
    fn new(
        device: &ID3D11Device,
        label: &'static str,
        shader_module: ShaderModule,
        buffer_size: usize,
        blend_state: ID3D11BlendState,
    ) -> Result<Self> {
        let vertex =
            create_vertex_shader(device, shader_bytes(shader_module, ShaderStage::Vertex)?)?;
        let fragment =
            create_fragment_shader(device, shader_bytes(shader_module, ShaderStage::Fragment)?)?;

        Ok(PipelineState {
            vertex,
            fragment,
            instances: StructuredBuffer::new(device, label, buffer_size)?,
            blend_state,
            depth_stencil_state: create_depth_stencil_state(device, D3D11_DEPTH_WRITE_MASK_ZERO)?,
        })
    }

    fn update_buffer(
        &mut self,
        device: &ID3D11Device,
        device_context: &ID3D11DeviceContext,
        data: &[T],
    ) -> Result<()> {
        self.instances.write(device, device_context, data)
    }

    fn draw_range(
        &self,
        device_context: &ID3D11DeviceContext,
        batch_params_buffer: &ID3D11Buffer,
        first_instance: u32,
        instance_count: u32,
    ) -> Result<()> {
        self.ensure_range(first_instance, instance_count)?;
        update_batch_start(device_context, batch_params_buffer, first_instance)?;
        set_pipeline_state(
            device_context,
            slice::from_ref(&self.instances.view),
            D3D_PRIMITIVE_TOPOLOGY_TRIANGLESTRIP,
            &self.vertex,
            &self.fragment,
            &self.blend_state,
            &self.depth_stencil_state,
        );
        unsafe {
            device_context.DrawInstanced(4, instance_count, 0, 0);
        }
        Ok(())
    }

    fn draw_range_with_texture(
        &self,
        device_context: &ID3D11DeviceContext,
        texture: &[Option<ID3D11ShaderResourceView>],
        batch_params_buffer: &ID3D11Buffer,
        sampler: &[Option<ID3D11SamplerState>],
        first_instance: u32,
        instance_count: u32,
    ) -> Result<()> {
        self.ensure_range(first_instance, instance_count)?;
        update_batch_start(device_context, batch_params_buffer, first_instance)?;
        set_pipeline_state(
            device_context,
            slice::from_ref(&self.instances.view),
            D3D_PRIMITIVE_TOPOLOGY_TRIANGLESTRIP,
            &self.vertex,
            &self.fragment,
            &self.blend_state,
            &self.depth_stencil_state,
        );
        unsafe {
            device_context.PSSetSamplers(0, Some(sampler));
            device_context.VSSetShaderResources(0, Some(texture));
            device_context.PSSetShaderResources(0, Some(texture));
            device_context.DrawInstanced(4, instance_count, 0, 0);
            let unbound = [None];
            device_context.VSSetShaderResources(0, Some(&unbound));
            device_context.PSSetShaderResources(0, Some(&unbound));
        }
        Ok(())
    }

    fn ensure_range(&self, first_instance: u32, instance_count: u32) -> Result<()> {
        anyhow::ensure!(
            first_instance as usize + instance_count as usize <= self.instances.capacity,
            "DirectX instance range exceeds the {} buffer",
            self.instances.label
        );
        Ok(())
    }
}

/// Draws opaque rectangles ahead of everything else, writing depth so that
/// later passes skip the pixels they cover.
struct OpaqueQuadPipeline {
    vertex: ID3D11VertexShader,
    fragment: ID3D11PixelShader,
    blend_state: ID3D11BlendState,
    depth_stencil_state: ID3D11DepthStencilState,
}

impl OpaqueQuadPipeline {
    fn new(device: &ID3D11Device) -> Result<Self> {
        let vertex = create_vertex_shader(
            device,
            shader_bytes(ShaderModule::OpaqueQuad, ShaderStage::Vertex)?,
        )?;
        let fragment = create_fragment_shader(
            device,
            shader_bytes(ShaderModule::OpaqueQuad, ShaderStage::Fragment)?,
        )?;
        Ok(OpaqueQuadPipeline {
            vertex,
            fragment,
            blend_state: create_opaque_blend_state(device)?,
            depth_stencil_state: create_depth_stencil_state(device, D3D11_DEPTH_WRITE_MASK_ALL)?,
        })
    }

    /// Draws every quad, last first. The vertex shader drops all but opaque
    /// rectangles.
    fn draw(
        &self,
        device_context: &ID3D11DeviceContext,
        quad_pipeline: &PipelineState<Quad>,
        batch_params_buffer: &ID3D11Buffer,
        quad_count: u32,
    ) -> Result<()> {
        if quad_count == 0 {
            return Ok(());
        }
        quad_pipeline.ensure_range(0, quad_count)?;
        // Drawing front to back lets the depth test skip pixels that a later
        // quad already covers.
        update_batch_start(device_context, batch_params_buffer, quad_count - 1)?;
        set_pipeline_state(
            device_context,
            slice::from_ref(&quad_pipeline.instances.view),
            D3D_PRIMITIVE_TOPOLOGY_TRIANGLESTRIP,
            &self.vertex,
            &self.fragment,
            &self.blend_state,
            &self.depth_stencil_state,
        );
        unsafe { device_context.DrawInstanced(4, quad_count, 0, 0) };
        Ok(())
    }
}

impl Drop for D3D11Renderer {
    fn drop(&mut self) {
        #[cfg(debug_assertions)]
        if let Some(devices) = &self.devices {
            report_live_objects(&devices.device).ok();
        }
    }
}

/// Attaches a window's composition swap chain to the window, if it uses DirectComposition.
fn create_direct_composition(
    resources: &DirectXResources,
    target: RenderTargetKind,
) -> Result<Option<DirectComposition>> {
    let RenderTargetKind::Window {
        hwnd,
        disable_direct_composition: false,
    } = target
    else {
        return Ok(None);
    };
    let swap_chain = resources
        .swap_chain
        .as_ref()
        .context("DirectComposition needs a swap chain")?;
    let composition = DirectComposition::new(hwnd).context("Creating DirectComposition")?;
    composition
        .set_swap_chain(swap_chain)
        .context("Setting swap chain for DirectComposition")?;
    Ok(Some(composition))
}

/// The color a window's frame starts from before the scene is drawn.
fn clear_color(background_appearance: WindowBackgroundAppearance) -> [f32; 4] {
    match background_appearance {
        WindowBackgroundAppearance::Opaque => [1.0f32; 4],
        _ => [0.0f32; 4],
    }
}

#[inline]
fn get_comp_device() -> Result<IDCompositionDevice> {
    Ok(unsafe { DCompositionCreateDevice(None::<&IDXGIDevice>)? })
}

/// Waits (for at most a quarter of a second) until the card has finished what was sent to it.
fn wait_until_idle(device: &ID3D11Device, context: &ID3D11DeviceContext) {
    use windows::Win32::Graphics::Direct3D11::{D3D11_QUERY_DESC, D3D11_QUERY_EVENT, ID3D11Query};
    let mut query: Option<ID3D11Query> = None;
    let desc = D3D11_QUERY_DESC {
        Query: D3D11_QUERY_EVENT,
        MiscFlags: 0,
    };
    if unsafe { device.CreateQuery(&desc, Some(&mut query)) }.is_err() {
        return;
    }
    let Some(query) = query else { return };
    unsafe { context.End(&query) };
    unsafe { context.Flush() };
    let started = std::time::Instant::now();
    loop {
        let mut done: u32 = 0;
        let answer = unsafe {
            context.GetData(
                &query,
                Some((&mut done as *mut u32).cast()),
                std::mem::size_of::<u32>() as u32,
                0,
            )
        };
        if answer.is_ok() && done != 0 {
            return;
        }
        if started.elapsed() > Duration::from_millis(250) {
            log::warn!("the card did not finish the first frame of the move in 250 ms");
            return;
        }
        std::thread::sleep(Duration::from_micros(300));
    }
}

fn create_swap_chain_for_composition(
    dxgi_factory: &IDXGIFactory6,
    device: &ID3D11Device,
    width: u32,
    height: u32,
) -> Result<IDXGISwapChain1> {
    let desc = DXGI_SWAP_CHAIN_DESC1 {
        Width: width,
        Height: height,
        Format: RENDER_TARGET_FORMAT,
        Stereo: false.into(),
        SampleDesc: DXGI_SAMPLE_DESC {
            Count: 1,
            Quality: 0,
        },
        BufferUsage: DXGI_USAGE_RENDER_TARGET_OUTPUT,
        BufferCount: BUFFER_COUNT as u32,
        // Composition SwapChains only support the DXGI_SCALING_STRETCH Scaling.
        Scaling: DXGI_SCALING_STRETCH,
        SwapEffect: DXGI_SWAP_EFFECT_FLIP_SEQUENTIAL,
        AlphaMode: DXGI_ALPHA_MODE_PREMULTIPLIED,
        Flags: SWAP_CHAIN_FLAGS.0 as u32,
    };
    Ok(unsafe { dxgi_factory.CreateSwapChainForComposition(device, &desc, None)? })
}

fn create_swap_chain(
    dxgi_factory: &IDXGIFactory6,
    device: &ID3D11Device,
    hwnd: HWND,
    width: u32,
    height: u32,
) -> Result<IDXGISwapChain1> {
    use windows::Win32::Graphics::Dxgi::DXGI_MWA_NO_ALT_ENTER;

    let desc = DXGI_SWAP_CHAIN_DESC1 {
        Width: width,
        Height: height,
        Format: RENDER_TARGET_FORMAT,
        Stereo: false.into(),
        SampleDesc: DXGI_SAMPLE_DESC {
            Count: 1,
            Quality: 0,
        },
        BufferUsage: DXGI_USAGE_RENDER_TARGET_OUTPUT,
        BufferCount: BUFFER_COUNT as u32,
        Scaling: DXGI_SCALING_NONE,
        SwapEffect: DXGI_SWAP_EFFECT_FLIP_SEQUENTIAL,
        AlphaMode: DXGI_ALPHA_MODE_IGNORE,
        Flags: SWAP_CHAIN_FLAGS.0 as u32,
    };
    let swap_chain =
        unsafe { dxgi_factory.CreateSwapChainForHwnd(device, hwnd, &desc, None, None) }?;
    unsafe { dxgi_factory.MakeWindowAssociation(hwnd, DXGI_MWA_NO_ALT_ENTER) }?;
    Ok(swap_chain)
}

#[inline]
fn create_resources(
    devices: &DirectXRendererDevices,
    swap_chain: Option<&IDXGISwapChain1>,
    width: u32,
    height: u32,
) -> Result<(
    ID3D11Texture2D,
    Option<ID3D11RenderTargetView>,
    ID3D11Texture2D,
    Option<ID3D11DepthStencilView>,
    D3D11_VIEWPORT,
)> {
    let (render_target, render_target_view) =
        create_render_target_and_its_view(swap_chain, &devices.device, width, height)?;
    let (depth_stencil_texture, depth_stencil_view) =
        create_depth_stencil_texture_and_view(&devices.device, width, height)?;
    let viewport = set_viewport(&devices.device_context, width as f32, height as f32);
    Ok((
        render_target,
        render_target_view,
        depth_stencil_texture,
        depth_stencil_view,
        viewport,
    ))
}

#[inline]
fn create_render_target_and_its_view(
    swap_chain: Option<&IDXGISwapChain1>,
    device: &ID3D11Device,
    width: u32,
    height: u32,
) -> Result<(ID3D11Texture2D, Option<ID3D11RenderTargetView>)> {
    let render_target: ID3D11Texture2D = match swap_chain {
        Some(swap_chain) => unsafe { swap_chain.GetBuffer(0) }?,
        None => {
            let desc = D3D11_TEXTURE2D_DESC {
                Width: width,
                Height: height,
                MipLevels: 1,
                ArraySize: 1,
                Format: RENDER_TARGET_FORMAT,
                SampleDesc: DXGI_SAMPLE_DESC {
                    Count: 1,
                    Quality: 0,
                },
                Usage: D3D11_USAGE_DEFAULT,
                BindFlags: D3D11_BIND_RENDER_TARGET.0 as u32,
                CPUAccessFlags: 0,
                MiscFlags: 0,
            };
            let mut texture = None;
            unsafe { device.CreateTexture2D(&desc, None, Some(&mut texture))? };
            texture.context("creating offscreen render target")?
        }
    };
    let mut render_target_view = None;
    unsafe { device.CreateRenderTargetView(&render_target, None, Some(&mut render_target_view))? };
    Ok((render_target, render_target_view))
}

#[inline]
fn set_viewport(device_context: &ID3D11DeviceContext, width: f32, height: f32) -> D3D11_VIEWPORT {
    let viewport = [D3D11_VIEWPORT {
        TopLeftX: 0.0,
        TopLeftY: 0.0,
        Width: width,
        Height: height,
        MinDepth: 0.0,
        MaxDepth: 1.0,
    }];
    unsafe { device_context.RSSetViewports(Some(&viewport)) };
    viewport[0]
}

#[inline]
fn create_depth_stencil_texture_and_view(
    device: &ID3D11Device,
    width: u32,
    height: u32,
) -> Result<(ID3D11Texture2D, Option<ID3D11DepthStencilView>)> {
    let texture = unsafe {
        let mut output = None;
        let desc = D3D11_TEXTURE2D_DESC {
            Width: width,
            Height: height,
            MipLevels: 1,
            ArraySize: 1,
            Format: DXGI_FORMAT_D32_FLOAT,
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            Usage: D3D11_USAGE_DEFAULT,
            BindFlags: D3D11_BIND_DEPTH_STENCIL.0 as u32,
            CPUAccessFlags: 0,
            MiscFlags: 0,
        };
        device.CreateTexture2D(&desc, None, Some(&mut output))?;
        output.unwrap()
    };
    let mut view = None;
    unsafe { device.CreateDepthStencilView(&texture, None, Some(&mut view))? };
    Ok((texture, view))
}

/// Whether `ClearView` works on this device (it came with Direct3D 11.1; an old driver may lack it).
fn can_clear_parts(device: &ID3D11Device) -> bool {
    let mut options = D3D11_FEATURE_DATA_D3D11_OPTIONS::default();
    // SAFETY: the pointer and the size are those of the structure this feature is answered in.
    unsafe {
        device.CheckFeatureSupport(
            D3D11_FEATURE_D3D11_OPTIONS,
            &mut options as *mut _ as *mut _,
            size_of::<D3D11_FEATURE_DATA_D3D11_OPTIONS>() as u32,
        )
    }
    .is_ok()
        && options.ClearView.as_bool()
}

#[inline]
fn create_rasterizer_state(device: &ID3D11Device) -> Result<ID3D11RasterizerState> {
    let desc = D3D11_RASTERIZER_DESC {
        FillMode: D3D11_FILL_SOLID,
        CullMode: D3D11_CULL_NONE,
        FrontCounterClockwise: false.into(),
        DepthBias: 0,
        DepthBiasClamp: 0.0,
        SlopeScaledDepthBias: 0.0,
        DepthClipEnable: true.into(),
        // (every frame sets the rectangle: the whole target, or what the frame changes)
        ScissorEnable: true.into(),
        MultisampleEnable: true.into(),
        AntialiasedLineEnable: false.into(),
    };
    let mut state = None;
    // SAFETY: the descriptor and output slot are valid for the duration of the call.
    unsafe { device.CreateRasterizerState(&desc, Some(&mut state))? };
    state.context("Creating rasterizer state returned no state")
}

// https://learn.microsoft.com/en-us/windows/win32/api/d3d11/ns-d3d11-d3d11_blend_desc
#[inline]
fn create_blend_state(device: &ID3D11Device) -> Result<ID3D11BlendState> {
    let mut desc = D3D11_BLEND_DESC::default();
    desc.RenderTarget[0].BlendEnable = true.into();
    desc.RenderTarget[0].BlendOp = D3D11_BLEND_OP_ADD;
    desc.RenderTarget[0].BlendOpAlpha = D3D11_BLEND_OP_ADD;
    desc.RenderTarget[0].SrcBlend = D3D11_BLEND_SRC_ALPHA;
    desc.RenderTarget[0].SrcBlendAlpha = D3D11_BLEND_ONE;
    desc.RenderTarget[0].DestBlend = D3D11_BLEND_INV_SRC_ALPHA;
    desc.RenderTarget[0].DestBlendAlpha = D3D11_BLEND_INV_SRC_ALPHA;
    desc.RenderTarget[0].RenderTargetWriteMask = D3D11_COLOR_WRITE_ENABLE_ALL.0 as u8;
    unsafe {
        let mut state = None;
        device.CreateBlendState(&desc, Some(&mut state))?;
        Ok(state.unwrap())
    }
}

#[inline]
fn create_opaque_blend_state(device: &ID3D11Device) -> Result<ID3D11BlendState> {
    let mut desc = D3D11_BLEND_DESC::default();
    desc.RenderTarget[0].BlendEnable = false.into();
    desc.RenderTarget[0].BlendOp = D3D11_BLEND_OP_ADD;
    desc.RenderTarget[0].BlendOpAlpha = D3D11_BLEND_OP_ADD;
    desc.RenderTarget[0].SrcBlend = D3D11_BLEND_ONE;
    desc.RenderTarget[0].SrcBlendAlpha = D3D11_BLEND_ONE;
    desc.RenderTarget[0].DestBlend = D3D11_BLEND_ZERO;
    desc.RenderTarget[0].DestBlendAlpha = D3D11_BLEND_ZERO;
    desc.RenderTarget[0].RenderTargetWriteMask = D3D11_COLOR_WRITE_ENABLE_ALL.0 as u8;
    unsafe {
        let mut state = None;
        device.CreateBlendState(&desc, Some(&mut state))?;
        Ok(state.unwrap())
    }
}

#[inline]
fn create_depth_stencil_state(
    device: &ID3D11Device,
    write_mask: D3D11_DEPTH_WRITE_MASK,
) -> Result<ID3D11DepthStencilState> {
    let stencil_op = D3D11_DEPTH_STENCILOP_DESC {
        StencilFailOp: D3D11_STENCIL_OP_KEEP,
        StencilDepthFailOp: D3D11_STENCIL_OP_KEEP,
        StencilPassOp: D3D11_STENCIL_OP_KEEP,
        StencilFunc: D3D11_COMPARISON_ALWAYS,
    };
    let desc = D3D11_DEPTH_STENCIL_DESC {
        DepthEnable: true.into(),
        DepthWriteMask: write_mask,
        DepthFunc: D3D11_COMPARISON_GREATER,
        StencilEnable: false.into(),
        StencilReadMask: D3D11_DEFAULT_STENCIL_READ_MASK as u8,
        StencilWriteMask: D3D11_DEFAULT_STENCIL_WRITE_MASK as u8,
        FrontFace: stencil_op,
        BackFace: stencil_op,
    };
    unsafe {
        let mut state = None;
        device.CreateDepthStencilState(&desc, Some(&mut state))?;
        Ok(state.unwrap())
    }
}

#[inline]
fn create_blend_state_for_subpixel_rendering(device: &ID3D11Device) -> Result<ID3D11BlendState> {
    let mut desc = D3D11_BLEND_DESC::default();
    desc.RenderTarget[0].BlendEnable = true.into();
    desc.RenderTarget[0].BlendOp = D3D11_BLEND_OP_ADD;
    desc.RenderTarget[0].BlendOpAlpha = D3D11_BLEND_OP_ADD;
    desc.RenderTarget[0].SrcBlend = D3D11_BLEND_SRC1_COLOR;
    desc.RenderTarget[0].DestBlend = D3D11_BLEND_INV_SRC1_COLOR;
    // It does not make sense to draw transparent subpixel-rendered text, since it cannot be meaningfully alpha-blended onto anything else.
    desc.RenderTarget[0].SrcBlendAlpha = D3D11_BLEND_ONE;
    desc.RenderTarget[0].DestBlendAlpha = D3D11_BLEND_ZERO;
    desc.RenderTarget[0].RenderTargetWriteMask =
        D3D11_COLOR_WRITE_ENABLE_ALL.0 as u8 & !D3D11_COLOR_WRITE_ENABLE_ALPHA.0 as u8;

    unsafe {
        let mut state = None;
        device.CreateBlendState(&desc, Some(&mut state))?;
        Ok(state.unwrap())
    }
}

#[inline]
fn create_vertex_shader(device: &ID3D11Device, bytes: &[u8]) -> Result<ID3D11VertexShader> {
    unsafe {
        let mut shader = None;
        device.CreateVertexShader(bytes, None, Some(&mut shader))?;
        Ok(shader.unwrap())
    }
}

#[inline]
fn create_fragment_shader(device: &ID3D11Device, bytes: &[u8]) -> Result<ID3D11PixelShader> {
    unsafe {
        let mut shader = None;
        device.CreatePixelShader(bytes, None, Some(&mut shader))?;
        Ok(shader.unwrap())
    }
}

#[inline]
fn create_constant_buffer<T>(device: &ID3D11Device) -> Result<Option<ID3D11Buffer>> {
    const { assert!(std::mem::size_of::<T>() != 0 && std::mem::size_of::<T>().is_multiple_of(16)) };
    let desc = D3D11_BUFFER_DESC {
        ByteWidth: std::mem::size_of::<T>() as u32,
        Usage: D3D11_USAGE_DYNAMIC,
        BindFlags: D3D11_BIND_CONSTANT_BUFFER.0 as u32,
        CPUAccessFlags: D3D11_CPU_ACCESS_WRITE.0 as u32,
        MiscFlags: 0,
        StructureByteStride: 0,
    };
    let mut buffer = None;
    unsafe { device.CreateBuffer(&desc, None, Some(&mut buffer)) }?;
    Ok(buffer)
}

#[inline]
fn create_buffer(
    device: &ID3D11Device,
    element_size: usize,
    buffer_size: usize,
) -> Result<ID3D11Buffer> {
    let byte_width = element_size
        .checked_mul(buffer_size)
        .and_then(|size| u32::try_from(size).ok())
        .context("structured buffer size overflows u32")?;
    let desc = D3D11_BUFFER_DESC {
        ByteWidth: byte_width,
        Usage: D3D11_USAGE_DYNAMIC,
        BindFlags: D3D11_BIND_SHADER_RESOURCE.0 as u32,
        CPUAccessFlags: D3D11_CPU_ACCESS_WRITE.0 as u32,
        MiscFlags: D3D11_RESOURCE_MISC_BUFFER_STRUCTURED.0 as u32,
        StructureByteStride: u32::try_from(element_size)
            .context("structured buffer stride overflows u32")?,
    };
    let mut buffer = None;
    unsafe { device.CreateBuffer(&desc, None, Some(&mut buffer)) }?;
    Ok(buffer.unwrap())
}

#[inline]
fn create_buffer_view(
    device: &ID3D11Device,
    buffer: &ID3D11Buffer,
) -> Result<Option<ID3D11ShaderResourceView>> {
    let mut view = None;
    unsafe { device.CreateShaderResourceView(buffer, None, Some(&mut view)) }?;
    Ok(view)
}

#[inline]
fn update_buffer<T>(
    device_context: &ID3D11DeviceContext,
    buffer: &ID3D11Buffer,
    data: &[T],
) -> Result<()> {
    unsafe {
        let mut dest = std::mem::zeroed();
        device_context.Map(buffer, 0, D3D11_MAP_WRITE_DISCARD, 0, Some(&mut dest))?;
        std::ptr::copy_nonoverlapping(data.as_ptr(), dest.pData as _, data.len());
        device_context.Unmap(buffer, 0);
    }
    Ok(())
}

#[inline]
fn update_batch_start(
    device_context: &ID3D11DeviceContext,
    buffer: &ID3D11Buffer,
    first_instance: u32,
) -> Result<()> {
    update_buffer(
        device_context,
        buffer,
        &[BatchParams {
            start_index: first_instance,
            _padding: [0; 3],
        }],
    )
}

#[inline]
fn set_pipeline_state(
    device_context: &ID3D11DeviceContext,
    buffer_view: &[Option<ID3D11ShaderResourceView>],
    topology: D3D_PRIMITIVE_TOPOLOGY,
    vertex_shader: &ID3D11VertexShader,
    fragment_shader: &ID3D11PixelShader,
    blend_state: &ID3D11BlendState,
    depth_stencil_state: &ID3D11DepthStencilState,
) {
    unsafe {
        device_context.VSSetShaderResources(1, Some(buffer_view));
        device_context.PSSetShaderResources(1, Some(buffer_view));
        device_context.IASetPrimitiveTopology(topology);
        device_context.VSSetShader(vertex_shader, None);
        device_context.PSSetShader(fragment_shader, None);
        device_context.OMSetBlendState(blend_state, None, 0xFFFFFFFF);
        device_context.OMSetDepthStencilState(depth_stencil_state, 0);
    }
}

#[cfg(debug_assertions)]
fn report_live_objects(device: &ID3D11Device) -> Result<()> {
    let debug_device: ID3D11Debug = device.cast()?;
    unsafe {
        debug_device.ReportLiveDeviceObjects(D3D11_RLDO_DETAIL)?;
    }
    Ok(())
}

const BUFFER_COUNT: usize = 3;

/// While a window is being resized its buffers are a multiple of this many pixels on a side.
const RESIZE_ROOM: u32 = 256;

/// After this long without another size the buffers fit the window again, also if the end of the
/// resizing is never told.
const RESIZE_REST: Duration = Duration::from_secs(1);

/// The longest side of a Direct3D 11 surface.
const MAX_SIDE: u32 = 16384;

/// The size of the buffers for a window of this size, which has buffers of the size `surface` now.
fn surface_for(window: (u32, u32), surface: (u32, u32), resizing: bool) -> (u32, u32) {
    if !resizing {
        return window;
    }
    if window.0 <= surface.0 && window.1 <= surface.1 {
        return surface;
    }
    let roomy = |side: u32| side.next_multiple_of(RESIZE_ROOM).min(MAX_SIDE);
    (roomy(window.0), roomy(window.1))
}

/// Every window swap chain is made, and resized, with a frame-latency waitable object (see
/// `FrameLatency`).
const SWAP_CHAIN_FLAGS: DXGI_SWAP_CHAIN_FLAG = DXGI_SWAP_CHAIN_FLAG_FRAME_LATENCY_WAITABLE_OBJECT;

/// The display's refresh period in microseconds, as the platform's vsync thread measured it (0:
/// not yet; 60 Hz is assumed). Bounds how long `present` waits for room in the swap chain.
static REFRESH_PERIOD_US: AtomicU32 = AtomicU32::new(0);

/// Tells the renderers the display's refresh period, so that presenting never waits for longer
/// than about one of them.
pub fn set_refresh_period(period: Duration) {
    REFRESH_PERIOD_US.store(
        period.as_micros().min(u32::MAX as u128) as u32,
        Ordering::Relaxed,
    );
}

/// How long to wait for room in a swap chain's queue: a little over one refresh period, and never
/// more than 20 ms.
fn room_wait_ms(refresh_period_us: u32) -> u32 {
    let period_us = if refresh_period_us == 0 {
        16_667
    } else {
        refresh_period_us
    };
    (period_us.div_ceil(1000) + 1).min(20)
}

/// A swap chain's frame-latency waitable object, with one frame allowed in its queue. It is
/// signalled when the frame presented last has been taken by the compositor, that is when a frame
/// presented now is shown at the next vblank.
struct FrameLatency(HANDLE);

impl FrameLatency {
    fn new(swap_chain: &IDXGISwapChain1) -> Option<Self> {
        let swap_chain = swap_chain.cast::<IDXGISwapChain2>().log_err()?;
        unsafe {
            swap_chain.SetMaximumFrameLatency(1).log_err()?;
            let handle = swap_chain.GetFrameLatencyWaitableObject();
            (!handle.is_invalid()).then_some(Self(handle))
        }
    }

    /// Waits for room in the queue, at most a little over one refresh period: true when there is
    /// room.
    fn wait(&self) -> bool {
        let wait_ms = room_wait_ms(REFRESH_PERIOD_US.load(Ordering::Relaxed));
        let room = unsafe { WaitForSingleObject(self.0, wait_ms) == WAIT_OBJECT_0 };
        if room {
            self.drain();
        }
        room
    }

    /// Takes away the signals left over. The object counts: a frame presented without a wait
    /// (the wait timed out) still signals when the compositor takes it, and each such signal
    /// would let every later frame queue behind one not yet shown, so the pointer's highlight
    /// trailed more the longer the window was used (rustyfiles issue 5966). With one frame
    /// allowed in the queue, one signal per wait is all there is to have.
    fn drain(&self) {
        // Bounded, so a handle that stays signalled cannot hold the UI thread.
        for _ in 0..16 {
            if unsafe { WaitForSingleObject(self.0, 0) } != WAIT_OBJECT_0 {
                break;
            }
        }
    }
}

impl Drop for FrameLatency {
    fn drop(&mut self) {
        unsafe { CloseHandle(self.0).log_err() };
    }
}

pub(crate) mod shader_resources {
    use anyhow::Result;

    #[derive(Copy, Clone, Debug, Eq, PartialEq)]
    pub(crate) enum ShaderModule {
        Quad,
        OpaqueQuad,
        Shadow,
        Underline,
        PathTile,
        MonochromeSprite,
        SubpixelSprite,
        PolychromeSprite,
    }

    #[derive(Copy, Clone, Debug, Eq, PartialEq)]
    pub(crate) enum ShaderStage {
        Vertex,
        Fragment,
    }

    macro_rules! compiled_shader {
        ($name:literal) => {
            include_bytes!(concat!(env!("OUT_DIR"), "/", $name, ".cso"))
        };
    }

    pub(crate) fn shader_bytes(module: ShaderModule, stage: ShaderStage) -> Result<&'static [u8]> {
        let bytes: &'static [u8] = match (module, stage) {
            (ShaderModule::Quad, ShaderStage::Vertex) => compiled_shader!("quad_vs"),
            (ShaderModule::Quad, ShaderStage::Fragment) => compiled_shader!("quad_ps"),
            (ShaderModule::OpaqueQuad, ShaderStage::Vertex) => compiled_shader!("opaque_quad_vs"),
            (ShaderModule::OpaqueQuad, ShaderStage::Fragment) => compiled_shader!("opaque_quad_ps"),
            (ShaderModule::Shadow, ShaderStage::Vertex) => compiled_shader!("shadow_vs"),
            (ShaderModule::Shadow, ShaderStage::Fragment) => compiled_shader!("shadow_ps"),
            (ShaderModule::Underline, ShaderStage::Vertex) => compiled_shader!("underline_vs"),
            (ShaderModule::Underline, ShaderStage::Fragment) => compiled_shader!("underline_ps"),
            (ShaderModule::PathTile, ShaderStage::Vertex) => compiled_shader!("path_tile_vs"),
            (ShaderModule::PathTile, ShaderStage::Fragment) => compiled_shader!("path_tile_ps"),
            (ShaderModule::MonochromeSprite, ShaderStage::Vertex) => {
                compiled_shader!("monochrome_sprite_vs")
            }
            (ShaderModule::MonochromeSprite, ShaderStage::Fragment) => {
                compiled_shader!("monochrome_sprite_ps")
            }
            (ShaderModule::SubpixelSprite, ShaderStage::Vertex) => {
                compiled_shader!("subpixel_sprite_vs")
            }
            (ShaderModule::SubpixelSprite, ShaderStage::Fragment) => {
                compiled_shader!("subpixel_sprite_ps")
            }
            (ShaderModule::PolychromeSprite, ShaderStage::Vertex) => {
                compiled_shader!("polychrome_sprite_vs")
            }
            (ShaderModule::PolychromeSprite, ShaderStage::Fragment) => {
                compiled_shader!("polychrome_sprite_ps")
            }
        };
        // The build script emits empty placeholders when it cannot run fxc.exe.
        anyhow::ensure!(
            !bytes.is_empty(),
            "gpui_renderer_d3d11 was built without compiled shaders; see build.rs"
        );
        Ok(bytes)
    }
}

#[cfg(test)]
mod resize_tests {
    use super::test_support::*;
    use super::*;
    use crate::directx_devices::DirectXDevices;

    #[test]
    fn a_window_at_rest_has_buffers_of_its_own_size() {
        assert_eq!(surface_for((1000, 700), (1, 1), false), (1000, 700));
        // Also after a resize that left some room, and for a smaller window.
        assert_eq!(surface_for((1000, 700), (1024, 768), false), (1000, 700));
        assert_eq!(surface_for((1000, 700), (1000, 700), false), (1000, 700));
    }

    #[test]
    fn buffers_are_kept_while_a_window_that_is_resized_fits_in() {
        assert_eq!(surface_for((999, 650), (1000, 700), true), (1000, 700));
        assert_eq!(surface_for((1000, 700), (1000, 700), true), (1000, 700));
        assert_eq!(surface_for((1024, 768), (1024, 768), true), (1024, 768));
    }

    #[test]
    fn a_window_that_outgrows_its_buffers_gets_some_room() {
        // One side is enough.
        assert_eq!(surface_for((1001, 700), (1000, 700), true), (1024, 768));
        assert_eq!(surface_for((1025, 700), (1024, 768), true), (1280, 768));
        assert_eq!(surface_for((3840, 2160), (1000, 700), true), (3840, 2304));
    }

    #[test]
    fn a_pull_over_a_thousand_pixels_makes_few_buffers() {
        let mut surface = (1000, 700);
        let mut made = 0;
        for step in 0..1000 {
            let next = surface_for((1000 + step, 700 + step / 2), surface, true);
            assert!(next.0 >= 1000 + step && next.1 >= 700 + step / 2);
            made += (next != surface) as u32;
            surface = next;
        }
        assert!(made < 10, "{made} times");
    }

    #[test]
    fn buffers_never_pass_the_limit_of_direct3d() {
        assert_eq!(
            surface_for((MAX_SIDE, 16300), (16000, 16000), true),
            (MAX_SIDE, MAX_SIDE)
        );
    }

    /// An opaque window is cleared to white, but not the room past it, which would flash at the
    /// edge of a window that grows.
    #[test]
    fn the_room_past_the_window_is_transparent() -> Result<()> {
        let _state = crate::hybrid::TEST_STATE.lock();
        let window = HiddenWindow::new()?;
        let mut renderer = renderer_on(&window, &DirectXDevices::create(true)?)?;
        let size = |width, height| gpui::size(DevicePixels(width), DevicePixels(height));
        renderer.resize(size(200, 100));
        renderer.set_resizing(true);
        renderer.resize(size(300, 120));
        assert_eq!(renderer.swap_chain_size(), (512, 256));
        // Smaller again: what the larger window had there is gone too.
        for (width, height) in [(300, 120), (280, 110)] {
            renderer.resize(size(width, height));
            renderer.render(&Scene::default(), [1.; 4])?;
            let image = renderer.read_render_target(WindowBackgroundAppearance::Transparent)?;
            let alpha = |x: i32, y: i32| image.as_bytes()[((y * 512 + x) * 4 + 3) as usize];
            assert_eq!(alpha(0, 0), 255);
            assert_eq!(alpha(width - 1, height - 1), 255);
            assert_eq!(alpha(width, 0), 0);
            assert_eq!(alpha(0, height), 0);
            assert_eq!(alpha(511, 255), 0);
        }
        assert!(renderer.fit_window());
        assert_eq!(renderer.swap_chain_size(), (280, 110));
        assert!(!renderer.fit_window());
        Ok(())
    }
}

#[cfg(test)]
mod frame_latency_tests {
    use super::{FrameLatency, room_wait_ms};

    #[test]
    fn signals_left_over_from_unwaited_frames_do_not_pile_up() {
        use windows::Win32::System::Threading::CreateSemaphoreW;
        // Three signals standing, as after two frames presented without a wait.
        let latency = FrameLatency(unsafe { CreateSemaphoreW(None, 3, 16, None) }.unwrap());
        assert!(latency.wait());
        assert!(!latency.wait());
    }

    #[test]
    fn presenting_waits_a_little_over_one_refresh_period_and_never_long() {
        // 60 Hz until the platform has measured the display.
        assert_eq!(room_wait_ms(0), 18);
        assert_eq!(room_wait_ms(16_667), 18);
        // 180 Hz: 5.6 ms, so 7 ms at most.
        assert_eq!(room_wait_ms(5_556), 7);
        // 300 Hz.
        assert_eq!(room_wait_ms(3_333), 5);
        // A slow display (30 Hz) or a nonsense period does not hold the UI thread for long.
        assert_eq!(room_wait_ms(33_333), 20);
        assert_eq!(room_wait_ms(u32::MAX), 20);
    }
}

#[cfg(test)]
mod frame_hold_tests {
    use super::*;
    use crate::directx_devices::DirectXDevices;

    fn renderer() -> Result<D3D11Renderer> {
        D3D11Renderer::new_offscreen(
            &DirectXDevices::create(true)?,
            FontRenderingParams {
                gamma_ratios: [1.0; 4],
                grayscale_enhanced_contrast: 1.0,
                subpixel_enhanced_contrast: 0.5,
                is_bgr: false,
            },
        )
    }

    #[test]
    fn a_hold_asks_for_frames_only_once_a_frame_was_left_undrawn() -> Result<()> {
        let mut renderer = renderer()?;
        renderer.hold_frames_for_upgrade(Duration::from_secs(60));
        assert!(!renderer.is_holding_frames());
        renderer.hold.as_mut().unwrap().skipped = true;
        assert!(renderer.is_holding_frames());
        // Not over: no forced frame yet, and the hold stays.
        assert!(!renderer.take_hold_ended());
        assert!(renderer.is_holding_frames());
        Ok(())
    }

    #[test]
    fn a_hold_that_ends_after_a_skipped_frame_asks_for_one_forced_frame() -> Result<()> {
        let mut renderer = renderer()?;
        renderer.hold_frames_for_upgrade(Duration::ZERO);
        renderer.hold.as_mut().unwrap().skipped = true;
        assert!(!renderer.is_holding_frames());
        assert!(renderer.take_hold_ended());
        // Once.
        assert!(!renderer.take_hold_ended());
        assert!(renderer.hold.is_none());
        Ok(())
    }

    #[test]
    fn a_hold_that_ends_with_nothing_skipped_needs_no_forced_frame() -> Result<()> {
        let mut renderer = renderer()?;
        renderer.hold_frames_for_upgrade(Duration::ZERO);
        assert!(!renderer.take_hold_ended());
        assert!(renderer.hold.is_none());
        Ok(())
    }
}

#[cfg(test)]
pub(crate) mod test_support {
    use super::*;
    use crate::directx_devices::DirectXDevices;
    use windows::Win32::UI::WindowsAndMessaging::{
        CreateWindowExW, DestroyWindow, WINDOW_EX_STYLE, WS_POPUP,
    };
    use windows::core::w;

    /// A window that is never shown: the renderer gets a swap chain and a DirectComposition
    /// visual for it, which is all the move needs.
    pub(crate) struct HiddenWindow(HWND);

    impl HiddenWindow {
        pub(crate) fn new() -> Result<Self> {
            let hwnd = unsafe {
                CreateWindowExW(
                    WINDOW_EX_STYLE(0),
                    w!("STATIC"),
                    w!(""),
                    WS_POPUP,
                    0,
                    0,
                    64,
                    64,
                    None,
                    None,
                    None,
                    None,
                )
            }?;
            Ok(Self(hwnd))
        }
    }

    impl Drop for HiddenWindow {
        fn drop(&mut self) {
            unsafe { DestroyWindow(self.0) }.ok();
        }
    }

    pub(crate) fn renderer_on(
        window: &HiddenWindow,
        devices: &DirectXDevices,
    ) -> Result<D3D11Renderer> {
        D3D11Renderer::new(
            window.0,
            devices,
            false,
            FontRenderingParams {
                gamma_ratios: [1.0; 4],
                grayscale_enhanced_contrast: 1.0,
                subpixel_enhanced_contrast: 0.5,
                is_bgr: false,
            },
            Arc::new(AtomicBool::new(false)),
        )
    }

    impl D3D11Renderer {
        /// Whether the renderer keeps the devices of a move it left until its first frame.
        pub(crate) fn is_waiting_to_commit(&self) -> bool {
            self.commit_pending && self.retired.is_some()
        }

        pub(crate) fn has_nothing_retired(&self) -> bool {
            !self.commit_pending && self.retired.is_none()
        }

        /// Makes the next move fail: the surface it would need is too large for any device.
        pub(crate) fn make_next_move_fail(&mut self) {
            self.width = 1 << 28;
            self.height = 1 << 28;
        }
    }
}

#[cfg(test)]
mod release_tests {
    use super::test_support::*;
    use super::*;
    use crate::directx_devices::DirectXDevices;
    use std::ffi::c_void;
    use std::sync::atomic::Ordering;
    use windows::Win32::Graphics::Direct3D::ID3DDestructionNotifier;

    unsafe extern "system" fn device_destroyed(context: *mut c_void) {
        unsafe { &*(context as *const AtomicBool) }.store(true, Ordering::SeqCst);
    }

    /// Calls `device_destroyed` with the returned flag when `device` is destroyed (its last
    /// reference let go).
    fn watch_destruction(device: &ID3D11Device) -> Result<&'static AtomicBool> {
        let flag: &'static AtomicBool = Box::leak(Box::new(AtomicBool::new(false)));
        let notifier: ID3DDestructionNotifier = windows::core::Interface::cast(device)?;
        unsafe {
            notifier.RegisterDestructionCallback(
                Some(device_destroyed),
                flag as *const AtomicBool as *const c_void,
            )
        }?;
        Ok(flag)
    }

    fn destroyed_within(flag: &AtomicBool, wait: Duration) -> bool {
        let started = std::time::Instant::now();
        while started.elapsed() < wait {
            if flag.load(Ordering::SeqCst) {
                return true;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        flag.load(Ordering::SeqCst)
    }

    /// After a move nothing of the devices the window left is alive: the renderer, the atlas and
    /// the window's visual hold no reference to them (what the interface keeps in memory after
    /// the fast start is WARP's own, which it does not give back: see `FORK.md`).
    #[test]
    fn nothing_of_the_old_devices_is_alive_after_a_move() -> Result<()> {
        let _state = crate::hybrid::TEST_STATE.lock();
        let window = HiddenWindow::new()?;
        let new = DirectXDevices::create(true)?;
        let mut renderer;
        let destroyed;
        {
            let old = DirectXDevices::create(true)?;
            destroyed = watch_destruction(&old.device)?;
            renderer = renderer_on(&window, &old)?;
        }
        assert!(!destroyed.load(Ordering::SeqCst));
        renderer.switch_devices(&new)?;
        assert!(renderer.is_waiting_to_commit());
        renderer.commit_new_swap_chain()?;
        assert!(
            destroyed_within(destroyed, Duration::from_secs(2)),
            "the old device is still alive after the move"
        );
        Ok(())
    }
}

#[cfg(test)]
mod move_tests {
    use super::test_support::*;
    use super::*;
    use crate::directx_devices::DirectXDevices;

    #[test]
    fn a_move_that_cannot_be_made_leaves_the_window_on_its_devices() -> Result<()> {
        let _state = crate::hybrid::TEST_STATE.lock();
        let window = HiddenWindow::new()?;
        let old = DirectXDevices::create(true)?;
        let new = DirectXDevices::create(true)?;
        let mut renderer = renderer_on(&window, &old)?;
        assert!(renderer.direct_composition.is_some());
        renderer.make_next_move_fail();
        renderer.switch_devices(&new)?;
        assert!(renderer.uses_devices(&old));
        assert!(renderer.has_nothing_retired());
        assert!(!renderer.skip_draws);
        Ok(())
    }
}
