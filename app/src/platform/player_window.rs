use std::{cell::Cell, mem::size_of, ptr::null_mut};

use dioxus::desktop::tao::{platform::windows::WindowExtWindows, window::Window};
use windows_sys::Win32::{
    Foundation::{HWND, LPARAM, LRESULT, RECT, WPARAM},
    Graphics::Gdi::{GetMonitorInfoW, MonitorFromRect, MONITORINFO, MONITOR_DEFAULTTONEAREST},
    UI::{
        Shell::{DefSubclassProc, RemoveWindowSubclass, SetWindowSubclass},
        WindowsAndMessaging::{
            GetClientRect, GetWindowPlacement, GetWindowRect, IsIconic, PostMessageW, SetWindowPlacement, SetWindowPos,
            MINMAXINFO, SC_MAXIMIZE, SIZE_MINIMIZED, SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE, SWP_NOZORDER,
            WINDOWPLACEMENT, WINDOWPOS, WMSZ_BOTTOM, WMSZ_BOTTOMLEFT, WMSZ_LEFT, WMSZ_RIGHT, WMSZ_TOP, WMSZ_TOPLEFT,
            WMSZ_TOPRIGHT, WM_APP, WM_GETMINMAXINFO, WM_NCDESTROY, WM_SIZE, WM_SIZING, WM_SYSCOMMAND,
            WM_WINDOWPOSCHANGING,
        },
    },
};

const REFIT_WINDOW: u32 = WM_APP + 0x403;

#[derive(Clone, Copy)]
struct PlaybackWindow {
    hwnd: HWND,
    catalog: WINDOWPLACEMENT,
    aspect: Option<f64>,
    fullscreen: bool,
}

thread_local! {
    static PLAYBACK: Cell<Option<PlaybackWindow>> = const { Cell::new(None) };
}

pub fn active() -> bool {
    PLAYBACK.get().is_some()
}

pub fn enter(win: &Window) {
    let hwnd = win.hwnd() as HWND;
    let mut catalog = WINDOWPLACEMENT {
        length: size_of::<WINDOWPLACEMENT>() as u32,
        ..Default::default()
    };
    // This runs on the window's own event-loop thread, as required by SetWindowSubclass.
    unsafe {
        if GetWindowPlacement(hwnd, &mut catalog) == 0 || SetWindowSubclass(hwnd, Some(resize), 0, 0) == 0 {
            return;
        }
    }
    if win.is_maximized() {
        win.set_maximized(false);
    }
    PLAYBACK.set(Some(PlaybackWindow {
        hwnd,
        catalog,
        aspect: None,
        fullscreen: false,
    }));
    win.set_maximizable(false);
}

pub fn leave(win: &Window) {
    if let Some(state) = PLAYBACK.take() {
        unsafe { RemoveWindowSubclass(state.hwnd, Some(resize), 0) };
        win.set_maximizable(true);
        unsafe { SetWindowPlacement(state.hwnd, &state.catalog) };
    }
}

pub fn suspend_for_fullscreen() {
    if let Some(mut state) = PLAYBACK.get() {
        state.fullscreen = true;
        PLAYBACK.set(Some(state));
    }
}

pub fn finish_fullscreen_change(fullscreen: bool) {
    if let Some(mut state) = PLAYBACK.get() {
        state.fullscreen = fullscreen;
        PLAYBACK.set(Some(state));
        fit_window(state, false);
    }
}

pub fn set_aspect(aspect: f64) {
    if let Some(mut state) = PLAYBACK.get() {
        if aspect.is_finite() && aspect > 0.0 && state.aspect != Some(aspect) {
            state.aspect = Some(aspect);
            PLAYBACK.set(Some(state));
            fit_window(state, true);
        }
    }
}

fn dimensions(rect: RECT) -> (i32, i32) {
    (rect.right - rect.left, rect.bottom - rect.top)
}

fn frame_size(hwnd: HWND) -> (i32, i32) {
    let mut outer = RECT::default();
    let mut client = RECT::default();
    unsafe {
        if GetWindowRect(hwnd, &mut outer) == 0 || GetClientRect(hwnd, &mut client) == 0 {
            return (0, 0);
        }
    }
    let (w, h) = dimensions(outer);
    let (cw, ch) = dimensions(client);
    ((w - cw).max(0), (h - ch).max(0))
}

fn work_area(rect: &RECT) -> Option<RECT> {
    let mut info = MONITORINFO {
        cbSize: size_of::<MONITORINFO>() as u32,
        ..Default::default()
    };
    let monitor = unsafe { MonitorFromRect(rect, MONITOR_DEFAULTTONEAREST) };
    (unsafe { GetMonitorInfoW(monitor, &mut info) } != 0).then_some(info.rcWork)
}

fn fit(width: i32, height: i32, aspect: f64) -> (i32, i32) {
    let w = f64::from(width.max(1));
    let h = f64::from(height.max(1));
    // Preserve whichever dimension already gives the correct ratio at pixel precision.
    if (w / aspect).round() == h || (h * aspect).round() == w {
        return (w as i32, h as i32);
    }
    (
        w.min(h * aspect).round().max(1.0) as i32,
        h.min(w / aspect).round().max(1.0) as i32,
    )
}

