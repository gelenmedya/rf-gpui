#![cfg(target_os = "windows")]
#![doc = include_str!("../README.md")]

mod directx_atlas;
mod directx_devices;
mod directx_renderer;
#[cfg(any(test, feature = "headless-renderer"))]
mod headless;
pub mod hybrid;
mod start_trace;

use parking_lot::Mutex;
use std::sync::{
    Arc, OnceLock,
    atomic::{AtomicBool, Ordering},
};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use windows::Win32::Foundation::HWND;

use directx_devices::{
    DirectXDevices, software_rendering_requested, try_to_recover_from_device_lost,
};
pub use directx_devices::{gpu_device_ms, software_rendering};
pub use directx_renderer::{D3D11Renderer, set_refresh_period};
#[cfg(any(test, feature = "headless-renderer"))]
pub use headless::D3D11HeadlessRenderer;
pub use hybrid::set_software_rendering;
pub use start_trace::{mark as start_mark, mark_once as start_mark_once};

/// Text rendering preferences used by the D3D11 glyph shaders.
#[derive(Clone, Copy)]
pub struct FontRenderingParams {
    pub gamma_ratios: [f32; 4],
    pub grayscale_enhanced_contrast: f32,
    pub subpixel_enhanced_contrast: f32,
    pub is_bgr: bool,
}

/// The first DirectX devices, being made on a helper thread.
///
/// A program that starts one of these at the top of its start-up and hands it to
/// [`D3D11Session::with_early_devices`] when it needs the devices has the device made while it sets
/// up the rest (the text system and the platform window each take about as long as a discrete
/// card's device, so the two used to add up). The hand-off waits for the thread, so nothing can
/// draw before the device exists, and the thread only makes devices: it waits for nothing the
/// starting thread holds.
pub struct EarlyDevices {
    first: JoinHandle<Result<DirectXDevices>>,
    /// With the fast start (`hybrid::set_fast_start`): the card's devices, made beside the WARP
    /// ones in `first`.
    hardware: Option<JoinHandle<Result<DirectXDevices>>>,
}

impl EarlyDevices {
    /// Starts making the devices. `None` when the thread cannot be started: the devices are then
    /// made where they are asked for, as without this.
    pub fn start() -> Option<Self> {
        let fast = hybrid::fast_start_wanted();
        if fast {
            hybrid::note_fast_start_begins();
        }
        // The card's thread starts when WARP's device is made (`warp_made`). WHY: creating the
        // card's device holds something WARP's creation needs too (WARP's device was made 110 ms
        // late in about a fifth of the starts, right after the card's, which cost the first frame
        // that much), and which thread got there first was luck.
        let (warp_made, card_may_begin) = std::sync::mpsc::channel::<()>();
        let first = std::thread::Builder::new()
            .name("gpui-devices".into())
            .spawn(move || {
                start_trace::mark("device thread begins");
                if fast {
                    // The first frames are drawn by WARP, which is ready in a few milliseconds.
                    let devices = DirectXDevices::create(true);
                    // (also when it failed: the card's must not wait for ever)
                    let _ = warp_made.send(());
                    devices
                } else {
                    let devices = DirectXDevices::new();
                    if let Ok(devices) = &devices {
                        crate::directx_renderer::warm_up_composition_swap_chain(devices);
                    }
                    devices
                }
            })
            .ok()?;
        let hardware = fast
            .then(|| {
                std::thread::Builder::new()
                    .name("gpui-devices-card".into())
                    .spawn(move || {
                        // (a closed channel, the WARP thread gone, is as good as a message)
                        let _ = card_may_begin.recv();
                        start_trace::mark("card device thread begins");
                        let devices = DirectXDevices::create(false);
                        if let Ok(devices) = &devices {
                            crate::directx_renderer::warm_up_composition_swap_chain(devices);
                        }
                        start_trace::mark("card device thread ends");
                        // (the frame thread may be parked: it moves the windows now)
                        hybrid::notify();
                        devices
                    })
                    .ok()
            })
            .flatten();
        Some(Self { first, hardware })
    }

