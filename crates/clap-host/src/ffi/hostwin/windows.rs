use clap_sys::ext::gui::clap_window_handle;
use std::ffi::c_void;
use std::sync::OnceLock;
use windows_sys::Win32::Foundation::{HWND, LPARAM, LRESULT, RECT, WPARAM};
use windows_sys::Win32::Graphics::Gdi::{RDW_ALLCHILDREN, RDW_UPDATENOW, RedrawWindow};
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::UI::Input::KeyboardAndMouse::GetActiveWindow;
use windows_sys::Win32::UI::WindowsAndMessaging::{
    AdjustWindowRectEx, CS_HREDRAW, CS_VREDRAW, CW_USEDEFAULT, CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, GWL_EXSTYLE,
    GWL_STYLE, GetWindowLongPtrW, IDC_ARROW, IsWindow, IsWindowVisible, LoadCursorW, MSG, PM_REMOVE, PeekMessageW, PostQuitMessage, RegisterClassExW,
    SW_HIDE, SW_SHOW, SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOZORDER, SetForegroundWindow, SetWindowPos, ShowWindow, WM_CLOSE, WM_QUIT, WM_TIMER,
    WNDCLASSEXW, WS_CAPTION, WS_CLIPCHILDREN, WS_OVERLAPPED, WS_SYSMENU,
};

pub const SUPPORTED: bool = true;

/// Rust names the process's first thread "main"; the app runs its UI (and message loop) there.
fn on_main_thread() -> bool {
    std::thread::current().name() == Some("main")
}

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().filter(|&c| c != 0).chain(Some(0)).collect()
}

const STYLE: u32 = WS_OVERLAPPED | WS_CAPTION | WS_SYSMENU | WS_CLIPCHILDREN;

unsafe extern "system" fn wndproc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    if msg == WM_CLOSE {
        // SAFETY: `hwnd` is the window this procedure was called for.
        unsafe { ShowWindow(hwnd, SW_HIDE) };
        return 0;
    }
    // SAFETY: default handling of a message for the window it was sent to.
    unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
}

/// Registers the window class once; the name lives for the whole process.
fn class_name() -> Option<&'static [u16]> {
    static CLASS: OnceLock<Option<Vec<u16>>> = OnceLock::new();
    CLASS
        .get_or_init(|| {
            let name = wide("SoundCraftClapEditor");
            // SAFETY: null asks for this process's module handle.
            let instance = unsafe { GetModuleHandleW(std::ptr::null()) };
            let wc = WNDCLASSEXW {
                cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
                style: CS_HREDRAW | CS_VREDRAW,
                lpfnWndProc: Some(wndproc),
                cbClsExtra: 0,
                cbWndExtra: 0,
                hInstance: instance,
                hIcon: std::ptr::null_mut(),
                // SAFETY: a system cursor (null instance + predefined id).
                hCursor: unsafe { LoadCursorW(std::ptr::null_mut(), IDC_ARROW) },
                hbrBackground: std::ptr::null_mut(),
                lpszMenuName: std::ptr::null(),
                lpszClassName: name.as_ptr(),
                hIconSm: std::ptr::null_mut(),
            };
            // SAFETY: a fully initialised class description whose strings outlive the call
            // (the name is kept for the process lifetime in this `OnceLock`).
            (unsafe { RegisterClassExW(&wc) } != 0).then_some(name)
        })
        .as_deref()
}

/// Outer window size for a client area of `w`×`h`.
fn outer_size(style: u32, ex_style: u32, w: f64, h: f64) -> (i32, i32) {
    let mut r = RECT { left: 0, top: 0, right: w as i32, bottom: h as i32 };
    // SAFETY: `r` is a valid, writable rect.
    unsafe { AdjustWindowRectEx(&mut r, style, 0, ex_style) };
    (r.right.saturating_sub(r.left), r.bottom.saturating_sub(r.top))
}

