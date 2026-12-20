//! Tray icon, box windows and the polling loop.
//!
//! Each box is two child windows of Explorer's desktop view, which keeps it on the
//! desktop, out of Alt-Tab, and visible through Win+D:
//! - a tint: the body and glow, always click-through so the real icons stay usable;
//! - a frame: title bar and border. Its fully transparent middle lets clicks through.
//! Both are drawn by `render` only when their look or size changes.
//!
//! Re-entrancy rule: COM calls into Explorer and most window calls can dispatch messages
//! back into these window procedures, so `APP` is never borrowed across one. `with_app`
//! closures only read or change data.

use crate::{
    desktop::Desktop,
    model::{self, Arrange, DesktopBox, Edges, Metrics, Rect},
    render::{self, Layer, Sizes},
    settings,
    store::{self, Snapshot, State},
    theme::{Align, Theme},
    update, watch,
};
use std::{cell::RefCell, collections::HashMap, rc::Rc, time::SystemTime};
use windows::{
    Win32::{
        Foundation::*,
        Graphics::Gdi::*,
        System::{
            LibraryLoader::GetModuleHandleW,
            Registry::*,
            Threading::{
                CreateMutexW, GetCurrentProcess, OpenProcess, PROCESS_SYNCHRONIZE, SetProcessWorkingSetSize,
                WaitForSingleObject,
            },
        },
        UI::{
            HiDpi::GetDpiForWindow,
            Input::KeyboardAndMouse::{
                GetAsyncKeyState, GetLastInputInfo, LASTINPUTINFO, ReleaseCapture, SetCapture, SetFocus,
                VK_ESCAPE, VK_LBUTTON, VK_RETURN,
            },
            Shell::{
                NIF_ICON, NIF_INFO, NIF_MESSAGE, NIF_TIP, NIIF_INFO, NIM_ADD, NIM_DELETE, NIM_MODIFY,
                NIN_BALLOONUSERCLICK, NOTIFYICONDATAW, QUNS_BUSY, SHCNE_ASSOCCHANGED, SHCNF_IDLIST, SHChangeNotify,
                QUNS_PRESENTATION_MODE, QUNS_RUNNING_D3D_FULL_SCREEN, SHQueryUserNotificationState,
                ShellExecuteW, Shell_NotifyIconW,
            },
            WindowsAndMessaging::*,
        },
    },
    core::{HSTRING, PCWSTR, w},
};

const FRAME_CLASS: PCWSTR = w!("OrganizerBoxFrame");
const TINT_CLASS: PCWSTR = w!("OrganizerBoxTint");
const HOST_CLASS: PCWSTR = w!("OrganizerHost");
const WM_TRAY: u32 = WM_APP + 1;
const WM_FOLLOW: u32 = WM_APP + 2;
/// Posted by `organizer.exe new` to the running instance.
const WM_NEW_BOX: u32 = WM_APP + 3;
/// Posted by the update check's thread when it is done. See `update::check_async`.
const WM_UPDATE: u32 = WM_APP + 4;
/// Posted by `organizer.exe exit` (the installer and uninstaller).
const WM_EXIT: u32 = WM_APP + 5;
/// Posted when the update installer has been downloaded. See `update::download_async`.
const WM_UPDATE_DOWNLOADED: u32 = WM_APP + 6;
/// Posted by `watch` for a double-click while the desktop is in front.
const WM_DESKTOP_DOUBLE_CLICK: u32 = WM_APP + 7;
/// Posted by `watch` when the left button is released while the desktop is in front.
const WM_DESKTOP_RELEASE: u32 = WM_APP + 8;
/// Posted by `watch` when a drag starts on the desktop.
const WM_DESKTOP_DRAG: u32 = WM_APP + 9;
/// Sent by `watch` to put the veil up (wparam 1), posted to take it down (wparam 0).
const WM_VEIL: u32 = WM_APP + 10;
const VEIL_CLASS: PCWSTR = w!("OrganizerVeil");
/// After a drag starts or ends, rolled-up boxes' icons are checked quickly while the icons
/// are frozen (see `watch::freeze`), then less often for a while, since Explorer may move
/// them again a moment later.
const REPARK_TIMER: usize = 5;
const REPARK_FAST_MS: u32 = 15;
const REPARK_FAST_FOR_MS: u128 = 150;
const REPARK_EVERY_MS: u32 = 50;
const REPARK_FOR_MS: u128 = 3000;
/// Explorer often pulls the icons back a second time a few milliseconds after the first,
/// so after parking them the freeze holds until they have stayed parked this long.
const REPARK_SETTLE_MS: u128 = 200;
/// A display change (a game switching resolution, a monitor plugged in) is only acted on
/// once the screen has kept the same size for this long with no fullscreen app in front.
/// Acting at once would squeeze every box onto a game's smaller screen and save that.
const DISPLAY_TIMER: usize = 6;
const DISPLAY_SETTLE_MS: u32 = 2000;
const FADE_TIMER: usize = 3;
const FADE_MS: f32 = 200.0;
/// About 60 frames a second, only while a fade runs.
const FADE_FRAME_MS: u32 = 16;
const ROLL_TIMER: usize = 4;
const ROLL_MS: f32 = 220.0;
const UPDATE_TIMER: usize = 2;
/// The first check waits a minute so it never competes with startup work.
const UPDATE_FIRST_MS: u32 = 60 * 1000;
const UPDATE_EVERY_MS: u32 = 12 * 60 * 60 * 1000;
const EM_SETSEL: u32 = 0x00B1;
const POLL_TIMER: usize = 1;
const POLL_MS: u32 = 1000;
const TICKS_PER_TRIM: u32 = 30;
/// Catches what happens away from the desktop, like a file deleted from another window.
const TICKS_PER_FULL_CHECK: u32 = 30;
/// Checks before the layout is put back after a reload, so Explorer is done refilling the
/// desktop, and the most to wait if its icon count never settles.
const RELOAD_MIN_CHECKS: u32 = 2;
const RELOAD_MAX_CHECKS: u32 = 10;
const RUN_KEY: PCWSTR = w!("Software\\Microsoft\\Windows\\CurrentVersion\\Run");
const RUN_VALUE: PCWSTR = w!("Organizer");
/// The desktop background's right-click menu. On Windows 11 it is under "Show more options".
const MENU_KEY: PCWSTR = w!("Software\\Classes\\DesktopBackground\\Shell\\OrganizerNewBox");
const MENU_COMMAND_KEY: PCWSTR = w!("Software\\Classes\\DesktopBackground\\Shell\\OrganizerNewBox\\command");

const CMD_NEW: usize = 1;
const CMD_LOCK: usize = 2;
const CMD_AUTOSTART: usize = 3;
const CMD_RESTORE: usize = 4;
const CMD_EXIT: usize = 5;
const CMD_THEME: usize = 6;
const CMD_CHECK_UPDATE: usize = 7;
const CMD_INSTALL_UPDATE: usize = 8;
const CMD_HIDE: usize = 9;
const CMD_RENAME: usize = 10;
const CMD_DELETE: usize = 11;
const CMD_ROLL: usize = 12;
const CMD_SETTINGS: usize = 13;
const CMD_ARRANGE_AUTO: usize = 14;
const CMD_ARRANGE_FREE: usize = 15;

struct Drag {
    id: u64,
    edges: Edges,
    start: Rect,
    cursor: POINT,
}

/// Where every icon was just before Organizer made Explorer reload the desktop. Explorer
/// may put icons anywhere while reloading, even back in its default layout.
struct Reload {
    before: Vec<model::Icon>,
    checks: u32,
}

struct Repark {
    start: std::time::Instant,
    /// Still checking at the quick pace.
    fast: bool,
    /// Icons Explorer pulled back have been parked again since this started.
    fixed: bool,
    /// When they were last parked again. See `REPARK_SETTLE_MS`.
    last_fix: Option<std::time::Instant>,
    /// For the log: "drag start" or "drop".
    moment: &'static str,
}

/// A box rolling open or shut. Its window height slides from `from` to `to`.
struct Roll {
    from: i32,
    to: i32,
    /// Height reached so far.
    h: i32,
    start: std::time::Instant,
    /// Where its icons were put last frame, so each frame only moves the ones that change.
    icons: Vec<model::Move>,
}

struct Rename {
    id: u64,
    edit: HWND,
    old_proc: isize,
}

#[derive(Default)]
struct App {
    state: State,
    host: HWND,
    tray_icon: HICON,
    desktop: Option<Desktop>,
    metrics: Option<Metrics>,
    windows: HashMap<u64, (HWND, HWND)>,
    drag: Option<Drag>,
    rename: Option<Rename>,
    polling: bool,
    ticks_since_trim: u32,
    worked_since_trim: bool,
    ticks_since_check: u32,
    last_input: u32,
    desktop_was_active: bool,
    theme: Rc<Theme>,
    theme_stamp: Option<SystemTime>,
    rendered_size: HashMap<u64, (i32, i32)>,
    follow_pending: bool,
    /// A newer release, once a check has found one.
    update: Option<update::Release>,
    checking_update: bool,
    downloading_update: bool,
    fade: Fade,
    rolling: HashMap<u64, Roll>,
    /// A desktop reload Organizer started, waiting for Explorer to finish it.
    reload: Option<Reload>,
    /// Icons as the last trusted check saw them, to undo a layout reset. See `poll_inner`.
    last_icons: Vec<model::Icon>,
    /// Icons seen by the last check, trusted or not.
    last_icon_count: usize,
    /// Watching rolled-up boxes' icons after a drag started or ended. See `repark`.
    repark: Option<Repark>,
    /// The screen as last seen after a display change still waiting to settle. While set,
    /// nothing is moved or read. See `display_settle`.
    display_pending: Option<RECT>,
    /// Explorer may still be filling the desktop when Organizer starts with Windows. The
    /// icons are put in their boxes again once the list has settled.
    place_when_settled: bool,
    /// Covers the screen's right edge with a picture of itself while Explorer may pull the
    /// icons of rolled-up boxes there. See `show_veil`.
    veil: Option<HWND>,
}

/// What is on screen of a box: its shown part, at the height a roll has reached so far.
fn displayed_rect(a: &App, id: u64) -> Option<Rect> {
    let shown = a.state.boxes.iter().find(|b| b.id == id)?.shown(&a.metrics?);
    Some(a.rolling.get(&id).map_or(shown, |r| Rect { h: r.h, ..shown }))
}

/// Hiding the desktop: boxes fade, icons switch off. Not saved, so Organizer always starts
/// with everything shown.
struct Fade {
    hidden: bool,
    /// Current opacity of every box window.
    alpha: u8,
    /// Opacity when the running fade started, and when it started.
    from: u8,
    start: Option<std::time::Instant>,
}

impl Default for Fade {
    fn default() -> Self {
        Self { hidden: false, alpha: 255, from: 255, start: None }
    }
}

thread_local! {
    static APP: RefCell<App> = RefCell::default();
}

fn with_app<R>(f: impl FnOnce(&mut App) -> R) -> R {
    APP.with(|a| f(&mut a.borrow_mut()))
}

fn loword(v: isize) -> i32 {
    (v & 0xFFFF) as i16 as i32
}
fn hiword(v: isize) -> i32 {
    ((v >> 16) & 0xFFFF) as i16 as i32
}
fn box_id(hwnd: HWND) -> u64 {
    unsafe { GetWindowLongPtrW(hwnd, GWLP_USERDATA) as u64 }
}

fn find_box(id: u64) -> Option<DesktopBox> {
    with_app(|a| a.state.boxes.iter().find(|b| b.id == id).cloned())
}

fn save() {
    with_app(|a| store::save(&a.state));
}

