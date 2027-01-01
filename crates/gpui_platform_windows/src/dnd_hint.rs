//! Lets the application choose the drop effect shown to the user while files are dragged over its
//! window (the stock drop target reports "copy" for every drag).
//!
//! The effect returned from `Drop` stays `DROPEFFECT_COPY` on purpose: the application performs the
//! copy or move itself, and returning MOVE would make some sources delete the originals.

use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};

use windows::Win32::System::Ole::{DROPEFFECT, DROPEFFECT_COPY, DROPEFFECT_LINK, DROPEFFECT_MOVE};
use windows::Win32::System::SystemServices::{
    MK_CONTROL, MK_RBUTTON, MK_SHIFT, MODIFIERKEYS_FLAGS,
};

/// MK_ALT (0x20) is not exported by the windows crate.
const MK_ALT_BIT: u32 = 0x20;

pub const NONE: u32 = 0;
pub const COPY: u32 = 1;
pub const MOVE: u32 = 2;
pub const LINK: u32 = 4;

static HINT: AtomicU32 = AtomicU32::new(COPY);

/// The effects the source of the drag over a window allows (the `pdwEffect` its `DoDragDrop` was
/// given), while one is over it; every effect when none is. A source that allows only COPY (an
/// archive's files extracted for the drag, a phone, a mail's attachment) must be copied: [`allowed`]
/// lets the application see that while it handles the drop.
static ALLOWED: AtomicU32 = AtomicU32::new(COPY | MOVE | LINK);

/// Effect to show when no modifier key is held (e.g. MOVE for same-volume drops).
pub fn set(effect: u32) {
    HINT.store(effect, Ordering::Relaxed);
}

/// The effects the source of the current drag allows (`COPY | MOVE | LINK` when no drag from
/// another program is over a window).
pub fn allowed() -> u32 {
    ALLOWED.load(Ordering::Relaxed)
}

pub(crate) fn set_allowed(ok: DROPEFFECT) {
    ALLOWED.store(ok.0, Ordering::Relaxed);
}

pub(crate) fn clear_allowed() {
    ALLOWED.store(COPY | MOVE | LINK, Ordering::Relaxed);
    RIGHT.store(false, Ordering::Relaxed);
}

/// The drag over a window is made with the right mouse button. Read from the key state while the
/// drag moves: by the drop the button is up.
static RIGHT: AtomicBool = AtomicBool::new(false);

/// Whether the drag being dropped was made with the right mouse button: File Explorer then asks
/// what to do with the items (Copy here, Move here, Create shortcuts here) instead of doing it.
/// Read while the application handles the drop.
pub fn right_button() -> bool {
    RIGHT.load(Ordering::Relaxed)
}

pub(crate) fn note_keys(keys: MODIFIERKEYS_FLAGS) {
    RIGHT.store(is_right_button(keys), Ordering::Relaxed);
}

fn is_right_button(keys: MODIFIERKEYS_FLAGS) -> bool {
    keys.0 & MK_RBUTTON.0 != 0
}

/// [`effect_for`], and one the source allows: an effect it does not allow makes Windows refuse the
/// drop, and the user sees nothing happen (an archive's copy-only drag over a window that would
/// move). Then COPY, MOVE or LINK, the first the source allows.
pub(crate) fn choose(keys: MODIFIERKEYS_FLAGS, ok: DROPEFFECT) -> DROPEFFECT {
    pick(effect_for(keys).0, ok.0)
}

/// The effect `Drop` reports: COPY, or the first effect the source allows when COPY is not among
/// them (a source that says nothing gets COPY).
pub(crate) fn for_drop(ok: DROPEFFECT) -> DROPEFFECT {
    if ok.0 == 0 {
        DROPEFFECT(COPY)
    } else {
        pick(COPY, ok.0)
    }
}

fn pick(want: u32, ok: u32) -> DROPEFFECT {
    if want & ok != 0 {
        return DROPEFFECT(want);
    }
    [COPY, MOVE, LINK]
        .into_iter()
        .find(|effect| effect & ok != 0)
        .map(DROPEFFECT)
        .unwrap_or(DROPEFFECT(NONE))
}

/// The effect for the keys held: Ctrl copies, Shift moves, Ctrl+Shift or Alt links, like File
/// Explorer; with none of them, the effect the application set.
pub(crate) fn effect_for(keys: MODIFIERKEYS_FLAGS) -> DROPEFFECT {
    let k = keys.0;
    let ctrl = k & MK_CONTROL.0 != 0;
    let shift = k & MK_SHIFT.0 != 0;
    let alt = k & MK_ALT_BIT != 0;
    if (ctrl && shift) || alt {
        DROPEFFECT_LINK
    } else if ctrl {
        DROPEFFECT_COPY
    } else if shift {
        DROPEFFECT_MOVE
    } else {
        DROPEFFECT(HINT.load(Ordering::Relaxed))
    }
}

