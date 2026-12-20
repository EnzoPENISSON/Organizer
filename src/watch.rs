//! Notices double-clicks and drops on the desktop. The desktop belongs to Explorer, so Organizer
//! never receives its clicks; a low-level mouse hook sees them instead.
//!
//! A mouse hook makes every mouse event in the system pass through this process, so it
//! exists only while the desktop is the foreground window. Windows reports foreground
//! changes as events (nothing is polled), and in a game or any other app no hook is
//! installed at all. The hook runs on its own thread, which does nothing else, so the
//! mouse never waits for the UI thread or for Explorer.

use std::{
    cell::Cell,
    sync::atomic::{AtomicBool, AtomicIsize, AtomicU32, Ordering},
};
use windows::Win32::{
    Foundation::{HWND, LPARAM, LRESULT, POINT, WPARAM},
    Graphics::Gdi::{RDW_ALLCHILDREN, RDW_ERASE, RDW_FRAME, RDW_INVALIDATE, RedrawWindow},
    System::{LibraryLoader::GetModuleHandleW, SystemInformation::GetTickCount},
    UI::{
        Accessibility::{HWINEVENTHOOK, SetWinEventHook},
        Input::KeyboardAndMouse::{GetAsyncKeyState, GetDoubleClickTime, VK_LBUTTON},
        WindowsAndMessaging::*,
    },
};

static TARGET: AtomicIsize = AtomicIsize::new(0);
static MESSAGE: AtomicU32 = AtomicU32::new(0);
static RELEASE_MESSAGE: AtomicU32 = AtomicU32::new(0);
static DRAG_MESSAGE: AtomicU32 = AtomicU32::new(0);
/// Explorer's icon list, to freeze around drags, or 0 when nothing needs hiding.
static FREEZE_LIST: AtomicIsize = AtomicIsize::new(0);
/// The icon list currently has drawing switched off by `freeze`.
static FROZEN: AtomicIsize = AtomicIsize::new(0);
/// A drag on the desktop is under way: the button went down there, moved, and is still held.
static DRAGGING: AtomicBool = AtomicBool::new(false);
/// Sent to `TARGET` to put the veil up (wparam 1) or take it down (wparam 0). See `freeze`.
static VEIL_MESSAGE: AtomicU32 = AtomicU32::new(0);
/// Most the hook waits for the UI thread to put the veil up.
const VEIL_SEND_MS: u32 = 40;
static FREEZE_LATE: AtomicBool = AtomicBool::new(false);
/// The longest the icons may stay frozen once no drag holds them, whatever happens on the
/// UI thread. While a drag lasts, the freeze is renewed this often instead.
const FREEZE_LIMIT_MS: u32 = 500;
/// A freeze held by a drag still ends after this long, in case the release is never seen.
const DRAG_FREEZE_MAX_MS: u32 = 60_000;
/// Most a cross-process message from the hook may hold up the mouse.
const FREEZE_SEND_MS: u32 = 30;

thread_local! {
    static HOOK: Cell<Option<HHOOK>> = const { Cell::new(None) };
    /// Time and place of the last left-button press, while it could start a double-click.
    static LAST: Cell<Option<(u32, POINT)>> = const { Cell::new(None) };
    /// Where the left button went down, while it is held, and whether it has become a drag.
    static PRESS: Cell<Option<(POINT, bool)>> = const { Cell::new(None) };
    /// The timer that lifts a freeze no matter what, restarted by each freeze.
    static SAFETY: Cell<usize> = const { Cell::new(0) };
    /// When the drag under way started, to cap how long it may hold a freeze.
    static DRAG_STARTED: Cell<u32> = const { Cell::new(0) };
    /// The hook was kept through a foreground change during a press. See `set_hook`.
    static RECHECK_PENDING: Cell<bool> = const { Cell::new(false) };
}

