use std::ffi::{CStr, CString};
use std::os::raw::{c_char, c_double, c_int, c_void};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use libloading::Library;
use ruststream_core::error::RustStreamError;
use ruststream_core::models::{ExtractorLink, SubtitleFile};

use crate::{PlaybackState, PlayerBackend, PlayerCommand};

const MPV_FORMAT_FLAG: c_int = 3;
const MPV_FORMAT_DOUBLE: c_int = 5;
const MPV_EVENT_NONE: c_int = 0;
const MPV_EVENT_END_FILE: c_int = 7;
const MPV_END_FILE_REASON_ERROR: c_int = 4;

#[repr(C)]
struct MpvEventEndFile {
    reason: c_int,
    error: c_int,
}

const MPV_RENDER_PARAM_INVALID: c_int = 0;
const MPV_RENDER_PARAM_API_TYPE: c_int = 1;
const MPV_RENDER_PARAM_OPENGL_INIT_PARAMS: c_int = 2;
const MPV_RENDER_PARAM_OPENGL_FBO: c_int = 3;
const MPV_RENDER_PARAM_FLIP_Y: c_int = 4;

#[repr(C)]
struct MpvRenderParam {
    r#type: c_int,
    data: *mut c_void,
}

#[repr(C)]
struct MpvOpenglInitParams {
    get_proc_address: unsafe extern "C" fn(*mut c_void, *const c_char) -> *mut c_void,
    get_proc_address_ctx: *mut c_void,
}

#[repr(C)]
struct MpvOpenglFbo {
    fbo: c_int,
    w: c_int,
    h: c_int,
    internal_format: c_int,
}

#[repr(C)]
struct MpvEvent {
    event_id: c_int,
    error: c_int,
    reply_userdata: u64,
    data: *mut c_void,
}

struct MpvApi {
    _lib: Library,
    mpv_create: unsafe extern "C" fn() -> *mut c_void,
    mpv_initialize: unsafe extern "C" fn(*mut c_void) -> c_int,
    mpv_set_option_string: unsafe extern "C" fn(*mut c_void, *const c_char, *const c_char) -> c_int,
    mpv_command: unsafe extern "C" fn(*mut c_void, *const *const c_char) -> c_int,
    mpv_set_property_string:
        unsafe extern "C" fn(*mut c_void, *const c_char, *const c_char) -> c_int,
    mpv_get_property:
        unsafe extern "C" fn(*mut c_void, *const c_char, c_int, *mut c_void) -> c_int,
    mpv_wait_event: unsafe extern "C" fn(*mut c_void, c_double) -> *const MpvEvent,
    mpv_terminate_destroy: unsafe extern "C" fn(*mut c_void),
    mpv_error_string: unsafe extern "C" fn(c_int) -> *const c_char,
    mpv_render_context_create:
        unsafe extern "C" fn(*mut *mut c_void, *mut c_void, *const MpvRenderParam) -> c_int,
    mpv_render_context_set_update_callback:
        unsafe extern "C" fn(*mut c_void, Option<unsafe extern "C" fn(*mut c_void)>, *mut c_void),
    mpv_render_context_render:
        unsafe extern "C" fn(*mut c_void, *const MpvRenderParam) -> c_int,
    mpv_render_context_free: unsafe extern "C" fn(*mut c_void),
}

