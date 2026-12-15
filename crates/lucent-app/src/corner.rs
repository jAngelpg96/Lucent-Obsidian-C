//! « Show desktop » in the bottom-right corner of every screen, whatever the bar does (hidden, short, on another edge).
//! One tiny window per screen, on a thread of its own: invisible until the cursor is on it, never activated, above the
//! bar. It steps aside for a fullscreen app or game in front on its screen, so a game never loses a click to it.

use std::sync::atomic::{AtomicU32, Ordering};

use lucent_core::win32::apps_enum;
use lucent_core::win32::dock::{d3d_fullscreen, foreground_info, game_fullscreen, should_hide_for};
use windows::Win32::Foundation::{COLORREF, HWND, LPARAM, LRESULT, POINT, RECT, WPARAM};
use windows::Win32::Graphics::Gdi::{CreateSolidBrush, EnumDisplayMonitors, HDC, HMONITOR};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Threading::GetCurrentThreadId;
use windows::Win32::UI::HiDpi::{GetDpiForMonitor, MDT_EFFECTIVE_DPI};
use windows::Win32::UI::Input::KeyboardAndMouse::{GetAsyncKeyState, TME_LEAVE, TRACKMOUSEEVENT, TrackMouseEvent, VK_LBUTTON, VK_RBUTTON};
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, GetForegroundWindow, GetMessageW, HWND_TOPMOST, IDC_ARROW, IsWindowVisible, LWA_ALPHA, LoadCursorW, MA_NOACTIVATE, MSG, PostThreadMessageW,
    RegisterClassW, SW_HIDE, SWP_NOACTIVATE, SWP_SHOWWINDOW, SetLayeredWindowAttributes, SetTimer, SetWindowPos, ShowWindow, WM_CLOSE, WM_LBUTTONUP, WM_MOUSEACTIVATE, WM_MOUSEMOVE, WM_QUIT,
    WM_TIMER, WNDCLASSW, WS_EX_LAYERED, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_POPUP, WindowFromPoint,
};
use windows::core::{BOOL, w};

/// Side of the corner square, logical px (Windows' own button is about as wide).
const SIDE: i32 = 12;
/// Alpha at rest: not seen, yet Windows still gives it the clicks (0 would not get them).
const REST: u8 = 1;
const HOVER: u8 = 120;
const POLL_MS: u32 = 250;
/// `winuser.h`, not in the windows crate's WindowsAndMessaging.
const WM_MOUSELEAVE: u32 = 0x02A3;

static THREAD: AtomicU32 = AtomicU32::new(0);

struct Corner {
    hwnd: HWND,
    monitor: RECT,
    rect: RECT,
}

/// The corner square of a screen, `dpi` its effective DPI.
fn corner_rect(monitor: RECT, dpi: u32) -> RECT {
    let side = (SIDE * dpi as i32 + 48) / 96;
    RECT { left: monitor.right - side, top: monitor.bottom - side, right: monitor.right, bottom: monitor.bottom }
}

fn screens() -> Vec<(RECT, RECT)> {
    unsafe extern "system" fn each(m: HMONITOR, _: HDC, r: *mut RECT, data: LPARAM) -> BOOL {
        let out = unsafe { &mut *(data.0 as *mut Vec<(RECT, RECT)>) };
        let monitor = unsafe { *r };
        let (mut x, mut y) = (96, 96);
        let _ = unsafe { GetDpiForMonitor(m, MDT_EFFECTIVE_DPI, &mut x, &mut y) };
        out.push((monitor, corner_rect(monitor, x)));
        BOOL(1)
    }
    let mut out = Vec::new();
    let _ = unsafe { EnumDisplayMonitors(None, None, Some(each), LPARAM(&mut out as *mut _ as isize)) };
    out
}

fn set_alpha(hwnd: HWND, alpha: u8) {
    let _ = unsafe { SetLayeredWindowAttributes(hwnd, COLORREF(0), alpha, LWA_ALPHA) };
}

