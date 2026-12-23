//! The Win32 side: the window class, the custom frame (the title bar is ours), and the messages handed to `App`.

use std::{cell::{Cell, RefCell}, collections::HashMap, rc::Rc};

use nekominal_input::MouseButton;
use nekominal_model::{settings::Backdrop, strings::Text};
use windows::{
    Win32::{
        Foundation::{HANDLE, HWND, LPARAM, LRESULT, POINT, RECT, WPARAM},
        Graphics::{
            Dwm::{
                DWM_SYSTEMBACKDROP_TYPE, DWMWA_BORDER_COLOR, DWMWA_SYSTEMBACKDROP_TYPE, DWMWA_USE_IMMERSIVE_DARK_MODE,
                DWMWA_WINDOW_CORNER_PREFERENCE, DwmExtendFrameIntoClientArea, DwmSetWindowAttribute,
            },
            Gdi::{ClientToScreen, GetMonitorInfoW, MONITORINFO, MONITOR_DEFAULTTONEAREST, MonitorFromRect, ScreenToClient, ValidateRect},
        },
        System::LibraryLoader::GetModuleHandleW,
        UI::{
            Controls::MARGINS,
            HiDpi::{
                DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, GetDpiForWindow, GetSystemMetricsForDpi,
                SetProcessDpiAwarenessContext,
            },
            Input::Ime::{
                CANDIDATEFORM, CFS_EXCLUDE, CFS_POINT, COMPOSITIONFORM, GCS_COMPSTR, GCS_RESULTSTR, HIMC,
                IME_COMPOSITION_STRING, ImmGetCompositionStringW, ImmGetContext, ImmReleaseContext, ImmSetCandidateWindow,
                ImmSetCompositionWindow,
            },
            Input::KeyboardAndMouse::{MapVirtualKeyW, MAPVK_VK_TO_VSC_EX, ReleaseCapture, SetCapture, TME_LEAVE, TME_NONCLIENT, TRACKMOUSEEVENT, TrackMouseEvent},
            WindowsAndMessaging::*,
        },
    },
    core::w,
};

use crate::{
    app::{App, Capture, Cursor, Detach, WM_GPU_LOST, WM_WAKE},
    layout::{Hit, STRIP_LEFT},
};

/// Not in the generated bindings (it is a common-controls message).
const WM_MOUSELEAVE: u32 = 0x02A3;
/// The timer that scrolls the view while a selection drag is held outside the pane.
const DRAG_TIMER: usize = 1;
/// Looks at what the panes run, for the icons of the tabs: once a second.
const JOB_TIMER: usize = 2;
/// Asks for the next frame of the marks of the tabs that move (a spinner, a pulse), while one is on show.
const MARK_TIMER: usize = 3;
/// Turns the cursor off and on, at the pace of the settings, while it blinks.
const BLINK_TIMER: usize = 4;
/// Once, after the window first shows: the tabs of the restored session that ran as administrator ask Windows for their
/// elevated windows. A timer comes after the first paint, where a posted message would come before it.
const ELEVATE_TIMER: usize = 5;
/// The frame output asked for while it streams, put off to the pace of `OUTPUT_FRAME` (see `App::redraw_output`).
pub(crate) const FRAME_TIMER: usize = 6;
/// Once, a while after the floating panels closed: their layer gives back the memory of its swap chain.
pub(crate) const PANELS_TIMER: usize = 7;

pub(crate) const WM_NEW_WINDOW: u32 = WM_APP + 2;
/// Destroys the window from the message loop: the application asks for it from inside a handler, while it is borrowed, and
/// `WM_DESTROY` needs it free to save the session.
pub(crate) const WM_DESTROY_WINDOW: u32 = WM_APP + 3;
/// Shows, hides or makes the drop-down window (the "show the drop-down window" command posts it).
pub(crate) const WM_QUAKE: u32 = WM_APP + 4;
/// Opens the agents panel on the window, with the panes of every window (`App::run` posts it for `ViewAgents`).
pub(crate) const WM_AGENTS: u32 = WM_APP + 0x40;
/// Shows a pane a row of the agents panel of another window chose: wParam the uid of its tab, lParam its id.
pub(crate) const WM_SHOW_PANE: u32 = WM_APP + 0x41;
/// Hands every window to the updater that Update and restart started (`handoff.rs`), outside the borrow of the window.
pub(crate) const WM_HAND_OFF: u32 = WM_APP + 0x42;
/// The elevated copy answered a window that asked it for the session of a pane (`elevate.rs`): lParam is the id of the request.
pub(crate) const WM_ELEVATED: u32 = WM_APP + 0x43;
// The messages of the modules are numbered apart; two with one number would send the second to the handler of the first.
const _: () = {
    let all = [crate::app::WM_WAKE, WM_NEW_WINDOW, WM_DESTROY_WINDOW, WM_QUAKE, crate::app::WM_GPU_LOST, WM_AGENTS, WM_SHOW_PANE, WM_HAND_OFF, WM_ELEVATED, crate::toast::WM_TOAST];
    let mut i = 0;
    while i < all.len() {
        let mut j = i + 1;
        while j < all.len() {
            assert!(all[i] != all[j], "two window messages share a number");
            j += 1;
        }
        i += 1;
    }
};
/// The message the updater posts to the windows of a Nekominal that could not hand its tabs over (one run as
/// administrator, or without the automation API): save the session and close, as an update did before.
fn update_close_message() -> u32 {
    static MESSAGE: std::sync::OnceLock<u32> = std::sync::OnceLock::new();
    // SAFETY: registering a message name is a plain call.
    *MESSAGE.get_or_init(|| unsafe { RegisterWindowMessageW(w!("NekominalUpdateClose")) })
}

/// The id of the global hotkey that does the same: Win+`, as in Windows Terminal.
const QUAKE_HOTKEY: i32 = 1;

thread_local! {
    /// The virtual key the hotkey is registered with, while it is.
    static QUAKE_KEY: Cell<Option<u32>> = const { Cell::new(None) };
    /// Whether the user was told this run why Win+` does nothing.
    static QUAKE_TOLD: Cell<bool> = const { Cell::new(false) };
}

/// The virtual key that types ` with no Shift or AltGr, from what `VkKeyScanW` gives: the key under Esc on a US layout,
/// another key on a UK one, none where ` needs Shift or is a dead key under one (German, French, Nordic).
fn backtick_key(scan: i16) -> Option<u32> {
    let (vk, shift) = (scan as u16 & 0xFF, scan as u16 >> 8);
    (scan != -1 && shift == 0).then_some(u32::from(vk))
}

/// Takes Win+` for the drop-down window, as the active layout types it. Called again when a window is activated and when
/// the layout changes, so the key follows the layout and is taken once the program that held it (Windows Terminal) lets go.
fn take_quake_hotkey() -> Result<(), Text> {
    use windows::Win32::UI::Input::KeyboardAndMouse::{MOD_NOREPEAT, MOD_WIN, RegisterHotKey, UnregisterHotKey, VkKeyScanW};
    // SAFETY: plain calls; the hotkey belongs to this thread.
    unsafe {
        let key = backtick_key(VkKeyScanW(u16::from(b'`')));
        if key.is_some() && QUAKE_KEY.get() == key {
            return Ok(());
        }
        if QUAKE_KEY.take().is_some() {
            let _ = UnregisterHotKey(None, QUAKE_HOTKEY);
        }
        let vk = key.ok_or(Text::QuakeKeyMissing)?;
        RegisterHotKey(None, QUAKE_HOTKEY, MOD_WIN | MOD_NOREPEAT, vk).map_err(|e| {
            crate::util::log(&format!("drop-down hotkey Win+`: {e}"));
            Text::QuakeKeyTaken
        })?;
        QUAKE_KEY.set(Some(vk));
        Ok(())
    }
}

/// The drop-down window: shown at the top of the screen and given the keyboard when it is hidden or behind another
/// window, hidden when it has the keyboard, made the first time.
fn quake_toggle() {
    use windows::Win32::UI::WindowsAndMessaging::{GetForegroundWindow, IsWindowVisible, SW_HIDE, SetForegroundWindow};
    let quake = APPS.with(|apps| {
        apps.borrow().iter().find(|(_, app)| app.try_borrow().is_ok_and(|app| app.is_quake())).map(|(hwnd, _)| HWND(*hwnd as *mut _))
    });
    // SAFETY: plain calls on windows of this thread.
    unsafe {
        match quake {
            Some(hwnd) if IsWindowVisible(hwnd).as_bool() && GetForegroundWindow() == hwnd => {
                let _ = ShowWindow(hwnd, SW_HIDE);
            }
            Some(hwnd) => {
                with_app(hwnd, |app| app.dock_at_top());
                let _ = ShowWindow(hwnd, SW_SHOW);
                let _ = SetForegroundWindow(hwnd);
            }
            None => {
                let gpu = APPS.with(|apps| apps.borrow().values().find_map(|app| app.try_borrow().ok().map(|app| app.shared_gpu())));
                match create_window(gpu, None, true) {
                    Ok(hwnd) => {
                        with_app(hwnd, App::become_quake);
                        let _ = SetForegroundWindow(hwnd);
                    }
                    Err(e) => crate::util::log(&format!("drop-down window: {e}")),
                }
            }
        }
    }
}

thread_local! {
    static APPS: RefCell<HashMap<isize, Rc<RefCell<App>>>> = RefCell::new(HashMap::new());
    static RETIRED: RefCell<Vec<Rc<RefCell<App>>>> = const { RefCell::new(Vec::new()) };
    /// Windows is ending the session and one window has written it.
    static SESSION_ENDED: Cell<bool> = const { Cell::new(false) };
}