/// Asks a running Organizer to quit and waits up to 10 seconds for it to finish, so its
/// files can be replaced. Used by the installer and uninstaller: `organizer.exe exit`.
pub fn request_exit() {
    unsafe {
        let Ok(host) = FindWindowW(HOST_CLASS, None) else { return };
        let mut pid = 0;
        GetWindowThreadProcessId(host, Some(&mut pid));
        let process = OpenProcess(PROCESS_SYNCHRONIZE, false, pid);
        if PostMessageW(Some(host), WM_EXIT, WPARAM(0), LPARAM(0)).is_ok() {
            if let Ok(process) = process {
                WaitForSingleObject(process, 10_000);
                let _ = CloseHandle(process);
            }
        }
    }
}

/// Asks an already running Organizer to create a box. False if none is running.
pub fn request_new_box() -> bool {
    unsafe {
        match FindWindowW(HOST_CLASS, None) {
            Ok(host) if !host.is_invalid() => PostMessageW(Some(host), WM_NEW_BOX, WPARAM(0), LPARAM(0)).is_ok(),
            _ => false,
        }
    }
}

pub fn run(start_with_new_box: bool) {
    unsafe {
        // Two instances would fight over the same icons.
        let mutex = CreateMutexW(None, false, w!("Local\\OrganizerDesktopBoxes.v2"));
        if GetLastError() == ERROR_ALREADY_EXISTS || mutex.is_err() {
            return;
        }

        let instance: HINSTANCE = GetModuleHandleW(None).expect("module handle").into();
        let classes: [(PCWSTR, WNDPROC, WNDCLASS_STYLES); 4] = [
            (FRAME_CLASS, Some(frame_proc), CS_DBLCLKS),
            (TINT_CLASS, Some(tint_proc), WNDCLASS_STYLES(0)),
            (HOST_CLASS, Some(host_proc), WNDCLASS_STYLES(0)),
            (VEIL_CLASS, Some(tint_proc), WNDCLASS_STYLES(0)),
        ];
        for (name, proc, style) in classes {
            RegisterClassW(&WNDCLASSW {
                style,
                lpfnWndProc: proc,
                hInstance: instance,
                lpszClassName: name,
                ..Default::default()
            });
        }

        let host = CreateWindowExW(
            WS_EX_TOOLWINDOW,
            HOST_CLASS,
            w!("Organizer"),
            WS_POPUP,
            0, 0, 0, 0,
            None, None, Some(instance), None,
        )
        .expect("host window");

        let icon = make_tray_icon();
        with_app(|a| {
            a.state = store::load();
            a.theme = Rc::new(store::load_theme());
            a.theme_stamp = store::theme_stamp();
            a.host = host;
            a.tray_icon = icon;
        });
        add_tray_icon();
        report_finished_update();
        register_desktop_menu();
        migrate_autostart();
        connect();
        if start_with_new_box {
            new_box();
        }
        SetTimer(Some(host), POLL_TIMER, POLL_MS, None);
        if update::is_release_build() {
            SetTimer(Some(host), UPDATE_TIMER, UPDATE_FIRST_MS, None);
        }
        watch::start(host, WM_DESKTOP_DOUBLE_CLICK, WM_DESKTOP_RELEASE, WM_DESKTOP_DRAG, WM_VEIL);

        let mut msg = MSG::default();
        while GetMessageW(&mut msg, None, 0, 0).as_bool() {
            if settings::translate(&msg) {
                continue;
            }
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }

        // Never leave the desktop without icons.
        if let Some(d) = with_app(|a| a.desktop.clone().filter(|_| a.fade.hidden)) {
            let _ = d.set_icons_visible(true);
        }
        // Nor with its icons frozen or parked out of reach. The boxes stay rolled up in boxes.json.
        watch::set_freeze_target(None);
        watch::unfreeze();
        finish_rolls();
        unpark(&with_app(|a| a.state.boxes.clone()));
        remove_tray_icon();
        unregister_desktop_menu();
        destroy_box_windows();
        save();
        let _ = DestroyWindow(host);
        // Release Explorer's COM objects now, while COM still runs. Left in the thread-local
        // `APP`, they would be released during process teardown and Explorer would keep this
        // process alive, as an unkillable zombie, until Explorer itself restarts.
        let app = with_app(std::mem::take);
        drop(app);
        drop(mutex);
    }
}

// ---- Tray ----

/// The app icon embedded by build.rs (from assets/organizer.ico), at the tray's size.
unsafe fn make_tray_icon() -> HICON {
    /// Resource id given to the icon in build.rs.
    const ICON_ID: u16 = 1;
    unsafe {
        let instance: HINSTANCE = GetModuleHandleW(None).expect("module handle").into();
        let (cx, cy) = (GetSystemMetrics(SM_CXSMICON), GetSystemMetrics(SM_CYSMICON));
        LoadImageW(Some(instance), PCWSTR(ICON_ID as usize as *const u16), IMAGE_ICON, cx, cy, LR_DEFAULTCOLOR)
            .map(|h| HICON(h.0))
            .unwrap_or_else(|_| LoadIconW(None, IDI_APPLICATION).unwrap_or_default())
    }
}

fn tray_data() -> NOTIFYICONDATAW {
    let (host, icon) = with_app(|a| (a.host, a.tray_icon));
    let mut data = NOTIFYICONDATAW {
        cbSize: size_of::<NOTIFYICONDATAW>() as u32,
        hWnd: host,
        uID: 1,
        uFlags: NIF_ICON | NIF_MESSAGE | NIF_TIP,
        uCallbackMessage: WM_TRAY,
        hIcon: icon,
        ..Default::default()
    };
    fill_wstr(&mut data.szTip, "Organizer - desktop boxes");
    data
}

/// Copies `text` into a fixed, zeroed UTF-16 buffer, truncating to leave its null.
fn fill_wstr(buf: &mut [u16], text: &str) {
    let room = buf.len() - 1;
    for (slot, c) in buf[..room].iter_mut().zip(text.encode_utf16()) {
        *slot = c;
    }
}

/// A notification from the tray icon. Clicking it sends `NIN_BALLOONUSERCLICK`.
fn notify(title: &str, text: &str) {
    let mut data = tray_data();
    data.uFlags |= NIF_INFO;
    data.dwInfoFlags = NIIF_INFO;
    fill_wstr(&mut data.szInfoTitle, title);
    fill_wstr(&mut data.szInfo, text);
    unsafe {
        let _ = Shell_NotifyIconW(NIM_MODIFY, &data);
    }
}

// ---- Updates ----

fn start_update_check(manual: bool) {
    let (host, busy) = with_app(|a| (a.host, std::mem::replace(&mut a.checking_update, true)));
    if !busy && !update::check_async(host, WM_UPDATE, manual) {
        with_app(|a| a.checking_update = false);
    }
}

/// Automatic checks speak up only the first time they see a given release; a check from
/// the menu always answers.
fn on_update_checked(manual: bool, outcome: update::Outcome) {
    with_app(|a| a.checking_update = false);
    match outcome {
        update::Outcome::Newer(release) => {
            let seen = with_app(|a| a.update.as_ref().is_some_and(|r| r.tag == release.tag));
            if manual || !seen {
                let action = if release.installer.is_empty() { "open the download page" } else { "install it" };
                notify("Organizer update available", &format!("{} is available. Click to {action}.", release.tag));
            }
            with_app(|a| a.update = Some(release));
        }
        update::Outcome::UpToDate => {
            if manual {
                notify("Organizer is up to date", &format!("You have the latest version: {}.", update::label()));
            }
        }
        update::Outcome::Failed(e) => {
            store::log(&format!("update check failed: {e}"));
            if manual {
                notify("Could not check for updates", &e);
            }
        }
    }
}

/// Downloads the new release's installer, or opens its page if it has none.
fn install_update() {
    let Some(release) = with_app(|a| a.update.clone()) else { return };
    if with_app(|a| a.downloading_update) {
        return;
    }
    let host = with_app(|a| a.host);
    if update::download_async(host, WM_UPDATE_DOWNLOADED, &release) {
        with_app(|a| a.downloading_update = true);
        notify("Downloading Organizer update", &format!("{} will install in a moment.", release.tag));
    } else {
        open_update_page(&release);
    }
}

fn open_update_page(release: &update::Release) {
    unsafe {
        ShellExecuteW(None, w!("open"), &HSTRING::from(release.page.as_str()), None, None, SW_SHOWNORMAL);
    }
}

/// Runs the downloaded installer and quits so it can replace the exe. `/SILENT` shows its
/// progress but asks nothing, and it restarts Organizer when done (see installer/organizer.iss).
fn on_update_downloaded(result: Result<std::path::PathBuf, String>) {
    with_app(|a| a.downloading_update = false);
    if let Some(release) = with_app(|a| a.update.clone()) {
        if let Err(e) = store::save_pending_update(&release.tag) {
            store::log(&format!("could not note the pending update: {e}"));
        }
    }
    let started = result.and_then(|path| unsafe {
        let args = w!("/SILENT /SUPPRESSMSGBOXES /NORESTART");
        let run = ShellExecuteW(None, w!("open"), &HSTRING::from(path.as_os_str()), args, None, SW_SHOWNORMAL);
        // Values of 32 or less are errors.
        if run.0 as isize > 32 { Ok(()) } else { Err(format!("could not start the installer (error {})", run.0 as isize)) }
    });
    match started {
        Ok(()) => unsafe { PostQuitMessage(0) },
        Err(e) => {
            let _ = store::take_pending_update();
            store::log(&format!("update failed: {e}"));
            notify("Could not install the update", &e);
        }
    }
}

/// After an update, the installer starts Organizer again: say whether it worked.
fn report_finished_update() {
    let Some(tag) = store::take_pending_update() else { return };
    let installed = update::parse_tag(&tag).is_some_and(|wanted| update::current() >= wanted);
    if installed {
        store::log(&format!("updated to {tag}"));
        notify("Organizer was updated", &format!("You now have {}.", update::label()));
    } else {
        store::log(&format!("the update to {tag} did not finish, still on {}", update::label()));
        notify(
            "The update did not finish",
            &format!("You still have {}. Use Check for updates in the tray menu to try again.", update::label()),
        );
    }
}

fn add_tray_icon() {
    unsafe {
        let _ = Shell_NotifyIconW(NIM_ADD, &tray_data());
    }
}

fn remove_tray_icon() {
    unsafe {
        let _ = Shell_NotifyIconW(NIM_DELETE, &tray_data());
    }
}

/// The logon task that starts Organizer. See `set_autostart`.
const TASK_NAME: &str = "Organizer";

fn run_value_exists() -> bool {
    unsafe { RegGetValueW(HKEY_CURRENT_USER, RUN_KEY, RUN_VALUE, RRF_RT_REG_SZ, None, None, None).is_ok() }
}

/// Runs schtasks.exe without a console window, returning whether it succeeded.
fn schtasks(args: &[&str]) -> bool {
    use std::os::windows::process::CommandExt;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    std::process::Command::new("schtasks.exe")
        .args(args)
        .creation_flags(CREATE_NO_WINDOW)
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .is_ok_and(|s| s.success())
}

pub(crate) fn autostart_enabled() -> bool {
    run_value_exists() || schtasks(&["/Query", "/TN", TASK_NAME])
}