impl MpvApi {
    unsafe fn load(path: &str) -> Result<Self, RustStreamError> {
        let lib = Library::new(path)
            .map_err(|e| RustStreamError::ErrorLoading(format!("load {path}: {e}")))?;
        macro_rules! sym {
            ($name:ident, $ty:ty) => {{
                let s = lib
                    .get::<$ty>(concat!(stringify!($name), "\0").as_bytes())
                    .map_err(|e| {
                        RustStreamError::ErrorLoading(format!(
                            "missing symbol {} in {path}: {e}",
                            stringify!($name)
                        ))
                    })?;
                *s
            }};
        }
        let mpv_create = sym!(mpv_create, unsafe extern "C" fn() -> *mut c_void);
        let mpv_initialize = sym!(mpv_initialize, unsafe extern "C" fn(*mut c_void) -> c_int);
        let mpv_set_option_string = sym!(
            mpv_set_option_string,
            unsafe extern "C" fn(*mut c_void, *const c_char, *const c_char) -> c_int
        );
        let mpv_command = sym!(
            mpv_command,
            unsafe extern "C" fn(*mut c_void, *const *const c_char) -> c_int
        );
        let mpv_set_property_string = sym!(
            mpv_set_property_string,
            unsafe extern "C" fn(*mut c_void, *const c_char, *const c_char) -> c_int
        );
        let mpv_get_property = sym!(
            mpv_get_property,
            unsafe extern "C" fn(*mut c_void, *const c_char, c_int, *mut c_void) -> c_int
        );
        let mpv_wait_event = sym!(
            mpv_wait_event,
            unsafe extern "C" fn(*mut c_void, c_double) -> *const MpvEvent
        );
        let mpv_terminate_destroy =
            sym!(mpv_terminate_destroy, unsafe extern "C" fn(*mut c_void));
        let mpv_error_string =
            sym!(mpv_error_string, unsafe extern "C" fn(c_int) -> *const c_char);
        let mpv_render_context_create = sym!(
            mpv_render_context_create,
            unsafe extern "C" fn(*mut *mut c_void, *mut c_void, *const MpvRenderParam) -> c_int
        );
        let mpv_render_context_set_update_callback = sym!(
            mpv_render_context_set_update_callback,
            unsafe extern "C" fn(*mut c_void, Option<unsafe extern "C" fn(*mut c_void)>, *mut c_void)
        );
        let mpv_render_context_render = sym!(
            mpv_render_context_render,
            unsafe extern "C" fn(*mut c_void, *const MpvRenderParam) -> c_int
        );
        let mpv_render_context_free =
            sym!(mpv_render_context_free, unsafe extern "C" fn(*mut c_void));

        Ok(Self {
            _lib: lib,
            mpv_create,
            mpv_initialize,
            mpv_set_option_string,
            mpv_command,
            mpv_set_property_string,
            mpv_get_property,
            mpv_wait_event,
            mpv_terminate_destroy,
            mpv_error_string,
            mpv_render_context_create,
            mpv_render_context_set_update_callback,
            mpv_render_context_render,
            mpv_render_context_free,
        })
    }

    fn err_str(&self, code: c_int) -> String {
        unsafe {
            let ptr = (self.mpv_error_string)(code);
            if ptr.is_null() {
                format!("mpv error {code}")
            } else {
                CStr::from_ptr(ptr).to_string_lossy().into_owned()
            }
        }
    }
}

struct MpvHandle {
    api: Arc<MpvApi>,
    ctx: *mut c_void,
    active_url: Option<String>,
    last_error: Option<String>,
}

// Safety: MpvHandle is only accessed under a Mutex and mpv_handle is thread-safe.
unsafe impl Send for MpvHandle {}

impl Drop for MpvHandle {
    fn drop(&mut self) {
        if !self.ctx.is_null() {
            unsafe { (self.api.mpv_terminate_destroy)(self.ctx) };
            self.ctx = std::ptr::null_mut();
        }
    }
}

impl MpvHandle {
    fn check(&self, code: c_int, op: &str) -> Result<(), RustStreamError> {
        if code < 0 {
            Err(RustStreamError::ErrorLoading(format!(
                "libmpv {op}: {}",
                self.api.err_str(code)
            )))
        } else {
            Ok(())
        }
    }

    fn set_option(&self, name: &str, value: &str) -> Result<(), RustStreamError> {
        let k = cstr(name)?;
        let v = cstr(value)?;
        let rc = unsafe { (self.api.mpv_set_option_string)(self.ctx, k.as_ptr(), v.as_ptr()) };
        self.check(rc, name)
    }

    fn set_property(&self, name: &str, value: &str) -> Result<(), RustStreamError> {
        let k = cstr(name)?;
        let v = cstr(value)?;
        let rc = unsafe { (self.api.mpv_set_property_string)(self.ctx, k.as_ptr(), v.as_ptr()) };
        self.check(rc, name)
    }

    fn command(&self, args: &[&str]) -> Result<(), RustStreamError> {
        let cstrings: Vec<CString> = args.iter().map(|s| cstr(s)).collect::<Result<_, _>>()?;
        let mut ptrs: Vec<*const c_char> = cstrings.iter().map(|s| s.as_ptr()).collect();
        ptrs.push(std::ptr::null());
        let rc = unsafe { (self.api.mpv_command)(self.ctx, ptrs.as_ptr()) };
        self.check(rc, args.first().copied().unwrap_or("command"))
    }