unsafe extern "system" fn proc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    match msg {
        // The app in front stays in front: the second click brings its windows back.
        WM_MOUSEACTIVATE => return LRESULT(MA_NOACTIVATE as isize),
        WM_MOUSEMOVE => {
            set_alpha(hwnd, HOVER);
            let mut t = TRACKMOUSEEVENT { cbSize: std::mem::size_of::<TRACKMOUSEEVENT>() as u32, dwFlags: TME_LEAVE, hwndTrack: hwnd, dwHoverTime: 0 };
            let _ = unsafe { TrackMouseEvent(&mut t) };
        }
        WM_MOUSELEAVE => set_alpha(hwnd, REST),
        WM_LBUTTONUP => {
            if let Err(e) = apps_enum::toggle_desktop() {
                eprintln!("lucent-obsidian: show desktop: {e}");
            }
        }
        WM_CLOSE => return LRESULT(0),
        _ => return unsafe { DefWindowProcW(hwnd, msg, wp, lp) },
    }
    LRESULT(0)
}

fn create(monitor: RECT, rect: RECT) -> Option<Corner> {
    let hwnd = unsafe {
        let instance = GetModuleHandleW(None).ok()?;
        CreateWindowExW(
            WS_EX_TOOLWINDOW | WS_EX_LAYERED | WS_EX_NOACTIVATE,
            w!("LucentCorner"),
            w!(""),
            WS_POPUP,
            rect.left,
            rect.top,
            rect.right - rect.left,
            rect.bottom - rect.top,
            None,
            None,
            Some(instance.into()),
            None,
        )
    }
    .ok()?;
    set_alpha(hwnd, REST);
    Some(Corner { hwnd, monitor, rect })
}

fn sync(corners: &mut Vec<Corner>) {
    let now = screens();
    if corners.len() != now.len() || corners.iter().zip(&now).any(|(c, n)| (c.monitor, c.rect) != *n) {
        for c in corners.drain(..) {
            let _ = unsafe { DestroyWindow(c.hwnd) };
        }
        corners.extend(now.into_iter().filter_map(|(monitor, rect)| create(monitor, rect)));
    }
    let fg = foreground_info(unsafe { GetForegroundWindow() });
    let d3d = fg.is_some() && d3d_fullscreen();
    let pressed = unsafe { GetAsyncKeyState(VK_LBUTTON.0 as i32) < 0 || GetAsyncKeyState(VK_RBUTTON.0 as i32) < 0 };
    for c in corners.iter() {
        let busy = should_hide_for(fg.as_ref(), c.monitor, d3d) || (game_fullscreen(fg.as_ref(), d3d) && fg.as_ref().is_some_and(|f| f.monitor == c.monitor));
        let shown = unsafe { IsWindowVisible(c.hwnd) }.as_bool();
        if busy {
            if shown {
                let _ = unsafe { ShowWindow(c.hwnd, SW_HIDE) };
            }
            continue;
        }
        // Raised only when something else has the very corner (the bar, a topmost window), and never mid-click.
        let at = POINT { x: c.rect.right - 1, y: c.rect.bottom - 1 };
        if !shown || (!pressed && unsafe { WindowFromPoint(at) } != c.hwnd) {
            let r = c.rect;
            let _ = unsafe { SetWindowPos(c.hwnd, Some(HWND_TOPMOST), r.left, r.top, r.right - r.left, r.bottom - r.top, SWP_NOACTIVATE | SWP_SHOWWINDOW) };
        }
    }
}