/// Owns the window handle; destroyed in `close` (main thread only).
pub struct HostWindow {
    hwnd: HWND,
}

// SAFETY: the handle is only used on the main thread (every method checks); the struct
// merely carries it between threads' locks.
unsafe impl Send for HostWindow {}

impl HostWindow {
    fn live(&self) -> Option<HWND> {
        // SAFETY: `IsWindow` accepts any value and only reports whether it names a window.
        (on_main_thread() && unsafe { IsWindow(self.hwnd) } != 0).then_some(self.hwnd)
    }

    pub fn new(title: &str, w: f64, h: f64) -> Result<HostWindow, String> {
        if !on_main_thread() {
            return Err("plugin editors must be opened on the main thread".into());
        }
        let class = class_name().ok_or_else(|| "cannot register the editor window class".to_string())?;
        let title = wide(title);
        let (ow, oh) = outer_size(STYLE, 0, w, h);
        // SAFETY: main thread; the active window (or null) of this thread's queue.
        let owner = unsafe { GetActiveWindow() };
        // SAFETY: registered class and NUL-terminated strings that outlive the call; the
        // owner is null or a window of this thread.
        let hwnd = unsafe {
            CreateWindowExW(
                0,
                class.as_ptr(),
                title.as_ptr(),
                STYLE,
                CW_USEDEFAULT,
                CW_USEDEFAULT,
                ow,
                oh,
                owner,
                std::ptr::null_mut(),
                GetModuleHandleW(std::ptr::null()),
                std::ptr::null(),
            )
        };
        if hwnd.is_null() {
            return Err("cannot create the editor window".into());
        }
        Ok(HostWindow { hwnd })
    }

    /// The window handle (for resizes).
    pub fn raw(&self) -> *mut c_void {
        self.hwnd
    }

    /// The `HWND` the plugin creates its child window in.
    pub fn parent(&self) -> *mut c_void {
        self.live().unwrap_or(std::ptr::null_mut())
    }

    pub fn handle(&self) -> clap_window_handle {
        clap_window_handle { win32: self.parent() }
    }

    pub fn raise(&self) {
        if let Some(h) = self.live() {
            // SAFETY: a live window of this thread.
            unsafe {
                ShowWindow(h, SW_SHOW);
                SetForegroundWindow(h);
            }
        }
    }

    pub fn is_visible(&self) -> bool {
        // SAFETY: a live window of this thread.
        self.live().is_some_and(|h| unsafe { IsWindowVisible(h) } != 0)
    }

    /// Per-frame service on the main thread (#1447): while the transport plays eframe always keeps a
    /// repaint pending, and Win32 only synthesizes `WM_TIMER` and `WM_PAINT` when the queue runs dry —
    /// so a timer-driven editor is starved until playback pauses. Dispatches the thread's pending
    /// timers (thread-wide on purpose: nothing else on this thread uses Win32 timers, and a timer
    /// with a `TIMERPROC` only runs through dispatch) and flushes the paint they invalidate.
    pub fn service(&self) {
        let Some(hwnd) = self.live() else { return };
        pump_timers();
        // SAFETY: a live window of this thread; ALLCHILDREN reaches the plugin's child windows.
        unsafe { RedrawWindow(hwnd, std::ptr::null(), std::ptr::null_mut(), RDW_UPDATENOW | RDW_ALLCHILDREN) };
    }

    pub fn close(self) {
        if let Some(h) = self.live() {
            // SAFETY: our own live window; the plugin's GUI was destroyed first.
            unsafe { DestroyWindow(h) };
        }
    }

    /// The window's client area as RGBA pixels (top row first, opaque), for the plugin's
    /// thumbnail. Asks the window, and the plugin's child windows in it, to draw into a bitmap of
    /// our own (`PrintWindow` with full content, which also reads windows drawn with Direct3D or
    /// OpenGL and ones partly off screen or covered).
    pub fn capture(&self) -> Result<(u32, u32, Vec<u8>), String> {
        let hwnd = self.live().ok_or_else(|| "the plugin's window is not open".to_string())?;
        capture_window(hwnd)
    }
}