/// The task: at this user's logon, right away and at normal priority, with no time limit.
fn task_xml() -> String {
    let escape = |s: &str| s.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;").replace('"', "&quot;");
    let exe = std::env::current_exe().unwrap_or_default();
    let user = match (std::env::var("USERDOMAIN"), std::env::var("USERNAME")) {
        (Ok(d), Ok(u)) => format!("{d}\\{u}"),
        (_, Ok(u)) => u,
        _ => String::new(),
    };
    format!(
        r#"<?xml version="1.0" encoding="UTF-16"?>
<Task version="1.2" xmlns="http://schemas.microsoft.com/windows/2004/02/mit/task">
  <RegistrationInfo><Description>Starts Organizer when you sign in.</Description></RegistrationInfo>
  <Triggers><LogonTrigger><Enabled>true</Enabled><UserId>{user}</UserId></LogonTrigger></Triggers>
  <Principals><Principal id="Author"><UserId>{user}</UserId><LogonType>InteractiveToken</LogonType><RunLevel>LeastPrivilege</RunLevel></Principal></Principals>
  <Settings>
    <MultipleInstancesPolicy>IgnoreNew</MultipleInstancesPolicy>
    <DisallowStartIfOnBatteries>false</DisallowStartIfOnBatteries>
    <StopIfGoingOnBatteries>false</StopIfGoingOnBatteries>
    <AllowHardTerminate>true</AllowHardTerminate>
    <StartWhenAvailable>false</StartWhenAvailable>
    <IdleSettings><StopOnIdleEnd>false</StopOnIdleEnd><RestartOnIdle>false</RestartOnIdle></IdleSettings>
    <AllowStartOnDemand>true</AllowStartOnDemand>
    <Enabled>true</Enabled>
    <ExecutionTimeLimit>PT0S</ExecutionTimeLimit>
    <Priority>4</Priority>
  </Settings>
  <Actions Context="Author"><Exec><Command>{}</Command></Exec></Actions>
</Task>
"#,
        escape(&exe.display().to_string()),
        user = escape(&user),
    )
}

/// Registers the logon task, replacing any older one. schtasks reads the file as UTF-16.
fn create_task() -> bool {
    let path = std::env::temp_dir().join("organizer-task.xml");
    let bytes: Vec<u8> = [0xFEFFu16].into_iter().chain(task_xml().encode_utf16()).flat_map(u16::to_le_bytes).collect();
    if std::fs::write(&path, bytes).is_err() {
        return false;
    }
    let ok = schtasks(&["/Create", "/TN", TASK_NAME, "/XML", &path.to_string_lossy(), "/F"]);
    let _ = std::fs::remove_file(&path);
    ok
}

/// Moves a "Start with Windows" left in the Run key (by older versions or the installer)
/// to the logon task. Runs on its own thread
/// so startup never waits for schtasks.
fn migrate_autostart() {
    if !run_value_exists() {
        return;
    }
    let _ = std::thread::Builder::new().name("autostart".into()).spawn(|| {
        if create_task() {
            delete_run_value();
        } else {
            store::log("could not create the logon task, keeping the Run key");
        }
    });
}

fn delete_run_value() {
    unsafe {
        let mut key = HKEY::default();
        if RegOpenKeyExW(HKEY_CURRENT_USER, RUN_KEY, None, KEY_SET_VALUE, &mut key).is_ok() {
            let _ = RegDeleteValueW(key, RUN_VALUE);
            let _ = RegCloseKey(key);
        }
    }
}

pub(crate) fn locked() -> bool {
    with_app(|a| a.state.locked)
}

pub(crate) fn set_locked(locked: bool) {
    with_app(|a| a.state.locked = locked);
    save();
}

pub(crate) fn double_click_hides() -> bool {
    with_app(|a| a.state.double_click_hides)
}

/// Turning it off while hidden shows everything again, since the gesture to do so is gone.
pub(crate) fn set_double_click_hides(on: bool) {
    with_app(|a| a.state.double_click_hides = on);
    save();
    if !on {
        set_hidden(false);
    }
}

/// Makes Explorer reload the desktop, as F5 does, so it applies a changed Windows setting.
/// Explorer does not reliably keep icon positions through a reload (it can fall back to its
/// default layout), so the layout is recorded first and put back once the reload is done.
pub(crate) fn refresh_desktop() {
    finish_rolls();
    let d = with_app(|a| a.desktop.clone());
    if let Some(d) = &d {
        let before = d.icons().unwrap_or_default();
        with_app(|a| {
            // Toggled again mid-reload: the layout recorded first is still the right one.
            let before = a.reload.take().map_or(before, |r| r.before);
            a.reload = Some(Reload { before, checks: 0 });
        });
    }
    if !matches!(d.map(|d| d.refresh_view()), Some(Ok(()))) {
        unsafe { SHChangeNotify(SHCNE_ASSOCCHANGED, SHCNF_IDLIST, None, None) };
    }
}

/// Starting with Windows uses a logon task rather than the Run key: Windows holds Run-key
/// apps back for several seconds after sign-in and then starts them one after another,
/// while a logon task starts as soon as the user signs in. The Run key is only a fallback
/// for when the task cannot be created.
pub(crate) fn set_autostart(enable: bool) {
    if enable {
        if create_task() {
            delete_run_value();
            return;
        }
        store::log("could not create the logon task, using the Run key");
        unsafe {
            let mut key = HKEY::default();
            if RegOpenKeyExW(HKEY_CURRENT_USER, RUN_KEY, None, KEY_SET_VALUE, &mut key).is_err() {
                store::log("could not open the Run key");
                return;
            }
            let _ = RegSetValueExW(key, RUN_VALUE, None, REG_SZ, Some(&reg_sz(&exe_command(""))));
            let _ = RegCloseKey(key);
        }
    } else {
        delete_run_value();
        let _ = schtasks(&["/Delete", "/TN", TASK_NAME, "/F"]);
    }
}

/// This exe, quoted, followed by `args`.
fn exe_command(args: &str) -> String {
    let exe = std::env::current_exe().unwrap_or_default();
    format!("\"{}\"{}{}", exe.display(), if args.is_empty() { "" } else { " " }, args)
}

/// A REG_SZ value: UTF-16 with a terminating null.
fn reg_sz(text: &str) -> Vec<u8> {
    text.encode_utf16().chain([0]).flat_map(u16::to_le_bytes).collect()
}

fn set_default_value(subkey: PCWSTR, text: &str) -> bool {
    unsafe {
        let mut key = HKEY::default();
        let created = RegCreateKeyExW(HKEY_CURRENT_USER, subkey, None, None, REG_OPTION_NON_VOLATILE, KEY_SET_VALUE, None, &mut key, None);
        if created.is_err() {
            return false;
        }
        let ok = RegSetValueExW(key, None, None, REG_SZ, Some(&reg_sz(text))).is_ok();
        let _ = RegCloseKey(key);
        ok
    }
}

/// Adds "New box" to the desktop's right-click menu. Rewritten at every start, so the
/// command follows the exe if it moves.
fn register_desktop_menu() {
    if !(set_default_value(MENU_KEY, "New box") && set_default_value(MENU_COMMAND_KEY, &exe_command("new"))) {
        store::log("could not add New box to the desktop menu");
    }
}

fn unregister_desktop_menu() {
    unsafe {
        let _ = RegDeleteTreeW(HKEY_CURRENT_USER, MENU_KEY);
    }
}

/// Runs a popup menu and returns the chosen command. The menu needs its owner in the
/// foreground to close when the user clicks elsewhere.
unsafe fn track_menu(menu: HMENU) -> usize {
    unsafe {
        let host = with_app(|a| a.host);
        let mut p = POINT::default();
        let _ = GetCursorPos(&mut p);
        let _ = SetForegroundWindow(host);
        let cmd = TrackPopupMenu(menu, TPM_RETURNCMD | TPM_RIGHTBUTTON, p.x, p.y, Some(0), host, None);
        let _ = PostMessageW(Some(host), WM_NULL, WPARAM(0), LPARAM(0));
        let _ = DestroyMenu(menu);
        cmd.0 as usize
    }
}

fn show_tray_menu() {
    unsafe {
        let Ok(menu) = CreatePopupMenu() else { return };
        let locked = with_app(|a| a.state.locked);
        let check = |on: bool| if on { MF_CHECKED } else { MF_UNCHECKED };
        let _ = AppendMenuW(menu, MF_STRING, CMD_NEW, w!("New box"));
        let hidden = with_app(|a| a.fade.hidden);
        let _ = AppendMenuW(menu, MF_STRING, CMD_SETTINGS, w!("Settings..."));
        let _ = AppendMenuW(menu, MF_SEPARATOR, 0, None);
        let _ = AppendMenuW(menu, MF_STRING | check(autostart_enabled()), CMD_AUTOSTART, w!("Start with Windows"));
        let _ = AppendMenuW(menu, MF_STRING, CMD_RESTORE, w!("Remove all boxes and restore original layout..."));
        let _ = AppendMenuW(menu, MF_SEPARATOR, 0, None);
        let _ = AppendMenuW(menu, MF_STRING | MF_GRAYED, 0, &HSTRING::from(update::label()));
        if let Some(release) = with_app(|a| a.update.clone()) {
            let downloading = with_app(|a| a.downloading_update);
            let item = HSTRING::from(if downloading {
                format!("Downloading update {}...", release.tag)
            } else if !release.installer.is_empty() {
                format!("Install update {}", release.tag)
            } else {
                format!("Download update {}", release.tag)
            });
            let flags = MF_STRING | if downloading { MF_GRAYED } else { MF_ENABLED };
            let _ = AppendMenuW(menu, flags, CMD_INSTALL_UPDATE, &item);
        }
        let checking = with_app(|a| a.checking_update);
        let label = if checking { w!("Checking for updates...") } else { w!("Check for updates") };
        let _ = AppendMenuW(menu, MF_STRING | if checking { MF_GRAYED } else { MF_ENABLED }, CMD_CHECK_UPDATE, label);
        let _ = AppendMenuW(menu, MF_SEPARATOR, 0, None);
        let _ = AppendMenuW(menu, MF_STRING, CMD_EXIT, w!("Exit"));
        match track_menu(menu) {
            CMD_NEW => new_box(),
            CMD_LOCK => set_locked(!locked),
            CMD_THEME => open_theme(),
            CMD_SETTINGS => settings::open(),
            CMD_HIDE => set_hidden(!hidden),
            CMD_AUTOSTART => set_autostart(!autostart_enabled()),
            CMD_RESTORE => restore_original(),
            CMD_CHECK_UPDATE => start_update_check(true),
            CMD_INSTALL_UPDATE => install_update(),
            CMD_EXIT => PostQuitMessage(0),
            _ => {}
        }
        settings::refresh();
    }
}

pub(crate) fn open_theme() {
    if !store::theme_path().exists() {
        store::load_theme();
    }
    let path = HSTRING::from(store::theme_path().as_os_str());
    unsafe {
        let opened = ShellExecuteW(None, w!("open"), &path, None, None, SW_SHOWNORMAL);
        // Values of 32 or less are errors, such as no app being registered for .css files.
        if opened.0 as isize <= 32 {
            ShellExecuteW(None, w!("open"), w!("notepad.exe"), &path, None, SW_SHOWNORMAL);
        }
    }
}

fn show_box_menu(id: u64) {
    unsafe {
        let Some(b) = find_box(id) else { return };
        let Ok(menu) = CreatePopupMenu() else { return };
        let _ = AppendMenuW(menu, MF_STRING, CMD_NEW, w!("New box"));
        let _ = AppendMenuW(menu, MF_STRING, CMD_RENAME, w!("Rename"));
        let _ = AppendMenuW(menu, MF_STRING, CMD_ROLL, if b.collapsed { w!("Expand") } else { w!("Roll up") });
        // Destroyed along with the menu that holds it.
        if let Ok(arrange) = CreatePopupMenu() {
            let pick = |a: Arrange| if b.arrange == a { MF_CHECKED } else { MF_UNCHECKED };
            let _ = AppendMenuW(arrange, MF_STRING | pick(Arrange::Auto), CMD_ARRANGE_AUTO, w!("Automatically, each new icon after the last"));
            let _ = AppendMenuW(arrange, MF_STRING | pick(Arrange::Free), CMD_ARRANGE_FREE, w!("Where I drop them"));
            let _ = AppendMenuW(menu, MF_POPUP, arrange.0 as usize, w!("Arrange icons"));
        }
        let _ = AppendMenuW(menu, MF_SEPARATOR, 0, None);
        let _ = AppendMenuW(menu, MF_STRING, CMD_DELETE, w!("Delete box (icons stay on the desktop)"));
        match track_menu(menu) {
            CMD_NEW => new_box(),
            CMD_RENAME => begin_rename(id),
            CMD_ROLL => set_collapsed(id, !b.collapsed),
            CMD_ARRANGE_AUTO => set_arrange(id, Arrange::Auto),
            CMD_ARRANGE_FREE => set_arrange(id, Arrange::Free),
            CMD_DELETE => delete_box(id),
            _ => {}
        }
    }
}