pub fn start() {
    let _ = std::thread::Builder::new().name("lucent-corner".into()).spawn(|| unsafe {
        let Ok(instance) = GetModuleHandleW(None) else { return };
        // Without a cursor of its own the class shows this thread's first one: the busy circle.
        let class = WNDCLASSW { lpfnWndProc: Some(proc), hInstance: instance.into(), hCursor: LoadCursorW(None, IDC_ARROW).unwrap_or_default(), lpszClassName: w!("LucentCorner"), hbrBackground: CreateSolidBrush(COLORREF(0x00FF_FFFF)), ..Default::default() };
        if RegisterClassW(&class) == 0 {
            return;
        }
        THREAD.store(GetCurrentThreadId(), Ordering::SeqCst);
        let mut corners = Vec::new();
        sync(&mut corners);
        SetTimer(None, 0, POLL_MS, None);
        let mut msg = MSG::default();
        while GetMessageW(&mut msg, None, 0, 0).0 > 0 {
            if msg.message == WM_TIMER && msg.hwnd.is_invalid() {
                sync(&mut corners);
                continue;
            }
            DispatchMessageW(&msg);
        }
        for c in corners {
            let _ = DestroyWindow(c.hwnd);
        }
    });
}

/// Lucent quits: the corners go with it.
pub fn stop() {
    let id = THREAD.swap(0, Ordering::SeqCst);
    if id != 0 {
        let _ = unsafe { PostThreadMessageW(id, WM_QUIT, WPARAM(0), LPARAM(0)) };
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_square_sits_in_each_screens_own_corner() {
        let main = RECT { left: 0, top: 0, right: 1920, bottom: 1080 };
        assert_eq!(corner_rect(main, 96), RECT { left: 1908, top: 1068, right: 1920, bottom: 1080 });
        let left = RECT { left: -2560, top: -200, right: 0, bottom: 1240 };
        assert_eq!(corner_rect(left, 144), RECT { left: -18, top: 1222, right: 0, bottom: 1240 });
    }

    /// Needs a desktop and nothing on it: `cargo test -p lucent-app live_corner -- --ignored`.
    #[test]
    #[ignore]
    fn live_corner_sits_above_windows_and_an_open_window_ends_the_bare_desktop() {
        use lucent_core::win32::apps_enum::bare_screens;
        use windows::Win32::UI::WindowsAndMessaging::{SW_MINIMIZE, SW_SHOWNOACTIVATE, WS_EX_TOPMOST, WS_OVERLAPPEDWINDOW};
        let pause = || std::thread::sleep(std::time::Duration::from_millis(700));
        let (monitor, corner) = screens()[0];
        let at = POINT { x: corner.right - 1, y: corner.bottom - 1 };
        let class = |h: HWND| lucent_core::win32::dock::class_name(h);
        assert_eq!(bare_screens(&[monitor]), [true], "an empty desktop");
        // Another program's window takes the screen, then the corner sits above it.
        let mut other = std::process::Command::new("notepad.exe").spawn().unwrap();
        pause();
        pause();
        assert_eq!(bare_screens(&[monitor]), [false]);
        start();
        pause();
        assert_eq!(class(unsafe { WindowFromPoint(at) }), "LucentCorner");
        assert_ne!(class(unsafe { WindowFromPoint(POINT { x: corner.left - 2, y: corner.top - 2 }) }), "LucentCorner");
        // A topmost window over the corner loses it again.
        let over = unsafe { CreateWindowExW(WS_EX_TOPMOST, w!("STATIC"), w!("over"), WS_OVERLAPPEDWINDOW, corner.left - 300, corner.top - 300, 400, 400, None, None, None, None) }.unwrap();
        let _ = unsafe { ShowWindow(over, SW_SHOWNOACTIVATE) };
        pause();
        assert_eq!(class(unsafe { WindowFromPoint(at) }), "LucentCorner");
        let _ = unsafe { DestroyWindow(over) };
        // Minimized: the screen is bare again, with Lucent's own corner still on it.
        let pad = unsafe { windows::Win32::UI::WindowsAndMessaging::FindWindowW(w!("Notepad"), None) }.unwrap();
        let _ = unsafe { ShowWindow(pad, SW_MINIMIZE) };
        pause();
        assert_eq!(bare_screens(&[monitor]), [true]);
        let _ = other.kill();
        stop();
        pause();
        assert_ne!(class(unsafe { WindowFromPoint(at) }), "LucentCorner");
    }
}