/// Turns a drag that carries no file paths, only files held inside the source ("virtual files": a
/// mail's attachment, an image dragged out of a browser), into paths. The stock drop target refuses
/// such a drag. While the drag is over a window the reader is asked with `fetch == false` for the
/// paths the files WILL have (nothing is written yet, the drop handlers only look at them), and at
/// the drop with `fetch == true`, when it writes the files and gives their real paths. `data` is
/// the drag's `IDataObject`, borrowed for the call (a raw pointer, so the application may use its
/// own `windows` crate). `None`: the drag carries nothing the reader takes, and it is refused as
/// before.
pub type VirtualReader =
    fn(data: *mut std::ffi::c_void, fetch: bool) -> Option<Vec<std::path::PathBuf>>;

static VIRTUAL: std::sync::OnceLock<VirtualReader> = std::sync::OnceLock::new();

/// Registers the reader of virtual files (once; a second call is ignored).
pub fn set_virtual_reader(reader: VirtualReader) {
    let _ = VIRTUAL.set(reader);
}

pub(crate) fn read_virtual(
    data: *mut std::ffi::c_void,
    fetch: bool,
) -> Option<Vec<std::path::PathBuf>> {
    VIRTUAL
        .get()
        .and_then(|reader| reader(data, fetch))
        .filter(|paths| !paths.is_empty())
}

/// Gives the paths a drop carries to the application at the drop, before its handlers run, so that
/// it can keep files the source will take away again (rustyfiles issue 590: a PDF editor drags
/// pages as files it makes in `%TEMP%` and removes once the drag is over, but the copy of the
/// dropped files runs after the drop has returned: "the system cannot find the file specified").
/// The keeper returns the paths the drop is to go on with (the same ones, or copies it made). It
/// is called inside `IDropTarget::Drop`, while the source is still waiting for the drop to end.
pub type DropKeeper = fn(paths: Vec<std::path::PathBuf>) -> Vec<std::path::PathBuf>;

static KEEPER: std::sync::OnceLock<DropKeeper> = std::sync::OnceLock::new();

/// Registers the keeper of dropped paths (once; a second call is ignored).
pub fn set_drop_keeper(keeper: DropKeeper) {
    let _ = KEEPER.set(keeper);
}

pub(crate) fn keep_dropped(paths: Vec<std::path::PathBuf>) -> Vec<std::path::PathBuf> {
    match KEEPER.get() {
        Some(keeper) => keeper(paths),
        None => paths,
    }
}

/// A drop whose files are being fetched from the source on a background STA thread (rustyfiles
/// issue #7579: WinRAR extracts only when `CF_HDROP` is read at the drop, and virtual-file / async
/// sources download or stream on demand). Exposed via [`take_deferred`] while `FileDropEvent::Submit`
/// runs so the application can capture the drop destination and modifier keys at drop time, then
/// await the extracted paths off the interface thread.
pub struct DeferredDrop {
    rx: futures::channel::oneshot::Receiver<Option<Vec<std::path::PathBuf>>>,
}

impl DeferredDrop {
    pub(crate) fn pair() -> (
        futures::channel::oneshot::Sender<Option<Vec<std::path::PathBuf>>>,
        Self,
    ) {
        let (tx, rx) = futures::channel::oneshot::channel();
        (tx, Self { rx })
    }

    /// Awaits the background fetch and returns the non-empty resolved paths, or `None` if the
    /// source failed, was cancelled, or produced no files.
    pub async fn wait(self) -> Option<Vec<std::path::PathBuf>> {
        self.rx.await.ok().flatten().filter(|paths| !paths.is_empty())
    }
}

static DEFERRED_ENABLED: AtomicBool = AtomicBool::new(false);
static DEFERRED: parking_lot::Mutex<Option<DeferredDrop>> = parking_lot::Mutex::new(None);

/// Opts the application into deferred drops: when a drag source needs a potentially blocking
/// `GetData` at the drop (async sources, bare/relative `DragEnter` names like WinRAR, or virtual
/// files), the drop target fetches the files on a background STA thread and exposes the pending
/// result via [`take_deferred`] during `FileDropEvent::Submit`.
pub fn enable_deferred_drops() {
    DEFERRED_ENABLED.store(true, Ordering::Release);
}

pub(crate) fn deferred_enabled() -> bool {
    DEFERRED_ENABLED.load(Ordering::Acquire)
}

pub(crate) fn set_deferred(drop: DeferredDrop) {
    *DEFERRED.lock() = Some(drop);
}