// ---- Desktop connection ----

/// (Re)builds everything tied to Explorer. Run at startup and whenever Explorer
/// restarts, which destroys all our child windows along with their parent.
fn connect() -> bool {
    let desktop = match Desktop::connect() {
        Ok(d) => d,
        Err(e) => {
            store::log(&format!("cannot reach the desktop yet: {e}"));
            with_app(|a| a.desktop = None);
            return false;
        }
    };
    let metrics = read_metrics(&desktop).ok();
    // Explorer restarted while the desktop was hidden: start over with everything shown.
    if with_app(|a| std::mem::take(&mut a.fade).hidden) {
        let _ = desktop.set_icons_visible(true);
    }
    destroy_box_windows();
    with_app(|a| {
        a.desktop = Some(desktop);
        a.metrics = metrics;
        // The windows are new and `place_all` below puts every icon where it ends up.
        a.rolling.clear();
        a.place_when_settled = true;
    });
    for id in box_ids() {
        create_box_windows(id);
    }
    if let Some(view) = with_app(|a| a.desktop.as_ref().map(Desktop::hwnd)) {
        ensure_veil(view);
    }
    place_all();
    trim_memory();
    true
}

fn read_metrics(d: &Desktop) -> windows::core::Result<Metrics> {
    let t = with_app(|a| a.theme.clone());
    d.metrics(t.title_height, t.border_width, t.padding)
}

/// Hands pages back to Windows. Organizer idles nearly all the time, and most of its
/// working set is shell DLL code it only needed at startup or to show a menu.
fn trim_memory() {
    unsafe {
        let _ = SetProcessWorkingSetSize(GetCurrentProcess(), usize::MAX, usize::MAX);
    }
}

/// Work area of the monitor a rectangle is on, in view coordinates.
fn area_of(view: HWND, r: &Rect) -> Rect {
    unsafe {
        let mut screen = [POINT { x: r.x, y: r.y }, POINT { x: r.x + r.w, y: r.y + r.h }];
        MapWindowPoints(Some(view), None, &mut screen);
        let rc = RECT { left: screen[0].x, top: screen[0].y, right: screen[1].x, bottom: screen[1].y };
        let monitor = MonitorFromRect(&rc, MONITOR_DEFAULTTONEAREST);
        let mut info = MONITORINFO { cbSize: size_of::<MONITORINFO>() as u32, ..Default::default() };
        let _ = GetMonitorInfoW(monitor, &mut info);
        let mut pts = [
            POINT { x: info.rcWork.left, y: info.rcWork.top },
            POINT { x: info.rcWork.right, y: info.rcWork.bottom },
        ];
        MapWindowPoints(None, Some(view), &mut pts);
        Rect { x: pts[0].x, y: pts[0].y, w: pts[1].x - pts[0].x, h: pts[1].y - pts[0].y }
    }
}

/// Saves the layout once, before Organizer first changes anything, and then frees icon
/// placement. Does nothing while there are no boxes, so a box-less Organizer leaves the
/// desktop's settings alone.
fn prepare_desktop(d: &Desktop) -> windows::core::Result<()> {
    if with_app(|a| a.state.boxes.is_empty()) {
        return Ok(());
    }
    if !store::has_snapshot() {
        let snapshot = Snapshot {
            folder_flags: d.folder_flags()?,
            icons: d.icons()?.into_iter().map(|i| (i.key, i.x, i.y)).collect(),
        };
        if let Err(e) = store::save_snapshot(&snapshot) {
            store::log(&format!("could not save the original layout: {e}"));
        }
    }
    d.allow_free_placement()
}

/// Moves every box's icons to their slots and syncs windows to the settled rectangles.
fn place_all() {
    sync_freeze_target();
    let Some((d, m)) = with_app(|a| a.desktop.clone().zip(a.metrics)) else { return };
    if let Err(e) = prepare_desktop(&d) {
        store::log(&format!("could not prepare the desktop: {e}"));
        return;
    }
    let view = d.hwnd();
    let (moves, ids) = with_app(|a| {
        let moves = model::place_members(&mut a.state.boxes, &m, &|r| area_of(view, r));
        (moves, a.state.boxes.iter().map(|b| b.id).collect::<Vec<_>>())
    });
    for id in ids {
        sync_windows(id);
    }
    if let Err(e) = d.apply(&moves) {
        store::log(&format!("could not move icons: {e}"));
    }
    save();
}

fn poll() {
    sync_freeze_target();
    // Stay out of the way mid-gesture: a half-finished drag is not a final position.
    // Mid-roll, an open box has some icons still parked, which would read as dragged out.
    // While a display change settles, Explorer may have pulled icons onto a smaller screen:
    // they would read as dragged out of their boxes.
    let busy = with_app(|a| {
        a.polling || a.drag.is_some() || a.rename.is_some() || !a.rolling.is_empty() || a.display_pending.is_some()
    });
    if busy || game_is_running() || unsafe { GetAsyncKeyState(VK_LBUTTON.0 as i32) } as u16 & 0x8000 != 0 {
        return;
    }
    with_app(|a| a.polling = true);
    poll_inner();
    let trim = with_app(|a| {
        a.polling = false;
        a.ticks_since_trim += 1;
        let due = a.ticks_since_trim >= TICKS_PER_TRIM && a.worked_since_trim;
        if due {
            a.ticks_since_trim = 0;
            a.worked_since_trim = false;
        }
        due
    });
    if trim {
        trim_memory();
    }
}

/// True while a fullscreen app has the screen. Nobody can see or move the boxes then, so
/// Organizer stops touching Explorer and costs a game nothing.
fn game_is_running() -> bool {
    matches!(
        unsafe { SHQueryUserNotificationState() },
        Ok(QUNS_RUNNING_D3D_FULL_SCREEN | QUNS_BUSY | QUNS_PRESENTATION_MODE)
    )
}

/// True while the foreground window covers its whole monitor, like a game or a fullscreen
/// video. Catches what `game_is_running` can miss, such as a game that has not drawn yet.
fn fullscreen_in_front() -> bool {
    unsafe {
        let fg = GetForegroundWindow();
        if fg.is_invalid() || watch::is_desktop(fg) {
            return false;
        }
        let mut class = [0u16; 32];
        let n = GetClassNameW(fg, &mut class) as usize;
        if String::from_utf16_lossy(&class[..n]) == "Shell_TrayWnd" {
            return false;
        }
        let mut r = RECT::default();
        if GetWindowRect(fg, &mut r).is_err() {
            return false;
        }
        let mut info = MONITORINFO { cbSize: size_of::<MONITORINFO>() as u32, ..Default::default() };
        if !GetMonitorInfoW(MonitorFromWindow(fg, MONITOR_DEFAULTTONEAREST), &mut info).as_bool() {
            return false;
        }
        let m = info.rcMonitor;
        r.left <= m.left && r.top <= m.top && r.right >= m.right && r.bottom >= m.bottom
    }
}

/// The bounds of all screens together.
fn virtual_screen() -> RECT {
    unsafe {
        let (x, y) = (GetSystemMetrics(SM_XVIRTUALSCREEN), GetSystemMetrics(SM_YVIRTUALSCREEN));
        RECT { left: x, top: y, right: x + GetSystemMetrics(SM_CXVIRTUALSCREEN), bottom: y + GetSystemMetrics(SM_CYVIRTUALSCREEN) }
    }
}

/// A display change: wait for it to settle before touching anything. See `DISPLAY_TIMER`.
fn on_display_change() {
    let host = with_app(|a| {
        a.display_pending = Some(virtual_screen());
        a.host
    });
    // Restarts the wait if one is already running.
    unsafe { SetTimer(Some(host), DISPLAY_TIMER, DISPLAY_SETTLE_MS, None) };
}

/// Lays the boxes out again once the screen has kept its size through a whole wait and no
/// fullscreen app is in front. A game that changed the resolution keeps this waiting until
/// it closes or is left, by which time the screen is usually back to its normal size and
/// nothing has to move at all.
fn display_settle() {
    let now = virtual_screen();
    let waiting = game_is_running() || fullscreen_in_front();
    let settled = with_app(|a| {
        let same = a.display_pending == Some(now);
        a.display_pending = Some(now);
        same && !waiting
    });
    if !settled {
        return; // the timer repeats
    }
    let host = with_app(|a| {
        a.display_pending = None;
        a.host
    });
    unsafe {
        let _ = KillTimer(Some(host), DISPLAY_TIMER);
    }
    // The scale may have changed along with the resolution.
    if let Some(d) = with_app(|a| a.desktop.clone()) {
        if let Ok(m) = read_metrics(&d) {
            with_app(|a| a.metrics = Some(m));
        }
    }
    place_all();
}

fn desktop_is_active() -> bool {
    watch::is_desktop(unsafe { GetForegroundWindow() })
}

/// Asking Explorer about every icon is the app's only recurring cost, so it only happens
/// when an icon could have been dragged: after input, with the desktop in the foreground.
fn icons_need_checking() -> bool {
    let mut input = LASTINPUTINFO { cbSize: size_of::<LASTINPUTINFO>() as u32, ..Default::default() };
    let _ = unsafe { GetLastInputInfo(&mut input) }.ok();
    let active = desktop_is_active();
    with_app(|a| {
        a.ticks_since_check += 1;
        let used = input.dwTime != a.last_input && (active || a.desktop_was_active);
        let due = used || a.ticks_since_check >= TICKS_PER_FULL_CHECK;
        a.last_input = input.dwTime;
        a.desktop_was_active = active;
        if due {
            a.ticks_since_check = 0;
            a.worked_since_trim = true;
        }
        due
    })
}

/// Applies `theme.css` if it was saved since the last check.
fn reload_theme_if_changed(d: &Desktop) {
    let stamp = store::theme_stamp();
    if with_app(|a| a.theme_stamp) == stamp {
        return;
    }
    let theme = Rc::new(store::load_theme());
    // Loading recreates a deleted file, so read the stamp again.
    let stamp = store::theme_stamp();
    with_app(|a| {
        a.theme = theme;
        a.theme_stamp = stamp;
    });
    if let Ok(m) = read_metrics(d) {
        with_app(|a| a.metrics = Some(m));
    }
    place_all();
    for id in box_ids() {
        repaint(id);
    }
}

fn box_ids() -> Vec<u64> {
    with_app(|a| a.state.boxes.iter().map(|b| b.id).collect())
}