/// Reads a live window's client area; see [`HostWindow::capture`]. Main thread only.
fn capture_window(hwnd: HWND) -> Result<(u32, u32, Vec<u8>), String> {
    use windows_sys::Win32::Graphics::Gdi::{
        BI_RGB, BITMAPINFO, BITMAPINFOHEADER, CreateCompatibleBitmap, CreateCompatibleDC, DIB_RGB_COLORS, DeleteDC, DeleteObject, GetDC, GetDIBits,
        ReleaseDC, SelectObject,
    };
    use windows_sys::Win32::Storage::Xps::PrintWindow;
    use windows_sys::Win32::UI::WindowsAndMessaging::GetClientRect;
    // Checked before the bitmap and the pixel buffer are made: an editor larger than this (64 MiB of pixels at
    // most) is refused rather than allocated. A 4K screen is about half of it.
    const MAX_SIDE: i32 = 8192;
    const MAX_PIXELS: i64 = 16 * 1024 * 1024;
    let mut r = RECT { left: 0, top: 0, right: 0, bottom: 0 };
    // SAFETY: a live window of this thread and a RECT to write into.
    if unsafe { GetClientRect(hwnd, &mut r) } == 0 {
        return Err("the plugin's window size can't be read".into());
    }
    let (w, h) = (r.right - r.left, r.bottom - r.top);
    if w <= 0 || h <= 0 {
        return Err("the plugin's window has no picture to capture".into());
    }
    if w > MAX_SIDE || h > MAX_SIDE || i64::from(w) * i64::from(h) > MAX_PIXELS {
        return Err(format!("the plugin's window ({w}x{h}) is too large to capture"));
    }
    // SAFETY: the window's own device context, released below.
    let screen = unsafe { GetDC(hwnd) };
    if screen.is_null() {
        return Err("the plugin's window can't be drawn".into());
    }
    // SAFETY: a memory DC and bitmap compatible with the window's DC; each is freed below,
    // whatever happens in between.
    let (dc, bitmap) = unsafe { (CreateCompatibleDC(screen), CreateCompatibleBitmap(screen, w, h)) };
    let result = (|| {
        if dc.is_null() || bitmap.is_null() {
            return Err("there is not enough memory to capture the plugin's window".to_string());
        }
        // SAFETY: our DC and bitmap; the old object is put back before either is freed.
        let old = unsafe { SelectObject(dc, bitmap) };
        // SAFETY: a live window of this thread drawing into our DC.
        let drawn = unsafe { PrintWindow(hwnd, dc, PW_CLIENTONLY_FULL) } != 0;
        // SAFETY: restores the DC's original bitmap so ours can be read and freed.
        unsafe { SelectObject(dc, old) };
        if !drawn {
            return Err("the plugin's window didn't draw itself".to_string());
        }
        let mut info: BITMAPINFO = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: w,
                // Negative: rows top first.
                biHeight: -h,
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB,
                biSizeImage: 0,
                biXPelsPerMeter: 0,
                biYPelsPerMeter: 0,
                biClrUsed: 0,
                biClrImportant: 0,
            },
            bmiColors: [windows_sys::Win32::Graphics::Gdi::RGBQUAD { rgbBlue: 0, rgbGreen: 0, rgbRed: 0, rgbReserved: 0 }],
        };
        let mut pixels = vec![0u8; w as usize * h as usize * 4];
        // SAFETY: the buffer holds exactly `h` rows of `w` 32-bit pixels, the format `info` asks
        // for; the bitmap is not selected into any DC.
        let rows = unsafe { GetDIBits(dc, bitmap, 0, h as u32, pixels.as_mut_ptr().cast(), &mut info, DIB_RGB_COLORS) };
        if rows != h {
            return Err("the plugin's window picture can't be read".to_string());
        }
        // BGRA → RGBA; GDI leaves the alpha byte undefined, so the picture is made opaque.
        for px in pixels.as_chunks_mut::<4>().0 {
            px.swap(0, 2);
            px[3] = 255;
        }
        Ok((w as u32, h as u32, pixels))
    })();
    // SAFETY: frees what was made above (null handles are skipped) and releases the window DC.
    unsafe {
        if !bitmap.is_null() {
            DeleteObject(bitmap);
        }
        if !dc.is_null() {
            DeleteDC(dc);
        }
        ReleaseDC(hwnd, screen);
    }
    result
}