/// Takes the pending [`DeferredDrop`] for the drop currently being handled, if the source's files
/// are being fetched in the background. Returns `None` for normal drops whose paths are ready.
pub fn take_deferred() -> Option<DeferredDrop> {
    DEFERRED.lock().take()
}

pub(crate) fn clear_deferred() {
    DEFERRED.lock().take();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn modifier_keys_override_the_applications_effect() {
        set(MOVE);
        assert_eq!(effect_for(MODIFIERKEYS_FLAGS(0)).0, MOVE);
        assert_eq!(effect_for(MK_CONTROL).0, COPY);
        assert_eq!(effect_for(MK_SHIFT).0, MOVE);
        assert_eq!(
            effect_for(MODIFIERKEYS_FLAGS(MK_CONTROL.0 | MK_SHIFT.0)).0,
            LINK
        );
        assert_eq!(effect_for(MODIFIERKEYS_FLAGS(MK_ALT_BIT)).0, LINK);
        set(COPY);
        assert_eq!(effect_for(MODIFIERKEYS_FLAGS(0)).0, COPY);
    }

    #[test]
    fn the_key_state_tells_a_right_button_drag() {
        assert!(is_right_button(MK_RBUTTON));
        assert!(is_right_button(MODIFIERKEYS_FLAGS(
            MK_RBUTTON.0 | MK_SHIFT.0
        )));
        assert!(!is_right_button(MODIFIERKEYS_FLAGS(0)));
        assert!(!is_right_button(MK_CONTROL));
    }

    #[test]
    fn an_effect_the_source_does_not_allow_falls_back_to_one_it_does() {
        assert_eq!(pick(MOVE, COPY | MOVE).0, MOVE);
        assert_eq!(pick(MOVE, COPY).0, COPY);
        assert_eq!(pick(COPY, MOVE).0, MOVE);
        assert_eq!(pick(LINK, COPY | MOVE).0, COPY);
        assert_eq!(pick(MOVE, 0).0, NONE);
    }

    // The keeper and the reader are set once for the process, so one test sets both.
    #[test]
    fn the_applications_keeper_and_reader_are_asked() {
        use std::path::PathBuf;
        let paths = vec![PathBuf::from("a"), PathBuf::from("b")];
        assert_eq!(keep_dropped(paths.clone()), paths);
        assert_eq!(read_virtual(std::ptr::null_mut(), false), None);

        set_drop_keeper(|mut paths| {
            paths.reverse();
            paths
        });
        set_virtual_reader(|_, fetch| {
            Some(if fetch {
                vec![PathBuf::from("c")]
            } else {
                vec![]
            })
        });
        assert_eq!(
            keep_dropped(paths),
            vec![PathBuf::from("b"), PathBuf::from("a")]
        );
        // A reader that finds nothing is the same as no reader: the drag is refused.
        assert_eq!(read_virtual(std::ptr::null_mut(), false), None);
        assert_eq!(
            read_virtual(std::ptr::null_mut(), true),
            Some(vec![PathBuf::from("c")])
        );
    }

    #[test]
    fn a_drop_asks_for_copy_unless_the_source_forbids_it() {
        assert_eq!(for_drop(DROPEFFECT(COPY | MOVE | LINK)).0, COPY);
        assert_eq!(for_drop(DROPEFFECT(MOVE)).0, MOVE);
        assert_eq!(for_drop(DROPEFFECT(MOVE | LINK)).0, MOVE);
        assert_eq!(for_drop(DROPEFFECT(NONE)).0, COPY);
    }

    #[test]
    fn deferred_drop_take_clear_and_wait() {
        use std::path::PathBuf;
        // One test exercises the global slot sequentially so parallel tests cannot race on it.
        clear_deferred();
        assert!(take_deferred().is_none());

        let (tx, handle) = DeferredDrop::pair();
        set_deferred(handle);
        let taken = take_deferred().expect("deferred handle should be available");
        assert!(take_deferred().is_none(), "second take must return None");
        tx.send(Some(vec![PathBuf::from(r"C:\Temp\Rar$DRa0\file.txt")])).unwrap();
        assert_eq!(
            futures::executor::block_on(taken.wait()),
            Some(vec![PathBuf::from(r"C:\Temp\Rar$DRa0\file.txt")])
        );

        let (tx, handle) = DeferredDrop::pair();
        set_deferred(handle);
        let taken = take_deferred().unwrap();
        tx.send(Some(Vec::new())).unwrap();
        assert_eq!(futures::executor::block_on(taken.wait()), None);

        let (tx, handle) = DeferredDrop::pair();
        set_deferred(handle);
        let taken = take_deferred().unwrap();
        drop(tx);
        assert_eq!(futures::executor::block_on(taken.wait()), None);

        let (_tx, handle) = DeferredDrop::pair();
        set_deferred(handle);
        clear_deferred();
        assert!(take_deferred().is_none());
    }
}
