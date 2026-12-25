use std::ffi::{CStr, CString};
use std::os::raw::{c_char, c_double, c_int, c_void};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::Duration;

use async_trait::async_trait;
use libloading::Library;
use ruststream_core::error::RustStreamError;
use ruststream_core::models::{ExtractorLink, SubtitleFile};
use tokio::sync::broadcast;

use crate::{
    validate_header_kv, LoadOptions, MediaTrack, PlaybackState, PlayerBackend, PlayerCommand,
    PlayerEvent, VideoChapter,
};

const MPV_FORMAT_FLAG: c_int = 3;
const MPV_FORMAT_DOUBLE: c_int = 5;
const MPV_EVENT_NONE: c_int = 0;
const MPV_EVENT_SHUTDOWN: c_int = 1;
const MPV_EVENT_START_FILE: c_int = 6;
const MPV_EVENT_END_FILE: c_int = 7;
const MPV_EVENT_FILE_LOADED: c_int = 8;
const MPV_END_FILE_REASON_EOF: c_int = 0;
const MPV_END_FILE_REASON_ERROR: c_int = 4;
const DEFAULT_USER_AGENT: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/120.0.0.0 Safari/537.36";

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
    mpv_get_property_string:
        unsafe extern "C" fn(*mut c_void, *const c_char) -> *mut c_char,
    mpv_free: unsafe extern "C" fn(*mut c_void),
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
        let mpv_get_property_string = sym!(
            mpv_get_property_string,
            unsafe extern "C" fn(*mut c_void, *const c_char) -> *mut c_char
        );
        let mpv_free = sym!(mpv_free, unsafe extern "C" fn(*mut c_void));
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
            mpv_get_property_string,
            mpv_free,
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
    shutdown: Arc<AtomicBool>,
    event_thread: Option<JoinHandle<()>>,
}

// Safety: MpvHandle is only accessed under a Mutex and mpv_handle is thread-safe.
unsafe impl Send for MpvHandle {}