/// The icon of the app, resource 1 of the program (`nekominal.rc`); none when the build has no resources.
pub fn app_icon() -> windows::Win32::UI::WindowsAndMessaging::HICON {
    // SAFETY: loads a shared icon of this module by its number (MAKEINTRESOURCE(1)).
    unsafe {
        let module = GetModuleHandleW(None).ok();
        windows::Win32::UI::WindowsAndMessaging::LoadIconW(module.map(Into::into), windows::core::PCWSTR(1 as *const u16)).unwrap_or_default()
    }
}

/// Asks every window of the shell to close, each with the check of its busy shells, as its close button does.
pub fn close_all_windows() {
    let windows: Vec<isize> = APPS.with(|apps| apps.borrow().keys().copied().collect());
    for hwnd in windows {
        // SAFETY: posting to windows of this thread.
        unsafe { let _ = PostMessageW(Some(HWND(hwnd as *mut _)), WM_CLOSE, WPARAM(0), LPARAM(0)); }
    }
}

/// Every window, the one in front first, for the automation API (`api.rs`), which borrows each only as `with_app` does.
pub(crate) fn apps() -> Vec<(HWND, Rc<RefCell<App>>)> {
    // SAFETY: a plain query.
    let front = unsafe { GetForegroundWindow() }.0 as isize;
    let mut apps: Vec<(isize, Rc<RefCell<App>>)> = APPS.with(|apps| apps.borrow().iter().map(|(key, app)| (*key, app.clone())).collect());
    apps.sort_by_key(|(key, _)| (*key != front, *key));
    apps.into_iter().map(|(key, app)| (HWND(key as *mut _), app)).collect()
}

/// Runs `f` on the application unless it is not there yet or already busy (a message sent from inside a handler).
fn with_app<T>(hwnd: HWND, f: impl FnOnce(&mut App) -> T) -> Option<T> {
    let app = APPS.with(|apps| {
        let apps = apps.borrow();
        apps.get(&(hwnd.0 as isize)).cloned().or_else(|| {
            let owner = unsafe { GetWindow(hwnd, GW_OWNER) }.ok()?;
            apps.get(&(owner.0 as isize)).cloned()
        })
    })?;
    let mut app = app.try_borrow_mut().ok()?;
    Some(f(&mut app))
}

/// Raises what a change of the window means to a screen reader, outside the borrow of the window.
fn raise_access_events(hwnd: HWND, events: impl FnOnce(&mut App) -> Option<accesskit_windows::QueuedEvents>) {
    if let Some(events) = with_app(hwnd, events).flatten() {
        events.raise();
    }
}

/// The device is gone: a new one, and every window made again on it. Several windows may say so; once one has done it,
/// the device works again and the others have nothing to do.
fn recover_gpu(hwnd: HWND, forced: bool) {
    if !forced && with_app(hwnd, |app| app.gpu_works()).unwrap_or(true) {
        return;
    }
    let gpu = match crate::gpu::device_for(hwnd) {
        Ok(gpu) => gpu,
        Err(e) => {
            crate::util::log(&format!("device lost, and no new one: {e}"));
            return;
        }
    };
    let apps: Vec<Rc<RefCell<App>>> = APPS.with(|apps| apps.borrow().values().cloned().collect());
    for app in apps {
        if let Ok(mut app) = app.try_borrow_mut()
            && let Err(e) = app.recreate_gpu(&gpu)
        {
            crate::util::log(&format!("device lost: {e}"));
        }
    }
}

/// A toast that `hwnd` showed for the tab `uid` was clicked: the window that has the tab now (it may have moved to
/// another) selects it and comes forward; when no window has it any more, the one that showed the toast does.
fn show_toast_tab(hwnd: HWND, uid: u64) {
    let windows: Vec<HWND> = APPS.with(|apps| apps.borrow().keys().map(|key| HWND(*key as *mut _)).collect());
    let target = windows.into_iter().find(|&window| with_app(window, |app| app.show_tab(uid)) == Some(true)).unwrap_or(hwnd);
    // SAFETY: windows of this thread. The click of a toast lets the app take the foreground.
    unsafe {
        if IsIconic(target).as_bool() {
            let _ = ShowWindow(target, SW_RESTORE);
        }
        let _ = SetForegroundWindow(target);
    }
}

/// The agents panel on `hwnd`, listing the panes of every window: this one's first, then the others by handle, an order
/// that holds while they live.
fn open_agents_panel(hwnd: HWND) {
    let mut apps: Vec<(isize, Rc<RefCell<App>>)> = APPS.with(|apps| apps.borrow().iter().map(|(key, app)| (*key, app.clone())).collect());
    apps.sort_by_key(|(key, _)| (*key != hwnd.0 as isize, *key));
    let seen: Vec<_> = apps
        .iter()
        .enumerate()
        .filter_map(|(order, (_, app))| app.try_borrow().ok().map(|app| app.agents_seen(order)))
        .flatten()
        .collect();
    with_app(hwnd, |app| app.open_agents(seen));
}

fn reap_closed_windows() {
    // Drop UI and PTY resources outside window callbacks, while cleanup threads can still start.
    let retired = RETIRED.with(|apps| std::mem::take(&mut *apps.borrow_mut()));
    drop(retired);
}

fn lo(l: LPARAM) -> i32 {
    i32::from((l.0 & 0xFFFF) as i16)
}

fn hi(l: LPARAM) -> i32 {
    i32::from(((l.0 >> 16) & 0xFFFF) as i16)
}

fn key_scan(vk_code: i32, scan: u16, extended: bool) -> (u16, bool) {
    if scan != 0 || matches!(vk_code, nekominal_input::vk::VK_PACKET | nekominal_input::vk::VK_PROCESSKEY) {
        return (scan, extended);
    }
    // Virtual-key-only input can omit the scan code; recover it using this window thread's keyboard layout.
    let mapped = unsafe { MapVirtualKeyW(vk_code as u32, MAPVK_VK_TO_VSC_EX) };
    ((mapped & 0xFF) as u16, extended || mapped >> 8 == 0xE0)
}

fn scale_of(hwnd: HWND) -> f32 {
    // SAFETY: a window handle of this thread.
    unsafe { GetDpiForWindow(hwnd) as f32 / 96.0 }
}

pub fn client_size(hwnd: HWND) -> (u32, u32) {
    let mut rect = RECT::default();
    // SAFETY: a window handle of this thread and a rect that lives through the call.
    unsafe { GetClientRect(hwnd, &mut rect).ok() };
    ((rect.right - rect.left).max(1) as u32, (rect.bottom - rect.top).max(1) as u32)
}

pub fn is_maximized(hwnd: HWND) -> bool {
    // SAFETY: a window handle of this thread.
    unsafe { IsZoomed(hwnd).as_bool() }
}

/// The handle of a window, as the application holds it.
pub type Hwnd = HWND;

/// The number a window is known by outside the application: its automation id, the target of a thread's wake.
pub fn id(hwnd: Hwnd) -> isize {
    hwnd.0 as isize
}

pub fn from_id(id: isize) -> Hwnd {
    HWND(id as *mut _)
}

/// Sends `message` to the window; any thread may. False when it could not be posted (the window is gone).
pub fn post(hwnd: Hwnd, message: crate::plat::Message) -> bool {
    use crate::plat::{Message, WindowCommand};
    let (msg, wparam, lparam) = match message {
        Message::Wake => (crate::app::WM_WAKE, 0, 0),
        Message::GpuLost { forced } => (crate::app::WM_GPU_LOST, 0, isize::from(forced)),
        Message::Close => (WM_CLOSE, 0, 0),
        Message::DestroyWindow => (WM_DESTROY_WINDOW, 0, 0),
        Message::NewWindow => (WM_NEW_WINDOW, 0, 0),
        Message::Quake => (WM_QUAKE, 0, 0),
        Message::Agents => (WM_AGENTS, 0, 0),
        Message::ShowPane { tab, pane } => (WM_SHOW_PANE, tab as usize, pane as isize),
        Message::HandOff => (WM_HAND_OFF, 0, 0),
        Message::Elevated(id) => (WM_ELEVATED, 0, id as isize),
        Message::Window(command) => (
            WM_SYSCOMMAND,
            match command {
                WindowCommand::Minimize => SC_MINIMIZE,
                WindowCommand::Maximize => SC_MAXIMIZE,
                WindowCommand::Restore => SC_RESTORE,
                WindowCommand::Move => SC_MOVE,
                WindowCommand::Size => SC_SIZE,
                WindowCommand::Close => SC_CLOSE,
            } as usize,
            0,
        ),
    };
    // SAFETY: posting to a window from another thread is allowed; a window gone since does not take it.
    unsafe { PostMessageW(Some(hwnd), msg, WPARAM(wparam), LPARAM(lparam)) }.is_ok()
}

/// Asks for a frame of the window: WM_PAINT arrives when the queue is otherwise empty.
pub fn invalidate(hwnd: Hwnd) {
    // SAFETY: invalidating a window.
    unsafe { let _ = windows::Win32::Graphics::Gdi::InvalidateRect(Some(hwnd), None, false); }
}

/// Starts (or restarts) a timer of the window that fires every `ms`.
pub fn set_timer(hwnd: Hwnd, id: usize, ms: u32) -> bool {
    // SAFETY: a timer of a window of this thread.
    unsafe { SetTimer(Some(hwnd), id, ms, None) != 0 }
}

pub fn kill_timer(hwnd: Hwnd, id: usize) {
    // SAFETY: a timer of a window of this thread.
    unsafe { let _ = KillTimer(Some(hwnd), id); }
}

pub fn set_title(hwnd: Hwnd, title: &str) {
    // SAFETY: names a window.
    unsafe { let _ = SetWindowTextW(hwnd, &windows::core::HSTRING::from(title)); }
}

