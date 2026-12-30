//! The `<video>` of the player.
//!
//! In a browser it is driven directly through the DOM. In the apps the UI lives in
//! a WebView behind an asynchronous bridge, so the state is mirrored here a few times
//! a second and commands are sent as small scripts. A native player (libmpv, ExoPlayer)
//! replaces this module and nothing else.

use kino_ui::VIDEO_ID;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PlayOutcome {
    Ok,
    NotAllowed,
    Aborted,
    Error,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum VideoErrorKind {
    Unknown,
    Aborted,
    Network,
    Decode,
    NotSupported,
}

impl VideoErrorKind {
    #[allow(dead_code)]
    pub fn from_media_code(code: u16) -> Self {
        match code {
            1 => Self::Aborted,
            2 => Self::Network,
            3 => Self::Decode,
            4 => Self::NotSupported,
            _ => Self::Unknown,
        }
    }
}

#[cfg(target_arch = "wasm32")]
mod imp {
    use super::{PlayOutcome, VideoErrorKind, VIDEO_ID};
    use wasm_bindgen::JsCast;

    pub struct Video(web_sys::HtmlVideoElement);

    pub fn video() -> Option<Video> {
        web_sys::window()?
            .document()?
            .get_element_by_id(VIDEO_ID)?
            .dyn_into()
            .ok()
            .map(Video)
    }

    impl Video {
        pub fn current_time(&self) -> f64 {
            self.0.current_time()
        }
        /// Length of the loaded source; not finite while unknown.
        pub fn duration(&self) -> f64 {
            self.0.duration()
        }
        pub fn paused(&self) -> bool {
            self.0.paused()
        }
        pub fn ended(&self) -> bool {
            self.0.ended()
        }
        pub fn ready_state(&self) -> u16 {
            self.0.ready_state()
        }
        pub fn error_kind(&self) -> VideoErrorKind {
            let code = js_sys::Reflect::get(&self.0, &"error".into())
                .ok()
                .filter(|v| !v.is_null() && !v.is_undefined())
                .and_then(|err| js_sys::Reflect::get(&err, &"code".into()).ok())
                .and_then(|c| c.as_f64())
                .unwrap_or(0.0) as u16;
            VideoErrorKind::from_media_code(code)
        }
        pub fn cache_details(&self) -> (Option<f32>, Option<i64>) {
            let cur = self.0.current_time();
            let ranges = self.0.buffered();
            let behind = (0..ranges.length()).find_map(|i| {
                let start = ranges.start(i).ok()?;
                (start <= cur && ranges.end(i).ok()? >= cur).then_some((cur - start) as f32)
            });
            (behind, None)
        }
        pub fn buffered_ahead(&self) -> Option<f64> {
            let cur = self.0.current_time();
            let ranges = self.0.buffered();
            for i in 0..ranges.length() {
                let Ok(start) = ranges.start(i) else { continue };
                let Ok(end) = ranges.end(i) else { continue };
                if start <= cur + 0.5 && end >= cur {
                    return Some((end - cur).max(0.0));
                }
            }
            Some(0.0)
        }
        pub fn buffered_contains(&self, t: f64) -> bool {
            if !t.is_finite() {
                return false;
            }
            let ranges = self.0.buffered();
            for i in 0..ranges.length() {
                let Ok(start) = ranges.start(i) else { continue };
                let Ok(end) = ranges.end(i) else { continue };
                if t >= start && t <= end - 0.05 {
                    return true;
                }
            }
            false
        }
        pub fn set_current_time(&self, t: f64) {
            self.0.set_current_time(t);
        }
        pub fn play_checked(&self, on_done: impl FnOnce(PlayOutcome) + 'static) {
            let rt = dioxus::core::Runtime::try_current();
            let scope = rt.as_ref().and_then(|r| r.try_current_scope_id());
            let done = std::rc::Rc::new(std::cell::RefCell::new(Some(
                Box::new(on_done) as Box<dyn FnOnce(PlayOutcome)>
            )));
            let dispatch = move |outcome: PlayOutcome| {
                let Some(cb) = done.borrow_mut().take() else {
                    return;
                };
                match (&rt, scope) {
                    (Some(rt), Some(id)) => rt.in_scope(id, || cb(outcome)),
                    (Some(rt), None) => {
                        let _guard = dioxus::core::RuntimeGuard::new(rt.clone());
                        cb(outcome);
                    }
                    (None, _) => cb(outcome),
                }
            };
            let Ok(promise) = self.0.play() else {
                dispatch(PlayOutcome::Error);
                return;
            };
            let dispatch = std::rc::Rc::new(dispatch);
            let dispatch_err = dispatch.clone();
            let on_ok = wasm_bindgen::closure::Closure::once(move |_: wasm_bindgen::JsValue| {
                dispatch(PlayOutcome::Ok);
            });
            let on_err = wasm_bindgen::closure::Closure::once(move |err: wasm_bindgen::JsValue| {
                let name = js_sys::Reflect::get(&err, &"name".into())
                    .ok()
                    .and_then(|v| v.as_string())
                    .unwrap_or_default();
                let outcome = match name.as_str() {
                    "NotAllowedError" => PlayOutcome::NotAllowed,
                    "AbortError" => PlayOutcome::Aborted,
                    _ => PlayOutcome::Error,
                };
                dispatch_err(outcome);
            });
            let _ = promise.then2(&on_ok, &on_err);
            on_ok.forget();
            on_err.forget();
        }
        pub fn pause(&self) {
            let _ = self.0.pause();
        }
        /// Playback speed (1.0 is normal).
        pub fn set_rate(&self, rate: f64) {
            let _ = js_sys::Reflect::set(&self.0, &"preservesPitch".into(), &true.into());
            let _ = js_sys::Reflect::set(&self.0, &"webkitPreservesPitch".into(), &true.into());
            let _ = js_sys::Reflect::set(&self.0, &"mozPreservesPitch".into(), &true.into());
            self.0.set_default_playback_rate(rate);
            self.0.set_playback_rate(rate);
        }
        pub fn set_volume(&self, vol: f64) {
            self.0.set_volume(vol.clamp(0.0, 1.0));
        }
        pub fn set_muted(&self, muted: bool) {
            self.0.set_muted(muted);
        }
    }

    pub fn supports_native() -> bool {
        false
    }
    #[allow(clippy::too_many_arguments)]
    pub fn native_open(
        _url: &str,
        _title: &str,
        _next: Option<&str>,
        _start_sec: f64,
        _rate: f64,
        _audio: Option<i32>,
        _subtitle: Option<i32>,
        _autoplay: bool,
        _scale_mode: u8,
    ) {
    }
    pub fn native_set_audio(_audio: Option<i32>) {}
    pub fn native_set_subtitle(_subtitle: Option<i32>) {}
    pub fn native_set_scale(_mode: u8) {}
    pub fn native_scale_mode() -> u8 {
        1
    }
    pub fn native_close() {}
    #[cfg(all(feature = "desktop", not(feature = "mobile")))]
    #[allow(dead_code)]
    pub fn set_desktop_main_hwnd(_hwnd: isize) {}
    #[cfg(all(feature = "desktop", not(feature = "mobile")))]
    #[allow(dead_code)]
    pub fn sync_desktop_host() {}
    #[allow(dead_code)]
    pub fn frame_stream_port() -> Option<u16> {
        None
    }

    /// Starts mirroring (nothing to do in a browser).
    pub fn use_bridge() {}

    /// Resets mirrored WebView snapshot (no-op in browser where DOM is read directly).
    pub fn reset_web_snapshot(_initial_time: f64) {}

    /// Native player polling loop (not used in browser).
    pub fn use_native_events(_on_video: dioxus::prelude::Callback<&'static str>) {}
}

#[cfg(not(target_arch = "wasm32"))]
mod imp {
    use std::sync::{
        atomic::{AtomicBool, AtomicU8, Ordering},
        Mutex,
    };

    use dioxus::{document::eval, prelude::*};

    use super::{PlayOutcome, VideoErrorKind, VIDEO_ID};

    #[cfg(any(target_os = "android", all(feature = "desktop", not(target_os = "android"))))]
    use std::{
        sync::atomic::AtomicU64,
        time::{Duration, Instant},
    };

    #[cfg(all(feature = "desktop", not(target_os = "android")))]
    use std::collections::VecDeque;

    #[derive(Clone, Copy)]
    struct Snapshot {
        time: f64,
        duration: f64,
        paused: bool,
        ended: bool,
        ready_state: u16,
        cache_bytes: Option<i64>,
        buffered_start: f64,
        buffered_end: f64,
        buffered_ahead: f64,
        error_code: u16,
    }

    static SNAPSHOT: Mutex<Snapshot> = Mutex::new(Snapshot {
        time: 0.0,
        duration: f64::NAN,
        paused: true,
        ended: false,
        ready_state: 0,
        cache_bytes: None,
        buffered_start: f64::NAN,
        buffered_end: f64::NAN,
        buffered_ahead: f64::NAN,
        error_code: 0,
    });

    static NATIVE_ACTIVE: AtomicBool = AtomicBool::new(false);
    static NATIVE_SCALE_MODE: AtomicU8 = AtomicU8::new(1);

    #[cfg(any(target_os = "android", all(feature = "desktop", not(target_os = "android"))))]
    static NATIVE_SEQ: AtomicU64 = AtomicU64::new(0);

    #[cfg(all(feature = "desktop", not(target_os = "android")))]
    struct DesktopMpv {
        session: Option<kino_mpv::Session>,
        events: VecDeque<&'static str>,
        seq: u64,
        paused: bool,
        buffering: bool,
        ready: bool,
        ignore_paused_until: Option<Instant>,
        last_volume: f64,
        last_muted: bool,
        last_rate: f64,
    }

    #[cfg(all(feature = "desktop", not(target_os = "android")))]
    static DESKTOP_MPV: Mutex<DesktopMpv> = Mutex::new(DesktopMpv {
        session: None,
        events: VecDeque::new(),
        seq: 0,
        paused: true,
        buffering: false,
        ready: false,
        ignore_paused_until: None,
        last_volume: 1.0,
        last_muted: false,
        last_rate: 1.0,
    });

    #[cfg(all(target_os = "windows", feature = "desktop", not(feature = "mobile")))]
    mod frame_server {
        use std::io::{Read, Write};
        use std::net::{Shutdown, TcpListener, TcpStream};
        use std::sync::{
            atomic::{AtomicI32, AtomicIsize, Ordering},
            Arc, Condvar, Mutex, OnceLock,
        };
        use std::time::Duration;

        #[repr(C)]
        struct Rect {
            left: i32,
            top: i32,
            right: i32,
            bottom: i32,
        }

        #[link(name = "user32")]
        extern "system" {
            fn GetClientRect(h_wnd: isize, lp_rect: *mut Rect) -> i32;
            fn IsWindow(h_wnd: isize) -> i32;
        }

        static MAIN_HWND: AtomicIsize = AtomicIsize::new(0);

        pub fn set_main_hwnd(hwnd: isize) {
            MAIN_HWND.store(hwnd, Ordering::Relaxed);
            sync_size();
        }

        pub fn sync_size() {
            let hwnd = MAIN_HWND.load(Ordering::Relaxed);
            if hwnd == 0 {
                return;
            }
            // SAFETY: valid Win32 HWND checked by `IsWindow` and out-pointer lives on stack.
            let (cw, ch) = unsafe {
                if IsWindow(hwnd) == 0 {
                    return;
                }
                let mut rc = Rect {
                    left: 0,
                    top: 0,
                    right: 0,
                    bottom: 0,
                };
                if GetClientRect(hwnd, &mut rc) == 0 {
                    return;
                }
                ((rc.right - rc.left).max(64), (rc.bottom - rc.top).max(64))
            };
            let scale = (1280.0 / f64::from(cw)).min(720.0 / f64::from(ch)).min(1.0);
            let w = ((f64::from(cw) * scale).round() as i32).max(64) & !1;
            let h = ((f64::from(ch) * scale).round() as i32).max(64) & !1;
            let srv = server();
            srv.target_size.0.store(w, Ordering::Relaxed);
            srv.target_size.1.store(h, Ordering::Relaxed);
        }

        struct Frame {
            w: i32,
            h: i32,
            rgba: Vec<u8>,
        }

        struct FrameState {
            client: Option<TcpStream>,
            client_gen: u64,
            pending: Option<Frame>,
            last: Option<Frame>,
            resend_last: bool,
            spare: Vec<u8>,
        }

        struct FrameInner {
            state: Mutex<FrameState>,
            cv: Condvar,
        }

        pub struct FrameServer {
            pub port: u16,
            pub target_size: Arc<(AtomicI32, AtomicI32)>,
            inner: Arc<FrameInner>,
        }

        fn write_ws_frame(stream: &mut TcpStream, w: i32, h: i32, rgba: &[u8]) -> std::io::Result<()> {
            let payload_len = 8 + rgba.len();
            let mut hdr = [0u8; 10];
            let hdr_len = if payload_len <= 125 {
                hdr[0] = 0x82;
                hdr[1] = payload_len as u8;
                2
            } else if payload_len <= 65535 {
                hdr[0] = 0x82;
                hdr[1] = 126;
                hdr[2] = (payload_len >> 8) as u8;
                hdr[3] = payload_len as u8;
                4
            } else {
                hdr[0] = 0x82;
                hdr[1] = 127;
                hdr[2..10].copy_from_slice(&(payload_len as u64).to_be_bytes());
                10
            };
            let mut dims = [0u8; 8];
            dims[0..4].copy_from_slice(&(w as u32).to_le_bytes());
            dims[4..8].copy_from_slice(&(h as u32).to_le_bytes());
            stream.write_all(&hdr[..hdr_len])?;
            stream.write_all(&dims)?;
            stream.write_all(rgba)
        }

        impl FrameServer {
            fn start_with_listener(listener: TcpListener) -> Self {
                let port = listener.local_addr().map(|a| a.port()).unwrap_or(0);
                let inner = Arc::new(FrameInner {
                    state: Mutex::new(FrameState {
                        client: None,
                        client_gen: 0,
                        pending: None,
                        last: None,
                        resend_last: false,
                        spare: Vec::new(),
                    }),
                    cv: Condvar::new(),
                });
                let srv = FrameServer {
                    port,
                    target_size: Arc::new((AtomicI32::new(1280), AtomicI32::new(720))),
                    inner: inner.clone(),
                };
                let accept_inner = inner.clone();
                std::thread::Builder::new()
                    .name("kino-frame-ws".into())
                    .spawn(move || {
                        for conn in listener.incoming() {
                            let Ok(mut stream) = conn else { continue };
                            if handle_ws_handshake(&mut stream) {
                                let old = {
                                    let mut st = accept_inner.state.lock().unwrap_or_else(|e| e.into_inner());
                                    let old = st.client.replace(stream);
                                    st.client_gen = st.client_gen.wrapping_add(1);
                                    st.resend_last = st.last.is_some();
                                    accept_inner.cv.notify_one();
                                    old
                                };
                                if let Some(prev) = old {
                                    let _ = prev.shutdown(Shutdown::Both);
                                }
                            }
                        }
                    })
                    .ok();
                std::thread::Builder::new()
                    .name("kino-frame-writer".into())
                    .spawn(move || loop {
                        let (mut stream, client_gen, frame, from_last) = {
                            let mut st = inner.state.lock().unwrap_or_else(|e| e.into_inner());
                            loop {
                                if st.client.is_some() {
                                    let next = if let Some(pending) = st.pending.take() {
                                        st.resend_last = false;
                                        Some((pending, false))
                                    } else if st.resend_last {
                                        st.resend_last = false;
                                        st.last.take().map(|last| (last, true))
                                    } else {
                                        None
                                    };
                                    if let Some((frame, from_last)) = next {
                                        let cloned = st.client.as_ref().and_then(|s| s.try_clone().ok());
                                        match cloned {
                                            Some(cloned) => break (cloned, st.client_gen, frame, from_last),
                                            None => {
                                                st.client = None;
                                                st.resend_last = true;
                                                st.last = Some(frame);
                                            }
                                        }
                                    }
                                }
                                st = inner.cv.wait(st).unwrap_or_else(|e| e.into_inner());
                            }
                        };

                        let write_ok = write_ws_frame(&mut stream, frame.w, frame.h, &frame.rgba).is_ok();

                        let mut st = inner.state.lock().unwrap_or_else(|e| e.into_inner());
                        if !from_last {
                            if let Some(prev) = st.last.replace(frame) {
                                st.spare = prev.rgba;
                            }
                        } else if st.last.is_none() {
                            st.last = Some(frame);
                        } else {
                            st.spare = frame.rgba;
                        }
                        if !write_ok && st.client_gen == client_gen {
                            if let Some(dead) = st.client.take() {
                                let _ = dead.shutdown(Shutdown::Both);
                            }
                            st.resend_last = st.last.is_some();
                        }
                    })
                    .ok();
                srv
            }

            /// Queues the latest rendered frame without blocking the mpv render thread.
            /// If the writer is busy, the previously queued unsent frame is replaced.
            pub fn send_frame(&self, w: i32, h: i32, rgba: &[u8]) {
                let mut st = self.inner.state.lock().unwrap_or_else(|e| e.into_inner());
                let mut buf = st.pending.take().map(|f| f.rgba).unwrap_or_else(|| {
                    let mut spare = std::mem::take(&mut st.spare);
                    if spare.capacity() < rgba.len() {
                        spare = Vec::with_capacity(rgba.len());
                    }
                    spare
                });
                buf.clear();
                buf.extend_from_slice(rgba);
                st.pending = Some(Frame { w, h, rgba: buf });
                self.inner.cv.notify_one();
            }

            /// Drops any cached frame when playback closes or switches to a new file.
            pub fn reset_frames(&self) {
                let mut st = self.inner.state.lock().unwrap_or_else(|e| e.into_inner());
                if let Some(pending) = st.pending.take() {
                    st.spare = pending.rgba;
                }
                if let Some(last) = st.last.take() {
                    st.spare = last.rgba;
                }
                st.resend_last = false;
            }
        }

        fn sha1(input: &[u8]) -> [u8; 20] {
            let mut h: [u32; 5] = [0x67452301, 0xEFCDAB89, 0x98BADCFE, 0x10325476, 0xC3D2E1F0];
            let mut msg = input.to_vec();
            let bit_len = (input.len() as u64) * 8;
            msg.push(0x80);
            while (msg.len() % 64) != 56 {
                msg.push(0);
            }
            msg.extend_from_slice(&bit_len.to_be_bytes());
            for chunk in msg.as_chunks::<64>().0 {
                let mut w = [0u32; 80];
                for i in 0..16 {
                    w[i] = u32::from_be_bytes([chunk[i * 4], chunk[i * 4 + 1], chunk[i * 4 + 2], chunk[i * 4 + 3]]);
                }
                for i in 16..80 {
                    w[i] = (w[i - 3] ^ w[i - 8] ^ w[i - 14] ^ w[i - 16]).rotate_left(1);
                }
                let [mut a, mut b, mut c, mut d, mut e] = h;
                for (i, &wi) in w.iter().enumerate() {
                    let (f, k) = match i {
                        0..=19 => ((b & c) | ((!b) & d), 0x5A827999u32),
                        20..=39 => (b ^ c ^ d, 0x6ED9EBA1u32),
                        40..=59 => ((b & c) | (b & d) | (c & d), 0x8F1BBCDCu32),
                        _ => (b ^ c ^ d, 0xCA62C1D6u32),
                    };
                    let temp = a
                        .rotate_left(5)
                        .wrapping_add(f)
                        .wrapping_add(e)
                        .wrapping_add(k)
                        .wrapping_add(wi);
                    e = d;
                    d = c;
                    c = b.rotate_left(30);
                    b = a;
                    a = temp;
                }
                h[0] = h[0].wrapping_add(a);
                h[1] = h[1].wrapping_add(b);
                h[2] = h[2].wrapping_add(c);
                h[3] = h[3].wrapping_add(d);
                h[4] = h[4].wrapping_add(e);
            }
            let mut out = [0u8; 20];
            for (i, val) in h.iter().enumerate() {
                out[i * 4..i * 4 + 4].copy_from_slice(&val.to_be_bytes());
            }
            out
        }

        fn base64_encode(bytes: &[u8]) -> String {
            const TBL: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
            let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
            for chunk in bytes.chunks(3) {
                let b0 = chunk[0] as u32;
                let b1 = chunk.get(1).copied().unwrap_or(0) as u32;
                let b2 = chunk.get(2).copied().unwrap_or(0) as u32;
                let n = (b0 << 16) | (b1 << 8) | b2;
                out.push(TBL[((n >> 18) & 63) as usize] as char);
                out.push(TBL[((n >> 12) & 63) as usize] as char);
                out.push(if chunk.len() > 1 {
                    TBL[((n >> 6) & 63) as usize] as char
                } else {
                    '='
                });
                out.push(if chunk.len() > 2 {
                    TBL[(n & 63) as usize] as char
                } else {
                    '='
                });
            }
            out
        }

        fn handle_ws_handshake(stream: &mut TcpStream) -> bool {
            let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
            let mut buf = [0u8; 4096];
            let mut total = 0;
            loop {
                let Ok(n) = stream.read(&mut buf[total..]) else {
                    return false;
                };
                if n == 0 {
                    return false;
                }
                total += n;
                if buf[..total].windows(4).any(|w| w == b"\r\n\r\n") || total == buf.len() {
                    break;
                }
            }
            let req = String::from_utf8_lossy(&buf[..total]);
            let key = req.lines().find_map(|line| {
                let (name, val) = line.split_once(':')?;
                name.trim()
                    .eq_ignore_ascii_case("sec-websocket-key")
                    .then(|| val.trim().to_owned())
            });
            let Some(key) = key else {
                return false;
            };
            let accept = base64_encode(&sha1(format!("{key}258EAFA5-E914-47DA-95CA-C5AB0DC85B11").as_bytes()));
            let resp = format!(
                "HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Accept: {accept}\r\n\r\n"
            );
            let _ = stream.set_nodelay(true);
            let _ = stream.set_write_timeout(Some(Duration::from_secs(3)));
            stream.write_all(resp.as_bytes()).is_ok()
        }

        pub fn server() -> &'static FrameServer {
            static SERVER: OnceLock<FrameServer> = OnceLock::new();
            SERVER.get_or_init(|| {
                let listener = TcpListener::bind("127.0.0.1:0").expect("bind frame server");
                FrameServer::start_with_listener(listener)
            })
        }

        #[cfg(test)]
        mod tests {
            use super::*;

            fn connect_ws(port: u16) -> TcpStream {
                let mut stream = TcpStream::connect(("127.0.0.1", port)).expect("connect ws");
                stream
                    .set_read_timeout(Some(Duration::from_secs(2)))
                    .expect("set read timeout");
                stream
                    .write_all(
                        b"GET / HTTP/1.1\r\nHost: 127.0.0.1\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\nSec-WebSocket-Version: 13\r\n\r\n",
                    )
                    .expect("send handshake");
                let mut resp = [0u8; 256];
                let mut total = 0;
                while !resp[..total].windows(4).any(|w| w == b"\r\n\r\n") {
                    let n = stream.read(&mut resp[total..]).expect("read handshake");
                    assert!(n > 0);
                    total += n;
                }
                assert!(String::from_utf8_lossy(&resp[..total]).starts_with("HTTP/1.1 101"));
                stream
            }

            fn read_ws_frame(stream: &mut TcpStream) -> (u32, u32, Vec<u8>) {
                let mut hdr = [0u8; 2];
                stream.read_exact(&mut hdr).expect("read header");
                assert_eq!(hdr[0], 0x82);
                let len = match hdr[1] {
                    126 => {
                        let mut b = [0u8; 2];
                        stream.read_exact(&mut b).expect("read len16");
                        u16::from_be_bytes(b) as usize
                    }
                    127 => {
                        let mut b = [0u8; 8];
                        stream.read_exact(&mut b).expect("read len64");
                        u64::from_be_bytes(b) as usize
                    }
                    n => n as usize,
                };
                let mut payload = vec![0u8; len];
                stream.read_exact(&mut payload).expect("read payload");
                let w = u32::from_le_bytes(payload[0..4].try_into().expect("width"));
                let h = u32::from_le_bytes(payload[4..8].try_into().expect("height"));
                (w, h, payload[8..].to_vec())
            }

            #[test]
            fn coalesces_frames_and_resends_last_on_reconnect() {
                let listener = TcpListener::bind("127.0.0.1:0").expect("bind test listener");
                let srv = FrameServer::start_with_listener(listener);

                // Before any client connects, only the newest frame is retained.
                srv.send_frame(2, 1, &[1, 1, 1, 255, 1, 1, 1, 255]);
                srv.send_frame(2, 1, &[2, 2, 2, 255, 2, 2, 2, 255]);
                let mut c1 = connect_ws(srv.port);
                let (w, h, px) = read_ws_frame(&mut c1);
                assert_eq!((w, h, px.as_slice()), (2, 1, &[2, 2, 2, 255, 2, 2, 2, 255][..]));
                drop(c1);

                // Reconnecting while paused immediately receives the last delivered frame.
                let mut c2 = connect_ws(srv.port);
                let (w, h, px) = read_ws_frame(&mut c2);
                assert_eq!((w, h, px.as_slice()), (2, 1, &[2, 2, 2, 255, 2, 2, 2, 255][..]));
                drop(c2);

                // Clearing frames prevents stale frames from leaking into the next session.
                srv.reset_frames();
                let mut c3 = connect_ws(srv.port);
                c3.set_read_timeout(Some(Duration::from_millis(120)))
                    .expect("set timeout");
                let mut probe = [0u8; 1];
                assert!(c3.read(&mut probe).is_err());
            }
        }
    }

    #[cfg(all(feature = "desktop", not(feature = "mobile")))]
    pub fn set_desktop_main_hwnd(hwnd: isize) {
        #[cfg(target_os = "windows")]
        frame_server::set_main_hwnd(hwnd);
        #[cfg(not(target_os = "windows"))]
        let _ = hwnd;
    }

    #[cfg(all(feature = "desktop", not(feature = "mobile")))]
    pub fn sync_desktop_host() {
        #[cfg(target_os = "windows")]
        frame_server::sync_size();
    }

    pub fn frame_stream_port() -> Option<u16> {
        #[cfg(all(target_os = "windows", feature = "desktop", not(feature = "mobile")))]
        {
            Some(frame_server::server().port)
        }
        #[cfg(not(all(target_os = "windows", feature = "desktop", not(feature = "mobile"))))]
        {
            None
        }
    }

    #[cfg(target_os = "android")]
    #[derive(Clone, Copy, Default)]
    struct PollState {
        seq: u64,
        seek_seq: u64,
        metadata_sent: bool,
        ready_sent: bool,
        played_sent: bool,
        waiting: bool,
        paused: bool,
        ended_sent: bool,
        error_sent: bool,
        last_scale_mode: u8,
        last_time_sec: f64,
        ignore_paused_until: Option<Instant>,
        ignore_seek_until: Option<Instant>,
    }

    #[cfg(target_os = "android")]
    static POLL_STATE: Mutex<PollState> = Mutex::new(PollState {
        seq: 0,
        seek_seq: 0,
        metadata_sent: false,
        ready_sent: false,
        played_sent: false,
        waiting: false,
        paused: true,
        ended_sent: false,
        error_sent: false,
        last_scale_mode: 0,
        last_time_sec: -1.0,
        ignore_paused_until: None,
        ignore_seek_until: None,
    });

    pub struct Video;

    pub fn video() -> Option<Video> {
        Some(Video)
    }

    pub fn supports_native() -> bool {
        #[cfg(target_os = "android")]
        {
            true
        }
        #[cfg(all(feature = "desktop", not(target_os = "android")))]
        {
            kino_mpv::is_available()
        }
        #[cfg(not(any(target_os = "android", feature = "desktop")))]
        {
            false
        }
    }

    pub fn is_native_active() -> bool {
        NATIVE_ACTIVE.load(Ordering::Relaxed)
    }

    #[cfg(target_os = "android")]
    #[allow(clippy::too_many_arguments)]
    pub fn native_open(
        url: &str,
        _title: &str,
        _next: Option<&str>,
        start_sec: f64,
        rate: f64,
        audio: Option<i32>,
        subtitle: Option<i32>,
        autoplay: bool,
        scale_mode: u8,
    ) {
        let start = start_sec.max(0.0);
        *SNAPSHOT.lock().expect("video snapshot") = Snapshot {
            time: start,
            duration: f64::NAN,
            paused: !autoplay,
            ended: false,
            ready_state: 0,
            cache_bytes: None,
            buffered_start: f64::NAN,
            buffered_end: f64::NAN,
            buffered_ahead: f64::NAN,
            error_code: 0,
        };
        NATIVE_SCALE_MODE.store(if scale_mode == 2 { 2 } else { 1 }, Ordering::Relaxed);
        let seq = super::super::android::native_open(url, start, rate as f32, audio, subtitle, autoplay, scale_mode);
        NATIVE_SEQ.store(seq, Ordering::Relaxed);
        *POLL_STATE.lock().expect("poll state") = PollState {
            seq,
            paused: !autoplay,
            last_time_sec: -1.0,
            ..PollState::default()
        };
        NATIVE_ACTIVE.store(true, Ordering::Relaxed);
    }

    #[cfg(all(feature = "desktop", not(target_os = "android")))]
    #[allow(clippy::too_many_arguments)]
    pub fn native_open(
        url: &str,
        title: &str,
        next: Option<&str>,
        start_sec: f64,
        rate: f64,
        audio: Option<i32>,
        subtitle: Option<i32>,
        autoplay: bool,
        scale_mode: u8,
    ) {
        let start = start_sec.max(0.0);
        let eff_scale = if scale_mode == 2 { 2 } else { 1 };
        *SNAPSHOT.lock().expect("video snapshot") = Snapshot {
            time: start,
            duration: f64::NAN,
            paused: !autoplay,
            ended: false,
            ready_state: 0,
            cache_bytes: None,
            buffered_start: f64::NAN,
            buffered_end: f64::NAN,
            buffered_ahead: f64::NAN,
            error_code: 0,
        };
        NATIVE_SCALE_MODE.store(eff_scale, Ordering::Relaxed);
        let seq = NATIVE_SEQ.fetch_add(1, Ordering::Relaxed) + 1;
        let full_url = if url.starts_with('/') {
            super::super::abs(url)
        } else {
            url.to_owned()
        };

        let (opts, existing, prev_seq) = {
            let mut m = DESKTOP_MPV.lock().expect("desktop mpv");
            let prev_seq = m.seq;
            m.seq = seq;
            m.events.clear();
            m.paused = !autoplay;
            m.buffering = false;
            m.ready = false;
            m.ignore_paused_until = Some(Instant::now() + Duration::from_millis(600));
            m.last_rate = rate;
            let opts = kino_mpv::PlayOptions {
                url: full_url,
                title: title.to_owned(),
                start,
                audio: audio.and_then(|i| usize::try_from(i).ok()),
                subtitle: subtitle.and_then(|i| usize::try_from(i).ok()),
                next: next.map(str::to_owned),
                autoplay,
                rate,
                volume: m.last_volume,
                muted: m.last_muted,
                scale_mode: eff_scale,
                wid: None,
            };
            let existing = m.session.take();
            (opts, existing, prev_seq)
        };

        NATIVE_ACTIVE.store(true, Ordering::Relaxed);
        #[cfg(all(target_os = "windows", not(feature = "mobile")))]
        frame_server::server().reset_frames();

        if let Some(sess) = existing {
            if let Err(err) = sess.load(opts) {
                eprintln!("mpv load failed: {err}");
                NATIVE_ACTIVE.store(false, Ordering::Relaxed);
                let mut m = DESKTOP_MPV.lock().expect("desktop mpv");
                m.events.push_back("error");
            } else {
                let stale = {
                    let mut m = DESKTOP_MPV.lock().expect("desktop mpv");
                    if m.seq == seq {
                        // Reuse the existing session's event callback, which captured `prev_seq`.
                        m.seq = prev_seq;
                        m.session = Some(sess);
                        None
                    } else {
                        Some(sess)
                    }
                };
                if let Some(old) = stale {
                    old.close();
                    std::thread::spawn(move || drop(old));
                }
            }
            return;
        }

        let on_event = move |ev| {
            let mut stale_session = None;
            {
                let mut m = DESKTOP_MPV.lock().expect("desktop mpv");
                if m.seq != seq {
                    return;
                }
                match ev {
                    kino_mpv::PlayerEvent::Loaded { duration, .. } => {
                        m.ready = true;
                        m.buffering = false;
                        let mut snap = SNAPSHOT.lock().expect("video snapshot");
                        snap.duration = duration.unwrap_or(f64::NAN);
                        snap.ready_state = 4;
                        m.events.push_back("metadata");
                        m.events.push_back("canplay");
                        if !m.paused {
                            m.events.push_back("playing");
                        }
                    }
                    kino_mpv::PlayerEvent::Cache { ahead, start, bytes } => {
                        let mut snap = SNAPSHOT.lock().expect("video snapshot");
                        snap.buffered_start = start.unwrap_or(f64::NAN);
                        snap.buffered_ahead = ahead.unwrap_or(f64::NAN);
                        snap.buffered_end = snap.time + snap.buffered_ahead;
                        snap.cache_bytes = bytes;
                    }
                    kino_mpv::PlayerEvent::Position { position, duration } => {
                        let mut snap = SNAPSHOT.lock().expect("video snapshot");
                        snap.time = position;
                        if let Some(d) = duration {
                            snap.duration = d;
                        }
                        if m.ready {
                            m.events.push_back("time");
                        }
                    }
                    kino_mpv::PlayerEvent::Paused(p) => {
                        let guarded = m.ignore_paused_until.is_some_and(|u| Instant::now() < u);
                        if guarded {
                            if p == m.paused {
                                m.ignore_paused_until = None;
                            }
                            return;
                        }
                        m.ignore_paused_until = None;
                        if p != m.paused {
                            m.paused = p;
                            SNAPSHOT.lock().expect("video snapshot").paused = p;
                            m.events.push_back(if p { "pause" } else { "play" });
                        }
                    }
                    kino_mpv::PlayerEvent::Buffering(b) => {
                        if b != m.buffering {
                            m.buffering = b;
                            SNAPSHOT.lock().expect("video snapshot").ready_state = if b { 1 } else { 4 };
                            let ev = if b {
                                "waiting"
                            } else if !m.paused {
                                "playing"
                            } else {
                                "canplay"
                            };
                            m.events.push_back(ev);
                        }
                    }
                    kino_mpv::PlayerEvent::Seeked => {
                        m.events.push_back("seeked");
                    }
                    kino_mpv::PlayerEvent::NextRequested => {
                        m.events.push_back("next");
                    }
                    kino_mpv::PlayerEvent::Ended => {
                        SNAPSHOT.lock().expect("video snapshot").paused = true;
                        m.paused = true;
                        m.events.push_back("ended");
                    }
                    kino_mpv::PlayerEvent::Closed { .. } => {
                        stale_session = m.session.take();
                        NATIVE_ACTIVE.store(false, Ordering::Relaxed);
                        m.events.push_back("closed");
                    }
                    kino_mpv::PlayerEvent::Error(err) => {
                        eprintln!("mpv playback error: {err}");
                        NATIVE_ACTIVE.store(false, Ordering::Relaxed);
                        m.events.push_back("error");
                    }
                    kino_mpv::PlayerEvent::Tracks { .. } => {}
                }
            }
            drop(stale_session);
        };

        #[cfg(all(target_os = "windows", not(feature = "mobile")))]
        let start_res = {
            let srv = frame_server::server();
            frame_server::sync_size();
            kino_mpv::Session::start_rendered(
                opts,
                srv.target_size.clone(),
                move |w, h, rgba| srv.send_frame(w, h, rgba),
                on_event,
            )
        };
        #[cfg(not(all(target_os = "windows", not(feature = "mobile"))))]
        let start_res = kino_mpv::Session::start(opts, false, on_event);

        match start_res {
            Ok(sess) => {
                let outdated = {
                    let mut m = DESKTOP_MPV.lock().expect("desktop mpv");
                    if m.seq == seq {
                        m.session = Some(sess);
                        None
                    } else {
                        Some(sess)
                    }
                };
                if let Some(old) = outdated {
                    old.close();
                    std::thread::spawn(move || drop(old));
                }
            }
            Err(err) => {
                eprintln!("mpv start failed: {err}");
                NATIVE_ACTIVE.store(false, Ordering::Relaxed);
                DESKTOP_MPV.lock().expect("desktop mpv").events.push_back("error");
            }
        }
    }

    #[cfg(not(any(target_os = "android", feature = "desktop")))]
    #[allow(clippy::too_many_arguments)]
    pub fn native_open(
        _url: &str,
        _title: &str,
        _next: Option<&str>,
        _start_sec: f64,
        _rate: f64,
        _audio: Option<i32>,
        _subtitle: Option<i32>,
        _autoplay: bool,
        _scale_mode: u8,
    ) {
    }

    pub fn native_set_audio(audio: Option<i32>) {
        #[cfg(target_os = "android")]
        if is_native_active() {
            super::super::android::native_select_audio(audio);
        }
        #[cfg(all(feature = "desktop", not(target_os = "android")))]
        if is_native_active() {
            if let Some(sess) = DESKTOP_MPV.lock().expect("desktop mpv").session.as_ref() {
                sess.set_audio(audio.and_then(|i| usize::try_from(i).ok()));
            }
        }
        #[cfg(not(any(target_os = "android", feature = "desktop")))]
        let _ = audio;
    }

    pub fn native_set_subtitle(subtitle: Option<i32>) {
        #[cfg(target_os = "android")]
        if is_native_active() {
            super::super::android::native_select_subtitle(subtitle);
        }
        #[cfg(all(feature = "desktop", not(target_os = "android")))]
        if is_native_active() {
            if let Some(sess) = DESKTOP_MPV.lock().expect("desktop mpv").session.as_ref() {
                sess.set_subtitle(subtitle.and_then(|i| usize::try_from(i).ok()));
            }
        }
        #[cfg(not(any(target_os = "android", feature = "desktop")))]
        let _ = subtitle;
    }

    pub fn native_set_scale(mode: u8) {
        if mode == 1 || mode == 2 {
            NATIVE_SCALE_MODE.store(mode, Ordering::Relaxed);
        }
        #[cfg(target_os = "android")]
        if is_native_active() {
            super::super::android::native_set_scale(mode);
        }
        #[cfg(all(feature = "desktop", not(target_os = "android")))]
        if is_native_active() {
            if let Some(sess) = DESKTOP_MPV.lock().expect("desktop mpv").session.as_ref() {
                sess.set_scale(mode);
            }
        }
    }

    pub fn native_scale_mode() -> u8 {
        NATIVE_SCALE_MODE.load(Ordering::Relaxed)
    }

    pub fn native_close() {
        let was_active = NATIVE_ACTIVE.swap(false, Ordering::Relaxed);
        #[cfg(target_os = "android")]
        {
            NATIVE_SEQ.store(0, Ordering::Relaxed);
            if was_active {
                super::super::android::native_close();
            }
        }
        #[cfg(all(feature = "desktop", not(target_os = "android")))]
        {
            let _ = was_active;
            #[cfg(all(target_os = "windows", not(feature = "mobile")))]
            frame_server::server().reset_frames();
            let sess = {
                let mut m = DESKTOP_MPV.lock().expect("desktop mpv");
                m.seq = NATIVE_SEQ.fetch_add(1, Ordering::Relaxed) + 1;
                m.events.clear();
                m.session.take()
            };
            if let Some(s) = sess {
                s.close();
                std::thread::spawn(move || drop(s));
            }
        }
        #[cfg(not(any(target_os = "android", feature = "desktop")))]
        let _ = was_active;
    }

    fn snapshot() -> Snapshot {
        *SNAPSHOT.lock().expect("video snapshot")
    }

    fn run(js: String) {
        let _ = eval(&js);
    }

    impl Video {
        pub fn current_time(&self) -> f64 {
            snapshot().time
        }
        pub fn duration(&self) -> f64 {
            snapshot().duration
        }
        pub fn paused(&self) -> bool {
            snapshot().paused
        }
        pub fn ended(&self) -> bool {
            snapshot().ended
        }
        pub fn ready_state(&self) -> u16 {
            snapshot().ready_state
        }
        pub fn error_kind(&self) -> VideoErrorKind {
            VideoErrorKind::from_media_code(snapshot().error_code)
        }
        pub fn cache_details(&self) -> (Option<f32>, Option<i64>) {
            let s = snapshot();
            let behind = s.time - s.buffered_start;
            (
                (behind.is_finite() && behind >= 0.0).then_some(behind as f32),
                s.cache_bytes,
            )
        }
        pub fn buffered_ahead(&self) -> Option<f64> {
            let buf = snapshot().buffered_ahead;
            buf.is_finite().then_some(buf.max(0.0))
        }
        pub fn buffered_contains(&self, t: f64) -> bool {
            if !t.is_finite() {
                return false;
            }
            let s = snapshot();
            s.buffered_start.is_finite()
                && s.buffered_end.is_finite()
                && t >= s.buffered_start
                && t <= s.buffered_end - 0.05
        }
        pub fn set_current_time(&self, t: f64) {
            if !t.is_finite() {
                return;
            }
            let t = t.max(0.0);
            {
                let mut snap = SNAPSHOT.lock().expect("video snapshot");
                snap.time = t;
                snap.buffered_ahead = f64::NAN;
                snap.buffered_start = f64::NAN;
                snap.buffered_end = f64::NAN;
                snap.cache_bytes = None;
            }
            #[cfg(target_os = "android")]
            if is_native_active() {
                {
                    let mut st = POLL_STATE.lock().expect("poll state");
                    st.ignore_seek_until = Some(Instant::now() + Duration::from_millis(500));
                }
                super::super::android::native_seek(t);
                return;
            }
            #[cfg(all(feature = "desktop", not(target_os = "android")))]
            if is_native_active() {
                if let Some(sess) = DESKTOP_MPV.lock().expect("desktop mpv").session.as_ref() {
                    sess.seek(t);
                }
                return;
            }
            run(format!(
                "var v=document.getElementById('{VIDEO_ID}'); if(v && typeof v.play==='function') v.currentTime={t};"
            ));
        }
        pub fn play_checked(&self, on_done: impl FnOnce(PlayOutcome) + 'static) {
            SNAPSHOT.lock().expect("video snapshot").paused = false;
            #[cfg(target_os = "android")]
            if is_native_active() {
                {
                    let mut st = POLL_STATE.lock().expect("poll state");
                    st.paused = false;
                    st.ended_sent = false;
                    st.ignore_paused_until = Some(Instant::now() + Duration::from_millis(500));
                }
                super::super::android::native_play();
                on_done(PlayOutcome::Ok);
                return;
            }
            #[cfg(all(feature = "desktop", not(target_os = "android")))]
            if is_native_active() {
                {
                    let mut m = DESKTOP_MPV.lock().expect("desktop mpv");
                    m.paused = false;
                    m.ignore_paused_until = Some(Instant::now() + Duration::from_millis(500));
                    if let Some(sess) = m.session.as_ref() {
                        sess.pause(false);
                    }
                }
                on_done(PlayOutcome::Ok);
                return;
            }
            spawn(async move {
                let res = eval(&format!(
                    "var v=document.getElementById('{VIDEO_ID}'); if(!v || typeof v.play!=='function') return 'none'; \
                     return await v.play().then(function(){{return 'ok';}}, function(e){{return (e&&e.name)||'err';}});"
                ))
                .join::<String>()
                .await
                .unwrap_or_else(|_| "err".into());
                let outcome = match res.as_str() {
                    "ok" => PlayOutcome::Ok,
                    "NotAllowedError" => PlayOutcome::NotAllowed,
                    "AbortError" => PlayOutcome::Aborted,
                    _ => PlayOutcome::Error,
                };
                if outcome != PlayOutcome::Ok {
                    SNAPSHOT.lock().expect("video snapshot").paused = true;
                }
                on_done(outcome);
            });
        }
        pub fn pause(&self) {
            SNAPSHOT.lock().expect("video snapshot").paused = true;
            #[cfg(target_os = "android")]
            if is_native_active() {
                {
                    let mut st = POLL_STATE.lock().expect("poll state");
                    st.paused = true;
                    st.ignore_paused_until = Some(Instant::now() + Duration::from_millis(500));
                }
                super::super::android::native_pause();
                return;
            }
            #[cfg(all(feature = "desktop", not(target_os = "android")))]
            if is_native_active() {
                let mut m = DESKTOP_MPV.lock().expect("desktop mpv");
                m.paused = true;
                m.ignore_paused_until = Some(Instant::now() + Duration::from_millis(500));
                if let Some(sess) = m.session.as_ref() {
                    sess.pause(true);
                }
                return;
            }
            run(format!(
                "var v=document.getElementById('{VIDEO_ID}'); if(v && typeof v.pause==='function') v.pause();"
            ));
        }
        /// Playback speed (1.0 is normal).
        pub fn set_rate(&self, rate: f64) {
            if !rate.is_finite() {
                return;
            }
            let rate = rate.clamp(0.25, 4.0);
            #[cfg(target_os = "android")]
            if is_native_active() {
                super::super::android::native_set_rate(rate as f32);
                return;
            }
            #[cfg(all(feature = "desktop", not(target_os = "android")))]
            {
                let mut m = DESKTOP_MPV.lock().expect("desktop mpv");
                m.last_rate = rate;
                if is_native_active() {
                    if let Some(sess) = m.session.as_ref() {
                        sess.set_rate(rate);
                    }
                    return;
                }
            }
            run(format!(
                "var v=document.getElementById('{VIDEO_ID}'); if(v && typeof v.play==='function') {{ v.preservesPitch=true; v.mozPreservesPitch=true; v.webkitPreservesPitch=true; v.defaultPlaybackRate={rate}; v.playbackRate={rate}; }}"
            ));
        }
        pub fn set_volume(&self, vol: f64) {
            let vol = if vol.is_finite() { vol.clamp(0.0, 1.0) } else { 1.0 };
            #[cfg(target_os = "android")]
            if is_native_active() {
                super::super::android::native_set_volume(vol as f32);
                return;
            }
            #[cfg(all(feature = "desktop", not(target_os = "android")))]
            {
                let mut m = DESKTOP_MPV.lock().expect("desktop mpv");
                m.last_volume = vol;
                if is_native_active() {
                    if let Some(sess) = m.session.as_ref() {
                        sess.set_volume(vol);
                    }
                    return;
                }
            }
            run(format!(
                "var v=document.getElementById('{VIDEO_ID}'); if(v && typeof v.play==='function') v.volume={vol};"
            ));
        }
        pub fn set_muted(&self, muted: bool) {
            #[cfg(target_os = "android")]
            if is_native_active() {
                super::super::android::native_set_muted(muted);
                return;
            }
            #[cfg(all(feature = "desktop", not(target_os = "android")))]
            {
                let mut m = DESKTOP_MPV.lock().expect("desktop mpv");
                m.last_muted = muted;
                if is_native_active() {
                    if let Some(sess) = m.session.as_ref() {
                        sess.set_muted(muted);
                    }
                    return;
                }
            }
            run(format!(
                "var v=document.getElementById('{VIDEO_ID}'); if(v && typeof v.play==='function') v.muted={muted};"
            ));
        }
    }

    struct VideoBridgeGuard;
    impl Drop for VideoBridgeGuard {
        fn drop(&mut self) {
            run(
                "if (window.__kinoVideoBridgeStop) { try { window.__kinoVideoBridgeStop(); } catch (e) {} } \
                 if (window.__kinoVideoBridgeTimer) { clearInterval(window.__kinoVideoBridgeTimer); window.__kinoVideoBridgeTimer = null; }"
                    .into(),
            );
        }
    }

    /// Synchronously clears mirrored WebView playback state before loading a new `<video>` source
    /// so stale `currentTime` from native mpv or a previous stream can never double-add with `offset`.
    pub fn reset_web_snapshot(initial_time: f64) {
        *SNAPSHOT.lock().expect("video snapshot") = Snapshot {
            time: if initial_time.is_finite() {
                initial_time.max(0.0)
            } else {
                0.0
            },
            duration: f64::NAN,
            paused: true,
            ended: false,
            ready_state: 0,
            cache_bytes: None,
            buffered_start: f64::NAN,
            buffered_end: f64::NAN,
            buffered_ahead: f64::NAN,
            error_code: 0,
        };
    }

    /// Reads the position and state of the `<video>` four times a second and on key media events.
    pub fn use_bridge() {
        use_hook(|| {
            spawn(async move {
                let mut bridge = eval(&format!(
                    "if (window.__kinoVideoBridgeStop) {{ try {{ window.__kinoVideoBridgeStop(); }} catch (e) {{}} }} \
                     if (window.__kinoVideoBridgeTimer) {{ clearInterval(window.__kinoVideoBridgeTimer); }} \
                     var sync = function () {{ \
                       var v = document.getElementById('{VIDEO_ID}'); \
                       if (v && typeof v.play === 'function') {{ \
                         var bStart = -1, bEnd = -1, buf = -1; \
                         if (v.buffered && v.buffered.length) {{ \
                           var t = v.currentTime || 0; \
                           for (var i = 0; i < v.buffered.length; i++) {{ \
                             var s = v.buffered.start(i), e = v.buffered.end(i); \
                             if (s <= t + 0.5 && e >= t) {{ \
                               bStart = s; bEnd = e; buf = e - t; \
                               break; \
                             }} \
                           }} \
                         }} \
                         dioxus.send([v.currentTime, isFinite(v.duration) ? v.duration : -1, !!v.paused, !!v.ended, v.readyState, bStart, bEnd, buf, v.error ? v.error.code : 0]); \
                       }} \
                     }}; \
                     var onEv = function (e) {{ if (e && e.target && e.target.id === '{VIDEO_ID}') sync(); }}; \
                     var evs = ['loadedmetadata', 'canplay', 'playing', 'pause', 'ended', 'seeked']; \
                     for (var k = 0; k < evs.length; k++) document.addEventListener(evs[k], onEv, true); \
                     window.__kinoVideoBridgeSync = sync; \
                     window.__kinoVideoBridgeTimer = setInterval(sync, 250); \
                     window.__kinoVideoBridgeStop = function () {{ \
                       for (var k = 0; k < evs.length; k++) document.removeEventListener(evs[k], onEv, true); \
                       if (window.__kinoVideoBridgeTimer) {{ clearInterval(window.__kinoVideoBridgeTimer); window.__kinoVideoBridgeTimer = null; }} \
                       delete window.__kinoVideoBridgeSync; \
                       delete window.__kinoVideoBridgeStop; \
                     }};"
                ));
                while let Ok((time, duration, paused, ended, ready_state, b_start, b_end, buffered_ahead, error_code)) =
                    bridge.recv::<(f64, f64, bool, bool, u16, f64, f64, f64, u16)>().await
                {
                    if !is_native_active() {
                        *SNAPSHOT.lock().expect("video snapshot") = Snapshot {
                            time,
                            duration: if duration < 0.0 { f64::NAN } else { duration },
                            paused,
                            ended,
                            ready_state,
                            cache_bytes: None,
                            buffered_start: if b_start < 0.0 { f64::NAN } else { b_start },
                            buffered_end: if b_end < 0.0 { f64::NAN } else { b_end },
                            buffered_ahead: if buffered_ahead < 0.0 { f64::NAN } else { buffered_ahead },
                            error_code,
                        };
                    }
                }
            });
            std::rc::Rc::new(VideoBridgeGuard)
        });
    }

    #[cfg(target_os = "android")]
    fn poll_native_once() -> Vec<&'static str> {
        let mut events = Vec::new();
        if !is_native_active() {
            return events;
        }
        let expected_seq = NATIVE_SEQ.load(Ordering::Relaxed);
        if expected_seq == 0 {
            return events;
        }
        let Some(snap) = super::super::android::poll_native_player() else {
            return events;
        };
        if snap.open_seq != expected_seq {
            return events;
        }

        let now = Instant::now();
        let mut st = POLL_STATE.lock().expect("poll state");
        if st.seq != expected_seq {
            return events;
        }

        let mut cur = SNAPSHOT.lock().expect("video snapshot");
        cur.duration = snap.duration_sec;
        cur.ready_state = if snap.ready && !snap.buffering { 4 } else { 1 };

        let seeked = snap.seek_seq != st.seek_seq;
        if seeked {
            st.seek_seq = snap.seek_seq;
            st.ignore_seek_until = None;
        }
        let seek_guarded = st.ignore_seek_until.is_some_and(|u| now < u);
        if !seek_guarded {
            st.ignore_seek_until = None;
            cur.time = snap.position_sec;
            cur.buffered_end = snap.buffered_end;
            cur.buffered_ahead = snap.buffered_end - cur.time;
        }

        let pause_guarded = match st.ignore_paused_until {
            Some(until) if now < until => {
                if snap.paused == st.paused {
                    st.ignore_paused_until = None;
                    false
                } else {
                    true
                }
            }
            _ => {
                st.ignore_paused_until = None;
                false
            }
        };

        if pause_guarded {
            cur.paused = st.paused;
        } else {
            cur.paused = snap.paused;
        }

        if snap.error {
            if !st.error_sent {
                st.error_sent = true;
                events.push("error");
            }
            return events;
        }

        if seeked {
            events.push("seeked");
        }

        if (snap.ready || snap.duration_sec.is_finite()) && !st.metadata_sent {
            st.metadata_sent = true;
            events.push("metadata");
        }

        if snap.ready && !st.ready_sent {
            st.ready_sent = true;
            st.waiting = false;
            events.push("canplay");
        }

        if st.ready_sent && snap.buffering && !st.waiting && !snap.ended {
            st.waiting = true;
            events.push("waiting");
        }

        if snap.ready && !snap.buffering && !snap.ended {
            if !snap.paused && (!st.played_sent || st.waiting) {
                st.played_sent = true;
                st.waiting = false;
                events.push("playing");
            } else if snap.paused && st.waiting {
                st.waiting = false;
                events.push("canplay");
            }
        }

        if !pause_guarded && snap.paused != st.paused && !snap.ended {
            st.paused = snap.paused;
            events.push(if snap.paused { "pause" } else { "play" });
        }

        if st.ready_sent && !seek_guarded && (snap.position_sec - st.last_time_sec).abs() >= 0.15 && !snap.ended {
            st.last_time_sec = snap.position_sec;
            events.push("time");
        }

        if !snap.ended && st.ended_sent {
            st.ended_sent = false;
        }
        if snap.ended && !st.ended_sent {
            st.ended_sent = true;
            cur.paused = true;
            events.push("ended");
        }

        if (snap.scale_mode == 1 || snap.scale_mode == 2) && snap.scale_mode != st.last_scale_mode {
            st.last_scale_mode = snap.scale_mode;
            NATIVE_SCALE_MODE.store(snap.scale_mode, Ordering::Relaxed);
            events.push("scale");
        }

        events
    }

    /// Polls native player (Android ExoPlayer or Desktop libmpv) and forwards transitions to `on_video`.
    pub fn use_native_events(on_video: Callback<&'static str>) {
        #[cfg(target_os = "android")]
        use_hook(|| {
            spawn(async move {
                loop {
                    let ms = if is_native_active() { 200 } else { 400 };
                    super::super::sleep(ms).await;
                    if !is_native_active() {
                        continue;
                    }
                    for ev in poll_native_once() {
                        on_video.call(ev);
                    }
                }
            });
        });
        #[cfg(all(feature = "desktop", not(target_os = "android")))]
        use_hook(|| {
            spawn(async move {
                loop {
                    let ms = if cfg!(all(target_os = "windows", not(feature = "mobile"))) || is_native_active() {
                        150
                    } else {
                        400
                    };
                    super::super::sleep(ms).await;
                    let mut m = DESKTOP_MPV.lock().expect("desktop mpv");
                    let pending: Vec<_> = m.events.drain(..).collect();
                    #[cfg(all(target_os = "windows", not(feature = "mobile")))]
                    let aspect = m.session.as_ref().and_then(kino_mpv::Session::video_aspect);
                    drop(m);
                    #[cfg(all(target_os = "windows", not(feature = "mobile")))]
                    if let Some(aspect) = aspect.filter(|_| is_native_active()) {
                        super::super::player_window::set_aspect(aspect);
                    }
                    for ev in pending {
                        on_video.call(ev);
                    }
                }
            });
        });
        #[cfg(not(any(target_os = "android", feature = "desktop")))]
        let _ = on_video;
    }
}