impl Drop for MpvHandle {
    fn drop(&mut self) {
        self.shutdown.store(true, Ordering::SeqCst);
        if let Some(t) = self.event_thread.take() {
            let _ = t.join();
        }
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

    fn get_string(&self, name: &str) -> Option<String> {
        let k = cstr(name).ok()?;
        let ptr = unsafe { (self.api.mpv_get_property_string)(self.ctx, k.as_ptr()) };
        if ptr.is_null() {
            return None;
        }
        let s = unsafe { CStr::from_ptr(ptr).to_string_lossy().into_owned() };
        unsafe { (self.api.mpv_free)(ptr.cast()) };
        Some(s)
    }
}

pub(crate) fn parse_chapter_list(json: &str, duration_ms: u64) -> Vec<VideoChapter> {
    let Ok(items) = serde_json::from_str::<Vec<serde_json::Value>>(json) else {
        return Vec::new();
    };
    let raw: Vec<(String, u64)> = items
        .into_iter()
        .filter_map(|v| {
            let time_s = v.get("time")?.as_f64()?.max(0.0);
            let title = v
                .get("title")
                .and_then(|x| x.as_str())
                .map(str::trim)
                .unwrap_or("")
                .to_string();
            Some((title, (time_s * 1000.0) as u64))
        })
        .collect();
    raw.iter()
        .enumerate()
        .map(|(i, (title, start_ms))| {
            let end_ms = raw
                .get(i + 1)
                .map(|(_, next)| *next)
                .unwrap_or(duration_ms.max(*start_ms));
            VideoChapter {
                title: title.clone(),
                start_ms: *start_ms,
                end_ms,
            }
        })
        .collect()
}

pub(crate) fn parse_track_list(json: &str) -> Vec<MediaTrack> {
    let Ok(items) = serde_json::from_str::<Vec<serde_json::Value>>(json) else {
        return Vec::new();
    };
    items
        .into_iter()
        .filter_map(|v| {
            let id = v.get("id")?.as_i64()?;
            let track_type = v.get("type")?.as_str()?.to_string();
            let str_field = |k: &str| {
                v.get(k)
                    .and_then(|x| x.as_str())
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(ToOwned::to_owned)
            };
            let u32_field = |k: &str| v.get(k).and_then(|x| x.as_u64()).map(|n| n as u32);
            Some(MediaTrack {
                id,
                track_type,
                title: str_field("title"),
                lang: str_field("lang"),
                codec: str_field("codec"),
                width: u32_field("demux-w"),
                height: u32_field("demux-h"),
                channels: u32_field("demux-channel-count"),
                selected: v.get("selected").and_then(|x| x.as_bool()).unwrap_or(false),
                external: v.get("external").and_then(|x| x.as_bool()).unwrap_or(false),
            })
        })
        .collect()
}

struct EventCtx(*mut c_void);
unsafe impl Send for EventCtx {}

fn spawn_event_thread(
    api: Arc<MpvApi>,
    ctx: *mut c_void,
    shutdown: Arc<AtomicBool>,
    last_error: Arc<Mutex<Option<String>>>,
    events_tx: broadcast::Sender<PlayerEvent>,
) -> JoinHandle<()> {
    let ev_ctx = EventCtx(ctx);
    std::thread::spawn(move || {
        let ev_ctx = ev_ctx;
        let mut in_load = false;
        while !shutdown.load(Ordering::SeqCst) {
            let ev = unsafe { (api.mpv_wait_event)(ev_ctx.0, 0.25) };
            if ev.is_null() {
                continue;
            }
            let event_id = unsafe { (*ev).event_id };
            match event_id {
                MPV_EVENT_NONE => {}
                MPV_EVENT_SHUTDOWN => break,
                MPV_EVENT_START_FILE => {
                    in_load = true;
                }
                MPV_EVENT_FILE_LOADED => {
                    in_load = false;
                    let _ = events_tx.send(PlayerEvent::Loaded);
                }
                MPV_EVENT_END_FILE => {
                    let data = unsafe { (*ev).data } as *const MpvEventEndFile;
                    if !data.is_null() {
                        let end = unsafe { &*data };
                        if end.reason == MPV_END_FILE_REASON_ERROR && end.error < 0 {
                            let err = api.err_str(end.error);
                            if let Ok(mut guard) = last_error.lock() {
                                *guard = Some(err.clone());
                            }
                            if in_load {
                                in_load = false;
                                let _ = events_tx.send(PlayerEvent::Failed(err.clone()));
                            }
                            let _ = events_tx.send(PlayerEvent::Ended {
                                reason_error: Some(err),
                            });
                        } else if end.reason == MPV_END_FILE_REASON_EOF {
                            if in_load {
                                in_load = false;
                                let _ = events_tx.send(PlayerEvent::Failed(
                                    "stream ended before loading".into(),
                                ));
                            }
                            let _ = events_tx.send(PlayerEvent::Ended { reason_error: None });
                        }
                    }
                }
                _ => {}
            }
        }
    })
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

pub(crate) fn prepare_load_properties(
    link: &ExtractorLink,
) -> Result<(String, String, Vec<String>), RustStreamError> {
    let mut user_agent = DEFAULT_USER_AGENT.to_string();
    let mut referer = link.referer.clone();
    let mut header_fields = Vec::new();
    for (k, v) in &link.headers {
        validate_header_kv(k, v)?;
        if k.eq_ignore_ascii_case("user-agent") {
            user_agent = v.clone();
        } else if k.eq_ignore_ascii_case("referer") {
            if referer.is_empty() {
                referer = v.clone();
            }
        } else {
            header_fields.push(format!("{k}: {v}"));
        }
    }
    if !referer.is_empty() {
        validate_header_kv("Referer", &referer)?;
    }
    Ok((user_agent, referer, header_fields))
}

/// In-process `libmpv` player backend loaded dynamically at runtime.
pub struct LibmpvBackend {
    handle: Arc<Mutex<MpvHandle>>,
    embedded: bool,
    last_error: Arc<Mutex<Option<String>>>,
    events_tx: broadcast::Sender<PlayerEvent>,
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
        let shutdown = Arc::new(AtomicBool::new(false));
        let last_error = Arc::new(Mutex::new(None));
        let (events_tx, _) = broadcast::channel(64);
        let mut handle = MpvHandle {
            api: Arc::clone(&api),
            ctx,
            active_url: None,
            shutdown: Arc::clone(&shutdown),
            event_thread: None,
        };
        handle.set_option("idle", "yes")?;
        if embedded {
            handle.set_option("vo", "libmpv")?;
            // Use copy-back hwdec for embedded OpenGL (`vo=libmpv`) to avoid broken
            // zero-copy D3D11/WGL interop (pink/green screen) on Windows GPUs.
            handle.set_option("hwdec", "auto-copy")?;
            // Convert >8-bit pixel formats (e.g. yuv420p10/p010) to 8-bit yuv420p
            // before GL upload; no-op for 8-bit yuv420p, avoids broken 16-bit
            // texture sampling (magenta/purple screen) on OpenGL ES drivers.
            let _ = handle.set_option("vf", "format=yuv420p");
        } else {
            handle.set_option("force-window", "no")?;
            handle.set_option("hwdec", "auto")?;
        }
        handle.set_option("keep-open", "yes")?;
        handle.set_option("volume-max", "150")?;
        // CloudStream default subtitle style (§10)
        let _ = handle.set_option("sub-color", "#FFFFFF");
        let _ = handle.set_option("sub-border-color", "#000000");
        let _ = handle.set_option("sub-border-size", "2.5");
        let _ = handle.set_option("sub-back-color", "#00000000");
        let _ = handle.set_option("sub-margin-y", "20");
        let _ = handle.set_option("user-agent", DEFAULT_USER_AGENT);
        let _ = handle.set_option("ytdl", "no");
        let rc = unsafe { (api.mpv_initialize)(handle.ctx) };
        handle.check(rc, "mpv_initialize")?;
        handle.event_thread = Some(spawn_event_thread(
            Arc::clone(&api),
            handle.ctx,
            shutdown,
            Arc::clone(&last_error),
            events_tx.clone(),
        ));
        Ok(Self {
            handle: Arc::new(Mutex::new(handle)),
            embedded,
            last_error,
            events_tx,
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
    async fn load_with_options(
        &self,
        link: &ExtractorLink,
        subtitles: &[SubtitleFile],
        opts: LoadOptions,
    ) -> Result<(), RustStreamError> {
        let (user_agent, referer, header_fields) = prepare_load_properties(link)?;
        let mut rx = self.events_tx.subscribe();
        let url = link.url.clone();
        let handle = Arc::clone(&self.handle);
        let last_error = Arc::clone(&self.last_error);
        let embedded = self.embedded;

        tokio::task::spawn_blocking(move || {
            let mut h = handle
                .lock()
                .map_err(|_| RustStreamError::ErrorLoading("libmpv lock poisoned".into()))?;
            if let Ok(mut guard) = last_error.lock() {
                *guard = None;
            }
            if !embedded {
                let _ = h.set_property("force-window", "yes");
            }
            let _ = h.set_property("ytdl", "no");
            h.set_property("user-agent", &user_agent)?;
            h.set_property("referrer", &referer)?;
            h.set_property("http-header-fields", "")?;
            for field in &header_fields {
                h.command(&["change-list", "http-header-fields", "append", field])?;
            }
            h.command(&["loadfile", &url, "replace"])?;
            h.active_url = Some(url);
            Ok::<_, RustStreamError>(())
        })
        .await
        .map_err(|e| RustStreamError::ErrorLoading(format!("libmpv task failed: {e}")))??;

        let wait_res = tokio::time::timeout(Duration::from_secs(20), async {
            loop {
                match rx.recv().await {
                    Ok(PlayerEvent::Loaded) => return Ok(()),
                    Ok(PlayerEvent::Failed(err)) => {
                        return Err(RustStreamError::ErrorLoading(format!("libmpv load failed: {err}")));
                    }
                    Ok(PlayerEvent::Ended { .. }) => {}
                    Err(broadcast::error::RecvError::Lagged(_)) => continue,
                    Err(broadcast::error::RecvError::Closed) => {
                        return Err(RustStreamError::ErrorLoading("libmpv event stream closed".into()));
                    }
                }
            }
        })
        .await;

        match wait_res {
            Ok(Ok(())) => {}
            Ok(Err(e)) => {
                if let Ok(mut h) = self.handle.lock() {
                    h.active_url = None;
                }
                return Err(e);
            }
            Err(_) => {
                let handle = Arc::clone(&self.handle);
                let _ = tokio::task::spawn_blocking(move || {
                    if let Ok(mut h) = handle.lock() {
                        let _ = h.command(&["stop"]);
                        h.active_url = None;
                    }
                })
                .await;
                return Err(RustStreamError::ErrorLoading("libmpv load timed out".into()));
            }
        }

        let subtitles = subtitles.to_vec();
        let audio_tracks = link.audio_tracks.clone();
        let handle = Arc::clone(&self.handle);
        let start_ms = opts.start_ms;
        tokio::task::spawn_blocking(move || {
            let h = handle
                .lock()
                .map_err(|_| RustStreamError::ErrorLoading("libmpv lock poisoned".into()))?;
            for sub in &subtitles {
                let lang = sub.lang.trim();
                let title = if lang.is_empty() { "External" } else { lang };
                let res = if lang.is_empty() {
                    h.command(&["sub-add", &sub.url, "auto", title])
                } else {
                    h.command(&["sub-add", &sub.url, "auto", title, lang])
                };
                if let Err(e) = res {
                    eprintln!("subtitle load warning: {e}");
                }
            }
            for a in &audio_tracks {
                let lang = a.lang.as_deref().unwrap_or_default();
                if let Err(e) = h.command(&["audio-add", &a.url, "auto", lang, lang]) {
                    eprintln!("audio track warning: {e}");
                }
            }
            if start_ms > 0 {
                let secs = format!("{:.3}", start_ms as f64 / 1000.0);
                let _ = h.command(&["seek", &secs, "absolute"]);
            }
            h.set_property("pause", "no")?;
            Ok(())
        })
        .await
        .map_err(|e| RustStreamError::ErrorLoading(format!("libmpv task failed: {e}")))?
    }

    async fn send(&self, cmd: PlayerCommand) -> Result<(), RustStreamError> {
        let handle = Arc::clone(&self.handle);
        let embedded = self.embedded;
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
                PlayerCommand::SetHwdec(enabled) => {
                    let val = if !enabled {
                        "no"
                    } else if embedded {
                        "auto-copy"
                    } else {
                        "auto"
                    };
                    let _ = h.set_property("hwdec", val);
                }
                PlayerCommand::SetAudioTrack(id) => {
                    let val = id.map(|i| i.to_string()).unwrap_or_else(|| "no".into());
                    h.set_property("aid", &val)?;
                }
                PlayerCommand::SetSubtitleTrack(id) => {
                    let val = id.map(|i| i.to_string()).unwrap_or_else(|| "no".into());
                    h.set_property("sid", &val)?;
                }
                PlayerCommand::SetVideoTrack(id) => {
                    let val = id.map(|i| i.to_string()).unwrap_or_else(|| "auto".into());
                    h.set_property("vid", &val)?;
                }
                PlayerCommand::AddTrack { audio, url, title, lang } => {
                    let cmd = if audio { "audio-add" } else { "sub-add" };
                    h.command(&[cmd, &url, "select", &title, &lang])?;
                }
                PlayerCommand::SetProperties(list) => {
                    for (name, value) in list {
                        // Older mpv versions lack some of these; the rest still apply.
                        if let Err(e) = h.set_property(name, &value) {
                            eprintln!("player setting ignored: {e}");
                        }
                    }
                }
                PlayerCommand::Stop => {
                    h.command(&["stop"])?;
                    let _ = h.set_property("force-window", "no");
                    h.active_url = None;
                }
            }
            Ok(())
        })
        .await
        .map_err(|e| RustStreamError::ErrorLoading(format!("libmpv task failed: {e}")))?
    }

    async fn state(&self) -> PlaybackState {
        let handle = Arc::clone(&self.handle);
        let last_err = Arc::clone(&self.last_error);
        tokio::task::spawn_blocking(move || {
            let Ok(h) = handle.lock() else {
                return PlaybackState::default();
            };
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
            let duration_ms = (dur_s * 1000.0) as u64;
            let tracks = h
                .get_string("track-list")
                .map(|j| parse_track_list(&j))
                .unwrap_or_default();
            let chapters = h
                .get_string("chapter-list")
                .map(|j| parse_chapter_list(&j, duration_ms))
                .unwrap_or_default();
            let last_error = last_err.lock().ok().and_then(|g| g.clone());
            PlaybackState {
                is_playing: h.active_url.is_some() && !paused,
                position_ms: (pos_s * 1000.0) as u64,
                duration_ms,
                volume: vol,
                speed,
                active_url: h.active_url.clone(),
                eof_reached,
                last_error,
                buffering,
                buffered_ms,
                video_width,
                video_height,
                tracks,
                chapters,
            }
        })
        .await
        .unwrap_or_default()
    }

    fn events(&self) -> broadcast::Receiver<PlayerEvent> {
        self.events_tx.subscribe()
    }
}

/// A second, invisible player that takes still frames for the seek bar.
pub struct FrameGrabber {
    backend: LibmpvBackend,
    url: tokio::sync::Mutex<Option<String>>,
}

impl FrameGrabber {
    pub fn new() -> Result<Self, RustStreamError> {
        let backend = LibmpvBackend::new_embedded()?;
        if let Ok(h) = backend.handle.lock() {
            for (name, value) in [
                ("vo", "null"),
                ("ao", "null"),
                ("aid", "no"),
                ("sid", "no"),
                ("hwdec", "no"),
                ("vf", "scale=240:-2"),
                ("demuxer-max-bytes", "4MiB"),
                ("demuxer-readahead-secs", "0"),
                ("screenshot-format", "jpg"),
                ("screenshot-jpeg-quality", "75"),
            ] {
                h.set_property(name, value)?;
            }
        }
        Ok(Self { backend, url: tokio::sync::Mutex::new(None) })
    }