fn poll_inner() {
    let Some(d) = with_app(|a| a.desktop.clone()) else {
        connect();
        return;
    };
    if !unsafe { IsWindow(Some(d.hwnd())) }.as_bool() {
        connect();
        return;
    }
    // Hidden, nothing can be seen or dragged, so there is nothing to check.
    if with_app(|a| a.state.boxes.is_empty() || a.fade.hidden) {
        return;
    }
    // Explorer sometimes raises its icon list (showing icons, refreshing): the boxes would
    // still be there, just underneath. The topmost child is one cheap lookup.
    if unsafe { GetWindow(d.hwnd(), GW_CHILD) }.is_ok_and(|top| top == d.list()) {
        for (frame, tint) in all_box_windows() {
            raise(frame, tint);
        }
    }
    reload_theme_if_changed(&d);
    // A pending reload is watched every second until it is done.
    if !icons_need_checking() && with_app(|a| a.reload.is_none() && !a.place_when_settled) {
        return;
    }
    let result = (|| {
        prepare_desktop(&d)?;
        Ok::<_, windows::core::Error>((read_metrics(&d)?, d.icons()?))
    })();
    let (m, icons) = match result {
        Ok(v) => v,
        Err(e) => {
            store::log(&format!("lost the desktop, reconnecting: {e}"));
            with_app(|a| a.desktop = None);
            return;
        }
    };
    // An empty list is Explorer still loading, not every file having been deleted. While it
    // reloads the desktop (F5, a changed setting) the list also fills in over a moment, and
    // icons not back yet would read as gone: they would leave their boxes and come back in
    // a shuffled order. So the list is only trusted once two checks in a row agree on its size.
    let settled = with_app(|a| std::mem::replace(&mut a.last_icon_count, icons.len()) == icons.len());
    let settled = settled && !icons.is_empty();
    let view = d.hwnd();

    // Just connected, maybe before Explorer had loaded every icon: once the list has
    // settled, late icons go into their boxes instead of reading as dragged out.
    if with_app(|a| a.place_when_settled && a.reload.is_none()) {
        if settled {
            with_app(|a| a.place_when_settled = false);
            place_all();
        }
        return;
    }

    // After a reload Organizer started, or one that reset the layout on its own, nothing
    // the user did is in these positions: put the recorded layout back instead of reading
    // them as drags. Boxes keep their members.
    let reload = with_app(|a| {
        a.metrics = Some(m);
        let r = a.reload.as_mut()?;
        r.checks += 1;
        let done = (settled && r.checks >= RELOAD_MIN_CHECKS) || r.checks >= RELOAD_MAX_CHECKS;
        Some(done.then(|| a.reload.take().map(|r| r.before)).flatten())
    });
    let reset = match reload {
        Some(Some(before)) => Some(before),
        Some(None) => return, // still reloading
        None if !settled => return,
        None => with_app(|a| model::looks_like_reset(&a.state.boxes, &icons, &m).then(|| a.last_icons.clone())),
    };
    if let Some(before) = reset {
        store::log("the desktop was reloaded, putting the icons back");
        let moves = with_app(|a| model::restore_layout(&mut a.state.boxes, &before, &icons, &m, &|r| area_of(view, r)));
        for id in box_ids() {
            sync_windows(id);
        }
        if let Err(e) = d.apply(&moves) {
            store::log(&format!("could not move icons: {e}"));
        }
        // The next check compares against the restored layout, not this one.
        with_app(|a| a.last_icons = before);
        save();
        return;
    }

    let outcome = with_app(|a| {
        let outcome = model::reconcile(&mut a.state.boxes, &icons, &m, &|r| area_of(view, r));
        a.last_icons = icons.clone();
        outcome
    });
    for id in &outcome.resized {
        sync_windows(*id);
    }
    if let Err(e) = d.apply(&outcome.moves) {
        store::log(&format!("could not move icons: {e}"));
    }
    if outcome.changed {
        save();
    }
}

// ---- Box actions ----

fn new_box() {
    set_hidden(false); // a new box should be seen
    let Some((d, m)) = with_app(|a| a.desktop.clone().zip(a.metrics)) else { return };
    let icons = d.icons().unwrap_or_default();
    let view = d.hwnd();
    let (width, height) = (m.cell_w * 4 + 2 * (m.border + m.pad), m.height_for(m.cell_w * 4, 8));
    let id = with_app(|a| {
        // Search the monitor under the cursor, where the user just clicked.
        let mut cursor = POINT::default();
        unsafe {
            let _ = GetCursorPos(&mut cursor);
            let _ = ScreenToClient(view, &mut cursor);
        }
        let area = area_of(view, &Rect { x: cursor.x, y: cursor.y, w: 1, h: 1 });
        let rect = model::free_spot(&area, width, height, &icons, &a.state.boxes, &m);
        a.state.next_id += 1;
        let id = a.state.next_id;
        a.state.boxes.push(DesktopBox {
            id,
            name: format!("Box {}", id),
            rect,
            members: Vec::new(),
            collapsed: false,
            arrange: Arrange::Auto,
        });
        id
    });
    create_box_windows(id);
    if let Err(e) = prepare_desktop(&d) {
        store::log(&format!("could not prepare the desktop: {e}"));
    }
    save();
}

/// Rolls a box up to its title bar, parking its icons off-screen, or opens it again.
/// The box slides between the two heights. Clicking again mid-roll turns it around.
fn set_collapsed(id: u64, collapsed: bool) {
    end_rename(true);
    let Some((d, m)) = with_app(|a| a.desktop.clone().zip(a.metrics)) else { return };
    let view = d.hwnd();
    let host = with_app(|a| {
        let from = displayed_rect(a, id)?.h;
        let b = a.state.boxes.iter_mut().find(|b| b.id == id && b.collapsed != collapsed)?;
        b.collapsed = collapsed;
        // Settle first, so a box opening near the bottom of the screen slides up before it
        // grows. Its icons are left to the animation.
        model::place_members(std::slice::from_mut(b), &m, &|r| area_of(view, r));
        let to = b.shown(&m).h;
        let icons = match a.rolling.remove(&id) {
            Some(turned_around) => turned_around.icons,
            None => model::rolling_targets(b, &m, from),
        };
        a.rolling.insert(id, Roll { from, to, h: from, start: std::time::Instant::now(), icons });
        Some(a.host)
    });
    let Some(host) = host else { return };
    // Frames move icons with the fast call, which uses the handles read here.
    if let Err(e) = d.refresh() {
        store::log(&format!("could not read icons: {e}"));
    }
    save();
    unsafe { SetTimer(Some(host), ROLL_TIMER, FADE_FRAME_MS, None) };
    roll_step();
}

/// One frame of every running roll: new heights, and the icons whose rows were just
/// covered or uncovered. A finished roll ends with `place_all`, so Explorer keeps the result.
fn roll_step() {
    let info = with_app(|a| {
        let (d, m) = a.desktop.clone().zip(a.metrics).filter(|_| !a.rolling.is_empty())?;
        let (mut moves, mut ids, mut done) = (Vec::new(), Vec::new(), Vec::new());
        for (&id, r) in a.rolling.iter_mut() {
            let Some(b) = a.state.boxes.iter().find(|b| b.id == id) else {
                done.push(id);
                continue;
            };
            let t = (r.start.elapsed().as_secs_f32() * 1000.0 / ROLL_MS).min(1.0);
            let eased = 1.0 - (1.0 - t).powi(3); // ease-out, like the fade
            r.h = r.from + ((r.to - r.from) as f32 * eased).round() as i32;
            let icons = model::rolling_targets(b, &m, r.h);
            moves.extend(icons.iter().filter(|i| !r.icons.contains(i)).cloned());
            r.icons = icons;
            ids.push(id);
            if t >= 1.0 {
                done.push(id);
            }
        }
        for id in &done {
            a.rolling.remove(id);
        }
        Some((d, moves, ids, done, a.rolling.is_empty(), a.host))
    });
    let Some((d, moves, ids, done, idle, host)) = info else {
        let host = with_app(|a| a.host);
        unsafe {
            let _ = KillTimer(Some(host), ROLL_TIMER);
        }
        return;
    };
    // Icons first: one leaving is gone before the edge passes over it.
    if let Err(e) = d.follow(&moves) {
        store::log(&format!("could not move icons: {e}"));
    }
    for id in ids {
        sync_windows(id);
    }
    if idle {
        unsafe {
            let _ = KillTimer(Some(host), ROLL_TIMER);
        }
    }
    if !done.is_empty() {
        place_all();
    }
}

/// Explorer pulls the icons of rolled-up boxes, which it sees as off the desktop, back onto
/// it when a drag starts or ends there. They can't be kept from that, so `watch` freezes
/// the icons' drawing at those moments, and this parks them again before drawing resumes:
/// the desktop is only ever drawn with them out of sight.
fn start_reparking(moment: &'static str) {
    let host = with_app(|a| {
        let any = a.state.boxes.iter().any(|b| b.collapsed);
        if any {
            a.repark = Some(Repark { start: std::time::Instant::now(), fast: true, fixed: false, last_fix: None, moment });
        }
        any.then_some(a.host)
    });
    let Some(host) = host else {
        watch::unfreeze();
        return;
    };
    unsafe { SetTimer(Some(host), REPARK_TIMER, REPARK_FAST_MS, None) };
    repark();
}

/// One check: parks any icon of a rolled-up box that is on screen, with the fast move, and
/// lifts the freeze once that is done, or once it is clear there is nothing to do.
fn repark() {
    let info = with_app(|a| {
        let r = a.repark.as_mut()?;
        let elapsed = r.start.elapsed().as_millis();
        // Quick checks for as long as the icons are frozen, so the freeze ends promptly.
        let slow_down = r.fast && elapsed > REPARK_FAST_FOR_MS && !watch::is_frozen();
        r.fast &= !slow_down;
        // A drag keeps this going until it ends, however long it takes: the drop starts
        // the next round.
        let over = elapsed > REPARK_FOR_MS && !watch::is_dragging();
        let settled = r.last_fix.is_none_or(|t| t.elapsed().as_millis() >= REPARK_SETTLE_MS);
        let state = (elapsed, r.fixed && settled, r.moment, slow_down, over);
        if state.4 {
            a.repark = None;
        }
        // A roll in progress places those icons itself; a hidden desktop shows nothing.
        let quiet = a.fade.hidden || !a.rolling.is_empty() || a.drag.is_some();
        Some((state, a.desktop.clone().filter(|_| !quiet), a.metrics, a.host))
    });
    let host = with_app(|a| a.host);
    let Some(((elapsed, fixed_and_settled, moment, slow_down, done), desktop, metrics, _)) = info else {
        unsafe {
            let _ = KillTimer(Some(host), REPARK_TIMER);
        }
        watch::unfreeze();
        return;
    };
    if done {
        unsafe {
            let _ = KillTimer(Some(host), REPARK_TIMER);
        }
        watch::unfreeze();
        return;
    }
    if slow_down {
        unsafe { SetTimer(Some(host), REPARK_TIMER, REPARK_EVERY_MS, None) };
    }
    let (Some(d), Some(m)) = (desktop, metrics) else {
        watch::unfreeze();
        return;
    };
    let Ok(icons) = d.icons() else {
        watch::unfreeze();
        return;
    };
    let moves = with_app(|a| model::strays(&a.state.boxes, &icons, &m));
    if moves.is_empty() {
        // Parked again and left alone for a moment, or Explorer has had its moment and not
        // touched them. Mid-drag the icons stay frozen: Explorer can pull them back again
        // at any moment until the drop.
        let fixed = with_app(|a| a.repark.as_ref().is_some_and(|r| r.fixed));
        let calm = if fixed { fixed_and_settled } else { elapsed >= REPARK_FAST_FOR_MS };
        if calm && !watch::is_dragging() {
            watch::unfreeze();
        }
        return;
    }
    let frozen = watch::is_frozen();
    let first = with_app(|a| {
        let r = a.repark.as_mut()?;
        let first = !r.fixed;
        r.fixed = true;
        r.last_fix = Some(std::time::Instant::now());
        Some(first)
    })
    .unwrap_or(true);
    if first || !frozen {
        let shown = match (frozen, watch::freeze_was_late()) {
            (true, false) => "while frozen",
            (true, true) => "veil came up too late, so it may have showed",
            (false, _) => "NOT frozen, so it showed",
        };
        let again = if first { "" } else { " (once more)" };
        store::log(&format!("parking {} icons again{again} {elapsed} ms after a {moment}, {shown}", moves.len()));
    }
    if let Err(e) = d.follow(&moves) {
        store::log(&format!("could not park icons: {e}"));
        watch::unfreeze();
    }
}