/// The button of the window on the taskbar flashes until the window is in front.
pub fn flash(hwnd: Hwnd) {
    let flash = FLASHWINFO { cbSize: std::mem::size_of::<FLASHWINFO>() as u32, hwnd, dwFlags: FLASHW_TRAY | FLASHW_TIMERNOFG, uCount: 0, dwTimeout: 0 };
    // SAFETY: the structure lives through the call and names a window.
    unsafe { let _ = FlashWindowEx(&flash); }
}

/// Plays the sound of the system for a plain message.
pub fn beep() {
    // SAFETY: plays a sound.
    unsafe { let _ = windows::Win32::System::Diagnostics::Debug::MessageBeep(MESSAGEBOX_STYLE(0)); }
}

/// Whether the user asked for the sounds of the system to be shown as well (for the deaf).
pub fn show_sounds() -> bool {
    // SAFETY: a plain query.
    unsafe { GetSystemMetrics(SM_SHOWSOUNDS) != 0 }
}

pub fn is_foreground(hwnd: Hwnd) -> bool {
    // SAFETY: a plain query.
    unsafe { GetForegroundWindow() == hwnd }
}

pub fn is_minimized(hwnd: Hwnd) -> bool {
    // SAFETY: a plain query of a window of this thread.
    unsafe { IsIconic(hwnd).as_bool() }
}

pub fn is_visible(hwnd: Hwnd) -> bool {
    // SAFETY: a plain query of a window of this thread.
    unsafe { IsWindowVisible(hwnd).as_bool() }
}

/// Where the window is on the screen.
pub fn origin(hwnd: Hwnd) -> Option<(i32, i32)> {
    let mut rect = RECT::default();
    // SAFETY: a window of this thread and a rect that lives through the call.
    unsafe { GetWindowRect(hwnd, &mut rect).ok()? };
    Some((rect.left, rect.top))
}

/// Moves a window by `(dx, dy)` pixels without changing its size or its place in front.
pub fn move_by(hwnd: Hwnd, dx: i32, dy: i32) {
    let mut at = RECT::default();
    // SAFETY: plain queries and a move of a window of this thread.
    unsafe {
        if GetWindowRect(hwnd, &mut at).is_ok() {
            let _ = SetWindowPos(hwnd, None, at.left + dx, at.top + dy, 0, 0, SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE);
        }
    }
}

/// A point of the client area of `popup` (a window of its own on the screen) as a point of the client area of `owner`.
pub fn popup_point_in_owner(owner: Hwnd, popup: Hwnd, point: (i32, i32)) -> Option<(i32, i32)> {
    let mut rect = RECT::default();
    // SAFETY: both windows are owned by this thread.
    unsafe {
        GetWindowRect(popup, &mut rect).ok()?;
        let mut point = POINT { x: rect.left + point.0, y: rect.top + point.1 };
        ScreenToClient(owner, &mut point).as_bool().then_some((point.x, point.y))
    }
}

/// A point of the client area as a point of the screen.
pub fn client_to_screen(hwnd: Hwnd, (x, y): (i32, i32)) -> (i32, i32) {
    let mut point = POINT { x, y };
    // SAFETY: converts a point of a window of this thread.
    unsafe { let _ = ClientToScreen(hwnd, &mut point); }
    (point.x, point.y)
}

/// The rectangle of the whole virtual screen (every monitor).
pub fn virtual_screen(_hwnd: Hwnd) -> nekominal_model::session::PixelRect {
    // SAFETY: plain queries.
    unsafe {
        nekominal_model::session::PixelRect {
            x: GetSystemMetrics(SM_XVIRTUALSCREEN),
            y: GetSystemMetrics(SM_YVIRTUALSCREEN),
            width: GetSystemMetrics(SM_CXVIRTUALSCREEN).max(0) as u32,
            height: GetSystemMetrics(SM_CYVIRTUALSCREEN).max(0) as u32,
        }
    }
}

/// Where the window is when it is not maximized or minimized, and whether it is maximized.
pub fn placement(hwnd: Hwnd) -> Option<nekominal_model::session::Placement> {
    let mut placement = WINDOWPLACEMENT { length: std::mem::size_of::<WINDOWPLACEMENT>() as u32, ..Default::default() };
    // SAFETY: a window of this thread and a structure that lives through the call.
    unsafe { GetWindowPlacement(hwnd, &mut placement) }.ok().map(|()| {
        let rect = placement.rcNormalPosition;
        nekominal_model::session::Placement {
            rect: nekominal_model::session::PixelRect { x: rect.left, y: rect.top, width: (rect.right - rect.left).max(0) as u32, height: (rect.bottom - rect.top).max(0) as u32 },
            maximized: placement.showCmd == SW_SHOWMAXIMIZED.0 as u32,
        }
    })
}

/// Keeps the window over all the others, or lets it go back among them.
pub fn set_topmost(hwnd: Hwnd, on: bool) {
    let after = if on { HWND_TOPMOST } else { HWND_NOTOPMOST };
    // SAFETY: changes the z-order of a window of this thread only.
    unsafe { let _ = SetWindowPos(hwnd, Some(after), 0, 0, 0, 0, SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE); }
}

/// What full screen needs to put the window back: the placement it had.
pub type Restore = WINDOWPLACEMENT;

/// The window over the whole monitor it is on, its client area the whole window. The window keeps its style: without
/// `WS_OVERLAPPEDWINDOW` DWM no longer holds the backdrop, which flickered while what was behind the window redrew.
pub fn enter_fullscreen(hwnd: Hwnd) -> Option<Restore> {
    let mut placement = WINDOWPLACEMENT { length: std::mem::size_of::<WINDOWPLACEMENT>() as u32, ..Default::default() };
    let mut monitor = MONITORINFO { cbSize: std::mem::size_of::<MONITORINFO>() as u32, ..Default::default() };
    // SAFETY: plain Win32 calls on a window of this thread; the structures live through the calls.
    unsafe {
        if GetWindowPlacement(hwnd, &mut placement).is_err() || !GetMonitorInfoW(windows::Win32::Graphics::Gdi::MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST), &mut monitor).as_bool() {
            return None;
        }
        mark_fullscreen(hwnd, true);
        let r = monitor.rcMonitor;
        let _ = SetWindowPos(hwnd, Some(HWND_TOP), r.left, r.top, r.right - r.left, r.bottom - r.top, SWP_NOOWNERZORDER | SWP_FRAMECHANGED);
    }
    Some(placement)
}

/// The way back from [`enter_fullscreen`]: the placement it had.
pub fn leave_fullscreen(hwnd: Hwnd, placement: Restore) {
    mark_fullscreen(hwnd, false);
    // SAFETY: plain Win32 calls on a window of this thread; the structure lives through the call.
    unsafe {
        let _ = SetWindowPlacement(hwnd, &placement);
        let _ = SetWindowPos(hwnd, None, 0, 0, 0, 0, SWP_NOMOVE | SWP_NOSIZE | SWP_NOZORDER | SWP_NOOWNERZORDER | SWP_FRAMECHANGED);
    }
}

/// Whether the device of the window was lost (a removed one says why it went).
pub fn device_lost(gpu: &crate::gpu::Gpu) -> bool {
    // SAFETY: a query of a device a window holds.
    unsafe { gpu.device.GetDeviceRemovedReason() }.is_err()
}

/// The window along the top of the work area of the monitor under the pointer, as wide as it and `share` of its height.
pub fn dock_at_top(hwnd: Hwnd, share: f32) {
    // SAFETY: plain queries and a move of a window of this thread; the structures live through the calls.
    unsafe {
        let mut pointer = POINT::default();
        let _ = windows::Win32::UI::WindowsAndMessaging::GetCursorPos(&mut pointer);
        let monitor = windows::Win32::Graphics::Gdi::MonitorFromPoint(pointer, MONITOR_DEFAULTTONEAREST);
        let mut info = MONITORINFO { cbSize: std::mem::size_of::<MONITORINFO>() as u32, ..Default::default() };
        if !GetMonitorInfoW(monitor, &mut info).as_bool() {
            return;
        }
        let work = info.rcWork;
        let height = ((work.bottom - work.top) as f32 * share).round() as i32;
        let _ = SetWindowPos(hwnd, Some(HWND_TOP), work.left, work.top, work.right - work.left, height, SWP_NOOWNERZORDER);
    }
}

/// Destroys a window of this thread (the pop-up's, with its swap chain).
pub fn destroy(hwnd: Hwnd) {
    // SAFETY: destroys a window of this thread.
    unsafe { let _ = DestroyWindow(hwnd); }
}

/// Brings the window up from wherever it is: restored if it was minimized, shown if it was hidden, and in front.
pub fn raise(hwnd: Hwnd) {
    // SAFETY: plain calls on a window of this thread.
    unsafe {
        if IsIconic(hwnd).as_bool() {
            let _ = ShowWindow(hwnd, SW_RESTORE);
        } else if !IsWindowVisible(hwnd).as_bool() {
            let _ = ShowWindow(hwnd, SW_SHOW);
        }
        let _ = SetForegroundWindow(hwnd);
    }
}

/// The language of the user, as a locale name such as `zh-TW`.
pub fn locale_name() -> Option<String> {
    let mut name = [0u16; 85];
    // SAFETY: the buffer has the room LOCALE_NAME_MAX_LENGTH asks for.
    let len = unsafe { windows::Win32::Globalization::GetUserDefaultLocaleName(&mut name) };
    (len > 1).then(|| String::from_utf16_lossy(&name[..(len as usize - 1)]))
}