    fn get_double(&self, name: &str) -> Option<f64> {
        let k = cstr(name).ok()?;
        let mut val: c_double = 0.0;
        let rc = unsafe {
            (self.api.mpv_get_property)(
                self.ctx,
                k.as_ptr(),
                MPV_FORMAT_DOUBLE,
                (&mut val as *mut c_double).cast(),
            )
        };
        if rc >= 0 {
            Some(val)
        } else {
            None
        }
    }

    fn get_flag(&self, name: &str) -> Option<bool> {
        let k = cstr(name).ok()?;
        let mut val: c_int = 0;
        let rc = unsafe {
            (self.api.mpv_get_property)(
                self.ctx,
                k.as_ptr(),
                MPV_FORMAT_FLAG,
                (&mut val as *mut c_int).cast(),
            )
        };
        if rc >= 0 {
            Some(val != 0)
        } else {
            None
        }
    }

    fn drain_events(&mut self) {
        loop {
            let ev = unsafe { (self.api.mpv_wait_event)(self.ctx, 0.0) };
            if ev.is_null() {
                break;
            }
            let event_id = unsafe { (*ev).event_id };
            if event_id == MPV_EVENT_NONE {
                break;
            }
            if event_id == MPV_EVENT_END_FILE {
                let data = unsafe { (*ev).data } as *const MpvEventEndFile;
                if !data.is_null() {
                    let end = unsafe { &*data };
                    if end.reason == MPV_END_FILE_REASON_ERROR && end.error < 0 {
                        self.last_error = Some(self.api.err_str(end.error));
                    }
                }
            }
        }
    }
}

fn cstr(s: &str) -> Result<CString, RustStreamError> {
    CString::new(s).map_err(|e| RustStreamError::Parse(format!("interior NUL in string: {e}")))
}

fn candidate_library_names() -> Vec<String> {
    let mut names = Vec::new();
    if let Ok(custom) = std::env::var("RUSTSTREAM_LIBMPV") {
        if !custom.trim().is_empty() {
            names.push(custom);
        }
    }
    #[cfg(target_os = "windows")]
    names.extend(["libmpv-2.dll", "mpv-2.dll", "mpv-1.dll"].map(str::to_string));
    #[cfg(target_os = "macos")]
    names.extend(["libmpv.2.dylib", "libmpv.dylib"].map(str::to_string));
    #[cfg(all(not(target_os = "windows"), not(target_os = "macos")))]
    names.extend(["libmpv.so.2", "libmpv.so"].map(str::to_string));
    names
}

pub(crate) fn format_header_fields(link: &ExtractorLink) -> Option<String> {
    if link.headers.is_empty() {
        return None;
    }
    let fields: Vec<String> = link
        .headers
        .iter()
        .map(|(k, v)| format!("{k}: {v}"))
        .collect();
    Some(fields.join(","))
}

/// In-process `libmpv` player backend loaded dynamically at runtime.
pub struct LibmpvBackend {
    handle: Arc<Mutex<MpvHandle>>,
    embedded: bool,
}

/// Embedded OpenGL render context bound to the host UI's GL context.
pub struct MpvRenderContext {
    api: Arc<MpvApi>,
    ctx: *mut c_void,
    update_cb: *mut Box<dyn Fn() + Send + Sync>,
}

unsafe impl Send for MpvRenderContext {}

impl MpvRenderContext {
    /// Render the current video frame into the given OpenGL FBO.
    pub fn render(&self, fbo: c_int, width: c_int, height: c_int) {
        if self.ctx.is_null() || width <= 0 || height <= 0 {
            return;
        }
        let mut fbo_param = MpvOpenglFbo {
            fbo,
            w: width,
            h: height,
            internal_format: 0,
        };
        let mut flip_y: c_int = 1;
        let params = [
            MpvRenderParam {
                r#type: MPV_RENDER_PARAM_OPENGL_FBO,
                data: (&mut fbo_param as *mut MpvOpenglFbo).cast(),
            },
            MpvRenderParam {
                r#type: MPV_RENDER_PARAM_FLIP_Y,
                data: (&mut flip_y as *mut c_int).cast(),
            },
            MpvRenderParam {
                r#type: MPV_RENDER_PARAM_INVALID,
                data: std::ptr::null_mut(),
            },
        ];
        unsafe {
            (self.api.mpv_render_context_render)(self.ctx, params.as_ptr());
        }
    }
}