    /// The first devices, and the card's when they are still to come (the interface is to move to
    /// them).
    fn finish(self) -> Result<(DirectXDevices, Option<JoinHandle<Result<DirectXDevices>>>)> {
        start_trace::mark("devices join begins");
        let joined = self.first.join();
        start_trace::mark("devices taken over");
        match joined {
            // (a request for software rendering that came after the thread started)
            Ok(Ok(devices)) if devices.software || !software_rendering_requested() => {
                // One line per start, so that a log says which device drew the first frame and
                // which way the start went.
                log::info!(
                    "start: first devices are {} ({}), {}",
                    if devices.software { "WARP" } else { "the card" },
                    if self.hardware.is_some() {
                        "fast start: the card's devices are made meanwhile"
                    } else if devices.software {
                        "software rendering asked for"
                    } else {
                        "normal start: the first window waits for the card's device"
                    },
                    match hybrid::gpu_device_ms() {
                        Some(ms) => format!("the card's device took {ms} ms"),
                        None => "the card's device is not made yet".to_string(),
                    }
                );
                Ok((devices, self.hardware))
            }
            Ok(Ok(_)) => Ok((DirectXDevices::new()?, None)),
            // Failed, or panicked, on the helper thread: once more here, as without the helper.
            Ok(Err(err)) => {
                log::warn!("the early DirectX devices failed ({err:#}); trying again");
                Ok((DirectXDevices::new()?, None))
            }
            Err(_) => {
                log::warn!("the early DirectX devices panicked; trying again");
                Ok((DirectXDevices::new()?, None))
            }
        }
    }
}

/// The devices of a session: made already, or still being made on a helper thread, in which case
/// the first one who needs them waits for the thread (and nobody else does).
struct DeviceSlot {
    devices: OnceLock<DirectXDevices>,
    early: Mutex<Option<EarlyDevices>>,
    /// The card's devices, still being made while WARP's are in use (the fast start). The frame
    /// thread takes them once and moves the windows when they are made.
    upgrade: Mutex<Option<JoinHandle<Result<DirectXDevices>>>>,
    /// The card's devices are being made and the windows are to move to them: set when the first
    /// ones are taken over (the frame thread takes `upgrade` at once, so this stays for whoever
    /// asks later) and cleared by `planned_move` as soon as it is known that no move will come
    /// (the card cannot make devices, or is not wanted any more). A hold on frames that outlives
    /// that makes every window made later skip its frames for 300 ms for nothing.
    upgrade_started: AtomicBool,
}

impl DeviceSlot {
    fn ready(devices: DirectXDevices) -> Arc<Self> {
        devices.note_in_use();
        Arc::new(Self {
            devices: OnceLock::from(devices),
            early: Mutex::new(None),
            upgrade: Mutex::new(None),
            upgrade_started: AtomicBool::new(false),
        })
    }

    fn pending(early: EarlyDevices) -> Arc<Self> {
        Arc::new(Self {
            devices: OnceLock::new(),
            early: Mutex::new(Some(early)),
            upgrade: Mutex::new(None),
            upgrade_started: AtomicBool::new(false),
        })
    }

    /// The devices if they are made; never waits.
    fn try_get(&self) -> Option<&DirectXDevices> {
        self.devices.get()
    }

    /// The devices, waiting for the helper thread when they are not made yet.
    fn get(&self) -> Result<&DirectXDevices> {
        if let Some(devices) = self.devices.get() {
            return Ok(devices);
        }
        let mut early = self.early.lock();
        if let Some(devices) = self.devices.get() {
            return Ok(devices);
        }
        let (made, upgrade) = match early.take() {
            Some(early) => early.finish(),
            None => DirectXDevices::new().map(|devices| (devices, None)),
        }
        .context("Creating DirectX devices")?;
        self.upgrade_started
            .store(upgrade.is_some(), Ordering::Relaxed);
        *self.upgrade.lock() = upgrade;
        made.note_in_use();
        Ok(self.devices.get_or_init(|| made))
    }
}