/// The modifier keys that are down.
pub fn held() -> nekominal_model::keymap::Modifiers {
    use windows::Win32::UI::Input::KeyboardAndMouse::GetKeyState;
    // SAFETY: plain queries.
    let down = |vk: i32| unsafe { GetKeyState(vk) } < 0;
    nekominal_model::keymap::Modifiers { ctrl: down(0x11), shift: down(0x10), alt: down(0x12), meta: down(0x5B) || down(0x5C) }
}

/// Whether the key just pressed typed a character: WM_CHAR, which TranslateMessage put in the queue before the key came here.
pub fn char_follows(hwnd: Hwnd) -> bool {
    use windows::Win32::UI::WindowsAndMessaging::{MSG, PM_NOREMOVE, PeekMessageW, WM_CHAR};
    let mut msg = MSG::default();
    // SAFETY: looks at the queue of our own window without taking anything from it.
    unsafe { PeekMessageW(&mut msg, Some(hwnd), WM_CHAR, WM_CHAR, PM_NOREMOVE).as_bool() && msg.wParam.0 >= 0x20 }
}

/// The caption button a non-client hit test code names.
fn caption_hit(code: u32) -> Option<Hit> {
    match code {
        HTMINBUTTON => Some(Hit::Minimize),
        HTMAXBUTTON => Some(Hit::Maximize),
        HTCLOSE => Some(Hit::Close),
        _ => None,
    }
}

/// Width in pixels of the resize border around the window.
fn border(hwnd: HWND) -> i32 {
    // SAFETY: plain metrics query.
    unsafe { GetSystemMetricsForDpi(SM_CXSIZEFRAME, GetDpiForWindow(hwnd)) + GetSystemMetricsForDpi(SM_CXPADDEDBORDER, GetDpiForWindow(hwnd)) }
}

/// Where the pointer is at the window's edge, for resizing; `None` inside.
fn edge_hit(hwnd: HWND, x: i32, y: i32) -> Option<u32> {
    if is_maximized(hwnd) {
        return None;
    }
    let mut rect = RECT::default();
    // SAFETY: as above.
    unsafe { GetWindowRect(hwnd, &mut rect).ok() };
    let b = border(hwnd).max(5);
    let (left, right) = (x < rect.left + b, x >= rect.right - b);
    let (top, bottom) = (y < rect.top + b, y >= rect.bottom - b);
    Some(match (left, right, top, bottom) {
        (true, _, true, _) => HTTOPLEFT,
        (_, true, true, _) => HTTOPRIGHT,
        (true, _, _, true) => HTBOTTOMLEFT,
        (_, true, _, true) => HTBOTTOMRIGHT,
        (true, ..) => HTLEFT,
        (_, true, ..) => HTRIGHT,
        (_, _, true, _) => HTTOP,
        (_, _, _, true) => HTBOTTOM,
        _ => return None,
    })
    .map(|code| code as u32)
}

/// The composition string of the input method (`what` is the preedit or the result), as text.
fn composition_text(himc: HIMC, what: IME_COMPOSITION_STRING) -> String {
    // SAFETY: the buffer is as long as the call says it needs.
    unsafe {
        let bytes = ImmGetCompositionStringW(himc, what, None, 0);
        if bytes <= 0 {
            return String::new();
        }
        let mut units = vec![0u16; bytes as usize / 2];
        ImmGetCompositionStringW(himc, what, Some(units.as_mut_ptr().cast()), bytes as u32);
        String::from_utf16_lossy(&units)
    }
}