    /// Write the key frame nearest to `position_ms` to `out`, a `.jpg` path.
    pub async fn grab(
        &self,
        link: &ExtractorLink,
        position_ms: u64,
        out: &std::path::Path,
    ) -> Result<(), RustStreamError> {
        let mut url = self.url.lock().await;
        if url.as_deref() != Some(&link.url) {
            *url = None;
            let video = ExtractorLink { audio_tracks: Vec::new(), ..link.clone() };
            self.backend.load(&video, &[]).await?;
            self.backend.send(PlayerCommand::Pause).await?;
            *url = Some(link.url.clone());
        }
        let out = out.to_string_lossy().into_owned();
        let handle = Arc::clone(&self.backend.handle);
        tokio::task::spawn_blocking(move || {
            let h = handle.lock().map_err(|_| RustStreamError::ErrorLoading("libmpv lock poisoned".into()))?;
            h.command(&["seek", &format!("{:.3}", position_ms as f64 / 1000.0), "absolute+keyframes"])?;
            // `seeking` turns true with the command and false once the new frame is there.
            for _ in 0..200 {
                std::thread::sleep(Duration::from_millis(20));
                if h.get_flag("seeking") == Some(false) {
                    return h.command(&["screenshot-to-file", &out, "video"]);
                }
            }
            Err(RustStreamError::ErrorLoading("no preview frame in time".into()))
        })
        .await
        .map_err(|e| RustStreamError::ErrorLoading(e.to_string()))?
    }