/// Shared D3D11 devices for windows in one graphics session.
#[derive(Clone)]
pub struct D3D11Session {
    devices: Arc<DeviceSlot>,
    disable_direct_composition: bool,
    invalidate_devices: Arc<AtomicBool>,
    /// These devices replace working ones on purpose (a move between the card and WARP): windows
    /// keep showing their last frame until the first of the new devices is complete. False for the
    /// devices that follow a lost one, which leave nothing to show.
    planned: bool,
}

impl D3D11Session {
    /// Creates the device set shared by the windows of a platform instance.
    pub fn new(disable_direct_composition: bool) -> Result<Self> {
        Self::with_early_devices(None, disable_direct_composition)
    }

    /// Like [`new`](Self::new), taking the devices from `early` (waiting for them) when given.
    pub fn with_early_devices(
        early: Option<EarlyDevices>,
        disable_direct_composition: bool,
    ) -> Result<Self> {
        // With a helper thread the devices are taken over when a window's renderer is made (or
        // anything else asks for them), not here: the application's own start-up, the window and
        // the first scene are made while the thread still works.
        let devices = match early {
            Some(early) => DeviceSlot::pending(early),
            None => DeviceSlot::ready(DirectXDevices::new().context("Creating DirectX devices")?),
        };
        Ok(Self {
            devices,
            disable_direct_composition,
            invalidate_devices: Arc::new(AtomicBool::new(false)),
            planned: false,
        })
    }

    /// Whether this session's devices came from a planned move (see `planned`), not a lost device.
    pub fn is_planned_switch(&self) -> bool {
        self.planned
    }

    /// Whether windows need a DirectComposition presentation target.
    pub fn uses_direct_composition(&self) -> bool {
        !self.disable_direct_composition
    }

    /// Whether `renderer` draws with this session's devices, that is, was not made (or left
    /// behind) by a replacement of the devices.
    pub fn renderer_is_current(&self, renderer: &D3D11Renderer) -> bool {
        self.devices
            .try_get()
            .is_some_and(|devices| renderer.uses_devices(devices))
    }

    /// Creates the renderer for a window with the platform's font preferences.
    pub fn create_renderer(
        &self,
        hwnd: HWND,
        font_params: FontRenderingParams,
    ) -> Result<D3D11Renderer> {
        let devices = self.devices.get()?;
        let mut renderer = D3D11Renderer::new(
            hwnd,
            devices,
            self.disable_direct_composition,
            font_params,
            self.invalidate_devices.clone(),
        )
        .context("Creating DirectX renderer")?;
        if devices.software && self.devices.upgrade_started.load(Ordering::Relaxed) {
            renderer.hold_frames_for_upgrade(hybrid::UPGRADE_WAIT);
        }
        Ok(renderer)
    }

    /// Rebuilds one window's resources using the recovered session's devices. `presentable` is
    /// whether the window's contents can reach the screen right now (shown, not minimized, not on
    /// another desktop).
    pub fn recover_renderer(&self, renderer: &mut D3D11Renderer, presentable: bool) -> Result<()> {
        let devices = self.devices.get()?;
        // A planned move keeps the old devices alive until the window has drawn a frame on the new
        // ones, and a window that is not presented draws none (a dock's hidden pop-ups): it would
        // hold the card it was to leave, and its buffers, until it is shown. Nobody sees such a
        // window, so it is rebuilt at once, as after a lost device, and drawn when it is shown.
        if self.planned && presentable {
            renderer.switch_devices(devices)
        } else {
            renderer.handle_device_lost(devices)
        }
    }