/// Puts the composition and candidate windows of the input method at the cursor cell of the pane.
fn place_ime(hwnd: HWND) {
    let Some((x, y, height)) = with_app(hwnd, |app| app.ime_anchor()).flatten() else { return };
    // SAFETY: the context belongs to this window and is released below; the forms live through the calls.
    unsafe {
        let himc = ImmGetContext(hwnd);
        if himc.is_invalid() {
            return;
        }
        let composition = COMPOSITIONFORM { dwStyle: CFS_POINT, ptCurrentPos: POINT { x, y }, rcArea: RECT::default() };
        let _ = ImmSetCompositionWindow(himc, &composition);
        // The line is kept clear, so a candidate window with no room below it opens above it, not over it.
        let line = RECT { left: x, top: y, right: x + 1, bottom: y + height };
        let candidates = CANDIDATEFORM { dwIndex: 0, dwStyle: CFS_EXCLUDE, ptCurrentPos: POINT { x, y: y + height }, rcArea: line };
        let _ = ImmSetCandidateWindow(himc, &candidates);
        let _ = ImmReleaseContext(hwnd, himc);
    }
}
unsafe extern "system" fn wndproc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    match msg {
        // The client area is the whole window except the frame the system draws left, right and below; the title
        // bar is ours. When maximized the window overhangs the screen by the frame: keep the top inside it. Over the
        // whole monitor it is the whole window.
        WM_NCCALCSIZE if wparam.0 != 0 && is_fullscreen_marked(hwnd) => LRESULT(0),
        // Full screen stays over a whole monitor: the style it keeps would let Snap (Win+arrows) shrink it to half the screen
        // or maximize it. Moved to another monitor (Win+Shift+arrows), it covers that one; a minimize goes through.
        WM_WINDOWPOSCHANGING if is_fullscreen_marked(hwnd) => {
            // SAFETY: lParam points to the WINDOWPOS of the change.
            unsafe {
                let pos = &mut *(lparam.0 as *mut WINDOWPOS);
                if !pos.flags.contains(SWP_NOMOVE) || !pos.flags.contains(SWP_NOSIZE) {
                    let mut now = RECT::default();
                    let _ = GetWindowRect(hwnd, &mut now);
                    let (x, y) = if pos.flags.contains(SWP_NOMOVE) { (now.left, now.top) } else { (pos.x, pos.y) };
                    let (w, h) = if pos.flags.contains(SWP_NOSIZE) { (now.right - now.left, now.bottom - now.top) } else { (pos.cx, pos.cy) };
                    let to = RECT { left: x, top: y, right: x + w, bottom: y + h };
                    let mut monitor = MONITORINFO { cbSize: std::mem::size_of::<MONITORINFO>() as u32, ..Default::default() };
                    if !IsIconic(hwnd).as_bool() && x > -32000 && GetMonitorInfoW(MonitorFromRect(&to, MONITOR_DEFAULTTONEAREST), &mut monitor).as_bool() {
                        let r = monitor.rcMonitor;
                        (pos.x, pos.y, pos.cx, pos.cy) = (r.left, r.top, r.right - r.left, r.bottom - r.top);
                        pos.flags &= !(SWP_NOMOVE | SWP_NOSIZE);
                    }
                }
            }
            LRESULT(0)
        }
        WM_NCCALCSIZE if wparam.0 != 0 => {
            // SAFETY: with wParam set, lParam points to an NCCALCSIZE_PARAMS.
            unsafe {
                let params = &mut *(lparam.0 as *mut NCCALCSIZE_PARAMS);
                let top = params.rgrc[0].top;
                let result = DefWindowProcW(hwnd, msg, wparam, lparam);
                params.rgrc[0].top = if is_maximized(hwnd) { top + border(hwnd) } else { top };
                result
            }
        }
        WM_NCHITTEST => {
            let (x, y) = (lo(lparam), hi(lparam));
            if !with_app(hwnd, |app| app.is_fullscreen()).unwrap_or(false)
                && let Some(edge) = edge_hit(hwnd, x, y)
            {
                return LRESULT(edge as isize);
            }
            let mut point = POINT { x, y };
            // SAFETY: a window handle of this thread.
            unsafe { let _ = ScreenToClient(hwnd, &mut point); };
            match with_app(hwnd, |app| app.hit_test(point.x, point.y)) {
                // A window in full screen stays where it is, as on macOS.
                Some(Hit::Drag) if with_app(hwnd, |app| app.is_fullscreen()) == Some(true) => LRESULT(HTCLIENT as isize),
                Some(Hit::Drag) => LRESULT(HTCAPTION as isize),
                // The window answers for its own caption buttons; the maximize one is what shows the snap layouts.
                Some(Hit::Minimize) => LRESULT(HTMINBUTTON as isize),
                Some(Hit::Maximize) => LRESULT(HTMAXBUTTON as isize),
                Some(Hit::Close) => LRESULT(HTCLOSE as isize),
                _ => LRESULT(HTCLIENT as isize),
            }
        }
        WM_NCMOUSEMOVE => {
            let hit = caption_hit(wparam.0 as u32);
            if hit.is_some() {
                let mut track = TRACKMOUSEEVENT { cbSize: std::mem::size_of::<TRACKMOUSEEVENT>() as u32, dwFlags: TME_LEAVE | TME_NONCLIENT, hwndTrack: hwnd, dwHoverTime: 0 };
                // SAFETY: a valid request for this window.
                unsafe { let _ = TrackMouseEvent(&mut track); };
            }
            with_app(hwnd, |app| app.on_caption_hover(hit.unwrap_or(Hit::None)));
            if hit.is_some() { LRESULT(0) } else { unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) } }
        }
        WM_NCMOUSELEAVE => {
            with_app(hwnd, |app| {
                app.on_caption_hover(Hit::None);
                app.on_caption_press(Hit::None);
            });
            LRESULT(0)
        }
        // A press on the frame or the title bar while a menu is open closes the menu and does nothing else, as a click
        // outside any menu of Windows does: the drag area would start moving the window under the menu, and the caption
        // buttons have presses of their own.
        WM_NCLBUTTONDOWN | WM_NCLBUTTONDBLCLK | WM_NCRBUTTONDOWN | WM_NCMBUTTONDOWN
            if with_app(hwnd, |app| {
                let open = app.popup_keeps_owner_active();
                if open {
                    app.close_popup();
                }
                open
            }) == Some(true) =>
        {
            LRESULT(0)
        }
        // Without the default handling there is no modal loop: the button is pressed here and acts when let go of over
        // the same button.
        WM_NCLBUTTONDOWN if caption_hit(wparam.0 as u32).is_some() => {
            let hit = caption_hit(wparam.0 as u32).unwrap_or(Hit::None);
            with_app(hwnd, |app| app.on_caption_press(hit));
            LRESULT(0)
        }
        WM_NCLBUTTONUP if caption_hit(wparam.0 as u32).is_some() => {
            let hit = caption_hit(wparam.0 as u32).unwrap_or(Hit::None);
            if with_app(hwnd, |app| app.on_caption_release(hit)) == Some(true) {
                let command = match hit {
                    Hit::Minimize => SC_MINIMIZE,
                    Hit::Maximize if is_maximized(hwnd) => SC_RESTORE,
                    Hit::Maximize => SC_MAXIMIZE,
                    _ => SC_CLOSE,
                };
                // SAFETY: posting to our own window.
                unsafe { let _ = PostMessageW(Some(hwnd), WM_SYSCOMMAND, WPARAM(command as usize), LPARAM(0)); }
            }
            LRESULT(0)
        }
        // The press is taken here: the default handling would hold the mouse and swallow the release.
        WM_NCRBUTTONDOWN if wparam.0 as u32 == HTCAPTION => LRESULT(0),
        // A right click on the title bar opens the menu of the window, with the settings under it.
        WM_NCRBUTTONUP if wparam.0 as u32 == HTCAPTION => {
            with_app(hwnd, |app| app.open_window_menu(hwnd, lo(lparam), hi(lparam)));
            LRESULT(0)
        }
        // A minimized window reports a tiny client area: laying the panes out to it would shrink every shell to 2×1 and
        // reflow their text. The restore sends the real size again.
        WM_SIZE if wparam.0 == SIZE_MINIMIZED as usize => LRESULT(0),
        WM_SIZE => {
            let size = client_size(hwnd);
            with_app(hwnd, |app| app.on_size(size, wparam.0 == SIZE_MAXIMIZED as usize));
            LRESULT(0)
        }
        WM_MOVE => {
            with_app(hwnd, App::on_move);
            LRESULT(0)
        }
        WM_DPICHANGED => {
            // SAFETY: lParam is the suggested new rectangle.
            unsafe {
                let r = &*(lparam.0 as *const RECT);
                let _ = SetWindowPos(hwnd, None, r.left, r.top, r.right - r.left, r.bottom - r.top, SWP_NOZORDER | SWP_NOACTIVATE);
            }
            let scale = scale_of(hwnd);
            with_app(hwnd, |app| app.on_dpi(scale));
            LRESULT(0)
        }
        // A Remote Desktop session that begins or ends changes the display, and the transparency effects switch with a
        // change of the settings; the default handling follows.
        WM_SETTINGCHANGE | WM_DISPLAYCHANGE => {
            with_app(hwnd, App::effects_changed);
            // SAFETY: default handling of the message.
            unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
        }
        WM_PAINT => {
            let started = std::time::Instant::now();
            let next_frame = with_app(hwnd, App::paint).unwrap_or(false);
            // A frame takes one refresh at most (the swap chain waits for it): one that takes more is told in the log, with
            // the adapter, so that a slow window can be looked into.
            if started.elapsed() > std::time::Duration::from_millis(24) {
                crate::util::log(&format!("slow frame: {:?}", started.elapsed()));
            }
            // SAFETY: the swap chain is the content; only the update region is cleared.
            unsafe { let _ = ValidateRect(Some(hwnd), None); };
            // After the validation, which would take it back: a slide of the tab chips asks for its next frame, and a
            // window with every chip in its place asks for none.
            if next_frame {
                with_app(hwnd, |app| app.redraw());
            }
            // A moving mark asks for frames at its own pace, not at every refresh: the timer stops with the last of them.
            // SAFETY: timers of this window, from its own thread.
            if with_app(hwnd, |app| app.animating()).unwrap_or(false) {
                unsafe { SetTimer(Some(hwnd), MARK_TIMER, crate::motion::MARK_FRAME_MS, None) };
            } else {
                unsafe { let _ = KillTimer(Some(hwnd), MARK_TIMER); }
            }
            // The blink keeps its own pace: its timer changes only when the blink starts, stops or changes speed, not with
            // every frame (which would keep putting it off).
            match with_app(hwnd, |app| app.blink_timer()).flatten() {
                Some(Some(ms)) => unsafe { SetTimer(Some(hwnd), BLINK_TIMER, ms, None); },
                Some(None) => unsafe { let _ = KillTimer(Some(hwnd), BLINK_TIMER); },
                None => {}
            }
            raise_access_events(hwnd, App::access_update);
            LRESULT(0)
        }
        WM_GETOBJECT => {
            // The result is turned into a message result with no borrow of the window held: UI Automation may send
            // another WM_GETOBJECT while it does.
            match with_app(hwnd, |app| app.access_getobject(wparam, lparam)).flatten() {
                Some(result) => result.into(),
                None => unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) },
            }
        }
        WM_ERASEBKGND => LRESULT(1),
        WM_DROPFILES => {
            let drop = windows::Win32::UI::Shell::HDROP(wparam.0 as *mut _);
            let mut at = POINT::default();
            // SAFETY: the drop handle of this message, read and then freed once.
            let paths = unsafe {
                let _ = windows::Win32::UI::Shell::DragQueryPoint(drop, &mut at);
                let paths = crate::paste_files::drop_paths(drop);
                windows::Win32::UI::Shell::DragFinish(drop);
                paths
            };
            with_app(hwnd, |app| app.drop_files(at.x, at.y, &paths));
            LRESULT(0)
        }
        crate::toast::WM_TOAST if wparam.0 as u64 == crate::toast::UPDATE => {
            with_app(hwnd, App::open_about);
            // SAFETY: a window of this thread. The click of a toast lets the app take the foreground.
            unsafe {
                if IsIconic(hwnd).as_bool() {
                    let _ = ShowWindow(hwnd, SW_RESTORE);
                }
                let _ = SetForegroundWindow(hwnd);
            }
            LRESULT(0)
        }
        crate::toast::WM_TOAST => {
            show_toast_tab(hwnd, wparam.0 as u64);
            LRESULT(0)
        }
        WM_DESTROY_WINDOW => {
            // SAFETY: a window of this thread.
            unsafe { let _ = DestroyWindow(hwnd); }
            LRESULT(0)
        }
        WM_CLOSE => {
            if with_app(hwnd, App::request_close_window) == Some(true) {
                unsafe { let _ = DestroyWindow(hwnd); }
            }
            LRESULT(0)
        }
        WM_ACTIVATE => {
            let active = (wparam.0 & 0xFFFF) != 0;
            if active {
                let _ = take_quake_hotkey();
            }
            with_app(hwnd, |app| app.on_activate(active));
            raise_access_events(hwnd, |app| app.access_focus(active));
            LRESULT(0)
        }
        WM_MOUSEMOVE => {
            if follow_move(hwnd, lparam) {
                return LRESULT(0);
            }
            let mut track = TRACKMOUSEEVENT { cbSize: std::mem::size_of::<TRACKMOUSEEVENT>() as u32, dwFlags: TME_LEAVE, hwndTrack: hwnd, dwHoverTime: 0 };
            // SAFETY: a valid request for this window.
            unsafe { let _ = TrackMouseEvent(&mut track); };
            // SAFETY: plain query.
            let time = unsafe { GetMessageTime() } as u32;
            with_app(hwnd, |app| app.on_mouse_move(lo(lparam), hi(lparam), time));
            if let Some(detach) = with_app(hwnd, App::take_detach).flatten() {
                start_detach(hwnd, detach);
            }
            LRESULT(0)
        }
        WM_MOUSELEAVE => {
            // Onto a panel of this window (`panels.rs`) is not away: the panel hands the pointer back.
            if !with_app(hwnd, |app| app.pointer_on_panels()).unwrap_or(false) {
                with_app(hwnd, App::on_mouse_leave);
            }
            LRESULT(0)
        }
        WM_LBUTTONDOWN | WM_LBUTTONUP | WM_MBUTTONDOWN | WM_MBUTTONUP | WM_RBUTTONDOWN | WM_RBUTTONUP => {
            if msg == WM_LBUTTONUP && end_follow(hwnd) {
                return LRESULT(0);
            }
            let down = matches!(msg, WM_LBUTTONDOWN | WM_MBUTTONDOWN | WM_RBUTTONDOWN);
            let button = match msg {
                WM_LBUTTONDOWN | WM_LBUTTONUP => MouseButton::Left,
                WM_MBUTTONDOWN | WM_MBUTTONUP => MouseButton::Middle,
                _ => MouseButton::Right,
            };
            // SAFETY: plain query.
            let time = unsafe { GetMessageTime() } as u32;
            let capture = with_app(hwnd, |app| app.on_button(lo(lparam), hi(lparam), button, down, time));
            match capture {
                // The capture keeps the moves coming while a button is held outside the window (a selection drag),
                // and a timer scrolls the view while the drag is held above or below the pane.
                // SAFETY: calls on this window from its own thread.
                Some(Capture::Take) => unsafe {
                    SetCapture(hwnd);
                    SetTimer(Some(hwnd), DRAG_TIMER, 50, None);
                },
                Some(Capture::Release) => unsafe {
                    let _ = KillTimer(Some(hwnd), DRAG_TIMER);
                    let _ = ReleaseCapture();
                },
                _ => {}
            }
            LRESULT(0)
        }
        WM_CAPTURECHANGED => {
            // SAFETY: stopping a timer of this window.
            unsafe { let _ = KillTimer(Some(hwnd), DRAG_TIMER); }
            with_app(hwnd, App::on_capture_lost);
            LRESULT(0)
        }
        WM_TIMER if wparam.0 == DRAG_TIMER => {
            with_app(hwnd, App::on_drag_tick);
            LRESULT(0)
        }
        WM_TIMER if wparam.0 == BLINK_TIMER => {
            with_app(hwnd, App::on_blink_tick);
            LRESULT(0)
        }
        WM_TIMER if wparam.0 == MARK_TIMER => {
            with_app(hwnd, |app| app.redraw());
            LRESULT(0)
        }
        WM_TIMER if wparam.0 == FRAME_TIMER => {
            with_app(hwnd, App::on_frame_timer);
            LRESULT(0)
        }
        WM_TIMER if wparam.0 == ELEVATE_TIMER => {
            // SAFETY: a timer of this window.
            unsafe { let _ = KillTimer(Some(hwnd), ELEVATE_TIMER); }
            with_app(hwnd, App::elevate_later);
            LRESULT(0)
        }
        WM_TIMER if wparam.0 == PANELS_TIMER => {
            with_app(hwnd, App::shrink_panels);
            LRESULT(0)
        }
        WM_TIMER if wparam.0 == JOB_TIMER => {
            with_app(hwnd, App::on_job_tick);
            LRESULT(0)
        }
        WM_SETCURSOR if (lparam.0 & 0xFFFF) as u32 == HTCLIENT && with_app(hwnd, |app| app.cursor()).flatten().is_some() => {
            let id = match with_app(hwnd, |app| app.cursor()).flatten() {
                Some(Cursor::ResizeH) => IDC_SIZEWE,
                Some(Cursor::ResizeV) => IDC_SIZENS,
                _ => IDC_HAND,
            };
            // SAFETY: loading and setting a system cursor.
            unsafe { SetCursor(LoadCursorW(None, id).ok()); }
            LRESULT(1)
        }
        WM_MOUSEWHEEL => {
            let delta = ((wparam.0 >> 16) & 0xFFFF) as u16 as i16;
            // The wheel reports screen coordinates.
            let mut p = POINT { x: lo(lparam), y: hi(lparam) };
            // SAFETY: as above.
            unsafe { let _ = ScreenToClient(hwnd, &mut p); }
            // SAFETY: plain query.
            let time = unsafe { GetMessageTime() } as u32;
            with_app(hwnd, |app| app.on_wheel(p.x, p.y, delta, time));
            LRESULT(0)
        }
        // On the settings page the system draws the composition, at the caret of the line being typed in, and what it
        // finishes arrives as characters.
        WM_IME_STARTCOMPOSITION | WM_IME_COMPOSITION | WM_IME_ENDCOMPOSITION if with_app(hwnd, |app| app.ime_in_page()).unwrap_or(false) => {
            place_ime(hwnd);
            // SAFETY: default handling.
            unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
        }
        // The input method composes into the terminal: its text is drawn inline at the cursor by the pane, so the
        // system's own composition window stays hidden (these messages are not passed on), and the candidate window
        // is placed under the cursor cell.
        WM_IME_STARTCOMPOSITION => {
            place_ime(hwnd);
            LRESULT(0)
        }
        WM_IME_COMPOSITION => {
            // SAFETY: the context belongs to this window and is released below.
            unsafe {
                let himc = ImmGetContext(hwnd);
                if !himc.is_invalid() {
                    let flags = lparam.0 as u32;
                    if flags & GCS_RESULTSTR.0 != 0 {
                        let text = composition_text(himc, GCS_RESULTSTR);
                        with_app(hwnd, |app| app.on_ime_commit(&text));
                    }
                    if flags & GCS_COMPSTR.0 != 0 {
                        let text = composition_text(himc, GCS_COMPSTR);
                        with_app(hwnd, |app| app.on_ime_preedit((!text.is_empty()).then_some(text)));
                    }
                    let _ = ImmReleaseContext(hwnd, himc);
                }
            }
            place_ime(hwnd);
            LRESULT(0)
        }
        WM_IME_ENDCOMPOSITION => {
            with_app(hwnd, |app| app.on_ime_preedit(None));
            LRESULT(0)
        }
        WM_KEYDOWN | WM_SYSKEYDOWN => {
            if msg == WM_SYSKEYDOWN && wparam.0 == 0x73 {
                let dismissed = with_app(hwnd, |app| {
                    if !app.popup_keeps_owner_active() { return false; }
                    app.close_popup();
                    true
                }).unwrap_or(false);
                return if dismissed { LRESULT(0) } else { unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) } };
            }
            let (scan, extended, repeat) = (((lparam.0 >> 16) & 0xFF) as u16, (lparam.0 >> 24) & 1 == 1, (lparam.0 >> 30) & 1 == 1);
            let (scan, extended) = key_scan(wparam.0 as i32, scan, extended);
            let handled = with_app(hwnd, |app| app.on_key_down(wparam.0 as i32, scan, extended, repeat)).unwrap_or(false);
            // Alt+Space opens the system menu; every other Alt chord belongs to the terminal.
            if handled || (msg == WM_SYSKEYDOWN && wparam.0 != 0x20) {
                return LRESULT(0);
            }
            // SAFETY: default handling.
            unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
        }
        // A lone Alt press and release must not start the (empty) window menu.
        WM_KEYUP | WM_SYSKEYUP if msg == WM_KEYUP || wparam.0 != 0x20 => {
            let (scan, extended) = (((lparam.0 >> 16) & 0xFF) as u16, (lparam.0 >> 24) & 1 == 1);
            let (scan, extended) = key_scan(wparam.0 as i32, scan, extended);
            with_app(hwnd, |app| app.on_key_up(wparam.0 as i32, scan, extended));
            LRESULT(0)
        }
        WM_CHAR => {
            with_app(hwnd, |app| app.on_char(wparam.0 as u16));
            LRESULT(0)
        }
        WM_SYSCHAR => LRESULT(0),
        // The default answer to an Alt chord that matches no menu is a beep.
        WM_MENUCHAR => LRESULT((1isize) << 16),
        WM_GPU_LOST => {
            // lParam 1 makes it all again on a device that still works: how the rebuild is tried by hand.
            recover_gpu(hwnd, lparam.0 == 1);
            LRESULT(0)
        }
        WM_WAKE => {
            with_app(hwnd, App::on_wake);
            LRESULT(0)
        }
        WM_ELEVATED => {
            let id = lparam.0 as u64;
            // The window being busy (a message sent from inside one of its calls) leaves the outcome untaken: the copy is told
            // that nobody took the session.
            if with_app(hwnd, |app| app.elevated_done(id)).is_none() {
                if let Some(crate::elevate::Outcome::Ready { reply, .. }) = crate::elevate::take(id) {
                    let _ = reply.send(crate::elevate::Reply::NotUsed);
                }
            }
            LRESULT(0)
        }
        WM_QUAKE => {
            let taken = take_quake_hotkey();
            quake_toggle();
            // Once a run, in the drop-down window: the palette is the only way the user finds out why Win+` did nothing.
            if let Err(why) = taken
                && !QUAKE_TOLD.replace(true)
                && let Some(quake) = APPS.with(|apps| apps.borrow().iter().find(|(_, app)| app.try_borrow().is_ok_and(|app| app.is_quake())).map(|(hwnd, _)| HWND(*hwnd as *mut _)))
            {
                with_app(quake, |app| app.inform_text(why));
            }
            LRESULT(0)
        }
        WM_INPUTLANGCHANGE => {
            let _ = take_quake_hotkey();
            unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
        }
        WM_AGENTS => {
            open_agents_panel(hwnd);
            LRESULT(0)
        }
        WM_SHOW_PANE => {
            with_app(hwnd, |app| app.show_pane(wparam.0 as u64, lparam.0 as u32));
            LRESULT(0)
        }
        WM_HAND_OFF => {
            // On success the process ends inside `give`.
            if let Some(pipe) = crate::handoff::take_give_to() {
                let error = crate::handoff::give(&pipe);
                with_app(hwnd, |app| app.hand_off_failed(&error));
            }
            LRESULT(0)
        }
        message if message == update_close_message() => {
            close_all_windows();
            LRESULT(0)
        }
        WM_NEW_WINDOW => {
            if let Some(gpu) = with_app(hwnd, |app| app.shared_gpu()) {
                if let Err(e) = create_window(Some(gpu), None, true) { crate::util::log(&format!("new window: {e}")); }
            }
            LRESULT(0)
        }
        WM_GETMINMAXINFO => {
            // SAFETY: lParam points to a MINMAXINFO.
            unsafe { (*(lparam.0 as *mut MINMAXINFO)).ptMinTrackSize = POINT { x: 480, y: 320 } };
            LRESULT(0)
        }
        // Windows ends the process after a shutdown or a sign-out without destroying the windows: the session is written
        // here, once, by the first window told, as the last window closing would.
        WM_ENDSESSION if wparam.0 != 0 && !SESSION_ENDED.replace(true) => {
            with_app(hwnd, |app| app.save_session());
            LRESULT(0)
        }
        WM_DESTROY => {
            let (app, last) = APPS.with(|apps| {
                let mut apps = apps.borrow_mut();
                let app = apps.remove(&(hwnd.0 as isize));
                (app, apps.is_empty())
            });
            if let Some(app) = app {
                // The last window writes what the next run starts from.
                if last && let Ok(app) = app.try_borrow() {
                    app.save_session();
                }
                RETIRED.with(|apps| apps.borrow_mut().push(app));
                if last { unsafe { PostQuitMessage(0) }; }
            }
            LRESULT(0)
        }
        // SAFETY: default handling of every other message.
        _ => unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) },
    }
}