/// Self-contained browser MSE + Safari native HLS Watch Party segment controller.
/// Drives `<video id="kino-video">` by fetching short independent keyframe-aligned `.m4s`
/// segments with `timestampOffset = actual_start_sec`, so `video.currentTime` equals the exact
/// movie timestamp and pauses/network blips never break playback or affect other room viewers.
const HLS_CONTROLLER_JS: &str = r#"
(function() {
  if (window.__kinoHls) return;
  var state = { gen: 0, timer: null, abort: null, ms: null, objUrl: null, video: null, busy: false };

  function sleep(ms) { return new Promise(function(r) { setTimeout(r, ms); }); }

  function detach() {
    state.gen++;
    if (state.timer) { clearInterval(state.timer); state.timer = null; }
    if (state.abort) { try { state.abort.abort(); } catch (e) {} state.abort = null; }
    var v = state.video || document.getElementById('kino-video');
    if (v && state.objUrl && v.src === state.objUrl) {
      try { v.pause(); } catch (e) {}
      try { v.removeAttribute('src'); v.load(); } catch (e) {}
    }
    if (state.objUrl) { try { URL.revokeObjectURL(state.objUrl); } catch (e) {} state.objUrl = null; }
    state.ms = null;
    state.video = null;
    state.busy = false;
  }

  function bufferedAhead(v) {
    if (!v || !v.buffered || !v.buffered.length) return 0;
    var t = v.currentTime || 0;
    for (var i = 0; i < v.buffered.length; i++) {
      var s = v.buffered.start(i), e = v.buffered.end(i);
      if (s <= t + 0.5 && e >= t) return Math.max(0, e - t);
    }
    return 0;
  }

  function nudgeAcrossGap(v) {
    if (!v || v.paused || v.readyState >= 3 || !v.buffered || !v.buffered.length) return;
    var t = v.currentTime || 0;
    for (var i = 0; i < v.buffered.length; i++) {
      var s = v.buffered.start(i), e = v.buffered.end(i);
      if (s <= t + 0.05 && e >= t + 0.1) return;
      if (s > t && s - t < 1.5 && e > s + 0.1) {
        try { v.currentTime = s + 0.02; } catch (err) {}
        return;
      }
    }
  }

  async function fetchRetry(url, signal, asJson, attempts) {
    var lastErr = null;
    for (var i = 0; i < attempts; i++) {
      if (signal.aborted) throw new Error('aborted');
      try {
        var resp = await fetch(url, { signal: signal, cache: 'no-store' });
        if (!resp.ok) {
          var err = new Error('HTTP ' + resp.status);
          err.status = resp.status;
          throw err;
        }
        return asJson ? await resp.json() : await resp.arrayBuffer();
      } catch (e) {
        if (signal.aborted) throw e;
        lastErr = e;
        if (e && e.status === 404) throw e;
        if (i + 1 < attempts) await sleep(350 * (i + 1));
      }
    }
    throw lastErr || new Error('fetch failed');
  }

  function waitUpdateEnd(sb) {
    return new Promise(function(resolve, reject) {
      if (!sb.updating) { resolve(); return; }
      var onEnd = function() { cleanup(); resolve(); };
      var onErr = function(e) { cleanup(); reject(e); };
      var cleanup = function() {
        sb.removeEventListener('updateend', onEnd);
        sb.removeEventListener('error', onErr);
      };
      sb.addEventListener('updateend', onEnd);
      sb.addEventListener('error', onErr);
    });
  }

  async function appendSafe(sb, v, buf, signal) {
    for (var attempt = 0; attempt < 2; attempt++) {
      if (signal.aborted) return;
      if (sb.updating) await waitUpdateEnd(sb);
      try {
        sb.appendBuffer(buf);
        await waitUpdateEnd(sb);
        return;
      } catch (e) {
        if (e && e.name === 'QuotaExceededError' && attempt === 0 && v.buffered && v.buffered.length) {
          var cutTo = Math.max(v.buffered.start(0) + 1, (v.currentTime || 0) - 12);
          if (cutTo > v.buffered.start(0) && !sb.updating) {
            sb.remove(v.buffered.start(0), cutTo);
            await waitUpdateEnd(sb);
            continue;
          }
        }
        throw e;
      }
    }
  }

  function pickMime(MS, raw) {
    var list = [raw, 'video/mp4; codecs="avc1.640028, mp4a.40.2"', 'video/mp4; codecs="avc1.4d4028, mp4a.40.2"', 'video/mp4; codecs="avc1.42e01e, mp4a.40.2"'];
    for (var i = 0; i < list.length; i++) {
      if (list[i] && MS.isTypeSupported(list[i])) return list[i];
    }
    return null;
  }

  async function attach(videoId, manifestUrl, playlistUrl, desiredStart, autoplay) {
    detach();
    var myGen = state.gen;
    var abort = new AbortController();
    state.abort = abort;

    var v = null;
    for (var w = 0; w < 40; w++) {
      if (state.gen !== myGen) return;
      var el = document.getElementById(videoId);
      if (el && typeof el.play === 'function') { v = el; break; }
      await sleep(25);
    }
    if (!v || state.gen !== myGen) return;
    state.video = v;

    var resolvedManifestUrl = new URL(manifestUrl, window.location.href).href;
    var resolvedPlaylistUrl = new URL(playlistUrl, window.location.href).href;

    var MS = window.MediaSource || window.ManagedMediaSource;
    if (!MS) {
      if (v.canPlayType && v.canPlayType('application/vnd.apple.mpegurl')) {
        v.src = resolvedPlaylistUrl;
        v.load();
        if (autoplay) v.play().catch(function() {});
      }
      return;
    }

    var manifest;
    try {
      manifest = await fetchRetry(resolvedManifestUrl, abort.signal, true, 4);
    } catch (e) {
      if (state.gen === myGen) v.dispatchEvent(new Event('error'));
      return;
    }
    if (state.gen !== myGen) return;

    var mime = pickMime(MS, manifest.mime);
    if (!mime) {
      if (v.canPlayType && v.canPlayType('application/vnd.apple.mpegurl')) {
        v.src = resolvedPlaylistUrl;
        v.load();
      } else {
        v.dispatchEvent(new Event('error'));
      }
      return;
    }

    if (window.ManagedMediaSource && MS === window.ManagedMediaSource) {
      try { v.disableRemotePlayback = true; } catch (e) {}
    }

    var ms = new MS();
    var objUrl = URL.createObjectURL(ms);
    state.ms = ms;
    state.objUrl = objUrl;
    v.src = objUrl;

    ms.addEventListener('sourceopen', async function() {
      if (state.gen !== myGen || ms.readyState !== 'open') return;
      var sb;
      try {
        sb = ms.addSourceBuffer(mime);
        sb.mode = 'segments';
        sb.timestampOffset = manifest.actual_start_sec || 0;
      } catch (e) {
        if (state.gen === myGen) v.dispatchEvent(new Event('error'));
        return;
      }

      var currentSid = manifest.sid;
      var latest = manifest;
      var lastSeq = -1;
      var lastEndSec = manifest.actual_start_sec || 0;
      var seekedInitial = false;
      var initUrl = new URL(manifest.init_url, resolvedManifestUrl).href;

      try {
        var initBuf = await fetchRetry(initUrl, abort.signal, false, 4);
        if (state.gen !== myGen) return;
        await appendSafe(sb, v, initBuf, abort.signal);
      } catch (e) {
        if (state.gen === myGen) v.dispatchEvent(new Event('error'));
        return;
      }

      async function pump() {
        if (state.gen !== myGen || state.busy || ms.readyState !== 'open') return;
        state.busy = true;
        try {
          // Trim old buffer behind currentTime so RAM stays bounded across long movies.
          if (v.buffered && v.buffered.length && !sb.updating) {
            var bStart = v.buffered.start(0);
            var curT = v.currentTime || 0;
            if (curT - bStart > 45) {
              sb.remove(bStart, curT - 30);
              await waitUpdateEnd(sb);
            }
          }

          var segs = latest.segments || [];
          var queue = [];
          if (lastSeq < 0) {
            if (segs.length) {
              var pivot = seekedInitial ? Math.max(v.currentTime || 0, lastEndSec - 0.5) : desiredStart;
              var chosenIdx = 0;
              for (var i = segs.length - 1; i >= 0; i--) {
                if (segs[i].start_sec <= pivot + 0.5) { chosenIdx = i; break; }
              }
              for (var j = chosenIdx; j < segs.length; j++) queue.push(segs[j]);
            }
          } else {
            for (var k = 0; k < segs.length; k++) {
              if (segs[k].seq > lastSeq) queue.push(segs[k]);
            }
          }

          for (var q = 0; q < queue.length; q++) {
            if (state.gen !== myGen || ms.readyState !== 'open') return;
            if (seekedInitial && bufferedAhead(v) >= 18) break;
            var seg = queue[q];
            var segUrl = new URL(seg.url, resolvedManifestUrl).href;
            var segBuf;
            try {
              segBuf = await fetchRetry(segUrl, abort.signal, false, 4);
            } catch (err) {
              if (err && err.status === 404) {
                lastSeq = seg.seq;
                continue;
              }
              break;
            }
            if (state.gen !== myGen || ms.readyState !== 'open') return;
            await appendSafe(sb, v, segBuf, abort.signal);
            lastSeq = seg.seq;
            var segEnd = (seg.start_sec || 0) + (seg.duration_sec || 0);
            if (segEnd > lastEndSec) lastEndSec = segEnd;
            if (!seekedInitial && v.buffered && v.buffered.length) {
              var r0 = v.buffered.start(0);
              var r1 = v.buffered.end(v.buffered.length - 1);
              var target = Math.max(r0, Math.min(desiredStart, Math.max(r0, r1 - 0.15)));
              try { v.currentTime = target; } catch (err) {}
              if (window.__kinoVideoBridgeSync) window.__kinoVideoBridgeSync();
              seekedInitial = true;
              if (autoplay && v.paused) {
                v.play().catch(function() {});
              }
            }
          }

          nudgeAcrossGap(v);

          if (latest.eof && segs.length && lastSeq >= segs[segs.length - 1].seq && ms.readyState === 'open' && !sb.updating) {
            try { ms.endOfStream(); } catch (err) {}
          }
        } catch (e) {
          // Transient append errors are recovered on the next poll tick.
        } finally {
          state.busy = false;
        }
      }

      await pump();

      var sep = resolvedManifestUrl.indexOf('?') >= 0 ? '&' : '?';
      var pollUrl = resolvedManifestUrl + sep + 'sid=' + encodeURIComponent(currentSid);
      state.timer = setInterval(async function() {
        if (state.gen !== myGen) return;
        nudgeAcrossGap(v);
        // While paused with a healthy local buffer, stay completely idle (0 server traffic).
        if (v.paused && bufferedAhead(v) >= 16) return;
        if (latest.eof) {
          await pump();
          return;
        }
        try {
          var nextM = await fetchRetry(pollUrl, abort.signal, true, 2);
          if (state.gen !== myGen) return;
          if (nextM.sid !== currentSid) {
            var nextSegs = nextM.segments || [];
            var curT = v.currentTime || 0;
            var coversCur = nextSegs.length > 0
              && nextSegs[0].start_sec <= lastEndSec + 10
              && (nextSegs[nextSegs.length - 1].start_sec + nextSegs[nextSegs.length - 1].duration_sec) >= curT - 2;
            if (coversCur && ms.readyState === 'open') {
              try {
                var newInitUrl = new URL(nextM.init_url, resolvedManifestUrl).href;
                var newInitBuf = await fetchRetry(newInitUrl, abort.signal, false, 3);
                if (state.gen !== myGen || ms.readyState !== 'open') return;
                if (sb.updating) await waitUpdateEnd(sb);
                await appendSafe(sb, v, newInitBuf, abort.signal);
                sb.timestampOffset = nextM.actual_start_sec || 0;
                currentSid = nextM.sid;
                pollUrl = resolvedManifestUrl + sep + 'sid=' + encodeURIComponent(currentSid);
                latest = nextM;
                lastSeq = -1;
                await pump();
                return;
              } catch (err) {}
            }
            // Room moved to a different position (e.g. seek); stop polling the old sid cleanly.
            if (state.timer) { clearInterval(state.timer); state.timer = null; }
            return;
          }
          latest = nextM;
          await pump();
        } catch (e) {}
      }, 1500);
    }, { once: true });
  }

  function seekIfBuffered(videoId, targetSec) {
    var v = document.getElementById(videoId);
    if (!v || !v.buffered || !v.buffered.length || !isFinite(targetSec)) return false;
    for (var i = 0; i < v.buffered.length; i++) {
      var s = v.buffered.start(i), e = v.buffered.end(i);
      if (targetSec >= s && targetSec <= e - 0.05) {
        if (Math.abs((v.currentTime || 0) - targetSec) > 0.04) {
          try { v.currentTime = targetSec; } catch (err) {}
          if (window.__kinoVideoBridgeSync) window.__kinoVideoBridgeSync();
        }
        return true;
      }
    }
    return false;
  }

  window.__kinoHls = { attach: attach, detach: detach, seekIfBuffered: seekIfBuffered };
})();
"#;