    /// True for snapshots of the same session, including after device replacement.
    pub fn same_session(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.invalidate_devices, &other.invalidate_devices)
    }

    /// Returns a check for the frame thread. On device loss the callback receives
    /// the replacement session snapshot to install before drawing again. The same check moves the
    /// interface between the card and WARP when `hybrid` wants the other one: the devices are made
    /// on a helper thread, and the callback gets a snapshot with [`is_planned_switch`] set.
    ///
    /// [`is_planned_switch`]: Self::is_planned_switch
    pub fn device_monitor(
        &self,
        on_recovered: impl Fn(&D3D11Session) + Send + 'static,
    ) -> impl FnMut() -> Result<()> + Send + 'static {
        let mut graphics = self.clone();
        // A test's way to run the recovery without losing a device: every so many milliseconds
        // (`GPUI_TEST_DEVICE_LOST_MS`). The clock is not read when the variable is not set.
        let test_lost_every = std::env::var("GPUI_TEST_DEVICE_LOST_MS")
            .ok()
            .and_then(|value| value.trim().parse::<u64>().ok())
            .map(Duration::from_millis);
        let mut test_lost_at = std::time::Instant::now();
        // The planned move: the other devices being made, and when a failed attempt may be made
        // again.
        let mut moving: Option<DevicesBeingMade> = None;
        let mut retry_at: Option<Instant> = None;
        let flip_every = hybrid::flip_every();
        let mut flipped_at = Instant::now();
        move || {
            // (devices still being made have nothing to lose)
            let Some(devices) = graphics.devices.try_get() else {
                return Ok(());
            };
            let device_lost = unsafe { devices.device.GetDeviceRemovedReason() };
            let invalidated = graphics.invalidate_devices.swap(false, Ordering::Acquire);
            let test_lost = test_lost_every.is_some_and(|every| {
                let due = test_lost_at.elapsed() >= every;
                if due {
                    test_lost_at = std::time::Instant::now();
                }
                due
            });
            if let Err(error) = device_lost {
                log::error!("DirectX device lost detected: {error:?}");
            } else if !(invalidated || test_lost) {
                if flip_every.is_some_and(|every| flipped_at.elapsed() >= every) {
                    flipped_at = Instant::now();
                    hybrid::flip_now();
                }
                let software = devices.software;
                if let Some(new_devices) =
                    graphics.planned_move(software, &mut moving, &mut retry_at)
                {
                    hybrid::note_switch();
                    log::info!(
                        "the interface moved to the {}",
                        if new_devices.software {
                            "CPU (WARP)"
                        } else {
                            "graphics card"
                        }
                    );
                    start_trace::mark("move: new devices handed to the windows");
                    graphics.devices = DeviceSlot::ready(new_devices);
                    graphics.planned = true;
                    on_recovered(&graphics);
                    start_trace::mark("move: windows told");
                    hybrid::forget_frames();
                }
                return Ok(());
            }

            // Recreating the device too soon after loss can leave windows blank.
            std::thread::sleep(Duration::from_millis(350));
            graphics.devices = DeviceSlot::ready(try_to_recover_from_device_lost(|| {
                DirectXDevices::new()
                    .context("Failed to recreate new DirectX devices after device lost")
            })?);
            graphics.planned = false;
            log::info!("DirectX devices successfully recreated.");

            on_recovered(&graphics);
            Ok(())
        }
    }

    /// One look at the planned move: starts making the other devices when `hybrid` wants them,
    /// and gives them when they are made and still wanted.
    fn planned_move(
        &self,
        software_in_use: bool,
        moving: &mut Option<DevicesBeingMade>,
        retry_at: &mut Option<Instant>,
    ) -> Option<DirectXDevices> {
        let wanted = hybrid::wanted_software();
        if wanted && software_in_use {
            // The card is not wanted (the application chose the CPU after the start, or there is
            // no card): the first devices are the ones to keep, and nothing is to be waited for.
            self.devices.upgrade_started.store(false, Ordering::Relaxed);
        }
        if moving.is_none() {
            // (the fast start: the card's devices were started with the first ones)
            *moving = self
                .devices
                .upgrade
                .lock()
                .take()
                .map(|thread| DevicesBeingMade {
                    thread,
                    software: false,
                });
        }
        if moving.is_none() && wanted != software_in_use {
            if retry_at.is_some_and(|at| Instant::now() < at) {
                return None;
            }
            *moving = DevicesBeingMade::start(wanted);
        }
        if !moving.as_ref().is_some_and(DevicesBeingMade::is_finished) {
            return None;
        }
        // (the fast start: the first frame is WARP's, however early the card is ready)
        if software_in_use && hybrid::first_frame_pending() {
            return None;
        }
        let made = moving.take()?;
        let software = made.software;
        let devices = match made.thread.join() {
            Ok(Ok(devices)) => devices,
            Ok(Err(err)) => {
                log::warn!("the devices for the move could not be made: {err:#}");
                self.devices.upgrade_started.store(false, Ordering::Relaxed);
                *retry_at = Some(Instant::now() + Duration::from_secs(30));
                return None;
            }
            Err(_) => {
                log::warn!("the devices for the move could not be made (the thread panicked)");
                self.devices.upgrade_started.store(false, Ordering::Relaxed);
                *retry_at = Some(Instant::now() + Duration::from_secs(30));
                return None;
            }
        };
        if devices.software != software {
            // Asked for the card's and given WARP's: there is no card to move to.
            hybrid::note_hardware_unavailable();
            self.devices.upgrade_started.store(false, Ordering::Relaxed);
            return None;
        }
        // (the wish may have changed while they were made: they are dropped, and the next look
        // starts again)
        let still_wanted = devices.software == hybrid::wanted_software();
        if !still_wanted {
            self.devices.upgrade_started.store(false, Ordering::Relaxed);
        }
        still_wanted.then_some(devices)
    }
}