/// The hook thread, which owns the hook. See `WM_RECHECK`.
static HOOK_THREAD: AtomicU32 = AtomicU32::new(0);
/// Posted to the hook thread to decide again whether the hook should exist.
const WM_RECHECK: u32 = WM_APP + 1;

/// Explorer pulls the icons of rolled-up boxes, which it sees as off the desktop, back
/// onto it when a drag starts or ends. To keep that from ever being seen, drawing of the
/// icons is switched off at those moments, before Explorer gets the mouse event, until
/// Organizer has parked them again (`unfreeze`). `list` is the icon list, or `None` when no
/// box is rolled up.
pub fn set_freeze_target(list: Option<HWND>) {
    FREEZE_LIST.store(list.map_or(0, |h| h.0 as isize), Ordering::Relaxed);
}

pub fn is_frozen() -> bool {
    FROZEN.load(Ordering::Relaxed) != 0
}

/// The veil did not come up within `VEIL_SEND_MS` for the last freeze, so the icons may have
/// been drawn before it applied. For the log.
pub fn freeze_was_late() -> bool {
    FREEZE_LATE.load(Ordering::Relaxed)
}

/// True from the start of a drag on the desktop until the UI thread has handled its drop
/// (`end_drag`). Explorer can pull parked icons back at any moment of a drag (each time it
/// passes over a box), so the icons stay frozen and are kept parked for all of it.
///
/// It does not end at the button's release, on the hook thread: a check left over from the
/// drag's start could then see no drag and lift the freeze before the drop is handled, and
/// Explorer would show the icons it pulls back on the drop.
pub fn is_dragging() -> bool {
    DRAGGING.load(Ordering::Relaxed)
}

/// Called by the UI thread once it has started handling a release.
pub fn end_drag() {
    DRAGGING.store(false, Ordering::Relaxed);
}

fn set_dragging(on: bool) {
    DRAGGING.store(on, Ordering::Relaxed);
    if on {
        DRAG_STARTED.with(|t| t.set(unsafe { GetTickCount() }));
    }
}

/// Runs on the hook thread, so it takes effect before Explorer sees the mouse event that
/// caused it: a sent message is handled before Explorer can read input queued after it.
fn freeze() {
    let list = FREEZE_LIST.load(Ordering::Relaxed);
    if list == 0 {
        return;
    }
    if FROZEN.compare_exchange(0, list, Ordering::Relaxed, Ordering::Relaxed).is_err() {
        // Still frozen from the drag's start: the veil is up. Give the drop a full
        // `FREEZE_LIMIT_MS` before the safety may lift it.
        arm_safety();
        return;
    }
    unsafe {
        // Not every Windows honors WM_SETREDRAW on the desktop: on some, the icons are drawn
        // anyway. The veil covers where Explorer puts them, so it holds either way. It goes
        // up first, before Explorer can see the mouse event, from a screenshot taken now.
        let host = HWND(TARGET.load(Ordering::Relaxed) as *mut _);
        let veiled = SendMessageTimeoutW(host, VEIL_MESSAGE.load(Ordering::Relaxed), WPARAM(1), LPARAM(0), SMTO_ABORTIFHUNG, VEIL_SEND_MS, None);
        let hwnd = HWND(list as *mut _);
        let sent = SendMessageTimeoutW(hwnd, WM_SETREDRAW, WPARAM(0), LPARAM(0), SMTO_ABORTIFHUNG, FREEZE_SEND_MS, None);
        // The veil is what counts where WM_SETREDRAW is ignored.
        let _ = sent;
        FREEZE_LATE.store(veiled.0 == 0, Ordering::Relaxed);
    }
    arm_safety();
}

/// Never left frozen: the hook thread lifts it on its own if the UI thread does not.
fn arm_safety() {
    unsafe {
        let old = SAFETY.with(|s| s.take());
        if old != 0 {
            let _ = KillTimer(None, old);
        }
        SAFETY.with(|s| s.set(SetTimer(None, 0, FREEZE_LIMIT_MS, Some(safety_unfreeze))));
    }
}