impl Drop for MpvRenderContext {
    fn drop(&mut self) {
        if !self.ctx.is_null() {
            unsafe {
                (self.api.mpv_render_context_set_update_callback)(
                    self.ctx,
                    None,
                    std::ptr::null_mut(),
                );
                (self.api.mpv_render_context_free)(self.ctx);
            }
            self.ctx = std::ptr::null_mut();
        }
        if !self.update_cb.is_null() {
            unsafe {
                drop(Box::from_raw(self.update_cb));
            }
            self.update_cb = std::ptr::null_mut();
        }
    }
}

unsafe extern "C" fn gl_get_proc_address(ctx: *mut c_void, name: *const c_char) -> *mut c_void {
    if ctx.is_null() || name.is_null() {
        return std::ptr::null_mut();
    }
    let f = &*(ctx as *const &dyn Fn(&CStr) -> *const c_void);
    let c_name = CStr::from_ptr(name);
    f(c_name) as *mut c_void
}

unsafe extern "C" fn on_mpv_render_update(ctx: *mut c_void) {
    if ctx.is_null() {
        return;
    }
    let cb = &*(ctx as *const Box<dyn Fn() + Send + Sync>);
    cb();
}

impl LibmpvBackend {
    /// Load `libmpv` from `RUSTSTREAM_LIBMPV` or standard system library names.
    pub fn new() -> Result<Self, RustStreamError> {
        Self::new_with_mode(false)
    }

    /// Load `libmpv` configured for embedded OpenGL rendering (`vo=libmpv`, no separate window).
    pub fn new_embedded() -> Result<Self, RustStreamError> {
        Self::new_with_mode(true)
    }

    fn new_with_mode(embedded: bool) -> Result<Self, RustStreamError> {
        let mut last_err = None;
        for name in candidate_library_names() {
            match Self::from_path_with_mode(&name, embedded) {
                Ok(backend) => return Ok(backend),
                Err(e) => last_err = Some(e),
            }
        }
        Err(last_err.unwrap_or_else(|| {
            RustStreamError::ErrorLoading("no libmpv library candidates found".into())
        }))
    }

    /// Load `libmpv` from an explicit shared library path.
    pub fn from_path(path: &str) -> Result<Self, RustStreamError> {
        Self::from_path_with_mode(path, false)
    }

    fn from_path_with_mode(path: &str, embedded: bool) -> Result<Self, RustStreamError> {
        // shortcut: LC_NUMERIC=C env var set; C setlocale not called to avoid libc dep.
        std::env::set_var("LC_NUMERIC", "C");
        let api = Arc::new(unsafe { MpvApi::load(path)? });
        let ctx = unsafe { (api.mpv_create)() };
        if ctx.is_null() {
            return Err(RustStreamError::ErrorLoading("mpv_create returned null".into()));
        }
        let handle = MpvHandle {
            api: Arc::clone(&api),
            ctx,
            active_url: None,
            last_error: None,
        };
        handle.set_option("idle", "yes")?;
        if embedded {
            handle.set_option("vo", "libmpv")?;
        } else {
            handle.set_option("force-window", "no")?;
        }
        handle.set_option("hwdec", "auto")?;
        handle.set_option("keep-open", "yes")?;
        handle.set_option("volume-max", "150")?;
        // CloudStream default subtitle style (§10)
        let _ = handle.set_option("sub-color", "#FFFFFF");
        let _ = handle.set_option("sub-border-color", "#000000");
        let _ = handle.set_option("sub-border-size", "2.5");
        let _ = handle.set_option("sub-back-color", "#00000000");
        let _ = handle.set_option("sub-margin-y", "20");
        let _ = handle.set_option(
            "user-agent",
            "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/120.0.0.0 Safari/537.36",
        );
        let _ = handle.set_option("ytdl", "yes");
        let rc = unsafe { (api.mpv_initialize)(handle.ctx) };
        handle.check(rc, "mpv_initialize")?;
        Ok(Self {
            handle: Arc::new(Mutex::new(handle)),
            embedded,
        })
    }

