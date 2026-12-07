use std::ffi::{CStr, CString};
use std::os::raw::c_char;
use std::path::PathBuf;
use std::sync::Arc;

use async_trait::async_trait;
use ruststream_app::{AppController, AppEvent, InstallConfirmer};
use ruststream_player::UnavailablePlayer;
use ruststream_plugins::PluginEntry;
use ruststream_storage::Storage;
use serde::Serialize;
use tokio::runtime::Runtime;

pub struct RustStreamHandle {
    rt: Runtime,
    controller: AppController,
}

// iOS UI confirms installation in Swift before dispatching InstallPlugin.
struct AlwaysAllowConfirmer;

#[async_trait]
impl InstallConfirmer for AlwaysAllowConfirmer {
    async fn confirm_install(&self, _entry: &PluginEntry) -> bool {
        true
    }
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
enum FfiResponse<T> {
    Ok(T),
    Error(String),
}

fn to_c_string(s: String) -> *mut c_char {
    match CString::new(s) {
        Ok(c) => c.into_raw(),
        Err(_) => CString::new(r#"{"error":"interior nul byte"}"#)
            .unwrap()
            .into_raw(),
    }
}

fn json_err(msg: impl ToString) -> *mut c_char {
    to_c_string(
        serde_json::to_string(&FfiResponse::<()>::Error(msg.to_string()))
            .unwrap_or_else(|_| r#"{"error":"serialization failed"}"#.into()),
    )
}

/// Initialize the RustStream core in `data_dir` (creates `ruststream.db` and `plugins/`).
/// Returns null on failure.
#[no_mangle]
pub extern "C" fn ruststream_app_new(data_dir: *const c_char) -> *mut RustStreamHandle {
    if data_dir.is_null() {
        return std::ptr::null_mut();
    }
    let Ok(dir_str) = (unsafe { CStr::from_ptr(data_dir) }).to_str() else {
        return std::ptr::null_mut();
    };
    let base = PathBuf::from(dir_str);
    if std::fs::create_dir_all(&base).is_err() {
        return std::ptr::null_mut();
    }
    let plugins_dir = base.join("plugins");
    let _ = std::fs::create_dir_all(&plugins_dir);

    let Ok(rt) = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
    else {
        return std::ptr::null_mut();
    };

    let Ok(storage) = Storage::open(base.join("ruststream.db")) else {
        return std::ptr::null_mut();
    };
    let player = Arc::new(UnavailablePlayer::default());
    let Ok(controller) = rt.block_on(AppController::new_with_plugins_dir(
        Arc::new(storage),
        player,
        plugins_dir,
    )) else {
        return std::ptr::null_mut();
    };

    let controller = controller.with_install_confirmer(Arc::new(AlwaysAllowConfirmer));
    Box::into_raw(Box::new(RustStreamHandle { rt, controller }))
}

/// Return current `AppState` wrapped as `{"ok": ...}` JSON. Caller must free with `ruststream_string_free`.
#[no_mangle]
pub extern "C" fn ruststream_app_state(handle: *mut RustStreamHandle) -> *mut c_char {
    if handle.is_null() {
        return json_err("null handle");
    }
    let h = unsafe { &*handle };
    let state = h.controller.subscribe().borrow().clone();
    match serde_json::to_string(&FfiResponse::Ok(state)) {
        Ok(s) => to_c_string(s),
        Err(e) => json_err(e),
    }
}

/// Dispatch an `AppEvent` JSON string and return `{"ok": AppState}` or `{"error": "..."}`.
/// Caller must free the returned string with `ruststream_string_free`.
#[no_mangle]
pub extern "C" fn ruststream_app_dispatch(
    handle: *mut RustStreamHandle,
    event_json: *const c_char,
) -> *mut c_char {
    if handle.is_null() || event_json.is_null() {
        return json_err("null argument");
    }
    let h = unsafe { &*handle };
    let Ok(raw) = (unsafe { CStr::from_ptr(event_json) }).to_str() else {
        return json_err("invalid utf-8 event");
    };
    let event: AppEvent = match serde_json::from_str(raw) {
        Ok(ev) => ev,
        Err(e) => return json_err(format!("invalid event json: {e}")),
    };
    match h.rt.block_on(h.controller.dispatch(event)) {
        Ok(state) => match serde_json::to_string(&FfiResponse::Ok(state)) {
            Ok(s) => to_c_string(s),
            Err(e) => json_err(e),
        },
        Err(e) => json_err(e),
    }
}

/// Free a string returned by `ruststream_app_state` or `ruststream_app_dispatch`.
#[no_mangle]
pub extern "C" fn ruststream_string_free(ptr: *mut c_char) {
    if !ptr.is_null() {
        unsafe { drop(CString::from_raw(ptr)) };
    }
}

/// Free a handle created by `ruststream_app_new`.
#[no_mangle]
pub extern "C" fn ruststream_app_free(handle: *mut RustStreamHandle) {
    if !handle.is_null() {
        unsafe { drop(Box::from_raw(handle)) };
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ffi_lifecycle_roundtrip() {
        let dir = std::env::temp_dir().join(format!("ruststream_ffi_test_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let c_dir = CString::new(dir.to_string_lossy().as_ref()).unwrap();

        let handle = ruststream_app_new(c_dir.as_ptr());
        assert!(!handle.is_null(), "handle should initialize");

        let state_ptr = ruststream_app_state(handle);
        let state_str = unsafe { CStr::from_ptr(state_ptr) }.to_str().unwrap();
        assert!(state_str.contains(r#""ok":"#), "unexpected state: {state_str}");
        ruststream_string_free(state_ptr);

        let ev = CString::new(r#"{"type":"search","query":"test","page":1}"#).unwrap();
        let res_ptr = ruststream_app_dispatch(handle, ev.as_ptr());
        let res_str = unsafe { CStr::from_ptr(res_ptr) }.to_str().unwrap();
        assert!(res_str.contains(r#""ok":"#), "unexpected dispatch: {res_str}");
        ruststream_string_free(res_ptr);

        ruststream_app_free(handle);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