const FULLSCREEN_PROP: windows::core::PCWSTR = w!("NekominalFullscreen");
/// DWMWA_BORDER_COLOR values: no border at all, and the one the system chooses.
const BORDER_COLOR_NONE: u32 = 0xFFFF_FFFE;
const BORDER_COLOR_DEFAULT: u32 = 0xFFFF_FFFF;
/// DWM_WINDOW_CORNER_PREFERENCE values: square corners, and the system's choice.
const CORNERS_SQUARE: i32 = 1;
const CORNERS_DEFAULT: i32 = 0;

/// Whether the window is over its whole monitor. A property of the window, not a field of `App`: the window procedure
/// asks while `App` is busy making the change. The frame DWM draws around a window with this style, the border and the
/// round corners, goes while it covers the monitor.
pub(crate) fn mark_fullscreen(hwnd: HWND, on: bool) {
    let (border, corners) = if on { (BORDER_COLOR_NONE, CORNERS_SQUARE) } else { (BORDER_COLOR_DEFAULT, CORNERS_DEFAULT) };
    // SAFETY: a property of a window of this thread, holding no resource; the attributes are 4-byte values.
    unsafe {
        if on {
            let _ = SetPropW(hwnd, FULLSCREEN_PROP, Some(HANDLE(1 as _)));
        } else {
            let _ = RemovePropW(hwnd, FULLSCREEN_PROP);
        }
        let _ = DwmSetWindowAttribute(hwnd, DWMWA_BORDER_COLOR, (&border as *const u32).cast(), 4);
        let _ = DwmSetWindowAttribute(hwnd, DWMWA_WINDOW_CORNER_PREFERENCE, (&corners as *const i32).cast(), 4);
    }
}