fn fit_window(state: PlaybackWindow, preserve_extent: bool) {
    let Some(aspect) = state.aspect.filter(|_| !state.fullscreen) else {
        return;
    };
    let mut rect = RECT::default();
    unsafe {
        if IsIconic(state.hwnd) != 0 || GetWindowRect(state.hwnd, &mut rect) == 0 {
            return;
        }
    }
    let (width, height) = dimensions(rect);
    let area = work_area(&rect).unwrap_or(rect);
    let (max_w, max_h) = dimensions(area);
    let (frame_w, frame_h) = frame_size(state.hwnd);
    let (width_limit, height_limit) = if preserve_extent {
        let extent = (width - frame_w).max(height - frame_h);
        if aspect >= 1.0 {
            (extent + frame_w, max_h)
        } else {
            (max_w, extent + frame_h)
        }
    } else {
        (width, height)
    };
    let (w, h) = fit(
        width_limit.min(max_w) - frame_w,
        height_limit.min(max_h) - frame_h,
        aspect,
    );
    let (w, h) = (w + frame_w, h + frame_h);
    let x = (rect.left + (width - w) / 2).clamp(area.left, (area.right - w).max(area.left));
    let y = (rect.top + (height - h) / 2).clamp(area.top, (area.bottom - h).max(area.top));
    if (x, y, w, h) != (rect.left, rect.top, width, height) {
        unsafe { SetWindowPos(state.hwnd, null_mut(), x, y, w, h, SWP_NOZORDER | SWP_NOACTIVATE) };
    }
}

fn drag_rect(rect: &mut RECT, edge: u32, frame: (i32, i32), aspect: f64) {
    let (frame_w, frame_h) = frame;
    let (width, height) = dimensions(*rect);
    let (w, h) = ((width - frame_w).max(1), (height - frame_h).max(1));
    let (mut w, mut h) = match edge {
        WMSZ_LEFT | WMSZ_RIGHT => (w, (f64::from(w) / aspect).round() as i32),
        WMSZ_TOP | WMSZ_BOTTOM => ((f64::from(h) * aspect).round() as i32, h),
        _ => fit(w, h, aspect),
    };
    if let Some(area) = work_area(rect) {
        let (max_w, max_h) = dimensions(area);
        (w, h) = fit(w.min(max_w - frame_w), h.min(max_h - frame_h), aspect);
    }
    let (w, h) = (w.max(1) + frame_w, h.max(1) + frame_h);
    match edge {
        WMSZ_LEFT | WMSZ_TOPLEFT | WMSZ_BOTTOMLEFT => rect.left = rect.right - w,
        WMSZ_TOP | WMSZ_BOTTOM => {
            rect.left += (width - w) / 2;
            rect.right = rect.left + w;
        }
        _ => rect.right = rect.left + w,
    }
    match edge {
        WMSZ_TOP | WMSZ_TOPLEFT | WMSZ_TOPRIGHT => rect.top = rect.bottom - h,
        WMSZ_LEFT | WMSZ_RIGHT => {
            rect.top += (height - h) / 2;
            rect.bottom = rect.top + h;
        }
        _ => rect.bottom = rect.top + h,
    }
}