    /// Create an OpenGL `mpv_render_context` on the current GL thread.
    pub fn create_render_context(
        &self,
        get_proc_address: &dyn Fn(&CStr) -> *const c_void,
        on_update: Box<dyn Fn() + Send + Sync>,
    ) -> Result<MpvRenderContext, RustStreamError> {
        let h = self
            .handle
            .lock()
            .map_err(|_| RustStreamError::ErrorLoading("libmpv lock poisoned".into()))?;
        let api_type = c"opengl";
        let mut init_params = MpvOpenglInitParams {
            get_proc_address: gl_get_proc_address,
            get_proc_address_ctx: (&get_proc_address as *const &dyn Fn(&CStr) -> *const c_void)
                .cast_mut()
                .cast(),
        };
        let params = [
            MpvRenderParam {
                r#type: MPV_RENDER_PARAM_API_TYPE,
                data: api_type.as_ptr().cast_mut().cast(),
            },
            MpvRenderParam {
                r#type: MPV_RENDER_PARAM_OPENGL_INIT_PARAMS,
                data: (&mut init_params as *mut MpvOpenglInitParams).cast(),
            },
            MpvRenderParam {
                r#type: MPV_RENDER_PARAM_INVALID,
                data: std::ptr::null_mut(),
            },
        ];
        let mut render_ctx: *mut c_void = std::ptr::null_mut();
        let rc = unsafe { (h.api.mpv_render_context_create)(&mut render_ctx, h.ctx, params.as_ptr()) };
        h.check(rc, "mpv_render_context_create")?;

        let cb_ptr = Box::into_raw(Box::new(on_update));
        unsafe {
            (h.api.mpv_render_context_set_update_callback)(
                render_ctx,
                Some(on_mpv_render_update),
                cb_ptr.cast(),
            );
        }
        Ok(MpvRenderContext {
            api: Arc::clone(&h.api),
            ctx: render_ctx,
            update_cb: cb_ptr,
        })
    }
}

#[async_trait]
impl PlayerBackend for LibmpvBackend {
    async fn load(
        &self,
        link: &ExtractorLink,
        subtitles: &[SubtitleFile],
    ) -> Result<(), RustStreamError> {
        let link = link.clone();
        let subtitles = subtitles.to_vec();
        let handle = Arc::clone(&self.handle);
        let embedded = self.embedded;
        tokio::task::spawn_blocking(move || {
            let mut h = handle
                .lock()
                .map_err(|_| RustStreamError::ErrorLoading("libmpv lock poisoned".into()))?;
            h.drain_events();
            if !embedded {
                let _ = h.set_property("force-window", "yes");
            }
            if !link.referer.is_empty() {
                h.set_property("referrer", &link.referer)?;
            } else {
                let _ = h.set_property("referrer", "");
            }
            if let Some(headers) = format_header_fields(&link) {
                h.set_property("http-header-fields", &headers)?;
            } else {
                let _ = h.set_property("http-header-fields", "");
            }
            h.command(&["loadfile", &link.url, "replace"])?;
            for sub in &subtitles {
                h.command(&["sub-add", &sub.url])?;
            }
            h.set_property("pause", "no")?;
            h.last_error = None;
            h.active_url = Some(link.url);
            h.drain_events();
            Ok(())
        })
        .await
        .map_err(|e| RustStreamError::ErrorLoading(format!("libmpv task failed: {e}")))?
    }