fn is_fullscreen_marked(hwnd: HWND) -> bool {
    // SAFETY: a query of a window of this thread.
    !unsafe { GetPropW(hwnd, FULLSCREEN_PROP) }.is_invalid()
}

/// The DWM backdrop the window shows through: 1 none, 2 Mica, 3 acrylic, 4 Mica Alt. Needs the frame extended over
/// the whole client area. Where the system draws none (`effects`) it is none and the frame is not extended: the
/// extended frame is what shows through the translucent terminal there.
pub(crate) fn set_backdrop(hwnd: HWND, backdrop: Backdrop, dark: bool) {
    let kind = match backdrop {
        _ if !crate::effects::on() => 1,
        Backdrop::Acrylic => 3,
        Backdrop::Mica => 2,
        Backdrop::MicaAlt => 4,
        Backdrop::None => 1,
    };
    let margin = if crate::effects::on() { -1 } else { 0 };
    let dark = i32::from(dark);
    // SAFETY: attribute values of the sizes DWM documents, on a window of this thread.
    unsafe {
        let _ = DwmSetWindowAttribute(hwnd, DWMWA_USE_IMMERSIVE_DARK_MODE, (&dark as *const i32).cast(), 4);
        let _ = DwmSetWindowAttribute(hwnd, DWMWA_SYSTEMBACKDROP_TYPE, (&DWM_SYSTEMBACKDROP_TYPE(kind) as *const DWM_SYSTEMBACKDROP_TYPE).cast(), 4);
        let _ = DwmExtendFrameIntoClientArea(hwnd, &MARGINS { cxLeftWidth: margin, cxRightWidth: margin, cyTopHeight: margin, cyBottomHeight: margin });
    }
}

/// The messages of the menu pop-up. They go to `App`, which owns what is drawn; while `App` is busy (a message sent
/// from inside one of its own calls) `with_app` finds it taken and the message is dropped.
pub(crate) unsafe extern "system" fn popup_proc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    const VK_ESCAPE: i32 = 0x1B;
    match msg {
        WM_MOUSEACTIVATE => LRESULT(MA_NOACTIVATE as isize),
        WM_PAINT => {
            with_app(hwnd, App::popup_paint);
            // SAFETY: the swap chain is the content; only the update region is cleared.
            unsafe { let _ = ValidateRect(Some(hwnd), None); };
            raise_access_events(hwnd, App::access_update);
            LRESULT(0)
        }
        WM_ERASEBKGND => LRESULT(1),
        WM_MOUSEMOVE => {
            let mut track = TRACKMOUSEEVENT { cbSize: std::mem::size_of::<TRACKMOUSEEVENT>() as u32, dwFlags: TME_LEAVE, hwndTrack: hwnd, dwHoverTime: 0 };
            // SAFETY: a valid request for this window.
            unsafe { let _ = TrackMouseEvent(&mut track); };
            with_app(hwnd, |app| app.popup_move(Some((lo(lparam), hi(lparam)))));
            LRESULT(0)
        }
        WM_MOUSELEAVE => {
            with_app(hwnd, |app| app.popup_move(None));
            LRESULT(0)
        }
        WM_LBUTTONUP => {
            with_app(hwnd, |app| app.popup_click(lo(lparam), hi(lparam)));
            LRESULT(0)
        }
        WM_CHAR => {
            with_app(hwnd, |app| app.popup_char(wparam.0 as u16));
            LRESULT(0)
        }
        WM_MOUSEWHEEL => {
            let delta = ((wparam.0 >> 16) & 0xFFFF) as u16 as i16;
            with_app(hwnd, |app| app.popup_wheel(delta));
            LRESULT(0)
        }
        WM_KEYDOWN => {
            let key = wparam.0 as i32;
            if key == VK_ESCAPE {
                with_app(hwnd, App::close_popup);
            } else {
                with_app(hwnd, |app| app.popup_key(key, lparam.0 & (1 << 30) != 0));
            }
            LRESULT(0)
        }
        WM_ACTIVATE if (wparam.0 & 0xFFFF) == 0 => {
            with_app(hwnd, App::popup_deactivated);
            LRESULT(0)
        }
        WM_CLOSE => {
            with_app(hwnd, App::close_popup);
            LRESULT(0)
        }
        // SAFETY: default handling of every other message.
        _ => unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) },
    }
}

/// A window for the application. `at` is the screen position of its top left corner (the system chooses without it);
/// `first_tab` false leaves it without a tab, for the caller to give it one.
fn create_window(shared_gpu: Option<crate::gpu::Gpu>, at: Option<(i32, i32)>, first_tab: bool) -> Result<HWND, String> {
    crate::effects::refresh();
    unsafe {
        let module = GetModuleHandleW(None).map_err(|e| e.to_string())?;
        // No GDI surface: the window shows the DirectComposition content only.
        let hwnd = CreateWindowExW(
            WS_EX_NOREDIRECTIONBITMAP,
            w!("NekominalShell"),
            w!("Nekominal"),
            // Without WS_SYSMENU DWM draws no caption buttons of its own (they would sit at the top, over ours).
            WINDOW_STYLE(WS_OVERLAPPEDWINDOW.0 & !WS_SYSMENU.0),
            CW_USEDEFAULT,
            CW_USEDEFAULT,
            1100,
            700,
            None,
            None,
            Some(module.into()),
            None,
        )
        .map_err(|e| e.to_string())?;
        let scale = scale_of(hwnd);
        // The window was created at 1100x700 pixels; make that DIP.
        let (x, y, keep_position) = at.map_or((0, 0, SWP_NOMOVE), |(x, y)| (x, y, SET_WINDOW_POS_FLAGS(0)));
        let _ = SetWindowPos(hwnd, None, x, y, (1100.0 * scale) as i32, (700.0 * scale) as i32, keep_position | SWP_NOZORDER | SWP_NOACTIVATE | SWP_FRAMECHANGED);
        let app = match App::new(hwnd, client_size(hwnd), scale, shared_gpu, first_tab) {
            Ok(app) => app,
            Err(e) => { let _ = DestroyWindow(hwnd); return Err(e); }
        };
        set_backdrop(hwnd, app.backdrop(), app.dark());
        APPS.with(|apps| apps.borrow_mut().insert(hwnd.0 as isize, Rc::new(RefCell::new(app))));
        // The window of the session that was restored goes where it was.
        let placement = with_app(hwnd, |app| app.take_placement()).flatten();
        if let Some(placement) = placement {
            let rect = placement.rect;
            let _ = SetWindowPos(hwnd, None, rect.x, rect.y, rect.width as i32, rect.height as i32, SWP_NOZORDER | SWP_NOACTIVATE);
        }
        // Coalescable by half a second: nothing it looks at needs the exact second, and Windows can wake the processor once
        // for it and the timers of other programs.
        SetCoalescableTimer(Some(hwnd), JOB_TIMER, 1000, None, 500);
        // An updater, which is not elevated, may ask an elevated window to close: Windows lets that one message through.
        // (Where UAC is off nothing stops the message, and the filter is not there to open.)
        if crate::app::behind_uac() {
            let _ = ChangeWindowMessageFilterEx(hwnd, update_close_message(), MSGFLT_ALLOW, None);
        }
        // Files dropped from Explorer come as WM_DROPFILES. shortcut: Windows blocks that message from a program of lower
        // integrity, so nothing drops on a window run as administrator; an OLE drop target would take those too.
        windows::Win32::UI::Shell::DragAcceptFiles(hwnd, true);
        let _ = ShowWindow(hwnd, if placement.is_some_and(|placement| placement.maximized) { SW_SHOWMAXIMIZED } else { SW_SHOW });
        with_app(hwnd, |app| app.redraw());
        if with_app(hwnd, App::elevates_later) == Some(true) {
            SetTimer(Some(hwnd), ELEVATE_TIMER, 100, None);
        }

        Ok(hwnd)
    }
}

/// A window that follows the pointer while the left button is held: a tab pulled out of a window, or a window of one tab
/// pulled by its chip. The pointer holds it `grab` pixels from its top left corner.
#[derive(Clone, Copy)]
struct Follow {
    host: HWND,
    grab: (i32, i32),
}