/// Tells `watch` which icon list to freeze around drags: only while a box is rolled up,
/// so with none, drags on the desktop are never touched.
fn sync_freeze_target() {
    let list = with_app(|a| {
        let needed = a.state.boxes.iter().any(|b| b.collapsed) && !a.fade.hidden;
        a.desktop.as_ref().map(Desktop::list).filter(|l| needed && !l.is_invalid())
    });
    watch::set_freeze_target(list);
}

/// Jumps every running roll to its end, before anything that needs icons where they belong.
fn finish_rolls() {
    let host = with_app(|a| {
        let rolling = !a.rolling.is_empty();
        a.rolling.clear();
        rolling.then_some(a.host)
    });
    if let Some(host) = host {
        unsafe {
            let _ = KillTimer(Some(host), ROLL_TIMER);
        }
        place_all();
    }
}

/// Switches how a box places its icons. Going automatic closes any gaps.
fn set_arrange(id: u64, arrange: Arrange) {
    finish_rolls();
    with_app(|a| {
        if let Some(b) = a.state.boxes.iter_mut().find(|b| b.id == id) {
            b.set_arrange(arrange);
        }
    });
    place_all();
}

/// Puts the parked icons of these boxes back in their slots, leaving the boxes as they are.
fn unpark(boxes: &[DesktopBox]) {
    let Some((d, m)) = with_app(|a| a.desktop.clone().zip(a.metrics)) else { return };
    if let Err(e) = d.apply(&model::unpark_moves(boxes, &m)) {
        store::log(&format!("could not bring back the icons of rolled-up boxes: {e}"));
    }
}

fn delete_box(id: u64) {
    finish_rolls();
    // A deleted box leaves its icons where they are, so a rolled-up one opens first.
    if let Some(b) = find_box(id) {
        unpark(&[b]);
    }
    let handles = with_app(|a| {
        a.state.boxes.retain(|b| b.id != id);
        a.rendered_size.remove(&id);
        a.windows.remove(&id)
    });
    if let Some((frame, tint)) = handles {
        unsafe {
            let _ = DestroyWindow(frame);
            let _ = DestroyWindow(tint);
        }
    }
    save();
}

fn restore_original() {
    unsafe {
        let answer = MessageBoxW(
            None,
            w!("This deletes all boxes and puts your icons back where they were before you first used Organizer.\n\nNo files are affected."),
            w!("Organizer"),
            MB_OKCANCEL | MB_ICONQUESTION | MB_SETFOREGROUND,
        );
        if answer != IDOK {
            return;
        }
    }
    // Icons added since the snapshot are not in it, so none may stay parked.
    finish_rolls();
    unpark(&with_app(|a| a.state.boxes.clone()));
    destroy_box_windows();
    with_app(|a| a.state.boxes.clear());
    save();

    let Some(d) = with_app(|a| a.desktop.clone()) else { return };
    let Some(snapshot) = store::load_snapshot() else { return };
    let moves: Vec<model::Move> = snapshot
        .icons
        .into_iter()
        .map(|(key, x, y)| model::Move { key, x, y })
        .collect();
    let result = d
        .set_placement_flags(0)
        .and_then(|_| d.apply(&moves))
        .and_then(|_| d.set_placement_flags(snapshot.folder_flags));
    match result {
        // Keep the snapshot on failure, so the user can try again.
        Ok(()) => store::delete_snapshot(),
        Err(e) => store::log(&format!("could not restore the layout: {e}")),
    }
}

fn begin_rename(id: u64) {
    end_rename(true);
    let Some(b) = find_box(id) else { return };
    let Some((view, m)) = with_app(|a| a.desktop.as_ref().map(Desktop::hwnd).zip(a.metrics)) else { return };
    unsafe {
        let mut p = POINT { x: b.rect.x, y: b.rect.y };
        let _ = ClientToScreen(view, &mut p);
        let Ok(edit) = CreateWindowExW(
            WS_EX_TOPMOST | WS_EX_TOOLWINDOW,
            w!("EDIT"),
            &HSTRING::from(b.name.as_str()),
            WS_POPUP | WS_BORDER | WINDOW_STYLE(ES_AUTOHSCROLL as u32),
            p.x, p.y, b.rect.w, m.title,
            None, None, None, None,
        ) else { return };
        let font = GetStockObject(DEFAULT_GUI_FONT);
        SendMessageW(edit, WM_SETFONT, Some(WPARAM(font.0 as usize)), Some(LPARAM(1)));
        let old_proc = SetWindowLongPtrW(edit, GWLP_WNDPROC, rename_proc as *const () as isize);
        with_app(|a| a.rename = Some(Rename { id, edit, old_proc }));
        let _ = ShowWindow(edit, SW_SHOW);
        let _ = SetForegroundWindow(edit);
        let _ = SetFocus(Some(edit));
        SendMessageW(edit, EM_SETSEL, Some(WPARAM(0)), Some(LPARAM(-1)));
    }
}

fn end_rename(commit: bool) {
    // Taking it first makes this safe to re-enter: destroying the edit sends WM_KILLFOCUS.
    let Some(r) = with_app(|a| a.rename.take()) else { return };
    unsafe {
        // Unhook before reading: WM_GETTEXT must reach the edit control, because only it
        // holds the typed text. DefWindowProc would return the original name.
        SetWindowLongPtrW(r.edit, GWLP_WNDPROC, r.old_proc);
        let mut buf = [0u16; 128];
        let len = GetWindowTextW(r.edit, &mut buf) as usize;
        let name = String::from_utf16_lossy(&buf[..len]).trim().to_string();
        let _ = DestroyWindow(r.edit);
        if commit && !name.is_empty() {
            with_app(|a| {
                if let Some(b) = a.state.boxes.iter_mut().find(|b| b.id == r.id) {
                    b.name = name;
                }
            });
            save();
            repaint(r.id);
        }
    }
}

unsafe extern "system" fn rename_proc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    let enter = VK_RETURN.0 as usize;
    let esc = VK_ESCAPE.0 as usize;
    match msg {
        WM_KEYDOWN if wp.0 == enter => {
            end_rename(true);
            return LRESULT(0);
        }
        WM_KEYDOWN if wp.0 == esc => {
            end_rename(false);
            return LRESULT(0);
        }
        // Swallowed so the edit control does not beep at them.
        WM_CHAR if wp.0 == 13 || wp.0 == 27 => return LRESULT(0),
        WM_KILLFOCUS => {
            end_rename(true);
            return LRESULT(0);
        }
        _ => {}
    }
    let old = with_app(|a| a.rename.as_ref().map(|r| r.old_proc));
    unsafe {
        match old {
            Some(p) => CallWindowProcW(std::mem::transmute::<isize, WNDPROC>(p), hwnd, msg, wp, lp),
            None => DefWindowProcW(hwnd, msg, wp, lp),
        }
    }
}

// ---- Box windows ----

fn create_box_windows(id: u64) {
    let Some(view) = with_app(|a| a.desktop.as_ref().map(Desktop::hwnd)) else { return };
    let Some(b) = find_box(id) else { return };
    unsafe {
        let instance: HINSTANCE = GetModuleHandleW(None).expect("module handle").into();
        let make = |class: PCWSTR, ex: WINDOW_EX_STYLE| -> Option<HWND> {
            let hwnd = CreateWindowExW(
                ex | WS_EX_LAYERED | WS_EX_NOACTIVATE,
                class,
                w!(""),
                WS_CHILD | WS_CLIPSIBLINGS,
                b.rect.x, b.rect.y, b.rect.w, b.rect.h,
                Some(view), None, Some(instance), None,
            )
            .map_err(|e| store::log(&format!("could not create a box window: {e}")))
            .ok()?;
            SetWindowLongPtrW(hwnd, GWLP_USERDATA, id as isize);
            Some(hwnd)
        };
        let Some(tint) = make(TINT_CLASS, WS_EX_TRANSPARENT) else { return };
        let Some(frame) = make(FRAME_CLASS, WINDOW_EX_STYLE(0)) else {
            let _ = DestroyWindow(tint);
            return;
        };
        with_app(|a| {
            a.windows.insert(id, (frame, tint));
            a.rendered_size.remove(&id);
        });
        sync_windows(id);
        if with_app(|a| a.fade.alpha > 0) {
            let _ = ShowWindow(tint, SW_SHOWNA);
            let _ = ShowWindow(frame, SW_SHOWNA);
        }
    }
}

// ---- Hiding the desktop ----

/// Toggles on a double-click on empty desktop space. Not on an icon (that opens it) and
/// not on a box's title bar (that renames the box).
fn on_desktop_double_click(lp: LPARAM) {
    let pt = POINT { x: loword(lp.0), y: hiword(lp.0) };
    let Some((d, m, hidden)) = with_app(|a| {
        let busy = a.drag.is_some() || a.rename.is_some() || !a.state.double_click_hides;
        (!busy).then(|| Some((a.desktop.clone()?, a.metrics?, a.fade.hidden))).flatten()
    }) else {
        return;
    };
    let hit = unsafe { WindowFromPoint(pt) };
    if !watch::is_desktop(unsafe { GetAncestor(hit, GA_ROOT) }) {
        return;
    }
    if !hidden {
        if hit != d.hwnd() && hit != d.list() {
            return;
        }
        let mut p = pt;
        unsafe {
            let _ = ScreenToClient(d.hwnd(), &mut p);
        }
        // An icon's position is its image's corner; its clickable cell surrounds it.
        let on_icon = d.icons().map_or(true, |icons| {
            icons.iter().any(|i| {
                let (x, y) = (i.x - m.icon_x, i.y - m.icon_y);
                (x..x + m.cell_w).contains(&p.x) && (y..y + m.cell_h).contains(&p.y)
            })
        });
        if on_icon {
            return;
        }
    }
    set_hidden(!hidden);
}

/// Fades the boxes out or in. The icons switch at the start, so showing feels immediate.
fn set_hidden(hide: bool) {
    let Some((d, host)) = with_app(|a| {
        if a.fade.hidden == hide {
            return None;
        }
        a.fade.hidden = hide;
        a.fade.from = a.fade.alpha;
        a.fade.start = Some(std::time::Instant::now());
        Some((a.desktop.clone()?, a.host))
    }) else {
        return;
    };
    if let Err(e) = d.set_icons_visible(!hide) {
        store::log(&format!("could not {} the desktop icons: {e}", if hide { "hide" } else { "show" }));
    }
    if !hide {
        for (frame, tint) in all_box_windows() {
            raise(frame, tint);
            unsafe {
                let _ = ShowWindow(tint, SW_SHOWNA);
                let _ = ShowWindow(frame, SW_SHOWNA);
            }
        }
    }
    unsafe { SetTimer(Some(host), FADE_TIMER, FADE_FRAME_MS, None) };
    fade_step();
}

/// Puts a box above the icon list again: frame on top, its tint right below. Only the
/// stacking order changes.
fn raise(frame: HWND, tint: HWND) {
    let flags = SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE;
    unsafe {
        let _ = SetWindowPos(frame, Some(HWND_TOP), 0, 0, 0, 0, flags);
        let _ = SetWindowPos(tint, Some(frame), 0, 0, 0, 0, flags);
    }
}

fn all_box_windows() -> Vec<(HWND, HWND)> {
    with_app(|a| a.windows.values().copied().collect())
}