/// The devices of a planned move, being made on a helper thread.
struct DevicesBeingMade {
    thread: JoinHandle<Result<DirectXDevices>>,
    /// Which kind they are meant to be.
    software: bool,
}

impl DevicesBeingMade {
    fn start(software: bool) -> Option<Self> {
        std::thread::Builder::new()
            .name("gpui-devices-move".into())
            .spawn(move || {
                let started = Instant::now();
                let devices = DirectXDevices::create(software);
                if let Ok(devices) = &devices {
                    crate::directx_renderer::warm_up_composition_swap_chain(devices);
                }
                log::info!(
                    "{} devices for the move made in {:?}",
                    if software { "WARP" } else { "hardware" },
                    started.elapsed()
                );
                // (the frame thread may be parked: it takes them over now, not at its next look)
                hybrid::notify();
                devices
            })
            .ok()
            .map(|thread| Self { thread, software })
    }

    fn is_finished(&self) -> bool {
        self.thread.is_finished()
    }
}

#[cfg(test)]
mod early_devices_tests {
    use super::*;

    #[test]
    fn devices_made_on_a_helper_thread_come_to_the_session() -> Result<()> {
        let _state = hybrid::TEST_STATE.lock();
        let early = EarlyDevices::start().expect("a thread can be started");
        let session = D3D11Session::with_early_devices(Some(early), false)?;
        // The hand-off waited for the thread: the device exists and works.
        unsafe { session.devices.get()?.device.GetDeviceRemovedReason() }?;
        assert!(session.uses_direct_composition());
        Ok(())
    }

    /// A session on WARP that is told the card's devices are being made, the handle being
    /// `upgrade`.
    fn session_waiting_for(upgrade: JoinHandle<Result<DirectXDevices>>) -> Result<D3D11Session> {
        let session = D3D11Session::with_early_devices(None, false)?;
        session
            .devices
            .upgrade_started
            .store(true, Ordering::Relaxed);
        *session.devices.upgrade.lock() = Some(upgrade);
        Ok(session)
    }

    /// Looks at the planned move until the card's devices are taken over or given up.
    fn look_until_settled(session: &D3D11Session, software_in_use: bool) -> Option<DirectXDevices> {
        let mut moving = None;
        let mut retry_at = None;
        for _ in 0..500 {
            if let Some(devices) = session.planned_move(software_in_use, &mut moving, &mut retry_at)
            {
                return Some(devices);
            }
            if moving.is_none() {
                return None;
            }
            std::thread::sleep(Duration::from_millis(2));
        }
        panic!("the card's devices were never settled");
    }