unsafe extern "system" fn safety_unfreeze(_: HWND, _: u32, id: usize, _: u32) {
    unsafe {
        let _ = KillTimer(None, id);
    }
    SAFETY.with(|s| s.set(0));
    // A drag still under way keeps the freeze (see `is_dragging`): check again later.
    let held = unsafe { GetAsyncKeyState(VK_LBUTTON.0 as i32) } as u16 & 0x8000 != 0;
    let young = unsafe { GetTickCount() }.wrapping_sub(DRAG_STARTED.with(|t| t.get())) < DRAG_FREEZE_MAX_MS;
    if is_dragging() && held && young && is_frozen() {
        SAFETY.with(|s| s.set(unsafe { SetTimer(None, 0, FREEZE_LIMIT_MS, Some(safety_unfreeze)) }));
        return;
    }
    set_dragging(false);
    unfreeze();
}

/// Switches drawing back on and redraws the icons once, as they are now. Safe from any
/// thread and when not frozen.
pub fn unfreeze() {
    let list = FROZEN.swap(0, Ordering::Relaxed);
    if list == 0 {
        return;
    }
    unsafe {
        let hwnd = HWND(list as *mut _);
        let _ = SendMessageTimeoutW(hwnd, WM_SETREDRAW, WPARAM(1), LPARAM(0), SMTO_ABORTIFHUNG, 200, None);
        let _ = RedrawWindow(Some(hwnd), None, None, RDW_INVALIDATE | RDW_ERASE | RDW_FRAME | RDW_ALLCHILDREN);
        // Posted, so it comes down after anything the UI thread is doing right now.
        let host = HWND(TARGET.load(Ordering::Relaxed) as *mut _);
        let _ = PostMessageW(Some(host), VEIL_MESSAGE.load(Ordering::Relaxed), WPARAM(0), LPARAM(0));
    }
}

/// True for the desktop's top-level windows.
pub fn is_desktop(hwnd: HWND) -> bool {
    let mut class = [0u16; 16];
    let n = unsafe { GetClassNameW(hwnd, &mut class) } as usize;
    matches!(String::from_utf16_lossy(&class[..n]).as_str(), "Progman" | "WorkerW")
}

/// Starts watching. Each double-click while the desktop is in the foreground posts `msg`
/// to `notify`, with the screen point packed in lparam (x low word, y high word). Each
/// release of the left button there posts `release_msg` (wparam 1 if it ended a drag), and
/// the start of each drag posts `drag_msg`.
pub fn start(notify: HWND, msg: u32, release_msg: u32, drag_msg: u32, veil_msg: u32) {
    TARGET.store(notify.0 as isize, Ordering::Relaxed);
    VEIL_MESSAGE.store(veil_msg, Ordering::Relaxed);
    MESSAGE.store(msg, Ordering::Relaxed);
    RELEASE_MESSAGE.store(release_msg, Ordering::Relaxed);
    DRAG_MESSAGE.store(drag_msg, Ordering::Relaxed);
    let started = std::thread::Builder::new().name("desktop-clicks".into()).spawn(|| unsafe {
        // Out-of-context events arrive as messages to this thread, in the loop below.
        SetWinEventHook(EVENT_SYSTEM_FOREGROUND, EVENT_SYSTEM_FOREGROUND, None, Some(on_foreground), 0, 0, WINEVENT_OUTOFCONTEXT);
        SetWinEventHook(EVENT_SYSTEM_CAPTURESTART, EVENT_SYSTEM_CAPTURESTART, None, Some(on_capture), 0, 0, WINEVENT_OUTOFCONTEXT);
        HOOK_THREAD.store(windows::Win32::System::Threading::GetCurrentThreadId(), Ordering::Relaxed);
        update_hook(GetForegroundWindow(), false);
        let mut msg = MSG::default();
        while GetMessageW(&mut msg, None, 0, 0).as_bool() {
            if msg.hwnd.is_invalid() && msg.message == WM_RECHECK {
                update_hook(GetForegroundWindow(), false);
                continue;
            }
            DispatchMessageW(&msg);
        }
    });
    if let Err(e) = started {
        crate::store::log(&format!("cannot watch for desktop double-clicks: {e}"));
    }
}

