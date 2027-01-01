use super::{inspect_window_on, with_custom_title_bar};
use crate::WindowsPlatform;
use futures::{FutureExt, StreamExt, channel::mpsc};
use gpui::{
    App, Bounds, DispatchEventResult, InputHandler, MouseButton, Pixels, PlatformInput,
    PlatformInputHandler, Point, ScrollDelta, ScrollSource, TouchPhase, UTF16Selection, Window,
    WindowBounds, point, px,
};
use std::{
    cell::{Cell, RefCell},
    ops::Range,
    rc::Rc,
};
use windows::Win32::{
    Foundation::{E_INVALIDARG, E_NOTIMPL, LPARAM, POINT, RECT, WPARAM},
    Graphics::{DirectManipulation::*, Gdi::ClientToScreen},
    UI::{
        Input::KeyboardAndMouse::{GetCapture, VK_F8},
        WindowsAndMessaging::*,
    },
};
use windows_core::Interface;

#[test]
fn function_key_messages_reach_the_window_in_order() -> anyhow::Result<()> {
    let platform = Rc::new(WindowsPlatform::for_window_tests()?);
    let (down, up) = inspect_window_on(
        platform.clone(),
        WindowBounds::Windowed,
        None,
        async move |_, hwnd, _| {
            let (send, mut received) = mpsc::unbounded();
            let inner = platform.window_for_test(hwnd).unwrap();
            inner.state.callbacks.input.set(Some(Box::new(move |event| {
                if matches!(event, PlatformInput::KeyDown(_) | PlatformInput::KeyUp(_)) {
                    let _ = send.unbounded_send(event);
                }
                DispatchEventResult {
                    propagate: false,
                    default_prevented: false,
                }
            })));
            // Key down goes through the message loop's accelerator translation.
            let key = WPARAM(VK_F8.0.into());
            let down = 1 | (0x42 << 16);
            // SAFETY: Both messages target a live test HWND and carry only values.
            unsafe {
                PostMessageW(Some(hwnd), WM_KEYDOWN, key, LPARAM(down)).unwrap();
                PostMessageW(Some(hwnd), WM_KEYUP, key, LPARAM(down | (3 << 30))).unwrap();
            }
            (received.next().await, received.next().await)
        },
    )?;
    assert!(
        matches!(down, Some(PlatformInput::KeyDown(event)) if event.keystroke.key == "f8" && !event.is_held)
    );
    assert!(matches!(up, Some(PlatformInput::KeyUp(event)) if event.keystroke.key == "f8"));
    Ok(())
}

#[test]
fn client_drag_captures_until_release_and_wheels_use_screen_coordinates() -> anyhow::Result<()> {
    let (captured, released, events, scale) =
        with_custom_title_bar(|window, hwnd, _, platform| {
            // The test counts the wheel messages one by one; the fork's smooth scrolling plays a
            // notch out over later frames (the lock on the desktop keeps other tests off meanwhile).
            let smooth_scroll =
                crate::SMOOTH_SCROLL.swap(false, std::sync::atomic::Ordering::Relaxed);
            let inner = platform.window_for_test(hwnd).unwrap();
            let events = Rc::new(RefCell::new(Vec::new()));
            inner.state.callbacks.input.set(Some(Box::new({
                let events = events.clone();
                move |event| {
                    events.borrow_mut().push(event);
                    DispatchEventResult {
                        propagate: false,
                        default_prevented: false,
                    }
                }
            })));
            let coords = |x: i32, y: i32| LPARAM(((x & 0xffff) | (y << 16)) as isize);
            let mut screen = POINT { x: 64, y: 80 };
            // SAFETY: The HWND belongs to this UI thread. The messages contain only
            // packed integer coordinates, button flags and signed wheel deltas.
            unsafe {
                SendMessageW(hwnd, WM_LBUTTONDOWN, Some(WPARAM(1)), Some(coords(64, 80)));
                SendMessageW(hwnd, WM_MOUSEMOVE, Some(WPARAM(1)), Some(coords(160, 120)));
                let captured = GetCapture() == hwnd;
                SendMessageW(hwnd, WM_LBUTTONUP, None, Some(coords(160, 120)));
                let released = GetCapture().is_invalid();
                ClientToScreen(hwnd, &mut screen).ok().unwrap();
                for message in [WM_MOUSEWHEEL, WM_MOUSEHWHEEL] {
                    for delta in [120i16, -120] {
                        SendMessageW(
                            hwnd,
                            message,
                            Some(WPARAM((delta as u16 as usize) << 16)),
                            Some(coords(screen.x, screen.y)),
                        );
                    }
                }
                crate::SMOOTH_SCROLL.store(smooth_scroll, std::sync::atomic::Ordering::Relaxed);
                (captured, released, events, window.scale_factor())
            }
        })?;
    assert!(captured && released);
    let mut events = events.take().into_iter();
    let start = point(px(64. / scale), px(80. / scale));
    let end = point(px(160. / scale), px(120. / scale));
    assert!(
        matches!(events.next(), Some(PlatformInput::MouseDown(e)) if e.button == MouseButton::Left && e.position == start)
    );
    assert!(
        matches!(events.next(), Some(PlatformInput::MouseMove(e)) if e.pressed_button == Some(MouseButton::Left) && e.position == end)
    );
    assert!(
        matches!(events.next(), Some(PlatformInput::MouseUp(e)) if e.button == MouseButton::Left && e.position == end)
    );
    for (horizontal, sign) in [(false, 1.), (false, -1.), (true, -1.), (true, 1.)] {
        let Some(PlatformInput::Scroll(event)) = events.next() else {
            panic!("missing wheel event")
        };
        assert_eq!(event.position, start);
        assert_eq!(event.source, ScrollSource::Pointer);
        let ScrollDelta::Lines(delta) = event.delta else {
            panic!("expected discrete wheel")
        };
        let (axis, other) = if horizontal || event.modifiers.shift {
            (delta.x, delta.y)
        } else {
            (delta.y, delta.x)
        };
        assert_eq!(other, 0.);
        assert_eq!(axis.signum(), sign);
    }
    Ok(())
}