    #[test]
    fn the_hold_on_frames_ends_when_the_card_cannot_make_its_devices() -> Result<()> {
        let _state = hybrid::TEST_STATE.lock();
        let session = session_waiting_for(std::thread::spawn(|| {
            Err(anyhow::anyhow!("no card in this test"))
        }))?;
        assert!(look_until_settled(&session, true).is_none());
        // Windows made from now on have nothing to wait for.
        assert!(!session.devices.upgrade_started.load(Ordering::Relaxed));
        Ok(())
    }

    #[test]
    fn the_card_waits_for_the_first_frame_of_the_fast_start() -> Result<()> {
        let _state = hybrid::TEST_STATE.lock();
        // (a card that was ready before the window drew anything, the case that made the first
        // frame the card's in some starts and WARP's in others)
        hybrid::note_fast_start_begins();
        let session = session_waiting_for(std::thread::spawn(|| DirectXDevices::create(false)))?;
        let (mut moving, mut retry_at) = (None, None);
        for _ in 0..200 {
            std::thread::sleep(Duration::from_millis(2));
            assert!(
                session
                    .planned_move(true, &mut moving, &mut retry_at)
                    .is_none(),
                "the card took over before the first frame"
            );
        }
        assert!(
            moving.is_some(),
            "the devices made are kept for after the first frame"
        );
        hybrid::note_first_frame();
        // (taken over now; a machine with no card has nothing to take, which also settles it)
        session.planned_move(true, &mut moving, &mut retry_at);
        assert!(
            moving.is_none(),
            "the devices are not taken after the first frame"
        );
        Ok(())
    }

    #[test]
    fn the_hold_on_frames_ends_when_the_card_is_not_wanted_any_more() -> Result<()> {
        let _state = hybrid::TEST_STATE.lock();
        let _mode = hybrid::TestMode::set(hybrid::RendererMode::Cpu);
        // (what the application does after the start when the user chose the CPU renderer: the
        // card's devices are still being made, and are of no use)
        let (release, wait) = std::sync::mpsc::channel::<()>();
        let session = session_waiting_for(std::thread::spawn(move || {
            wait.recv().ok();
            Err(anyhow::anyhow!("not made in this test"))
        }))?;
        let (mut moving, mut retry_at) = (None, None);
        assert!(
            session
                .planned_move(true, &mut moving, &mut retry_at)
                .is_none()
        );
        assert!(!session.devices.upgrade_started.load(Ordering::Relaxed));
        drop(release);
        Ok(())
    }

    /// A session whose devices came from a planned move, and a renderer on other devices.
    fn moved_session_and_renderer(
        window: &crate::directx_renderer::test_support::HiddenWindow,
    ) -> Result<(D3D11Session, D3D11Renderer)> {
        let mut session = D3D11Session::with_early_devices(None, false)?;
        session.planned = true;
        let renderer = crate::directx_renderer::test_support::renderer_on(
            window,
            &DirectXDevices::create(true)?,
        )?;
        Ok((session, renderer))
    }

    #[test]
    fn a_shown_window_keeps_its_old_devices_until_its_first_frame_on_the_new_ones() -> Result<()> {
        let _state = hybrid::TEST_STATE.lock();
        let window = crate::directx_renderer::test_support::HiddenWindow::new()?;
        let (session, mut renderer) = moved_session_and_renderer(&window)?;
        session.recover_renderer(&mut renderer, true)?;
        assert!(session.renderer_is_current(&renderer));
        assert!(renderer.is_waiting_to_commit());
        Ok(())
    }

    #[test]
    fn a_window_that_is_not_presented_lets_go_of_its_old_devices_at_once() -> Result<()> {
        let _state = hybrid::TEST_STATE.lock();
        let window = crate::directx_renderer::test_support::HiddenWindow::new()?;
        let (session, mut renderer) = moved_session_and_renderer(&window)?;
        session.recover_renderer(&mut renderer, false)?;
        assert!(session.renderer_is_current(&renderer));
        assert!(renderer.has_nothing_retired());
        Ok(())
    }
}