thread_local! {
    static FOLLOW: Cell<Option<Follow>> = const { Cell::new(None) };
}

/// The window that follows the pointer takes the pointer along; over the strip of tabs of another window it joins that
/// window and the drag goes on there. True when the message was for the window that follows.
fn follow_move(hwnd: HWND, lparam: LPARAM) -> bool {
    let Some(follow) = FOLLOW.with(Cell::get).filter(|follow| follow.host == hwnd) else { return false };
    let mut at = POINT { x: lo(lparam), y: hi(lparam) };
    // SAFETY: a window of this thread.
    unsafe {
        let _ = ClientToScreen(hwnd, &mut at);
        let _ = SetWindowPos(hwnd, None, at.x - follow.grab.0, at.y - follow.grab.1, 0, 0, SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE);
    }
    if let Some(target) = strip_under(at, hwnd) {
        join(hwnd, target, at, follow);
    }
    true
}

/// The button was let go of while a window follows the pointer: it stays where it is.
fn end_follow(hwnd: HWND) -> bool {
    if FOLLOW.with(Cell::get).is_none_or(|follow| follow.host != hwnd) {
        return false;
    }
    FOLLOW.with(|follow| follow.set(None));
    // SAFETY: releases the capture of this thread.
    unsafe { let _ = ReleaseCapture(); }
    true
}

/// The window other than `except` whose strip of tabs is under a screen point.
fn strip_under(point: POINT, except: HWND) -> Option<HWND> {
    let windows: Vec<HWND> = APPS.with(|apps| apps.borrow().keys().map(|key| HWND(*key as *mut _)).collect());
    windows.into_iter().find(|&candidate| {
        // SAFETY: windows of this thread.
        unsafe {
            if candidate == except || IsIconic(candidate).as_bool() {
                return false;
            }
            let mut client = point;
            let _ = ScreenToClient(candidate, &mut client);
            let mut area = RECT::default();
            let _ = GetClientRect(candidate, &mut area);
            client.x >= 0 && client.x < area.right && with_app(candidate, |app| app.over_strip(client.x, client.y)).unwrap_or(false)
        }
    })
}

/// The tab of the window that follows the pointer moves into the window whose strip is under it, held by the pointer.
fn join(host: HWND, target: HWND, at: POINT, follow: Follow) {
    let scale = scale_of(host);
    let grab = (follow.grab.0 as f32 - STRIP_LEFT * scale).max(0.0) / scale;
    let Some(tab) = with_app(host, |app| app.take_tab(0)).flatten() else { return };
    if with_app(target, |app| app.adopt_tab(tab)).is_none() {
        crate::util::log("the tab could not be handed to the other window");
        return;
    }
    let mut client = at;
    // SAFETY: windows of this thread. The capture moves to the window that has the tab now; the one that gave it up is
    // closing (it has no tab left).
    unsafe {
        let _ = ScreenToClient(target, &mut client);
        with_app(target, |app| app.begin_chip_drag(client.x, client.y, grab));
        FOLLOW.with(|follow| follow.set(None));
        SetCapture(target);
        let _ = SetForegroundWindow(target);
    }
}

/// A chip was dragged out of the strip of `source`: a window of one tab follows the pointer as it is, and a tab of
/// several becomes a window of its own that follows it.
fn start_detach(source: HWND, detach: Detach) {
    let scale = scale_of(source);
    let point = POINT { x: detach.pointer.0, y: detach.pointer.1 };
    // The pointer holds the window by its chip.
    let grab = ((STRIP_LEFT * scale + detach.grab) as i32, (24.0 * scale) as i32);
    let at = (point.x - grab.0, point.y - grab.1);
    if with_app(source, |app| app.tab_count()).unwrap_or(0) < 2 {
        // SAFETY: a window of this thread.
        unsafe {
            if is_maximized(source) {
                let _ = ShowWindow(source, SW_RESTORE);
            }
            let _ = SetWindowPos(source, None, at.0, at.1, 0, 0, SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE);
        }
        FOLLOW.with(|follow| follow.set(Some(Follow { host: source, grab })));
        with_app(source, App::cancel_drag);
        return;
    }
    let Some(gpu) = with_app(source, |app| app.shared_gpu()) else { return };
    let window = match create_window(Some(gpu), Some(at), false) {
        Ok(window) => window,
        Err(e) => {
            crate::util::log(&format!("new window: {e}"));
            return;
        }
    };
    let Some(tab) = with_app(source, |app| app.take_tab(detach.tab)).flatten() else { return };
    with_app(window, |app| app.adopt_tab(tab));
    FOLLOW.with(|follow| follow.set(Some(Follow { host: window, grab })));
    // SAFETY: the button is held; the new window takes the pointer from the one the chip came out of.
    unsafe { SetCapture(window) };
}
/// Started by the updater (`--adopt`): makes a window for each window handed over, its panes on their sessions, and tells
/// the updater which were adopted. False when there was nothing to adopt, and the first window is to be made as usual.
fn adopt_windows() -> bool {
    let Some((connection, windows)) = crate::handoff::adopt_pipe().and_then(crate::handoff::take) else { return false };
    let mut adopted = Vec::new();
    let mut made = 0;
    for window in windows {
        crate::handoff::set_pending(window.clone());
        let gpu = APPS.with(|apps| apps.borrow().values().find_map(|app| app.try_borrow().ok().map(|app| app.shared_gpu())));
        let window_made = match create_window(gpu, None, true) {
            Ok(_) => true,
            Err(e) => {
                crate::util::log(&format!("update: a window could not be made again: {e}"));
                false
            }
        };
        made += usize::from(window_made);
        adopted.extend(crate::handoff::window_done(&window, window_made));
    }
    crate::util::log(&format!("update: {made} windows, {} sessions adopted", adopted.len()));
    crate::handoff::confirm(connection, adopted);
    made > 0
}

pub fn run() -> Result<(), String> {
    // SAFETY: plain Win32 calls on the thread that owns the window.
    unsafe {
        let _ = SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
        // A launcher can start the process with Ctrl+C switched off, and the shells inherit that: Ctrl+C would not stop
        // anything in any of them. This process takes the default back for itself and for them.
        let _ = windows::Win32::System::Console::SetConsoleCtrlHandler(None, false);
        let module = GetModuleHandleW(None).map_err(|e| e.to_string())?;
        let class = WNDCLASSW {
            lpfnWndProc: Some(wndproc),
            hInstance: module.into(),
            lpszClassName: w!("NekominalShell"),
            hCursor: LoadCursorW(None, IDC_ARROW).map_err(|e| e.to_string())?,
            hIcon: app_icon(),
            ..Default::default()
        };
        RegisterClassW(&class);
        // Before the first window, whose panes get its variables; its file goes when this returns.
        let _api = crate::app::load_settings().0.api.enabled.then(crate::api::start);
        if !adopt_windows() {
            create_window(None, None, true)?;
        }

        let mut message = MSG::default();
        // The hotkey belongs to the thread, not to a window: it works whichever windows are open. Another program (Windows
        // Terminal) may hold it already; the command of the palette still works then, and activation tries again.
        let _ = take_quake_hotkey();
        while GetMessageW(&mut message, None, 0, 0).as_bool() {
            if message.message == windows::Win32::UI::WindowsAndMessaging::WM_HOTKEY && message.hwnd.is_invalid() && message.wParam.0 == QUAKE_HOTKEY as usize {
                quake_toggle();
                continue;
            }
            let _ = TranslateMessage(&message);
            DispatchMessageW(&message);
            reap_closed_windows();
        }
        // PTY cleanup starts threads; release the app before Windows begins thread-local teardown.
        let apps = APPS.with(|apps| std::mem::take(&mut *apps.borrow_mut()));
        drop(apps);
        reap_closed_windows();
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{backtick_key, key_scan};

    #[test]
    fn the_drop_down_key_is_the_one_that_types_a_backtick_without_shift() {
        assert_eq!(backtick_key(0x00C0), Some(0xC0)); // US: the key under Esc
        assert_eq!(backtick_key(0x00DF), Some(0xDF)); // UK: VK_OEM_8
        assert_eq!(backtick_key(0x01DD), None); // German: Shift+´, a dead key
        assert_eq!(backtick_key(0x06BA), None); // under AltGr
        assert_eq!(backtick_key(-1), None); // no key types it
    }
    use nekominal_input::{physical_key, vk};
    use nekominal_model::{commands::{self, Command}, keymap::{self, Modifiers}};

    #[test]
    fn virtual_key_only_paste_still_reaches_the_application_warning() {
        let keymap = keymap::build_keymap(commands::default_bindings(), &Default::default()).keymap;
        let (scan, extended) = key_scan(0x56, 0, false);
        let key = physical_key(scan, extended).expect("physical V from the active layout");
        let modifiers = Modifiers { ctrl: true, shift: true, ..Modifiers::default() };
        assert_eq!(keymap.find(modifiers, key.name()), Some(Command::EditPaste));
    }

    #[test]
    fn real_scan_codes_and_ime_are_preserved_and_extended_keys_are_recovered() {
        assert_eq!(key_scan(0x5A, 0x2F, false), (0x2F, false));
        assert_eq!(key_scan(0x25, 0x4B, true), (0x4B, true));
        assert_eq!(key_scan(vk::VK_PACKET, 0, false), (0, false));
        assert_eq!(key_scan(vk::VK_PROCESSKEY, 0, false), (0, false));
        assert_eq!(key_scan(0x7A, 0, false), (0x57, false));
        assert_eq!(key_scan(0xA3, 0, false), (0x1D, true));
    }
}