#[test]
fn a_touchpad_scroll_tells_when_the_fingers_have_lifted() -> anyhow::Result<()> {
    const READY: DIRECTMANIPULATION_STATUS = DIRECTMANIPULATION_READY;
    const RUNNING: DIRECTMANIPULATION_STATUS = DIRECTMANIPULATION_RUNNING;
    const INERTIA: DIRECTMANIPULATION_STATUS = DIRECTMANIPULATION_INERTIA;
    use ScrollSource::{Momentum, Pointer};
    use TouchPhase::{Ended, Moved, Started};

    enum Step {
        Status(DIRECTMANIPULATION_STATUS),
        MovedTo(f32),
    }
    use Step::{MovedTo, Status};

    // Direct Manipulation calls the handler like this on the UI thread when two
    // fingers scroll sideways on a touchpad.
    let scroll = |steps: Vec<Step>| {
        with_custom_title_bar(move |window, hwnd, _, platform| -> anyhow::Result<Vec<_>> {
            let inner = platform.window_for_test(hwnd).unwrap();
            let direct_manipulation = &inner.state.direct_manipulation;
            let handler: IDirectManipulationViewportEventHandler =
                direct_manipulation.new_interaction_handler().cast()?;
            let moved = windows_core::ComObject::new(MovedContent::default());
            let content: IDirectManipulationContent = moved.to_interface();
            let no_viewport = None::<&IDirectManipulationViewport>;
            let mut status = READY;
            for step in steps {
                // SAFETY: The handler, the content and the window are live on this thread.
                unsafe {
                    match step {
                        Status(next) => {
                            handler.OnViewportStatusChanged(no_viewport, next, status)?;
                            status = next;
                        }
                        MovedTo(x) => {
                            moved.0.set(x * window.scale_factor());
                            handler.OnContentUpdated(no_viewport, &content)?;
                        }
                    }
                }
            }
            Ok(direct_manipulation
                .drain_events()
                .into_iter()
                .map(|event| {
                    let PlatformInput::Scroll(event) = event else {
                        panic!("expected only scroll events")
                    };
                    let moved = f32::from(event.delta.pixel_delta(px(1.)).x).round();
                    (event.touch_phase, moved, event.source)
                })
                .collect())
        })?
    };

    let coasting = scroll(vec![
        Status(RUNNING),
        MovedTo(10.),
        MovedTo(30.),
        Status(INERTIA),
        MovedTo(50.),
        Status(READY),
    ])?;
    assert_eq!(
        coasting,
        [
            (Started, 10., Pointer),
            (Moved, 20., Pointer),
            (Moved, 0., Momentum),
            (Moved, 20., Momentum),
            (Ended, 0., Momentum),
        ]
    );

    let lifted_at_rest = scroll(vec![
        Status(RUNNING),
        MovedTo(10.),
        Status(INERTIA),
        Status(READY),
    ])?;
    assert_eq!(
        lifted_at_rest,
        [
            (Started, 10., Pointer),
            (Moved, 0., Momentum),
            (Ended, 0., Momentum),
        ]
    );

    let without_inertia = scroll(vec![Status(RUNNING), MovedTo(10.), Status(READY)])?;
    assert_eq!(
        without_inertia,
        [(Started, 10., Pointer), (Ended, 0., Pointer)]
    );

    let lifted_before_the_first_report = scroll(vec![
        Status(RUNNING),
        Status(INERTIA),
        MovedTo(10.),
        MovedTo(20.),
        Status(READY),
    ])?;
    assert_eq!(
        lifted_before_the_first_report,
        [
            (Started, 10., Momentum),
            (Moved, 10., Momentum),
            (Ended, 0., Momentum),
        ]
    );

    let caught = scroll(vec![
        Status(RUNNING),
        MovedTo(10.),
        Status(INERTIA),
        MovedTo(20.),
        Status(RUNNING),
        MovedTo(30.),
        Status(READY),
    ])?;
    assert_eq!(
        caught,
        [
            (Started, 10., Pointer),
            (Moved, 0., Momentum),
            (Moved, 10., Momentum),
            (Ended, 0., Momentum),
            (Started, 10., Pointer),
            (Ended, 0., Pointer),
        ]
    );
    Ok(())
}