// Windows provides the message-specific pointers for the duration of this callback.
unsafe extern "system" fn resize(
    hwnd: HWND,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
    _: usize,
    _: usize,
) -> LRESULT {
    if message == WM_NCDESTROY {
        PLAYBACK.take();
        unsafe { RemoveWindowSubclass(hwnd, Some(resize), 0) };
    }
    if let Some(state) = PLAYBACK.get().filter(|state| state.hwnd == hwnd && !state.fullscreen) {
        if message == WM_SYSCOMMAND && wparam & 0xfff0 == SC_MAXIMIZE as usize {
            return 0;
        }
        if let Some(aspect) = state.aspect {
            match message {
                WM_GETMINMAXINFO => {
                    let result = unsafe { DefSubclassProc(hwnd, message, wparam, lparam) };
                    let limits = unsafe { &mut *(lparam as *mut MINMAXINFO) };
                    let (fw, fh) = frame_size(hwnd);
                    let (w, h) = fit(240, 160, aspect);
                    limits.ptMinTrackSize.x = w + fw;
                    limits.ptMinTrackSize.y = h + fh;
                    return result;
                }
                WM_SIZING => {
                    let rect = unsafe { &mut *(lparam as *mut RECT) };
                    drag_rect(rect, wparam as u32, frame_size(hwnd), aspect);
                    return 1;
                }
                WM_SIZE if wparam != SIZE_MINIMIZED as usize => {
                    // Some system placements bypass WM_WINDOWPOSCHANGING. Correct them
                    // after Windows finishes the move, including restoration from minimized.
                    let w = (lparam & 0xffff) as i32;
                    let h = ((lparam >> 16) & 0xffff) as i32;
                    if w > 0 && h > 0 && fit(w, h, aspect) != (w, h) {
                        unsafe { PostMessageW(hwnd, REFIT_WINDOW, 0, 0) };
                    }
                }
                REFIT_WINDOW => {
                    fit_window(state, false);
                    return 0;
                }
                WM_WINDOWPOSCHANGING if unsafe { IsIconic(hwnd) } == 0 => {
                    let result = unsafe { DefSubclassProc(hwnd, message, wparam, lparam) };
                    let pos = unsafe { &mut *(lparam as *mut WINDOWPOS) };
                    if pos.flags & SWP_NOSIZE == 0 {
                        let (fw, fh) = frame_size(hwnd);
                        let (w, h) = fit(pos.cx - fw, pos.cy - fh, aspect);
                        if pos.flags & SWP_NOMOVE == 0 {
                            pos.x += (pos.cx - w - fw) / 2;
                            pos.y += (pos.cy - h - fh) / 2;
                        }
                        pos.cx = w + fw;
                        pos.cy = h + fh;
                    }
                    return result;
                }
                _ => {}
            }
        }
    }
    unsafe { DefSubclassProc(hwnd, message, wparam, lparam) }
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        CreateWindowExW, DestroyWindow, DispatchMessageW, IsZoomed, PeekMessageW, SendMessageW, MSG, PM_REMOVE,
        SWP_NOSENDCHANGING, WMSZ_BOTTOMRIGHT, WS_OVERLAPPEDWINDOW,
    };

    struct TestWindow(HWND);

    impl Drop for TestWindow {
        fn drop(&mut self) {
            unsafe { DestroyWindow(self.0) };
        }
    }

    fn client_size(hwnd: HWND) -> (i32, i32) {
        let mut rect = RECT::default();
        assert_ne!(unsafe { GetClientRect(hwnd, &mut rect) }, 0);
        dimensions(rect)
    }

    #[test]
    fn windows_enforces_video_aspect_during_drag_and_placement() {
        let class: Vec<u16> = "STATIC\0".encode_utf16().collect();
        let window = TestWindow(unsafe {
            CreateWindowExW(
                0,
                class.as_ptr(),
                std::ptr::null(),
                WS_OVERLAPPEDWINDOW,
                0,
                0,
                800,
                600,
                null_mut(),
                null_mut(),
                null_mut(),
                std::ptr::null(),
            )
        });
        let hwnd = window.0;
        assert!(!hwnd.is_null());
        assert_ne!(unsafe { SetWindowSubclass(hwnd, Some(resize), 0, 0) }, 0);
        PLAYBACK.set(Some(PlaybackWindow {
            hwnd,
            catalog: WINDOWPLACEMENT::default(),
            aspect: None,
            fullscreen: false,
        }));

        let (fw, fh) = frame_size(hwnd);
        let assert_aspect = |(w, h): (i32, i32), aspect: f64| {
            let error = (f64::from(w) - f64::from(h) * aspect).abs();
            assert!(
                w > 0 && h > 0 && error <= 0.5 * aspect.max(1.0),
                "{w}×{h}, expected {aspect}"
            );
        };
        let landscape = 16.0 / 9.0;
        set_aspect(landscape);
        assert_aspect(client_size(hwnd), landscape);

        for edge in WMSZ_LEFT..=WMSZ_BOTTOMRIGHT {
            let mut rect = RECT {
                left: 0,
                top: 0,
                right: 680 + fw,
                bottom: 500 + fh,
            };
            unsafe { SendMessageW(hwnd, WM_SIZING, edge as usize, (&mut rect as *mut RECT) as LPARAM) };
            let (w, h) = dimensions(rect);
            assert_aspect((w - fw, h - fh), landscape);
        }

        let place = |flags| {
            assert_ne!(
                unsafe { SetWindowPos(hwnd, null_mut(), 0, 0, 450 + fw, 530 + fh, flags | SWP_NOZORDER) },
                0
            );
        };
        place(0);
        assert_aspect(client_size(hwnd), landscape);
        unsafe { SendMessageW(hwnd, WM_SYSCOMMAND, SC_MAXIMIZE as usize, 0) };
        assert_eq!(unsafe { IsZoomed(hwnd) }, 0);

        place(SWP_NOSENDCHANGING);
        let mut message = MSG::default();
        assert_ne!(
            unsafe { PeekMessageW(&mut message, hwnd, REFIT_WINDOW, REFIT_WINDOW, PM_REMOVE) },
            0
        );
        unsafe { DispatchMessageW(&message) };
        assert_aspect(client_size(hwnd), landscape);

        suspend_for_fullscreen();
        place(0);
        assert_eq!(client_size(hwnd), (450, 530));
        let portrait = 9.0 / 16.0;
        set_aspect(portrait);
        assert_eq!(client_size(hwnd), (450, 530));
        finish_fullscreen_change(false);
        assert_aspect(client_size(hwnd), portrait);
    }
}