unsafe extern "system" fn on_foreground(_: HWINEVENTHOOK, _: u32, hwnd: HWND, _: i32, _: i32, _: u32, _: u32) {
    update_hook(hwnd, true);
}

/// A window took the mouse. When it is the desktop's icon list, a press on it has just
/// started, maybe a drag. Coming from another app, Windows only brings the desktop forward
/// when the button is released, so waiting for that would miss the whole drag, and with it
/// the freeze that keeps rolled-up boxes' icons out of sight on the drop.
unsafe extern "system" fn on_capture(_: HWINEVENTHOOK, _: u32, hwnd: HWND, _: i32, _: i32, _: u32, _: u32) {
    if hwnd.is_invalid() || !is_desktop(unsafe { GetAncestor(hwnd, GA_ROOT) }) {
        return;
    }
    let late = HOOK.with(|h| h.get().is_none());
    set_hook(true, true);
    // The hook came only now, after the press: by the time it could tell a drag from a
    // click, Explorer may already have started dragging and pulled the icons back. So
    // treat the press as a drag at once. For a mere click this costs one unseen screenshot.
    let held = unsafe { GetAsyncKeyState(VK_LBUTTON.0 as i32) } as u16 & 0x8000 != 0;
    if late && held && FREEZE_LIST.load(Ordering::Relaxed) != 0 {
        let mut cursor = POINT::default();
        let _ = unsafe { GetCursorPos(&mut cursor) };
        PRESS.with(|p| p.set(Some((cursor, true))));
        set_dragging(true);
        freeze();
        unsafe {
            let target = HWND(TARGET.load(Ordering::Relaxed) as *mut _);
            let _ = PostMessageW(Some(target), DRAG_MESSAGE.load(Ordering::Relaxed), WPARAM(0), LPARAM(0));
        }
    }
}

/// Installs the hook while `foreground` is the desktop, and removes it otherwise.
fn update_hook(foreground: HWND, from_event: bool) {
    set_hook(is_desktop(foreground), from_event);
}

fn set_hook(want: bool, from_event: bool) {
    // A press on the desktop is followed to its release, even if Windows changes the
    // foreground window meanwhile: losing the hook mid-drag lifted the freeze before the
    // drop. The release asks for this check again (`WM_RECHECK`).
    let held = unsafe { GetAsyncKeyState(VK_LBUTTON.0 as i32) } as u16 & 0x8000 != 0;
    if !want && held && PRESS.with(|p| p.get()).is_some() {
        RECHECK_PENDING.with(|r| r.set(true));
        return;
    }
    HOOK.with(|hook| unsafe {
        match (want, hook.get()) {
            (true, None) => {
                let module = GetModuleHandleW(None).ok().map(Into::into);
                let Ok(h) = SetWindowsHookExW(WH_MOUSE_LL, Some(mouse_proc), module, 0) else { return };
                hook.set(Some(h));
                // A click that brought the desktop forward came before the hook existed.
                // Count it, so the very first double-click on the desktop works too.
                let pressed = GetAsyncKeyState(VK_LBUTTON.0 as i32) as u16 & 0x8000 != 0;
                let mut cursor = POINT::default();
                let first = (from_event && pressed && GetCursorPos(&mut cursor).is_ok()).then(|| (GetTickCount(), cursor));
                LAST.with(|l| l.set(first));
                // Likewise a drag: the press that brings the desktop forward is often the
                // start of one, from another app straight onto an icon. Unseen, it would
                // not be frozen, and Explorer would show rolled-up boxes' icons on the drop.
                PRESS.with(|p| p.set(first.map(|(_, at)| (at, false))));
            }
            (false, Some(h)) => {
                let _ = UnhookWindowsHookEx(h);
                hook.set(None);
                PRESS.with(|p| p.set(None));
                // Its release will not be seen.
                set_dragging(false);
            }
            _ => {}
        }
    });
}