/// Content that Direct Manipulation has moved sideways, in physical pixels.
#[derive(Default)]
#[windows_core::implement(IDirectManipulationContent)]
struct MovedContent(Cell<f32>);

impl IDirectManipulationContent_Impl for MovedContent_Impl {
    fn GetContentTransform(&self, matrix: *mut f32, count: u32) -> windows_core::Result<()> {
        if count != 6 {
            return Err(E_INVALIDARG.into());
        }
        // SAFETY: The caller passes room for `count` numbers.
        unsafe {
            matrix
                .cast::<[f32; 6]>()
                .write([1., 0., 0., 1., self.0.get(), 0.])
        };
        Ok(())
    }
    fn GetContentRect(&self) -> windows_core::Result<RECT> {
        Err(E_NOTIMPL.into())
    }
    fn SetContentRect(&self, _: *const RECT) -> windows_core::Result<()> {
        Err(E_NOTIMPL.into())
    }
    fn GetViewport(
        &self,
        _: *const windows_core::GUID,
        _: *mut *mut core::ffi::c_void,
    ) -> windows_core::Result<()> {
        Err(E_NOTIMPL.into())
    }
    fn GetTag(
        &self,
        _: *const windows_core::GUID,
        _: *mut *mut core::ffi::c_void,
        _: *mut u32,
    ) -> windows_core::Result<()> {
        Err(E_NOTIMPL.into())
    }
    fn SetTag(
        &self,
        _: windows_core::Ref<'_, windows_core::IUnknown>,
        _: u32,
    ) -> windows_core::Result<()> {
        Err(E_NOTIMPL.into())
    }
    fn GetOutputTransform(&self, _: *mut f32, _: u32) -> windows_core::Result<()> {
        Err(E_NOTIMPL.into())
    }
    fn SyncContentTransform(&self, _: *const f32, _: u32) -> windows_core::Result<()> {
        Err(E_NOTIMPL.into())
    }
}

#[test]
fn ime_character_commits_to_the_window_input_handler() -> anyhow::Result<()> {
    let platform = Rc::new(WindowsPlatform::for_window_tests()?);
    let text = inspect_window_on(
        platform.clone(),
        WindowBounds::Windowed,
        None,
        async move |cx, hwnd, _| {
            let inner = platform.window_for_test(hwnd).unwrap();
            let (send, mut commits) = mpsc::unbounded();
            inner
                .state
                .input_handler
                .set(Some(PlatformInputHandler::new(
                    cx.clone(),
                    Box::new(Commit(send)),
                )));
            // SAFETY: DefWindowProcW turns this UTF-16 unit into WM_CHAR on the live Unicode HWND.
            unsafe {
                SendMessageW(
                    hwnd,
                    WM_IME_CHAR,
                    Some(WPARAM('é' as usize)),
                    Some(LPARAM(1)),
                );
            }
            // DefWindowProcW can post WM_CHAR rather than dispatching it inline.
            let timeout = cx
                .background_executor()
                .timer(std::time::Duration::from_secs(10));
            futures::select! {
                text = commits.next().fuse() => text,
                _ = timeout.fuse() => None,
            }
        },
    )?;
    assert_eq!(text.as_deref(), Some("é"));
    Ok(())
}

struct Commit(mpsc::UnboundedSender<String>);

impl InputHandler for Commit {
    fn replace_text_in_range(
        &mut self,
        _: Option<Range<usize>>,
        text: &str,
        _: &mut Window,
        _: &mut App,
    ) {
        let _ = self.0.unbounded_send(text.into());
    }
    fn selected_text_range(
        &mut self,
        _: bool,
        _: &mut Window,
        _: &mut App,
    ) -> Option<UTF16Selection> {
        None
    }
    fn marked_text_range(&mut self, _: &mut Window, _: &mut App) -> Option<Range<usize>> {
        None
    }
    fn text_for_range(
        &mut self,
        _: Range<usize>,
        _: &mut Option<Range<usize>>,
        _: &mut Window,
        _: &mut App,
    ) -> Option<String> {
        None
    }
    fn replace_and_mark_text_in_range(
        &mut self,
        _: Option<Range<usize>>,
        _: &str,
        _: Option<Range<usize>>,
        _: &mut Window,
        _: &mut App,
    ) {
    }
    fn unmark_text(&mut self, _: &mut Window, _: &mut App) {}
    fn bounds_for_range(
        &mut self,
        _: Range<usize>,
        _: &mut Window,
        _: &mut App,
    ) -> Option<Bounds<Pixels>> {
        None
    }
    fn character_index_for_point(
        &mut self,
        _: Point<Pixels>,
        _: &mut Window,
        _: &mut App,
    ) -> Option<usize> {
        None
    }
}