/// `PrintWindow` flags: the client area only, drawn in full (`PW_CLIENTONLY | PW_RENDERFULLCONTENT`).
const PW_CLIENTONLY_FULL: u32 = windows_sys::Win32::Storage::Xps::PW_CLIENTONLY | windows_sys::Win32::UI::WindowsAndMessaging::PW_RENDERFULLCONTENT;

/// Resizes a host window's client area (`window` from [`HostWindow::raw`]); main thread only.
pub fn resize(window: *mut c_void, w: f64, h: f64) {
    // SAFETY: `IsWindow` accepts any value.
    if !on_main_thread() || window.is_null() || unsafe { IsWindow(window) } == 0 {
        return;
    }
    // SAFETY: a live window of this thread; style values are read, not changed.
    let (style, ex) = unsafe { (GetWindowLongPtrW(window, GWL_STYLE) as u32, GetWindowLongPtrW(window, GWL_EXSTYLE) as u32) };
    let (ow, oh) = outer_size(style, ex, w, h);
    // SAFETY: as above; only the size changes.
    unsafe { SetWindowPos(window, std::ptr::null_mut(), 0, 0, ow, oh, SWP_NOMOVE | SWP_NOZORDER | SWP_NOACTIVATE) };
}

/// Dispatches up to 32 `WM_TIMER`s pending on this thread (main thread only). The cap keeps a timer
/// that re-arms on every dispatch from starving the frame; leftovers are served next tick.
fn pump_timers() {
    // SAFETY: `PeekMessageW`/`DispatchMessageW`/`PostQuitMessage` on this thread's own queue;
    // `msg` outlives them all.
    unsafe {
        let mut msg: MSG = std::mem::zeroed();
        for _ in 0..32 {
            if PeekMessageW(&mut msg, std::ptr::null_mut(), WM_TIMER, WM_TIMER, PM_REMOVE) == 0 {
                break;
            }
            if msg.message == WM_QUIT {
                // PeekMessageW returns WM_QUIT regardless of the filter — repost it with its
                // exit code so the app's own message loop still sees the quit, and stop here.
                PostQuitMessage(msg.wParam as i32);
                break;
            }
            DispatchMessageW(&msg);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use windows_sys::Win32::Graphics::Gdi::{GetUpdateRect, InvalidateRect};
    use windows_sys::Win32::UI::WindowsAndMessaging::{KillTimer, SetTimer};

    static FIRED: AtomicUsize = AtomicUsize::new(0);

    unsafe extern "system" fn on_timer(hwnd: HWND, _msg: u32, _id: usize, _time: u32) {
        FIRED.fetch_add(1, Ordering::Relaxed);
        // SAFETY: a live window of this thread.
        unsafe { InvalidateRect(hwnd, std::ptr::null(), 1) };
    }

    /// #1447: while the transport plays eframe always has a repaint pending, and Win32 only
    /// synthesizes `WM_TIMER`/`WM_PAINT` when the queue runs dry — an editor that animates from a
    /// timer freezes until Pause. `service` must dispatch the timer and its paint without a
    /// message loop ever waiting.
    #[test]
    fn an_editors_timer_and_paint_run_while_the_thread_never_waits_for_messages() {
        // windows are created and served on the app's UI thread — named "main" here.
        std::thread::Builder::new()
            .name("main".into())
            .spawn(|| {
                let window = HostWindow::new("timer test", 120.0, 80.0).expect("host window");
                let h = window.raw() as HWND;
                FIRED.store(0, Ordering::Relaxed);
                // SAFETY: live window of this thread; proc outlives the timer (killed below).
                unsafe { SetTimer(h, 1, 10, Some(on_timer)) };
                std::thread::sleep(std::time::Duration::from_millis(100));
                assert_eq!(FIRED.load(Ordering::Relaxed), 0, "the timer fired without anyone pumping");
                window.service();
                assert!(FIRED.load(Ordering::Relaxed) > 0, "service() did not dispatch WM_TIMER");
                // SAFETY: `GetUpdateRect` accepts any window; false means the paint was flushed.
                assert_eq!(unsafe { GetUpdateRect(h, std::ptr::null_mut(), 0) }, 0, "the timer's paint is still pending");
                unsafe { KillTimer(h, 1) };
                window.close();
            })
            .expect("spawn")
            .join()
            .expect("join");
    }

    /// `PeekMessageW` returns `WM_QUIT` regardless of the filter range, so the pump can swallow
    /// the quit the app's own loop is waiting for. It must repost it — with its exit code — and
    /// stop, leaving the signal for the owning loop.
    #[test]
    fn the_pump_leaves_a_quit_and_its_exit_code_for_the_owning_loop() {
        std::thread::Builder::new()
            .name("main".into())
            .spawn(|| {
                // SAFETY: this thread owns the queue it posts to and peeks.
                unsafe { PostQuitMessage(7) };
                pump_timers();
                // SAFETY: `MSG` is a plain Win32 data struct made of integer and pointer fields,
                // so an all-zero value is valid initialized storage.
                let mut msg: MSG = unsafe { std::mem::zeroed() };
                // SAFETY: `msg` is live owned storage, so `&mut msg` remains valid and writable
                // for the duration of the call.
                assert_ne!(unsafe { PeekMessageW(&mut msg, std::ptr::null_mut(), 0, 0, PM_REMOVE) }, 0, "the pump swallowed the quit");
                assert_eq!((msg.message, msg.wParam), (WM_QUIT, 7), "the quit signal or its exit code changed");
            })
            .expect("spawn")
            .join()
            .expect("join");
    }

    /// A thumbnail is the editor's own pixels: a child window painted one colour inside the host
    /// window (as a plugin's GUI is) comes back in that colour, right side up, opaque.
    #[test]
    fn capture_reads_the_plugins_child_window_pixels() {
        use windows_sys::Win32::Graphics::Gdi::CreateSolidBrush;
        use windows_sys::Win32::UI::WindowsAndMessaging::{WS_CHILD, WS_VISIBLE};
        std::thread::Builder::new()
            .name("main".into())
            .spawn(|| {
                let window = HostWindow::new("capture test", 160.0, 100.0).expect("host window");
                window.raise();
                let class = wide("SoundCraftClapCaptureTest");
                // SAFETY: a solid brush owned by the class for the rest of the process.
                let brush = unsafe { CreateSolidBrush(0x0028_28C8) };
                let wc = WNDCLASSEXW {
                    cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
                    style: 0,
                    lpfnWndProc: Some(DefWindowProcW),
                    cbClsExtra: 0,
                    cbWndExtra: 0,
                    // SAFETY: null asks for this process's module handle.
                    hInstance: unsafe { GetModuleHandleW(std::ptr::null()) },
                    hIcon: std::ptr::null_mut(),
                    hCursor: std::ptr::null_mut(),
                    hbrBackground: brush,
                    lpszMenuName: std::ptr::null(),
                    lpszClassName: class.as_ptr(),
                    hIconSm: std::ptr::null_mut(),
                };
                // SAFETY: a filled-in class whose strings outlive the call.
                unsafe { RegisterClassExW(&wc) };
                // SAFETY: the registered class, a child of our live host window.
                let child = unsafe {
                    CreateWindowExW(
                        0,
                        class.as_ptr(),
                        std::ptr::null(),
                        WS_CHILD | WS_VISIBLE,
                        0,
                        0,
                        160,
                        40,
                        window.parent(),
                        std::ptr::null_mut(),
                        GetModuleHandleW(std::ptr::null()),
                        std::ptr::null(),
                    )
                };
                assert!(!child.is_null(), "child window");
                // The compositor shows a new window's first paint a moment later (a real editor has
                // been open for a while when it is captured): try for up to two seconds.
                let red = |px: &[u8], w: u32, _h: u32| {
                    let i = (20 * w as usize + (w / 2) as usize) * 4;
                    px[i] > 150 && px[i + 1] < 90
                };
                let mut shot = window.capture().expect("capture");
                for _ in 0..40 {
                    if red(&shot.2, shot.0, shot.1) {
                        break;
                    }
                    window.service();
                    std::thread::sleep(std::time::Duration::from_millis(50));
                    shot = window.capture().expect("capture");
                }
                let (w, h, px) = shot;
                assert!(w >= 100 && h >= 60, "{w}x{h}");
                assert_eq!(px.len(), w as usize * h as usize * 4);
                let at = |x: u32, y: u32| {
                    let i = (y as usize * w as usize + x as usize) * 4;
                    [px[i], px[i + 1], px[i + 2], px[i + 3]]
                };
                // The plugin's child fills the top 40 rows only: red there, not below, so an image upside down fails.
                for (x, y) in [(w / 2, 20), (2, 2), (w - 3, 37)] {
                    let [r, g, b, a] = at(x, y);
                    assert!(r > 150 && g < 90 && b < 90 && a == 255, "pixel at {x},{y} is {r},{g},{b},{a}");
                }
                for (x, y) in [(w / 2, h - 3), (2, h - 3)] {
                    let [r, g, b, a] = at(x, y);
                    assert!(!(r > 150 && g < 90 && b < 90) && a == 255, "below the child, pixel at {x},{y} is {r},{g},{b},{a}");
                }
                window.close();
            })
            .expect("spawn")
            .join()
            .expect("join");
    }

    /// An editor window larger than the capture limit is refused before its pixels are allocated.
    #[test]
    fn a_window_too_large_to_capture_is_refused() {
        std::thread::Builder::new()
            .name("main".into())
            .spawn(|| {
                let window = HostWindow::new("capture limit test", 200.0, 100.0).expect("host window");
                // A child window keeps the size it is given (a top-level one is kept to the screen), as a plugin's
                // editor inside the host window does.
                let class = wide("STATIC");
                // SAFETY: a system class, as a child of our live host window.
                let big = unsafe {
                    CreateWindowExW(
                        0,
                        class.as_ptr(),
                        std::ptr::null(),
                        windows_sys::Win32::UI::WindowsAndMessaging::WS_CHILD,
                        0,
                        0,
                        9000,
                        2000,
                        window.parent(),
                        std::ptr::null_mut(),
                        GetModuleHandleW(std::ptr::null()),
                        std::ptr::null(),
                    )
                };
                assert!(!big.is_null(), "child window");
                let mut r = RECT { left: 0, top: 0, right: 0, bottom: 0 };
                // SAFETY: our live child window and a RECT to write into.
                unsafe { windows_sys::Win32::UI::WindowsAndMessaging::GetClientRect(big, &mut r) };
                let (w, h) = (r.right - r.left, r.bottom - r.top);
                assert!(i64::from(w) * i64::from(h) > 16 * 1024 * 1024, "the window is larger than the limit: {w}x{h}");
                let err = capture_window(big).expect_err("refused");
                assert!(err.contains("too large"), "{err}");
                window.close();
            })
            .expect("spawn")
            .join()
            .expect("join");
    }
}