/// Must return quickly: it holds up every mouse event while the desktop is in front.
unsafe extern "system" fn mouse_proc(code: i32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    let post = |msg: &AtomicU32, wparam: usize| unsafe {
        let target = HWND(TARGET.load(Ordering::Relaxed) as *mut _);
        let _ = PostMessageW(Some(target), msg.load(Ordering::Relaxed), WPARAM(wparam), LPARAM(0));
    };
    if code == HC_ACTION as i32 {
        let pt = unsafe { (*(lp.0 as *const MSLLHOOKSTRUCT)).pt };
        match wp.0 as u32 {
            WM_LBUTTONDOWN => PRESS.with(|p| p.set(Some((pt, false)))),
            WM_MOUSEMOVE => {
                // A press seen before the hook went away and came back is long over.
                let held = unsafe { GetAsyncKeyState(VK_LBUTTON.0 as i32) } as u16 & 0x8000 != 0;
                if let Some((from, false)) = PRESS.with(|p| p.get()).filter(|_| held) {
                    let far = unsafe {
                        (pt.x - from.x).abs() > GetSystemMetrics(SM_CXDRAG)
                            || (pt.y - from.y).abs() > GetSystemMetrics(SM_CYDRAG)
                    };
                    if far {
                        PRESS.with(|p| p.set(Some((from, true))));
                        set_dragging(true);
                        freeze();
                        post(&DRAG_MESSAGE, 0);
                    }
                }
            }
            WM_LBUTTONUP => {
                let dragged = PRESS.with(|p| p.take()).is_some_and(|(_, dragged)| dragged);
                // A drag stays on until the UI thread handles this release. See `is_dragging`.
                if dragged {
                    freeze();
                } else {
                    set_dragging(false);
                }
                post(&RELEASE_MESSAGE, dragged as usize);
                // The foreground changed during the press: decide about the hook now.
                // Posted, since a hook procedure must not remove its own hook.
                if RECHECK_PENDING.with(|r| r.take()) {
                    let _ = unsafe { PostThreadMessageW(HOOK_THREAD.load(Ordering::Relaxed), WM_RECHECK, WPARAM(0), LPARAM(0)) };
                }
            }
            _ => {}
        }
    }
    if code == HC_ACTION as i32 && wp.0 as u32 == WM_LBUTTONDOWN {
        let info = unsafe { &*(lp.0 as *const MSLLHOOKSTRUCT) };
        let (time, pt) = (info.time, info.pt);
        let double = LAST.with(|l| l.get()).is_some_and(|(t, p)| unsafe {
            time.wrapping_sub(t) <= GetDoubleClickTime()
                && (pt.x - p.x).abs() <= GetSystemMetrics(SM_CXDOUBLECLK) / 2
                && (pt.y - p.y).abs() <= GetSystemMetrics(SM_CYDOUBLECLK) / 2
        });
        // After a double-click, the next press starts over, so a triple-click toggles once.
        LAST.with(|l| l.set((!double).then_some((time, pt))));
        if double {
            let packed = (pt.y as u16 as u32) << 16 | pt.x as u16 as u32;
            let target = HWND(TARGET.load(Ordering::Relaxed) as *mut _);
            unsafe {
                let _ = PostMessageW(Some(target), MESSAGE.load(Ordering::Relaxed), WPARAM(0), LPARAM(packed as isize));
            }
        }
    }
    unsafe { CallNextHookEx(None, code, wp, lp) }
}