/// One frame of the fade. Only the windows' overall opacity changes, so nothing is redrawn.
fn fade_step() {
    let step = with_app(|a| {
        let f = &mut a.fade;
        let start = f.start?;
        let t = (start.elapsed().as_secs_f32() * 1000.0 / FADE_MS).min(1.0);
        let eased = 1.0 - (1.0 - t).powi(3); // ease-out: quick start, soft landing
        let to = if f.hidden { 0.0 } else { 255.0 };
        f.alpha = (f.from as f32 + (to - f.from as f32) * eased).round() as u8;
        let done = t >= 1.0;
        if done {
            f.start = None;
        }
        Some((f.alpha, done, f.hidden))
    });
    let host = with_app(|a| a.host);
    let Some((alpha, done, hidden)) = step else {
        unsafe {
            let _ = KillTimer(Some(host), FADE_TIMER);
        }
        return;
    };
    for (frame, tint) in all_box_windows() {
        if !hidden {
            // Showing the icons brings Explorer's icon list to the top, over the boxes, and
            // Explorer may do it a moment later. Raising every frame of the fade-in wins.
            raise(frame, tint);
        }
        set_opacity(frame, alpha);
        set_opacity(tint, alpha);
        if done && hidden {
            // Hidden windows cost the compositor nothing and can never catch a click.
            unsafe {
                let _ = ShowWindow(frame, SW_HIDE);
                let _ = ShowWindow(tint, SW_HIDE);
            }
        }
    }
    if done {
        unsafe {
            let _ = KillTimer(Some(host), FADE_TIMER);
        }
    }
}

fn blend(alpha: u8) -> BLENDFUNCTION {
    BLENDFUNCTION {
        BlendOp: AC_SRC_OVER as u8,
        SourceConstantAlpha: alpha,
        AlphaFormat: AC_SRC_ALPHA as u8,
        ..Default::default()
    }
}

/// Changes a layered window's overall opacity, keeping its pixels.
fn set_opacity(hwnd: HWND, alpha: u8) {
    unsafe {
        let _ = UpdateLayeredWindow(hwnd, None, None, None, None, None, COLORREF(0), Some(&blend(alpha)), ULW_ALPHA);
    }
}

fn destroy_box_windows() {
    let handles: Vec<_> = with_app(|a| {
        a.rendered_size.clear();
        a.windows.drain().map(|(_, h)| h).collect()
    });
    for (frame, tint) in handles {
        unsafe {
            let _ = DestroyWindow(frame);
            let _ = DestroyWindow(tint);
        }
    }
}

/// Theme lengths in device pixels for the current display scale.
fn sizes(t: &Theme, m: &Metrics, view: HWND) -> Sizes {
    let k = unsafe { GetDpiForWindow(view) }.max(96) as f32 / 96.0;
    Sizes {
        radius: t.radius * k,
        border: t.border_width * k,
        glow: t.glow_blur * k,
        title: m.title as f32,
        grip: m.grip(),
    }
}

/// Moves and sizes a box's windows, redrawing only if its size changed. A plain move is
/// just a window position, which keeps dragging cheap.
fn place_windows(id: u64, frame: HWND, tint: HWND, r: &Rect) {
    let Some((t, m, view, size)) = with_app(|a| {
        let view = a.desktop.as_ref()?.hwnd();
        Some((a.theme.clone(), a.metrics?, view, a.rendered_size.get(&id).copied()))
    }) else {
        return;
    };
    let margin = render::glow_margin(&sizes(&t, &m, view));
    unsafe {
        let flags = SWP_NOACTIVATE | SWP_NOREDRAW;
        let _ = SetWindowPos(frame, Some(HWND_TOP), r.x, r.y, r.w, r.h, flags);
        let _ = SetWindowPos(tint, Some(frame), r.x - margin, r.y - margin, r.w + 2 * margin, r.h + 2 * margin, flags);
    }
    if size != Some((r.w, r.h)) {
        repaint(id);
    }
}

fn sync_windows(id: u64) {
    let info = with_app(|a| {
        Some((*a.windows.get(&id)?, displayed_rect(a, id)?))
    });
    if let Some(((frame, tint), rect)) = info {
        place_windows(id, frame, tint, &rect);
    }
}

/// Redraws both layers of a box. Their pixels then live with the window manager, so
/// nothing stays allocated here and an idle box costs no CPU.
fn repaint(id: u64) {
    let Some(b) = find_box(id) else { return };
    let Some(((frame, tint), t, m, view, shown)) = with_app(|a| {
        Some((*a.windows.get(&id)?, a.theme.clone(), a.metrics?, a.desktop.as_ref()?.hwnd(), displayed_rect(a, id)?))
    }) else {
        return;
    };
    let s = sizes(&t, &m, view);
    let accent = t.accent;
    let (w, h) = (shown.w, shown.h);

    let mut top = render::frame_layer(&t, &s, accent, w, h);
    if let Some(mut mask) = title_mask(&b.name, &t, m.title, w, view) {
        render::draw_chevron(&mut mask, w, roll_chevron(&m, w, b.collapsed));
        render::blend_mask(&mut top, &mask, w, m.title, t.title_color.resolve(accent));
    }
    show_layer(frame, &top);
    drop(top);
    show_layer(tint, &render::tint_layer(&t, &s, accent, w, h));
    with_app(|a| a.rendered_size.insert(id, (w, h)));
}

/// Runs `f` with a memory DC holding a fresh top-down 32-bit bitmap of the given size.
fn with_bitmap<R>(w: i32, h: i32, f: impl FnOnce(HDC, &mut [u32]) -> R) -> Option<R> {
    unsafe {
        let info = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: w,
                biHeight: -h,
                biPlanes: 1,
                biBitCount: 32,
                ..Default::default()
            },
            ..Default::default()
        };
        let dc = CreateCompatibleDC(None);
        let mut bits = std::ptr::null_mut();
        let Ok(bitmap) = CreateDIBSection(Some(dc), &info, DIB_RGB_COLORS, &mut bits, None, 0) else {
            let _ = DeleteDC(dc);
            return None;
        };
        let previous = SelectObject(dc, bitmap.into());
        let result = f(dc, std::slice::from_raw_parts_mut(bits as *mut u32, (w * h) as usize));
        SelectObject(dc, previous);
        let _ = DeleteObject(bitmap.into());
        let _ = DeleteDC(dc);
        Some(result)
    }
}

fn show_layer(hwnd: HWND, layer: &Layer) {
    // Keeps the current fade, so a redraw mid-fade or while hidden does not pop in.
    let blend = blend(with_app(|a| a.fade.alpha));
    with_bitmap(layer.w, layer.h, |dc, px| unsafe {
        px.copy_from_slice(&layer.px);
        let size = SIZE { cx: layer.w, cy: layer.h };
        let origin = POINT::default();
        if let Err(e) = UpdateLayeredWindow(hwnd, None, None, Some(&size), Some(dc), Some(&origin), COLORREF(0), Some(&blend), ULW_ALPHA) {
            store::log(&format!("could not draw a box: {e}"));
        }
    });
}

/// Draws the title in white on black and returns its coverage, one byte per pixel.
/// Grayscale antialiasing, because ClearType's colored fringes need an opaque background.
fn title_mask(name: &str, t: &Theme, title_h: i32, w: i32, view: HWND) -> Option<Vec<u8>> {
    let dpi = unsafe { GetDpiForWindow(view) }.max(96) as f32;
    let px = |v: f32| (v * dpi / 96.0).round() as i32;
    let shown = if t.uppercase { name.to_uppercase() } else { name.to_string() };
    with_bitmap(w, title_h, |dc, bits| unsafe {
        let font = CreateFontW(
            -px(t.font_size), 0, 0, 0, t.font_weight, 0, 0, 0,
            DEFAULT_CHARSET, OUT_DEFAULT_PRECIS, CLIP_DEFAULT_PRECIS, ANTIALIASED_QUALITY,
            0, &HSTRING::from(t.font_family.as_str()),
        );
        let previous = SelectObject(dc, font.into());
        SetBkMode(dc, TRANSPARENT);
        SetTextColor(dc, COLORREF(0x00FFFFFF));
        SetTextCharacterExtra(dc, px(t.letter_spacing));
        let align = match t.text_align {
            Align::Left => DT_LEFT,
            Align::Center => DT_CENTER,
            Align::Right => DT_RIGHT,
        };
        // The text keeps clear of the roll-up button, and centered text stays centered.
        let pad = px(t.title_padding);
        let left = if t.text_align == Align::Center { pad.max(title_h) } else { pad };
        let mut rect = RECT { left, top: 0, right: w - pad.max(title_h), bottom: title_h };
        let mut text: Vec<u16> = shown.encode_utf16().collect();
        DrawTextW(dc, &mut text, &mut rect, align | DT_VCENTER | DT_SINGLELINE | DT_END_ELLIPSIS | DT_NOPREFIX);
        SelectObject(dc, previous);
        let _ = DeleteObject(font.into());
        bits.iter().map(|p| ((p >> 8) & 0xFF) as u8).collect()
    })
}

/// The roll-up button: a square at the right end of the title bar.
fn on_roll_button(x: i32, y: i32, w: i32, m: &Metrics) -> bool {
    (0..m.title).contains(&y) && (w - m.title..w).contains(&x)
}

/// The button's mark, pointing up to roll the box up or down to open it.
fn roll_chevron(m: &Metrics, w: i32, collapsed: bool) -> render::Chevron {
    let title = m.title as f32;
    render::Chevron {
        cx: w as f32 - title / 2.0,
        cy: title / 2.0,
        half: title * 0.16,
        stroke: (title / 20.0).max(1.0),
        up: !collapsed,
    }
}

fn hits_roll_button(hwnd: HWND, p: POINT) -> bool {
    let id = box_id(hwnd);
    find_box(id)
        .zip(with_app(|a| a.metrics))
        .is_some_and(|(b, m)| on_roll_button(p.x, p.y, b.rect.w, &m))
}

fn hit_edges(x: i32, y: i32, r: &Rect, m: &Metrics) -> Edges {
    let grip = m.grip();
    Edges {
        left: x < grip && y >= m.title,
        right: x >= r.w - grip && y >= m.title,
        top: false,
        bottom: y >= r.h - grip,
    }
}

fn cursor_for(e: Edges) -> PCWSTR {
    match (e.left, e.right, e.bottom) {
        (true, _, true) => IDC_SIZENESW,
        (_, true, true) => IDC_SIZENWSE,
        (_, _, true) => IDC_SIZENS,
        (true, _, _) | (_, true, _) => IDC_SIZEWE,
        _ => IDC_SIZEALL,
    }
}

fn client_point(lp: LPARAM) -> POINT {
    POINT { x: loword(lp.0), y: hiword(lp.0) }
}

fn begin_drag(hwnd: HWND, lp: LPARAM) {
    finish_rolls();
    let id = box_id(hwnd);
    let Some(b) = find_box(id) else { return };
    let Some((m, locked)) = with_app(|a| a.metrics.map(|m| (m, a.state.locked))) else { return };
    if locked {
        return;
    }
    let p = client_point(lp);
    let mut cursor = p;
    unsafe {
        let _ = ClientToScreen(hwnd, &mut cursor);
    }
    // A rolled-up box is only a title bar, so it can be moved but not resized.
    let edges = hit_edges(p.x, p.y, &b.shown(&m), &m);
    if let Some(d) = with_app(|a| a.desktop.clone()) {
        if let Err(e) = d.refresh() {
            store::log(&format!("could not read icons: {e}"));
        }
    }
    with_app(|a| a.drag = Some(Drag { id, edges, start: b.rect, cursor }));
    unsafe { SetCapture(hwnd) };
}