/// Attaches the built-in segmented fMP4 HLS/MSE player to `<video id="kino-video">`.
pub fn attach_hls(manifest_url: &str, playlist_url: &str, start_sec: f64, autoplay: bool) {
    let m_json = serde_json::to_string(manifest_url).unwrap_or_else(|_| "\"\"".into());
    let p_json = serde_json::to_string(playlist_url).unwrap_or_else(|_| "\"\"".into());
    let start = if start_sec.is_finite() { start_sec.max(0.0) } else { 0.0 };
    let script = format!(
        "{HLS_CONTROLLER_JS}\nif (window.__kinoHls) window.__kinoHls.attach('{VIDEO_ID}', {m_json}, {p_json}, {start}, {autoplay});"
    );
    let _ = dioxus::document::eval(&script);
}

/// Detaches any active HLS/MSE controller cleanly and aborts in-flight segment fetches.
pub fn detach_hls() {
    let _ = dioxus::document::eval("if (window.__kinoHls) window.__kinoHls.detach();");
}

/// Seeks `<video id="kino-video">` to `target_sec` ONLY if it lies strictly inside an already-buffered
/// MSE range (never triggering a stream abort or reload).
pub fn seek_hls_buffered(target_sec: f64) {
    if !target_sec.is_finite() {
        return;
    }
    let t = target_sec.max(0.0);
    let _ = dioxus::document::eval(&format!(
        "if (window.__kinoHls) window.__kinoHls.seekIfBuffered('{VIDEO_ID}', {t});"
    ));
}

pub use imp::{
    frame_stream_port, native_close, native_open, native_scale_mode, native_set_audio, native_set_scale,
    native_set_subtitle, reset_web_snapshot, supports_native, use_bridge, use_native_events, video,
};
#[cfg(all(feature = "desktop", not(feature = "mobile")))]
pub use imp::{set_desktop_main_hwnd, sync_desktop_host};