    async fn send(&self, cmd: PlayerCommand) -> Result<(), RustStreamError> {
        let handle = Arc::clone(&self.handle);
        tokio::task::spawn_blocking(move || {
            let mut h = handle
                .lock()
                .map_err(|_| RustStreamError::ErrorLoading("libmpv lock poisoned".into()))?;
            match cmd {
                PlayerCommand::Play => h.set_property("pause", "no")?,
                PlayerCommand::Pause => h.set_property("pause", "yes")?,
                PlayerCommand::SeekMs(ms) => {
                    let secs = format!("{:.3}", ms as f64 / 1000.0);
                    h.command(&["seek", &secs, "absolute"])?;
                }
                PlayerCommand::SetSpeed(s) => {
                    let val = format!("{s:.3}");
                    h.set_property("speed", &val)?;
                }
                PlayerCommand::SetVolume(v) => {
                    let val = v.min(150).to_string();
                    h.set_property("volume", &val)?;
                }
                PlayerCommand::SetResize(mode) => match mode {
                    crate::ResizeMode::Fit => {
                        h.set_property("panscan", "0.0")?;
                        h.set_property("keepaspect", "yes")?;
                    }
                    crate::ResizeMode::Fill => {
                        h.set_property("panscan", "0.0")?;
                        h.set_property("keepaspect", "no")?;
                    }
                    crate::ResizeMode::Zoom => {
                        h.set_property("keepaspect", "yes")?;
                        h.set_property("panscan", "1.0")?;
                    }
                },
                PlayerCommand::SetSubtitleDelayMs(ms) => {
                    let secs = format!("{:.3}", ms as f64 / 1000.0);
                    h.set_property("sub-delay", &secs)?;
                }
                PlayerCommand::SetSubtitleFontSize(sz) => {
                    let val = sz.clamp(12, 96).to_string();
                    h.set_property("sub-font-size", &val)?;
                }
                PlayerCommand::SetSubtitleMarginY(y) => {
                    let val = y.clamp(0, 300).to_string();
                    h.set_property("sub-margin-y", &val)?;
                }
                PlayerCommand::SetCompressor(enabled) => {
                    let val = if enabled { "lavfi=[acompressor]" } else { "" };
                    let _ = h.set_property("af", val);
                }
                PlayerCommand::CycleAudio => h.command(&["cycle", "aid"])?,
                PlayerCommand::CycleSubtitle => h.command(&["cycle", "sid"])?,
                PlayerCommand::Stop => {
                    h.command(&["stop"])?;
                    let _ = h.set_property("force-window", "no");
                    h.active_url = None;
                }
            }
            h.drain_events();
            Ok(())
        })
        .await
        .map_err(|e| RustStreamError::ErrorLoading(format!("libmpv task failed: {e}")))?
    }

    async fn state(&self) -> PlaybackState {
        let handle = Arc::clone(&self.handle);
        tokio::task::spawn_blocking(move || {
            let Ok(mut h) = handle.lock() else {
                return PlaybackState::default();
            };
            h.drain_events();
            let paused = h.get_flag("pause").unwrap_or(true);
            let pos_s = h.get_double("time-pos").unwrap_or(0.0).max(0.0);
            let dur_s = h.get_double("duration").unwrap_or(0.0).max(0.0);
            let vol = h.get_double("volume").unwrap_or(100.0).clamp(0.0, 150.0) as u8;
            let speed = h.get_double("speed").unwrap_or(1.0) as f32;
            let eof_reached = h.get_flag("eof-reached").unwrap_or(false);
            let buffering = h.get_flag("paused-for-cache").unwrap_or(false);
            let cache_dur_s = h.get_double("demuxer-cache-duration").unwrap_or(0.0).max(0.0);
            let buffered_ms = ((pos_s + cache_dur_s) * 1000.0) as u64;
            let video_width = h.get_double("width").unwrap_or(0.0).max(0.0) as u32;
            let video_height = h.get_double("height").unwrap_or(0.0).max(0.0) as u32;
            let last_error = h.last_error.clone();
            PlaybackState {
                is_playing: h.active_url.is_some() && !paused,
                position_ms: (pos_s * 1000.0) as u64,
                duration_ms: (dur_s * 1000.0) as u64,
                volume: vol,
                speed,
                active_url: h.active_url.clone(),
                eof_reached,
                last_error,
                buffering,
                buffered_ms,
                video_width,
                video_height,
            }
        })
        .await
        .unwrap_or_default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn missing_libmpv_returns_error_loading() {
        let err = LibmpvBackend::from_path("definitely_missing_libmpv_12345.dll")
            .err()
            .expect("expected missing library error");
        assert!(matches!(err, RustStreamError::ErrorLoading(_)));
    }

    #[test]
    fn header_fields_format_matches_mpv() {
        let mut link = ExtractorLink::new("Src", "1080p", "https://cdn.test/a.mp4", false);
        assert_eq!(format_header_fields(&link), None);
        link.headers.insert("User-Agent".into(), "RS/1.0".into());
        assert_eq!(
            format_header_fields(&link).as_deref(),
            Some("User-Agent: RS/1.0")
        );
    }
}