fn continue_drag(hwnd: HWND, lp: LPARAM) {
    let info = with_app(|a| {
        let drag = a.drag.as_ref()?;
        Some((drag.start, drag.edges, drag.cursor, a.metrics?, *a.windows.get(&drag.id)?, drag.id))
    });
    let Some((start, edges, origin, m, (frame, tint), id)) = info else { return };
    let mut cursor = client_point(lp);
    unsafe {
        let _ = ClientToScreen(hwnd, &mut cursor);
    }
    let min_h = m.height_for(m.min_width(), 1);
    let rect = model::drag_rect(start, edges, cursor.x - origin.x, cursor.y - origin.y, m.min_width(), min_h);
    let shown = with_app(|a| {
        let b = a.state.boxes.iter_mut().find(|b| b.id == id)?;
        b.rect = rect;
        Some(b.shown(&m))
    });
    place_windows(id, frame, tint, &shown.unwrap_or(rect));

    // Asking Explorer to move icons is posted, so fast mouse movement collapses into
    // one move and the box itself never waits for Explorer.
    let host = with_app(|a| {
        let first = !a.follow_pending;
        a.follow_pending = true;
        first.then_some(a.host)
    });
    if let Some(host) = host {
        unsafe {
            let _ = PostMessageW(Some(host), WM_FOLLOW, WPARAM(0), LPARAM(0));
        }
    }
}

/// Keeps the dragged box's icons in their slots while it moves.
fn follow_icons() {
    let info = with_app(|a| {
        a.follow_pending = false;
        let id = a.drag.as_ref()?.id;
        // A rolled-up box's icons are parked, so they have nowhere to follow it.
        let b = a.state.boxes.iter().find(|b| b.id == id && !b.collapsed)?;
        Some((a.desktop.clone()?, b.targets(&a.metrics?)))
    });
    if let Some((d, moves)) = info {
        if let Err(e) = d.follow(&moves) {
            store::log(&format!("could not move icons: {e}"));
        }
    }
}

fn end_drag() {
    if with_app(|a| a.drag.take()).is_some() {
        place_all();
    }
}

unsafe extern "system" fn frame_proc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    match msg {
        // Like a push button, the second click of a double-click on it is a click too.
        WM_LBUTTONDOWN | WM_LBUTTONDBLCLK if hits_roll_button(hwnd, client_point(lp)) => {
            if let Some(b) = find_box(box_id(hwnd)) {
                set_collapsed(b.id, !b.collapsed);
            }
        }
        WM_LBUTTONDOWN => begin_drag(hwnd, lp),
        WM_MOUSEMOVE => continue_drag(hwnd, lp),
        WM_LBUTTONUP => unsafe {
            let _ = ReleaseCapture();
            end_drag();
        },
        // Capture lost another way, such as Alt-Tab mid-drag: settle where the box is.
        WM_CAPTURECHANGED => end_drag(),
        WM_LBUTTONDBLCLK => begin_rename(box_id(hwnd)),
        WM_RBUTTONUP => show_box_menu(box_id(hwnd)),
        WM_SETCURSOR => unsafe {
            let id = box_id(hwnd);
            let mut p = POINT::default();
            let _ = GetCursorPos(&mut p);
            let _ = ScreenToClient(hwnd, &mut p);
            let cursor = match (find_box(id), with_app(|a| a.metrics.map(|m| (m, a.state.locked)))) {
                // Rolling up never moves anything, so it works while the boxes are locked.
                (Some(b), Some((m, _))) if on_roll_button(p.x, p.y, b.rect.w, &m) => IDC_HAND,
                (Some(b), Some((m, false))) => cursor_for(hit_edges(p.x, p.y, &b.shown(&m), &m)),
                _ => IDC_ARROW,
            };
            SetCursor(LoadCursorW(None, cursor).ok());
            return LRESULT(1);
        },
        _ => return unsafe { DefWindowProcW(hwnd, msg, wp, lp) },
    }
    LRESULT(0)
}

unsafe extern "system" fn tint_proc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    unsafe { DefWindowProcW(hwnd, msg, wp, lp) }
}

// ---- The veil ----
//
// Explorer pulls the icons of rolled-up boxes, parked just past the right edge of the
// rightmost screen, back into the last column of that screen when a drag starts or ends.
// Organizer parks them again within milliseconds, but Windows may draw them in between:
// WM_SETREDRAW, which `watch::freeze` sends, does not stop the desktop drawing on every
// Windows. So for those moments the edge is covered by a picture of itself, taken just
// before Explorer moves anything. It looks exactly like what is there, lets the mouse
// through, and sits below every other app and below the dragged icon's image.

/// Where Explorer puts pulled-back icons: the right-hand columns of the rightmost screen's
/// work area, in screen coordinates. One column more than they need, to be safe.
fn veil_rect(m: &Metrics, parked: usize) -> RECT {
    unsafe extern "system" fn rightmost(monitor: HMONITOR, _: HDC, _: *mut RECT, data: LPARAM) -> windows::core::BOOL {
        let best = unsafe { &mut *(data.0 as *mut Option<RECT>) };
        let mut info = MONITORINFO { cbSize: size_of::<MONITORINFO>() as u32, ..Default::default() };
        if unsafe { GetMonitorInfoW(monitor, &mut info) }.as_bool() && best.is_none_or(|b| info.rcWork.right > b.right) {
            *best = Some(info.rcWork);
        }
        true.into()
    }
    let mut best: Option<RECT> = None;
    unsafe {
        let _ = EnumDisplayMonitors(None, None, Some(rightmost), LPARAM(&mut best as *mut _ as isize));
    }
    let work = best.unwrap_or_default();
    let rows = ((work.bottom - work.top) / m.cell_h.max(1)).max(1) as usize;
    let columns = parked.div_ceil(rows) as i32 + 1;
    RECT { left: (work.right - columns * m.cell_w).max(work.left), ..work }
}

/// Puts the veil up from a picture of the screen taken now. Does nothing if it is already
/// up (its picture is still right) or no box is rolled up. Runs inside a message `watch`
/// sends, which holds up the mouse, so it is kept short.
fn show_veil() {
    let Some((view, m, parked)) = with_app(|a| {
        let parked: usize = a.state.boxes.iter().filter(|b| b.collapsed).map(|b| b.members.len()).sum();
        let view = a.desktop.as_ref()?.hwnd();
        (parked > 0 && !a.fade.hidden).then_some((view, a.metrics?, parked))
    }) else {
        return;
    };
    unsafe {
        let Some(veil) = ensure_veil(view) else { return };
        if IsWindowVisible(veil).as_bool() {
            return;
        }
        let r = veil_rect(&m, parked);
        let (w, h) = (r.right - r.left, r.bottom - r.top);
        if w <= 0 || h <= 0 {
            return;
        }
        let shown = with_bitmap(w, h, |dc, px| {
            let screen = GetDC(None);
            let copied = BitBlt(dc, 0, 0, w, h, Some(screen), r.left, r.top, SRCCOPY | CAPTUREBLT).is_ok();
            ReleaseDC(None, screen);
            if !copied {
                return false;
            }
            for p in px.iter_mut() {
                *p |= 0xFF00_0000; // opaque
            }
            let size = SIZE { cx: w, cy: h };
            let blend = BLENDFUNCTION { BlendOp: AC_SRC_OVER as u8, SourceConstantAlpha: 255, AlphaFormat: AC_SRC_ALPHA as u8, ..Default::default() };
            let origin = POINT { x: r.left, y: r.top };
            UpdateLayeredWindow(veil, None, Some(&origin), Some(&size), Some(dc), Some(&POINT::default()), COLORREF(0), Some(&blend), ULW_ALPHA).is_ok()
        });
        if shown == Some(true) {
            // Right above the desktop's own window, so below every app. Explorer reorders
            // the windows inside the desktop during a drop, which put the icons over a veil
            // that was one of them; it cannot put them over another top-level window.
            let flags = SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE | SWP_SHOWWINDOW;
            let desktop = GetAncestor(view, GA_ROOT);
            let above = GetWindow(desktop, GW_HWNDPREV).ok();
            match above {
                Some(a) if a == veil => {
                    let _ = SetWindowPos(veil, None, 0, 0, 0, 0, flags | SWP_NOZORDER);
                }
                // Inserted after `a` means right below it, so between it and the desktop.
                Some(a) => {
                    let _ = SetWindowPos(veil, Some(a), 0, 0, 0, 0, flags);
                }
                None => {
                    let _ = SetWindowPos(veil, Some(HWND_TOP), 0, 0, 0, 0, flags);
                }
            }
        }
    }
}

/// The veil window, made if missing. Made ahead of time, when Organizer connects to the
/// desktop, so a drop never waits for it. A top-level window of its own, not a child of
/// the desktop: see `show_veil`.
fn ensure_veil(_view: HWND) -> Option<HWND> {
    let veil = with_app(|a| a.veil);
    unsafe {
        if let Some(v) = veil.filter(|&v| IsWindow(Some(v)).as_bool()) {
            return Some(v);
        }
        let instance: HINSTANCE = GetModuleHandleW(None).ok()?.into();
        let v = CreateWindowExW(
            WS_EX_LAYERED | WS_EX_TRANSPARENT | WS_EX_NOACTIVATE | WS_EX_TOOLWINDOW,
            VEIL_CLASS,
            w!(""),
            WS_POPUP,
            0, 0, 0, 0,
            None, None, Some(instance), None,
        )
        .map_err(|e| store::log(&format!("could not make the veil: {e}")))
        .ok()?;
        with_app(|a| a.veil = Some(v));
        Some(v)
    }
}

fn hide_veil() {
    if let Some(veil) = with_app(|a| a.veil) {
        unsafe {
            let _ = ShowWindow(veil, SW_HIDE);
        }
    }
}

unsafe extern "system" fn host_proc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    thread_local! {
        static TASKBAR_CREATED: u32 = unsafe { RegisterWindowMessageW(w!("TaskbarCreated")) };
    }
    if msg == TASKBAR_CREATED.with(|m| *m) {
        // Explorer restarted: the tray icon and every box window are gone.
        add_tray_icon();
        connect();
        return LRESULT(0);
    }
    match msg {
        WM_TIMER if wp.0 == POLL_TIMER => poll(),
        WM_TIMER if wp.0 == UPDATE_TIMER => {
            // Replaces the one-minute first timer with the regular interval.
            unsafe { SetTimer(Some(hwnd), UPDATE_TIMER, UPDATE_EVERY_MS, None) };
            start_update_check(false);
        }
        WM_TIMER if wp.0 == FADE_TIMER => fade_step(),
        WM_TIMER if wp.0 == ROLL_TIMER => roll_step(),
        WM_TIMER if wp.0 == REPARK_TIMER => repark(),
        WM_DESKTOP_RELEASE => {
            // The drag ends here, not on the hook thread: see `watch::is_dragging`.
            watch::end_drag();
            start_reparking(if wp.0 != 0 { "drop" } else { "click" });
        }
        WM_DESKTOP_DRAG => start_reparking("drag start"),
        // Taken down only once nothing holds the icons frozen any more.
        WM_VEIL if wp.0 != 0 => show_veil(),
        WM_VEIL if !watch::is_frozen() => hide_veil(),
        WM_VEIL => {}
        WM_DESKTOP_DOUBLE_CLICK => on_desktop_double_click(lp),
        WM_UPDATE => on_update_checked(wp.0 != 0, unsafe { update::take(lp) }),
        WM_UPDATE_DOWNLOADED => on_update_downloaded(unsafe { update::take(lp) }),
        WM_EXIT => unsafe { PostQuitMessage(0) },
        WM_FOLLOW => follow_icons(),
        WM_NEW_BOX => new_box(),
        WM_TRAY if matches!(lp.0 as u32, WM_LBUTTONUP | WM_RBUTTONUP) => show_tray_menu(),
        WM_TRAY if lp.0 as u32 == NIN_BALLOONUSERCLICK => install_update(),
        WM_TIMER if wp.0 == DISPLAY_TIMER => display_settle(),
        WM_DISPLAYCHANGE => on_display_change(),
        WM_DESTROY => unsafe { PostQuitMessage(0) },
        _ => return unsafe { DefWindowProcW(hwnd, msg, wp, lp) },
    }
    LRESULT(0)
}