    /// Close the stream, so that it stops using the network.
    pub async fn close(&self) {
        *self.url.lock().await = None;
        let _ = self.backend.send(PlayerCommand::Stop).await;
    }
}

#[cfg(test)]
mod tests {
    /// Needs libmpv and ffmpeg, so it runs only when asked for:
    /// `RUSTSTREAM_LIBMPV=... RUSTSTREAM_TEST_VIDEO=... cargo test -p ruststream-player -- --ignored`
    #[tokio::test]
    #[ignore]
    async fn grabs_a_frame_and_adds_tracks_with_real_libmpv() {
        let video = std::env::var("RUSTSTREAM_TEST_VIDEO").unwrap();
        let link = ExtractorLink::new("t", "t", video, false);
        let out = std::env::temp_dir().join(format!("rs_frame_{}.jpg", std::process::id()));
        let grabber = FrameGrabber::new().unwrap();
        for position in [2_000, 6_000] {
            let _ = std::fs::remove_file(&out);
            grabber.grab(&link, position, &out).await.unwrap();
            assert!(std::fs::read(&out).unwrap().starts_with(&[0xff, 0xd8]));
        }
        grabber.close().await;

        let sub = std::env::temp_dir().join(format!("rs_sub_{}.srt", std::process::id()));
        std::fs::write(&sub, "1\n00:00:00,000 --> 00:00:09,000\nHi\n").unwrap();
        let player = &grabber.backend;
        player.load(&link, &[]).await.unwrap();
        let add = PlayerCommand::AddTrack {
            audio: false,
            url: sub.to_string_lossy().into_owned(),
            title: "Mine".into(),
            lang: "en".into(),
        };
        player.send(add).await.unwrap();
        let tracks = player.state().await.tracks;
        assert!(tracks.iter().any(|t| t.track_type == "sub" && t.title.as_deref() == Some("Mine")), "{tracks:?}");
        let _ = (std::fs::remove_file(&out), std::fs::remove_file(&sub));
    }

