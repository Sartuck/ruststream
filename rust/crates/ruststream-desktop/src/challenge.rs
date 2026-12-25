//! Cloudflare verification window: shows the challenged page and waits for the user to pass it.

use std::cell::Cell;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::ptr::{null, null_mut};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use async_trait::async_trait;
use ruststream_core::error::RustStreamError;
use ruststream_http::client::ProviderSession;
use ruststream_plugins::ChallengeSolver;
use windows_sys::Win32::Foundation::{HWND, LPARAM, LRESULT, WPARAM};
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::UI::HiDpi::GetDpiForSystem;
use windows_sys::Win32::UI::WindowsAndMessaging::*;
use wry::raw_window_handle::{
    HandleError, HasWindowHandle, RawWindowHandle, Win32WindowHandle, WindowHandle,
};
use wry::{NewWindowResponse, PermissionResponse, WebContext, WebViewBuilder};

const CLASS: &str = "RustStreamVerifyWindow";
const TIMEOUT: Duration = Duration::from_secs(180);

pub struct WebViewSolver {
    data_dir: PathBuf,
}

impl WebViewSolver {
    pub fn new(data_dir: PathBuf) -> Self {
        Self { data_dir }
    }
}

#[async_trait]
impl ChallengeSolver for WebViewSolver {
    async fn solve(&self, url: &str) -> Result<ProviderSession, RustStreamError> {
        let (tx, rx) = tokio::sync::oneshot::channel();
        let (url, data_dir) = (url.to_string(), self.data_dir.clone());
        // Own thread: wry pumps messages while it waits, which must not re-enter winit.
        std::thread::Builder::new()
            .name("challenge".into())
            .spawn(move || {
                let _ = tx.send(verify(&url, &data_dir));
            })
            .map_err(|e| RustStreamError::ErrorLoading(e.to_string()))?;
        match rx.await {
            Ok(Ok((user_agent, cookies))) => Ok(ProviderSession {
                user_agent,
                cookies,
            }),
            Ok(Err(e)) if e == "closed" || e == "timed out" => {
                Err(RustStreamError::ErrorLoading(format!("verification {e}")))
            }
            Ok(Err(e)) => Err(RustStreamError::Unsupported(format!(
                "verification window: {e}"
            ))),
            Err(_) => Err(RustStreamError::ErrorLoading("verification failed".into())),
        }
    }
}

thread_local!(static CLOSED: Cell<bool> = const { Cell::new(false) });

unsafe extern "system" fn wndproc(hwnd: HWND, msg: u32, w: WPARAM, l: LPARAM) -> LRESULT {
    // Only flag it: the webview has to be destroyed before its window.
    if msg == WM_CLOSE {
        CLOSED.set(true);
        return 0;
    }
    unsafe { DefWindowProcW(hwnd, msg, w, l) }
}

struct Window(HWND);

impl Window {
    fn open(title: &str) -> Result<Self, String> {
        let wide = |s: &str| s.encode_utf16().chain([0]).collect::<Vec<u16>>();
        let (class, title) = (wide(CLASS), wide(title));
        let hwnd = unsafe {
            let instance = GetModuleHandleW(null());
            let wc = WNDCLASSEXW {
                cbSize: size_of::<WNDCLASSEXW>() as u32,
                lpfnWndProc: Some(wndproc),
                hInstance: instance,
                hCursor: LoadCursorW(null_mut(), IDC_ARROW),
                lpszClassName: class.as_ptr(),
                ..Default::default()
            };
            // Fails harmlessly once registered.
            RegisterClassExW(&wc);
            let dpi = GetDpiForSystem() as i32;
            let (sw, sh) = (GetSystemMetrics(SM_CXSCREEN), GetSystemMetrics(SM_CYSCREEN));
            let (w, h) = ((480 * dpi / 96).min(sw), (640 * dpi / 96).min(sh));
            CreateWindowExW(
                0,
                class.as_ptr(),
                title.as_ptr(),
                WS_OVERLAPPEDWINDOW | WS_CLIPCHILDREN,
                (sw - w) / 2,
                (sh - h) / 2,
                w,
                h,
                null_mut(),
                null_mut(),
                instance,
                null(),
            )
        };
        if hwnd.is_null() {
            return Err(std::io::Error::last_os_error().to_string());
        }
        unsafe {
            ShowWindow(hwnd, SW_SHOWNORMAL);
            SetForegroundWindow(hwnd);
        }
        Ok(Self(hwnd))
    }
}