    use super::*;

    #[test]
    fn missing_libmpv_returns_error_loading() {
        let err = LibmpvBackend::from_path("definitely_missing_libmpv_12345.dll")
            .err()
            .expect("expected missing library error");
        assert!(matches!(err, RustStreamError::ErrorLoading(_)));
    }

    #[test]
    fn prepare_load_properties_handles_ua_referer_commas_and_rejects_crlf() {
        let mut link = ExtractorLink::new("Src", "1080p", "https://cdn.test/a.mp4", false);
        link.headers.insert(
            "user-agent".into(),
            "Mozilla/5.0 (Windows NT 10.0; Win64; x64) (KHTML, like Gecko)".into(),
        );
        link.headers.insert("Accept".into(), "a, b".into());
        let (ua, referer, fields) = prepare_load_properties(&link).unwrap();
        assert!(ua.contains("(KHTML, like Gecko)"));
        assert_eq!(referer, "");
        assert_eq!(fields, vec!["Accept: a, b"]);

        link.headers.insert("X-Bad".into(), "foo\r\nbar".into());
        assert!(prepare_load_properties(&link).is_err());
    }

    #[test]
    fn parse_track_list_extracts_video_audio_and_sub_tracks() {
        let json = r#"[
            {"id":1,"type":"video","codec":"h264","demux-w":1920,"demux-h":1080,"selected":true},
            {"id":1,"type":"audio","lang":"jpn","codec":"aac","demux-channel-count":2,"selected":true},
            {"id":2,"type":"sub","lang":"eng","title":"English","external":true,"selected":false}
        ]"#;
        let tracks = parse_track_list(json);
        assert_eq!(tracks.len(), 3);
        assert_eq!(tracks[0].width, Some(1920));
        assert_eq!(tracks[1].lang.as_deref(), Some("jpn"));
        assert_eq!(tracks[1].channels, Some(2));
        assert!(tracks[2].external);
        assert!(!tracks[2].selected);
    }

    #[test]
    fn parse_chapter_list_computes_start_and_end_ms() {
        let json = r#"[
            {"title":"Opening","time":90.0},
            {"title":"Episode","time":180.0}
        ]"#;
        let chapters = parse_chapter_list(json, 1440_000);
        assert_eq!(chapters.len(), 2);
        assert_eq!(chapters[0].title, "Opening");
        assert_eq!(chapters[0].start_ms, 90_000);
        assert_eq!(chapters[0].end_ms, 180_000);
        assert_eq!(chapters[1].end_ms, 1440_000);
    }
}