impl Drop for Window {
    fn drop(&mut self) {
        unsafe { DestroyWindow(self.0) };
    }
}

impl HasWindowHandle for Window {
    fn window_handle(&self) -> Result<WindowHandle<'_>, HandleError> {
        let hwnd = std::num::NonZeroIsize::new(self.0 as isize).ok_or(HandleError::Unavailable)?;
        let raw = RawWindowHandle::Win32(Win32WindowHandle::new(hwnd));
        // Valid for as long as `self` owns the window.
        Ok(unsafe { WindowHandle::borrow_raw(raw) })
    }
}

fn pump() {
    unsafe {
        MsgWaitForMultipleObjectsEx(0, null(), 100, QS_ALLINPUT, MWMO_INPUTAVAILABLE);
        let mut msg = MSG::default();
        while PeekMessageW(&mut msg, null_mut(), 0, 0, PM_REMOVE) != 0 {
            TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    }
}

fn is_cloudflare_cookie(name: &str) -> bool {
    ["cf_", "__cf", "_cf"].iter().any(|p| name.starts_with(p))
}

fn allowed_navigation(url: &str) -> bool {
    ["http://", "https://", "about:blank", "about:srcdoc"]
        .iter()
        .any(|p| url.starts_with(p))
}

/// Blocks until the user passes the check; returns the browser's user agent and Cloudflare cookies.
pub fn verify(url: &str, data_dir: &Path) -> Result<(String, HashMap<String, String>), String> {
    let rest = url
        .strip_prefix("https://")
        .or_else(|| url.strip_prefix("http://"))
        .ok_or("not a web address")?;
    let authority = rest.split(['/', '?', '#']).next().unwrap_or_default();
    let host = authority.rsplit('@').next().unwrap_or_default();

    CLOSED.set(false);
    // Declaration order matters: the webview drops before its window and context.
    let window = Window::open(&format!("Verify you're human · {host} · RustStream"))?;
    let mut context = WebContext::new(Some(data_dir.join("webview")));
    let webview = WebViewBuilder::new_with_web_context(&mut context)
        .with_incognito(true)
        .with_navigation_handler(|u| allowed_navigation(&u))
        .with_new_window_req_handler(|_, _| NewWindowResponse::Deny)
        .with_download_started_handler(|_, _| false)
        .with_permission_handler(|_| PermissionResponse::Deny)
        .build(&window)
        .map_err(|e| e.to_string())?;
    // The private profile can outlive the last window: drop old cookies so none count as new.
    for cookie in webview.cookies().map_err(|e| e.to_string())? {
        webview.delete_cookie(&cookie).map_err(|e| e.to_string())?;
    }
    webview.load_url(url).map_err(|e| e.to_string())?;

    let start = Instant::now();
    let mut checked = start;
    let mut cookies = None;
    let (tx, rx) = mpsc::channel();
    loop {
        pump();
        if CLOSED.get() {
            return Err("closed".into());
        }
        if start.elapsed() >= TIMEOUT {
            return Err("timed out".into());
        }
        // A user agent is only asked for once the cookies are in; it has no JSON escapes.
        if let Ok(json) = rx.try_recv() {
            let json: String = json;
            let agent = json.trim_matches('"');
            if agent.is_empty() || agent == "null" {
                return Err("no user agent".into());
            }
            return Ok((agent.to_string(), cookies.unwrap_or_default()));
        }
        if cookies.is_none() && checked.elapsed() >= Duration::from_millis(500) {
            checked = Instant::now();
            let found: HashMap<String, String> = webview
                .cookies_for_url(url)
                .map_err(|e| e.to_string())?
                .iter()
                .filter(|c| is_cloudflare_cookie(c.name()))
                .map(|c| (c.name().to_string(), c.value().to_string()))
                .collect();
            if found.contains_key("cf_clearance") {
                cookies = Some(found);
                let tx = tx.clone();
                webview
                    .evaluate_script_with_callback("navigator.userAgent", move |ua| {
                        let _ = tx.send(ua);
                    })
                    .map_err(|e| e.to_string())?;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_cloudflare_cookies_and_web_pages_pass() {
        for name in ["cf_clearance", "__cf_bm", "_cfuvid"] {
            assert!(is_cloudflare_cookie(name), "{name}");
        }
        for name in ["login", "session", "xcf_a", "CFID"] {
            assert!(!is_cloudflare_cookie(name), "{name}");
        }
        assert!(allowed_navigation("https://a.test/"));
        assert!(!allowed_navigation("file:///c:/x"));
        assert!(!allowed_navigation("ms-settings:"));
    }
}
