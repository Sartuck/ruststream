// No console window behind the released app; debug builds keep it for logs.
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod catalog;
#[cfg(windows)]
mod challenge;
mod episodes;
mod ext;
mod lang;
mod spec;
mod theme;

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use catalog::SampleCatalog;
use ruststream_app::{AppController, AppEvent, AppState, InstallConfirmer};
use ruststream_core::error::RustStreamError;
use ruststream_http::client::{HttpClient, HttpConfig};
use ruststream_player::libmpv::MpvRenderContext;
use ruststream_core::models::LoadResponse;
use ruststream_player::{LibmpvBackend, PlayerBackend, PlayerCommand, UnavailablePlayer};
use ruststream_plugins::{safe_plugin_name, PluginEntry};
use ruststream_storage::{AccentColor, AppLayout, BaseTheme, PlayerResize, Settings, Storage, WatchStatus};
use slint::{ComponentHandle, Image, Model, ModelRc, Rgba8Pixel, SharedPixelBuffer, SharedString, VecModel};

slint::include_modules!();

struct UiInstallConfirmer {
    ui_weak: Mutex<Option<slint::Weak<AppWindow>>>,
    pending: Mutex<Option<tokio::sync::oneshot::Sender<bool>>>,
}

impl UiInstallConfirmer {
    fn new() -> Self {
        Self {
            ui_weak: Mutex::new(None),
            pending: Mutex::new(None),
        }
    }

    fn respond(&self, accepted: bool) {
        if let Some(tx) = self.pending.lock().unwrap().take() {
            let _ = tx.send(accepted);
        }
    }
}

#[async_trait]
impl InstallConfirmer for UiInstallConfirmer {
    async fn confirm_install(&self, entry: &PluginEntry) -> bool {
        let Some(weak) = self.ui_weak.lock().unwrap().clone() else {
            return false;
        };
        let (tx, rx) = tokio::sync::oneshot::channel();
        if let Some(prev) = self.pending.lock().unwrap().replace(tx) {
            let _ = prev.send(false);
        }
        let name = entry.name.clone();
        let version = entry.version.to_string();
        let url = entry.url.clone();
        let sha256 = entry.sha256.clone().unwrap_or_else(|| "<missing>".into());
        let domains = if entry.permissions.allowed_domains.is_empty() {
            "none".to_string()
        } else {
            entry.permissions.allowed_domains.join(", ")
        };
        let perms = format!(
            "Cookies: {}  ·  Storage: {}",
            if entry.permissions.allow_cookies { "Allowed" } else { "Off" },
            if entry.permissions.allow_storage { "Allowed" } else { "Off" },
        );
        if slint::invoke_from_event_loop(move || {
            if let Some(ui) = weak.upgrade() {
                ui.set_confirm_install_name(name.into());
                ui.set_confirm_install_version(version.into());
                ui.set_confirm_install_url(url.into());
                ui.set_confirm_install_sha256(sha256.into());
                ui.set_confirm_install_domains(domains.into());
                ui.set_confirm_install_perms(perms.into());
                ui.set_confirm_install_open(true);
            }
        })
        .is_err()
        {
            return false;
        }
        rx.await.unwrap_or(false)
    }
}

fn apply_theme(ui: &AppWindow, settings: &Settings) {
    lang::select(&settings.language);
    ui.global::<Tr>().set_language(settings.language.clone().into());
    let sys_dark = true;
    let p = theme::palette_for(settings.theme, settings.accent, sys_dark);
    let t = ui.global::<Theme>();
    t.set_bg(p.bg.to_slint());
    t.set_surface(p.surface.to_slint());
    t.set_nav_bg(p.nav_bg.to_slint());
    t.set_elevated(p.elevated.to_slint());
    t.set_primary(p.primary.to_slint());
    t.set_primary_dark(p.primary_dark.to_slint());
    t.set_on_primary(p.on_primary.to_slint());
    t.set_ongoing(p.ongoing.to_slint());
    t.set_text(p.text.to_slint());
    t.set_muted(p.muted.to_slint());
    t.set_icon(p.icon.to_slint());
    t.set_border(p.border.0.to_slint_alpha(p.border.1));

    let theme_idx = BaseTheme::ALL
        .iter()
        .position(|&b| b == settings.theme)
        .unwrap_or(0) as i32;
    let accent_idx = AccentColor::ALL
        .iter()
        .position(|&a| a == settings.accent)
        .unwrap_or(0) as i32;
    ui.set_selected_theme(theme_idx);
    ui.set_selected_accent(accent_idx);
    ui.set_setting_autoplay_next(settings.autoplay_next);
    ui.set_setting_hwdec(settings.hwdec);
    ui.set_setting_doh(settings.doh_provider.clone().into());
    ui.set_setting_profile(settings.active_profile.clone().into());
    ui.set_setting_layout(format!("{:?}", settings.layout).into());
    ui.set_setting_sub_size(settings.sub_font_size.to_string().into());
    ui.set_setting_resize_default(format!("{:?}", settings.resize_mode).into());
    ui.set_setting_speed_default(format!("{:.2}x", settings.playback_speed).into());
    ui.set_setting_double_tap_secs(settings.double_tap_seek_secs as i32);
    ui.set_setting_swipe_gestures(settings.swipe_gestures_enabled);
    ui.set_setting_double_tap_seek(settings.double_tap_seek_enabled);
    ui.set_player_resize_text(format!("{:?}", settings.resize_mode).into());
    ui.set_show_setup(!settings.setup_completed);
}

/// Applies one change from the settings screen: switches flip, pick lists send the new value.
/// Returns false, changing nothing, for an unknown key or a value that does not parse.
fn change_setting(settings: &mut Settings, key: &str, value: &str) -> bool {
    match key {
        "autoplay" => settings.autoplay_next = !settings.autoplay_next,
        "hwdec" => settings.hwdec = !settings.hwdec,
        "swipe" => settings.swipe_gestures_enabled = !settings.swipe_gestures_enabled,
        "doubletap" => settings.double_tap_seek_enabled = !settings.double_tap_seek_enabled,
        "doh" => settings.doh_provider = value.into(),
        "layout" => {
            settings.layout = match value {
                "Auto" => AppLayout::Auto,
                "Desktop" => AppLayout::Desktop,
                "Tv" => AppLayout::Tv,
                _ => return false,
            }
        }
        "resize" => {
            settings.resize_mode = match value {
                "Fit" => PlayerResize::Fit,
                "Fill" => PlayerResize::Fill,
                "Zoom" => PlayerResize::Zoom,
                _ => return false,
            }
        }
        "subsize" => match value.parse() {
            Ok(v) => settings.sub_font_size = v,
            Err(_) => return false,
        },
        "seeksecs" => match value.parse() {
            Ok(v) => settings.double_tap_seek_secs = v,
            Err(_) => return false,
        },
        "speed" => match value.trim_end_matches('x').parse() {
            Ok(v) => settings.playback_speed = v,
            Err(_) => return false,
        },
        _ => return false,
    }
    true
}

fn app_data_dir() -> PathBuf {
    #[cfg(target_os = "windows")]
    let base = std::env::var_os("LOCALAPPDATA")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("."));
    #[cfg(not(target_os = "windows"))]
    let base = std::env::var_os("XDG_DATA_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".local/share")))
        .unwrap_or_else(|| PathBuf::from("."));
    base.join("ruststream")
}

fn format_ms(ms: u64) -> String {
    let total_secs = ms / 1000;
    let (hours, mins, secs) = (total_secs / 3600, total_secs / 60 % 60, total_secs % 60);
    if hours > 0 {
        format!("{hours}:{mins:02}:{secs:02}")
    } else {
        format!("{mins:02}:{secs:02}")
    }
}

/// Where a relative seek lands. A duration of 0 means unknown, as in a live stream.
fn seek_target(position_ms: u64, duration_ms: u64, delta_ms: i64) -> u64 {
    let target = position_ms.saturating_add_signed(delta_ms);
    if duration_ms > 0 {
        target.min(duration_ms)
    } else {
        target
    }
}

/// Replacing a list rebuilds its rows and loses a click in progress, so skip it when nothing changed.
fn same_items<T: PartialEq + 'static>(current: &ModelRc<T>, items: &[T]) -> bool {
    current.row_count() == items.len() && current.iter().zip(items).all(|(a, b)| a == *b)
}

fn model_rc<T: Clone + 'static>(items: Vec<T>) -> ModelRc<T> {
    ModelRc::from(Rc::new(VecModel::from(items)))
}

type ImageCache = Arc<Mutex<HashMap<String, Option<SharedPixelBuffer<Rgba8Pixel>>>>>;

const MAX_IMAGE_CACHE_ENTRIES: usize = 200;
const MAX_CONCURRENT_IMAGE_FETCHES: usize = 6;

fn image_semaphore() -> &'static Arc<tokio::sync::Semaphore> {
    static SEM: std::sync::OnceLock<Arc<tokio::sync::Semaphore>> = std::sync::OnceLock::new();
    SEM.get_or_init(|| Arc::new(tokio::sync::Semaphore::new(MAX_CONCURRENT_IMAGE_FETCHES)))
}

fn cached_poster(cache: &ImageCache, url: Option<&str>) -> Image {
    let Some(u) = url.map(str::trim).filter(|s| !s.is_empty()) else {
        return Image::default();
    };
    let guard = cache.lock().unwrap();
    if let Some(Some(buf)) = guard.get(u) {
        Image::from_rgba8(buf.clone())
    } else {
        Image::default()
    }
}

fn collect_poster_urls(state: &AppState) -> Vec<String> {
    let mut urls = HashSet::new();
    if let Some(h) = &state.home {
        for row in &h.items {
            for item in &row.list {
                if let Some(u) = &item.poster_url {
                    if u.starts_with("http") {
                        urls.insert(u.clone());
                    }
                }
            }
        }
    }
    for item in &state.search_results {
        if let Some(u) = &item.poster_url {
            if u.starts_with("http") {
                urls.insert(u.clone());
            }
        }
    }
    for b in &state.bookmarks {
        if let Some(u) = &b.poster_url {
            if u.starts_with("http") {
                urls.insert(u.clone());
            }
        }
    }
    if let Some(d) = &state.detail {
        if let Some(u) = &d.poster_url {
            if u.starts_with("http") {
                urls.insert(u.clone());
            }
        }
    }
    urls.extend(ext::extra_posters(state).into_iter().filter(|u| u.starts_with("http")));
    urls.into_iter().collect()
}

fn spawn_missing_posters(
    rt: &tokio::runtime::Handle,
    http: &HttpClient,
    cache: &ImageCache,
    session: &Arc<Mutex<UiSession>>,
    ui_weak: &slint::Weak<AppWindow>,
    state: &AppState,
) {
    spawn_posters(rt, http, cache, session, ui_weak, collect_poster_urls(state));
}

fn spawn_posters(
    rt: &tokio::runtime::Handle,
    http: &HttpClient,
    cache: &ImageCache,
    session: &Arc<Mutex<UiSession>>,
    ui_weak: &slint::Weak<AppWindow>,
    wanted: Vec<String>,
) {
    let pending: Vec<String> = {
        let mut guard = cache.lock().unwrap();
        let mut urls = Vec::new();
        for u in wanted {
            if !guard.contains_key(&u) {
                guard.insert(u.clone(), None);
                urls.push(u);
            }
        }
        urls
    };
    if pending.is_empty() {
        return;
    }

    for url in pending {
        let http = http.clone();
        let cache = Arc::clone(cache);
        let session = Arc::clone(session);
        let weak = ui_weak.clone();
        let sem = Arc::clone(image_semaphore());
        rt.spawn(async move {
            let Ok(_permit) = sem.acquire_owned().await else {
                return;
            };
            let Ok(bytes) = http.get_bytes(&url).await else {
                cache.lock().unwrap().remove(&url);
                return;
            };
            let decoded = tokio::task::spawn_blocking(move || {
                let img = image::load_from_memory(&bytes).ok()?;
                let rgba = img.to_rgba8();
                Some(SharedPixelBuffer::<Rgba8Pixel>::clone_from_slice(
                    rgba.as_raw(),
                    rgba.width(),
                    rgba.height(),
                ))
            })
            .await
            .ok()
            .flatten();

            let Some(buf) = decoded else {
                cache.lock().unwrap().remove(&url);
                return;
            };
            {
                let mut guard = cache.lock().unwrap();
                if guard.len() >= MAX_IMAGE_CACHE_ENTRIES {
                    if let Some(evict_key) = guard.keys().next().cloned() {
                        guard.remove(&evict_key);
                    }
                }
                guard.insert(url, Some(buf));
            }
            let (last_state, link_idx) = {
                let s = session.lock().unwrap();
                (s.last_state.clone(), s.active_link_index)
            };
            let _ = slint::invoke_from_event_loop(move || {
                if let Some(ui) = weak.upgrade() {
                    sync_state_to_ui(&ui, &last_state, &cache, false, link_idx);
                }
            });
        });
    }
}

/// Short messages in CloudStream's wording. The full error goes to stderr.
/// `None` when the user cancelled, which needs no message.
fn error_toast(headline: &str, err: &RustStreamError) -> Option<String> {
    eprintln!("{headline}: {err}");
    use RustStreamError::*;
    let reason = match err {
        CloudflareChallenge(_) => "Cloudflare check not completed",
        ErrorLoading(r) | Network(r) | Parse(r) | NotFound(r) | Unsupported(r) => r,
    };
    if reason.ends_with("cancelled by user") {
        return None;
    }
    Some(match (headline, err) {
        (LINKS_FAILED, NotFound(_)) => "No Links Found".into(),
        // The reasons are per link and technical; another source is the answer to all of them.
        (LINKS_FAILED, e) if !matches!(e, CloudflareChallenge(_)) => headline.into(),
        _ => format!("{headline}\n{reason}"),
    })
}

const LINKS_FAILED: &str = "Error Loading Links";

/// The app's main window. The class (winit's default) keeps a folder window named "RustStream" from matching.
#[cfg(windows)]
fn main_hwnd() -> windows_sys::Win32::Foundation::HWND {
    use windows_sys::{w, Win32::UI::WindowsAndMessaging::FindWindowW};
    unsafe { FindWindowW(w!("Window Class"), w!("RustStream")) }
}

/// Take the lock that marks the running instance; it lasts as long as the returned file is open.
/// `None` means another instance holds it.
fn lock_instance(data_dir: &std::path::Path) -> std::io::Result<Option<std::fs::File>> {
    let file = std::fs::File::create(data_dir.join("instance.lock"))?;
    match file.try_lock() {
        Ok(()) => Ok(Some(file)),
        Err(std::fs::TryLockError::WouldBlock) => Ok(None),
        Err(std::fs::TryLockError::Error(e)) => Err(e),
    }
}

const LOG_FILE: &str = "ruststream.log";

/// The released app has no console, so errors go to a file that is new with every start.
fn log_to_file(_data_dir: &std::path::Path) {
    #[cfg(all(windows, not(debug_assertions)))]
    if let Ok(file) = std::fs::File::create(_data_dir.join(LOG_FILE)) {
        use std::os::windows::io::IntoRawHandle;
        use windows_sys::Win32::System::Console::{SetStdHandle, STD_ERROR_HANDLE};
        unsafe { SetStdHandle(STD_ERROR_HANDLE, file.into_raw_handle()) };
    }
}

/// Bring the window of the running instance to the front.
fn focus_running_instance() {
    #[cfg(windows)]
    unsafe {
        use windows_sys::Win32::UI::WindowsAndMessaging::{IsIconic, SetForegroundWindow, ShowWindow, SW_RESTORE};
        let hwnd = main_hwnd();
        if IsIconic(hwnd) != 0 {
            ShowWindow(hwnd, SW_RESTORE);
        }
        SetForegroundWindow(hwnd);
    }
}

/// Turn the system's maximize and restore animations for the main window on or off.
fn set_window_transitions(_on: bool) {
    #[cfg(windows)]
    unsafe {
        use windows_sys::Win32::Graphics::Dwm::{DwmSetWindowAttribute, DWMWA_TRANSITIONS_FORCEDISABLED};
        let disabled = i32::from(!_on);
        DwmSetWindowAttribute(main_hwnd(), DWMWA_TRANSITIONS_FORCEDISABLED as u32, (&raw const disabled).cast(), 4);
    }
}

/// While a maximized window is full screen, make the monitor its normal size, so it never shows at
/// the real one on the way in or out. `false` puts the real one back.
fn set_monitor_as_normal_size(_on: bool) {
    #[cfg(windows)]
    unsafe {
        use std::cell::Cell;
        use windows_sys::Win32::Graphics::Gdi::{GetMonitorInfoW, MonitorFromWindow, MONITORINFO, MONITOR_DEFAULTTONEAREST};
        use windows_sys::Win32::UI::WindowsAndMessaging::{GetWindowPlacement, SetWindowPlacement, WINDOWPLACEMENT};
        thread_local!(static SAVED: Cell<Option<WINDOWPLACEMENT>> = const { Cell::new(None) });

        let hwnd = main_hwnd();
        if !_on {
            if let Some(saved) = SAVED.take() {
                SetWindowPlacement(hwnd, &saved);
            }
            return;
        }
        let mut placement = WINDOWPLACEMENT { length: size_of::<WINDOWPLACEMENT>() as u32, ..Default::default() };
        let mut monitor = MONITORINFO { cbSize: size_of::<MONITORINFO>() as u32, ..Default::default() };
        if GetWindowPlacement(hwnd, &mut placement) != 0
            && GetMonitorInfoW(MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST), &mut monitor) != 0
        {
            SAVED.set(Some(placement));
            placement.rcNormalPosition = monitor.rcMonitor;
            SetWindowPlacement(hwnd, &placement);
        }
    }
}

/// Windows keeps a maximized frameless window above the taskbar even in full screen,
/// so leave the maximized state first and return to it afterwards.
fn set_fullscreen(ui: &AppWindow, on: bool) {
    let window = ui.window();
    if on == window.is_fullscreen() {
        return;
    }
    set_window_transitions(false);
    if on {
        ui.set_restore_maximized(window.is_maximized());
        if window.is_maximized() {
            set_monitor_as_normal_size(true);
            window.set_maximized(false);
        }
        window.set_fullscreen(true);
    } else {
        window.set_fullscreen(false);
        if ui.get_restore_maximized() {
            window.set_maximized(true);
            set_monitor_as_normal_size(false);
        }
    }
    set_window_transitions(true);
}

fn set_timed_toast(ui: &AppWindow, msg: SharedString) {
    ui.set_toast_message(msg.clone());
    let weak = ui.as_weak();
    slint::Timer::single_shot(Duration::from_secs(4), move || {
        if let Some(ui) = weak.upgrade() {
            // A newer toast has its own timer.
            if !ui.get_repo_loading() && ui.get_toast_message() == msg {
                ui.set_toast_message("".into());
            }
        }
    });
}

fn sync_state_to_ui(
    ui: &AppWindow,
    state: &AppState,
    cache: &ImageCache,
    open_detail: bool,
    active_link_idx: usize,
) {
    let providers: Vec<ProviderItem> = state
        .providers
        .iter()
        .map(|p| ProviderItem {
            name: p.name.clone().into(),
            main_url: p.main_url.clone().into(),
            lang: p.lang.clone().into(),
        })
        .collect();
    ui.set_providers(model_rc(providers));
    ui.set_active_provider(state.active_provider.clone().unwrap_or_default().into());

    let to_card = |item: &ruststream_core::models::SearchResponse| ext::to_card(cache, item);

    use ruststream_core::models::TvType;
    let home_buckets: [(&str, fn(TvType) -> bool); 7] = [
        ("Movies", |t| matches!(t, TvType::Movie)),
        ("TV Shows", |t| matches!(t, TvType::TvSeries)),
        ("Anime", |t| matches!(t, TvType::Anime | TvType::AnimeMovie | TvType::Ova)),
        ("Asian Drama", |t| matches!(t, TvType::AsianDrama)),
        ("Documentaries", |t| matches!(t, TvType::Documentary)),
        ("Live", |t| matches!(t, TvType::Live)),
        ("More", |t| !matches!(
            t,
            TvType::Movie
                | TvType::TvSeries
                | TvType::Anime
                | TvType::AnimeMovie
                | TvType::Ova
                | TvType::AsianDrama
                | TvType::Documentary
                | TvType::Live
        )),
    ];

    let mut present_filters: Vec<SharedString> = Vec::new();
    if let Some(h) = state.home.as_ref() {
        for (label, pred) in home_buckets {
            if h.items.iter().any(|r| r.list.iter().any(|i| pred(i.tv_type))) {
                present_filters.push(label.into());
            }
        }
    }
    let home_filters: Vec<SharedString> = if present_filters.len() > 1 {
        std::iter::once(SharedString::from("All"))
            .chain(present_filters)
            .collect()
    } else {
        Vec::new()
    };
    let mut active_filter = ui.get_selected_home_filter();
    if active_filter.is_empty() || !home_filters.iter().any(|f| f == &active_filter) {
        active_filter = "All".into();
        ui.set_selected_home_filter(active_filter.clone());
    }
    ui.set_home_type_filters(model_rc(home_filters));

    let filter_pred: Option<fn(TvType) -> bool> = if active_filter == "All" {
        None
    } else {
        home_buckets
            .iter()
            .find(|(label, _)| *label == active_filter.as_str())
            .map(|(_, pred)| *pred)
    };

    let mut hero_source: Option<&ruststream_core::models::SearchResponse> = None;
    let mut home_rows: Vec<HomeRow> = state
        .home
        .as_ref()
        .map(|h| {
            let mut rows: Vec<HomeRow> = h
                .items
                .iter()
                .filter_map(|row| {
                    let filtered: Vec<&ruststream_core::models::SearchResponse> = row
                        .list
                        .iter()
                        .filter(|item| filter_pred.map_or(true, |p| p(item.tv_type)))
                        .collect();
                    if filtered.is_empty() {
                        return None;
                    }
                    if hero_source.is_none() {
                        hero_source = filtered.first().copied();
                    }
                    Some(HomeRow {
                        name: row.name.clone().into(),
                        cards: model_rc(filtered.into_iter().map(to_card).collect()),
                    })
                })
                .collect();

            if filter_pred.is_none() && h.items.len() == 1 {
                let single = &h.items[0];
                let mut split_rows = Vec::new();
                for (label, pred) in home_buckets {
                    if single.name.eq_ignore_ascii_case(label) {
                        continue;
                    }
                    let cards: Vec<MediaCard> = single
                        .list
                        .iter()
                        .filter(|item| pred(item.tv_type))
                        .map(to_card)
                        .collect();
                    if !cards.is_empty() {
                        split_rows.push(HomeRow {
                            name: label.into(),
                            cards: model_rc(cards),
                        });
                    }
                }
                if split_rows.len() > 1 {
                    rows.extend(split_rows);
                }
            }
            rows
        })
        .unwrap_or_default();

    if let Some(first_card) = hero_source.or_else(|| {
        state
            .home
            .as_ref()
            .and_then(|h| h.items.first())
            .and_then(|r| r.list.first())
    }) {
        ui.set_has_hero(true);
        ui.set_hero_item(to_card(first_card));
    } else {
        ui.set_has_hero(false);
    }
    if filter_pred.is_none() {
        home_rows.splice(0..0, ext::continue_row(state, cache));
    }
    ui.set_home_rows(model_rc(home_rows));

    ext::sync(ui, state, cache);

    let avail_plugins: Vec<PluginItem> = state
        .available_plugins
        .iter()
        .enumerate()
        // The same plugin can be listed by several repos: show it once.
        .filter(|(i, p)| {
            !state.available_plugins[..*i]
                .iter()
                .any(|q| q.internal_name == p.internal_name && q.url == p.url)
        })
        .map(|(_, p)| PluginItem {
            name: p.name.clone().into(),
            internal_name: p.internal_name.clone().into(),
            version: p.version.to_string().into(),
            language: p.language.clone().unwrap_or_else(|| "universal".into()).into(),
            url: p.url.clone().into(),
            sha256: p.sha256.clone().unwrap_or_default().into(),
            is_cs3: p.url.to_ascii_lowercase().ends_with(".cs3"),
            installed: state.installed_plugins.contains(&safe_plugin_name(&p.internal_name)),
        })
        .collect();
    ui.set_added_repos(model_rc(
        state
            .repos
            .iter()
            .cloned()
            .map(SharedString::from)
            .collect(),
    ));
    ui.set_available_plugins(model_rc(avail_plugins));
    ui.set_installed_plugins(model_rc(
        state
            .installed_plugins
            .iter()
            .cloned()
            .map(SharedString::from)
            .collect(),
    ));

    if let Some(d) = &state.detail {
        let is_bookmarked = state.bookmarks.iter().any(|b| b.url == d.url);
        ui.set_detail_name(d.name.clone().into());
        ui.set_detail_provider(d.api_name.clone().into());
        ui.set_detail_type(format!("{:?}", d.tv_type).into());
        ui.set_detail_year(d.year.map(|y| y.to_string()).unwrap_or_default().into());
        ui.set_detail_plot(d.plot.clone().unwrap_or_default().into());
        ui.set_detail_bookmarked(is_bookmarked);
        ui.set_detail_poster(cached_poster(cache, d.poster_url.as_deref()));
        let eps: Vec<EpisodeItem> = d
            .episodes
            .iter()
            .enumerate()
            .map(|(i, ep)| EpisodeItem {
                name: ep
                    .name
                    .clone()
                    .unwrap_or_else(|| format!("Episode {}", ep.episode.unwrap_or((i + 1) as u32)))
                    .into(),
                subtitle: ep
                    .season
                    .map(|s| format!("Season {s}"))
                    .unwrap_or_else(|| format!("{:?}", d.tv_type))
                    .into(),
                data: ep.data.clone().into(),
            })
            .collect();
        ui.set_detail_episodes(model_rc(eps));
        if open_detail {
            ui.set_selected_season("".into());
            ui.set_selected_episode_range("".into());
        }
        sync_episode_view(ui, state, d, cache);
        if open_detail {
            ui.set_showing_detail(true);
        }
    }

    let links: Vec<LinkItem> = state
        .links
        .iter()
        .enumerate()
        .map(|(i, l)| link_item(l, i))
        .collect();
    if !same_items(&ui.get_player_links(), &links) {
        ui.set_player_links(model_rc(links));
    }
    ui.set_active_link_index(active_link_idx as i32);

    sync_playback_to_ui(ui, state);
}

/// The season, range and order picked on the detail page.
fn episode_view(ui: &AppWindow, state: &AppState, d: &LoadResponse) -> episodes::EpisodeView {
    episodes::view(
        d,
        &state.episode_progress,
        &ui.get_selected_season(),
        &ui.get_selected_episode_range(),
        &ui.get_selected_episode_sort(),
        ext::shows_episode,
    )
}

fn sync_episode_view(ui: &AppWindow, state: &AppState, d: &LoadResponse, cache: &ImageCache) {
    let v = episode_view(ui, state, d);
    let now_ms = ext::now_ms();
    let rows: Vec<EpisodeRow> = v
        .rows
        .iter()
        .map(|&i| {
            let ep = &d.episodes[i];
            let has = |s: &Option<String>| s.as_deref().is_some_and(|s| !s.trim().is_empty());
            let number = episodes::number(ep, i);
            EpisodeRow {
                title: episodes::title(ep, i).into(),
                rating: ep
                    .rating
                    .filter(|&r| r > 0.1)
                    .map(|r| format!("Rated: {r:.1}"))
                    .unwrap_or_default()
                    .into(),
                runtime: episodes::readable_minutes(ep.run_time.unwrap_or(0).into()).into(),
                date: ep.air_date.map(|t| episodes::air_date(t, now_ms)).unwrap_or_default().into(),
                description: ep.description.as_deref().unwrap_or_default().trim().into(),
                poster: cached_poster(cache, ep.poster_url.as_deref()),
                large: has(&ep.poster_url) || has(&ep.description),
                filler: ext::is_filler(number),
                upcoming: ep.air_date.is_some_and(|t| t > now_ms),
                progress: episodes::progress(ep, &d.url, &state.episode_progress),
                data: ep.data.clone().into(),
                filename: match ep.season {
                    Some(s) => format!("{} - S{s:02}E{number:02}.mp4", d.name),
                    None => format!("{} - E{number:02}.mp4", d.name),
                }
                .into(),
            }
        })
        .collect();
    let choices = |labels: Vec<String>| {
        model_rc(
            labels
                .into_iter()
                .map(|l| ChoiceItem { label: l.clone().into(), value: l.into() })
                .collect(),
        )
    };
    ui.set_detail_seasons(choices(v.seasons));
    ui.set_selected_season(v.season.into());
    ui.set_episode_ranges(choices(v.ranges));
    ui.set_selected_episode_range(v.range.into());
    ui.set_episode_sorts(choices(v.sorts));
    ui.set_episode_sort_label(episodes::sort_button(&v.sort).into());
    ui.set_selected_episode_sort(v.sort.into());
    ui.set_episode_count(v.count.into());
    if !same_items(&ui.get_episode_rows(), &rows) {
        ui.set_episode_rows(model_rc(rows));
    }
}

fn sync_position_to_ui(ui: &AppWindow, pb: &ruststream_player::PlaybackState) {
    ui.set_player_position_text(format_ms(pb.position_ms).into());
    ui.set_player_duration_text(format_ms(pb.duration_ms).into());
    ui.set_player_duration_ms(pb.duration_ms.min(i32::MAX as u64) as i32);
    let remaining_ms = pb.duration_ms.saturating_sub(pb.position_ms);
    ui.set_player_remaining_duration_text(format!("-{}", format_ms(remaining_ms)).into());
    let frac = if pb.duration_ms > 0 {
        (pb.position_ms as f32 / pb.duration_ms as f32).clamp(0.0, 1.0)
    } else {
        0.0
    };
    ui.set_player_progress(frac);
}

/// Seek and show the new position at once, so quick repeats add up instead of starting from the last poll.
fn seek_to(
    rt: &tokio::runtime::Handle,
    ctrl: &Arc<AppController>,
    session: &Arc<Mutex<UiSession>>,
    weak: &slint::Weak<AppWindow>,
    position_ms: u64,
) {
    let playback = {
        let mut s = session.lock().unwrap();
        s.last_state.playback.position_ms = position_ms;
        s.last_state.playback.clone()
    };
    if let Some(ui) = weak.upgrade() {
        sync_position_to_ui(&ui, &playback);
    }
    let (ctrl, session, weak) = (Arc::clone(ctrl), Arc::clone(session), weak.clone());
    rt.spawn(async move {
        if let Ok(state) = ctrl.dispatch(AppEvent::SeekPlayback { position_ms }).await {
            session.lock().unwrap().last_state = state.clone();
            let _ = slint::invoke_from_event_loop(move || {
                if let Some(ui) = weak.upgrade() {
                    sync_playback_to_ui(&ui, &state);
                }
            });
        }
    });
}

fn sync_playback_to_ui(ui: &AppWindow, state: &AppState) {
    let pb = &state.playback;
    ui.set_player_active(pb.active_url.is_some());
    ui.set_player_playing(pb.is_playing);
    ui.global::<Ext>().set_direct(state.direct.is_some());
    ui.set_player_buffering(pb.buffering);
    ui.set_player_title(
        state
            .direct
            .as_ref()
            .map(|d| d.title.clone())
            .or_else(|| state.detail.as_ref().map(|d| d.name.clone()))
            .unwrap_or_else(|| "Now Playing".into())
            .into(),
    );
    ui.set_player_resolution(
        if pb.video_width > 0 && pb.video_height > 0 {
            format!("{}x{}", pb.video_width, pb.video_height)
        } else {
            String::new()
        }
        .into(),
    );
    ui.set_player_meta_line(
        state
            .detail
            .as_ref()
            .filter(|_| state.direct.is_none())
            .map(|d| {
                let mut parts = Vec::new();
                if let Some(y) = d.year {
                    parts.push(y.to_string());
                }
                parts.push(format!("{:?}", d.tv_type));
                parts.join(" • ")
            })
            .unwrap_or_default()
            .into(),
    );
    sync_position_to_ui(ui, pb);
    let video_codec = pb
        .tracks
        .iter()
        .find(|t| t.track_type == "video" && t.selected)
        .and_then(|t| t.codec.as_deref())
        .map(|c| c.trim().to_ascii_uppercase())
        .unwrap_or_default();
    ui.set_player_video_info(video_codec.into());
    let skip_label = active_skip_chapter(&pb.chapters, pb.position_ms)
        .or_else(|| ext::online_segment(pb.position_ms, pb.duration_ms))
        .map(|(label, _)| label)
        .unwrap_or("");
    ui.set_player_skip_chapter_label(skip_label.into());
    ui.set_player_time_text(
        format!(
            "{} / {}",
            format_ms(pb.position_ms),
            format_ms(pb.duration_ms)
        )
        .into(),
    );
    let buf_frac = if pb.duration_ms > 0 {
        (pb.buffered_ms as f32 / pb.duration_ms as f32).clamp(0.0, 1.0)
    } else {
        0.0
    };
    ui.set_player_buffered_progress(buf_frac);
    let speed_str = format!(
        "{}x",
        format!("{:.2}", pb.speed)
            .trim_end_matches('0')
            .trim_end_matches('.')
    );
    ui.set_player_speed_text(speed_str.into());
    ui.set_player_speed_value(pb.speed);
    ui.set_player_volume(pb.volume as f32);
    ui.set_player_sub_delay_ms(state.sub_delay_ms as i32);

    let (sub_items, audio_items, video_items) = build_track_items(&pb.tracks);
    ui.set_player_active_sub_id(sub_items.iter().find(|t| t.selected).map(|t| t.id).unwrap_or(-1));
    ui.set_player_active_audio_id(audio_items.iter().find(|t| t.selected).map(|t| t.id).unwrap_or(-1));
    ui.set_player_active_video_id(video_items.iter().find(|t| t.selected).map(|t| t.id).unwrap_or(-1));
    if !same_items(&ui.get_player_subtitle_tracks(), &sub_items) {
        ui.set_player_subtitle_tracks(model_rc(sub_items));
    }
    if !same_items(&ui.get_player_audio_tracks(), &audio_items) {
        ui.set_player_audio_tracks(model_rc(audio_items));
    }
    if !same_items(&ui.get_player_video_tracks(), &video_items) {
        ui.set_player_video_tracks(model_rc(video_items));
    }
}

fn link_item(l: &ruststream_core::models::ExtractorLink, index: usize) -> LinkItem {
    let src = l.source.trim();
    let name = l.name.trim();
    let (label, detail) = match (src.is_empty(), name.is_empty()) {
        (false, false) if !src.eq_ignore_ascii_case(name) => (src.to_string(), name),
        (false, _) => (src.to_string(), ""),
        (true, false) => (name.to_string(), ""),
        (true, true) => (format!("Source #{}", index + 1), ""),
    };
    LinkItem {
        label: label.into(),
        detail: detail.into(),
        quality: if l.quality > 0 { format!("{}p", l.quality).into() } else { Default::default() },
        index: index as i32,
    }
}

/// The first part names the track; the rest is shown under it.
fn track_item(t: &ruststream_player::MediaTrack, parts: &[String]) -> TrackItem {
    TrackItem {
        id: t.id as i32,
        label: parts[0].as_str().into(),
        detail: parts[1..].join(" • ").into(),
        selected: t.selected,
    }
}

fn language_name(raw: &str) -> String {
    let clean = raw.trim();
    let lookup = |code: &str| -> Option<&'static str> {
        match code.to_ascii_lowercase().as_str() {
            "en" | "eng" => Some("English"),
            "ja" | "jpn" => Some("Japanese"),
            "es" | "spa" => Some("Spanish"),
            "fr" | "fre" | "fra" => Some("French"),
            "de" | "ger" | "deu" => Some("German"),
            "pt" | "por" => Some("Portuguese"),
            "ar" | "ara" => Some("Arabic"),
            "hi" | "hin" => Some("Hindi"),
            "ko" | "kor" => Some("Korean"),
            "zh" | "chi" | "zho" => Some("Chinese"),
            "it" | "ita" => Some("Italian"),
            "ru" | "rus" => Some("Russian"),
            "tr" | "tur" => Some("Turkish"),
            "vi" | "vie" => Some("Vietnamese"),
            "th" | "tha" => Some("Thai"),
            "id" | "ind" => Some("Indonesian"),
            "pl" | "pol" => Some("Polish"),
            "nl" | "dut" | "nld" => Some("Dutch"),
            "sv" | "swe" => Some("Swedish"),
            "no" | "nor" | "nob" | "nno" => Some("Norwegian"),
            "da" | "dan" => Some("Danish"),
            "fi" | "fin" => Some("Finnish"),
            "el" | "gre" | "ell" => Some("Greek"),
            "he" | "heb" => Some("Hebrew"),
            "cs" | "cze" | "ces" => Some("Czech"),
            "hu" | "hun" => Some("Hungarian"),
            "ro" | "rum" | "ron" => Some("Romanian"),
            "uk" | "ukr" => Some("Ukrainian"),
            "bg" | "bul" => Some("Bulgarian"),
            "hr" | "hrv" => Some("Croatian"),
            "sr" | "srp" => Some("Serbian"),
            "sk" | "slo" | "slk" => Some("Slovak"),
            "sl" | "slv" => Some("Slovenian"),
            "ms" | "may" | "msa" => Some("Malay"),
            "tl" | "fil" | "tgl" => Some("Filipino"),
            "bn" | "ben" => Some("Bengali"),
            "ta" | "tam" => Some("Tamil"),
            "te" | "tel" => Some("Telugu"),
            "ur" | "urd" => Some("Urdu"),
            "fa" | "per" | "fas" => Some("Persian"),
            "und" => Some("Unknown"),
            _ => None,
        }
    };
    if let Some(name) = lookup(clean) {
        return name.to_string();
    }
    let primary = clean.split(['-', '_']).next().unwrap_or(clean);
    if let Some(name) = lookup(primary) {
        return name.to_string();
    }
    clean.to_string()
}

fn build_track_items(
    tracks: &[ruststream_player::MediaTrack],
) -> (Vec<TrackItem>, Vec<TrackItem>, Vec<TrackItem>) {
    let any_sub_selected = tracks
        .iter()
        .any(|t| t.track_type == "sub" && t.selected);
    let mut subs = vec![TrackItem {
        id: -1,
        label: "No Subtitles".into(),
        detail: Default::default(),
        selected: !any_sub_selected,
    }];
    let mut audio = Vec::new();
    let mut video = Vec::new();

    for t in tracks {
        match t.track_type.as_str() {
            "sub" => {
                let lang = t.lang.as_deref().map(language_name).filter(|s| !s.is_empty());
                let title = t.title.as_deref().map(str::trim).filter(|s| !s.is_empty());
                let mut parts: Vec<String> = Vec::new();
                if let Some(l) = lang {
                    parts.push(l);
                }
                if let Some(ti) = title {
                    let ti_name = language_name(ti);
                    if !parts.iter().any(|p| p.eq_ignore_ascii_case(&ti_name) || p.eq_ignore_ascii_case(ti)) {
                        parts.push(ti.to_string());
                    }
                }
                if parts.is_empty() {
                    parts.push(format!("Subtitle #{}", t.id));
                }
                if t.external {
                    parts.push("Online".into());
                }
                subs.push(track_item(t, &parts));
            }
            "audio" => {
                let lang = t
                    .lang
                    .as_deref()
                    .map(language_name)
                    .filter(|s| !s.is_empty())
                    .or_else(|| t.title.clone())
                    .unwrap_or_else(|| format!("Audio #{}", t.id));
                let channels = match t.channels {
                    Some(1) => Some("Mono".to_string()),
                    Some(2) => Some("Stereo".to_string()),
                    Some(6) => Some("5.1".to_string()),
                    Some(8) => Some("7.1".to_string()),
                    Some(n) if n > 0 => Some(format!("{n}ch")),
                    _ => None,
                };
                let codec = t
                    .codec
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(|s| s.to_ascii_uppercase());
                let mut parts = vec![lang];
                if let Some(ch) = channels {
                    parts.push(ch);
                }
                if let Some(c) = codec {
                    parts.push(c);
                }
                audio.push(track_item(t, &parts));
            }
            "video" => {
                let mut parts: Vec<String> = Vec::new();
                if let (Some(w), Some(h)) = (t.width, t.height) {
                    if w > 0 && h > 0 {
                        parts.push(format!("{w}x{h}"));
                    }
                }
                if let Some(ti) = t.title.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
                    parts.push(ti.to_string());
                }
                if let Some(c) = t.codec.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
                    parts.push(c.to_ascii_uppercase());
                }
                if parts.is_empty() {
                    parts.push(format!("Video #{}", t.id));
                }
                video.push(track_item(t, &parts));
            }
            _ => {}
        }
    }

    (subs, audio, video)
}

fn active_skip_chapter(
    chapters: &[ruststream_player::VideoChapter],
    position_ms: u64,
) -> Option<(&'static str, u64)> {
    for ch in chapters {
        if position_ms >= ch.start_ms && position_ms < ch.end_ms {
            let t = ch.title.trim().to_ascii_lowercase();
            let label = if t == "op" || t.contains("opening") || t.starts_with("op ") {
                Some("Skip Opening")
            } else if t.contains("intro") {
                Some("Skip Intro")
            } else if t == "ed" || t.contains("ending") || t.contains("outro") || t.starts_with("ed ") {
                Some("Skip Ending")
            } else if t.contains("credits") {
                Some("Skip Credits")
            } else if t.contains("recap") {
                Some("Skip Recap")
            } else if t.contains("preview") {
                Some("Skip Preview")
            } else {
                None
            };
            if let Some(l) = label {
                return Some((l, ch.end_ms));
            }
        }
    }
    None
}

#[derive(Default)]
struct UiSession {
    active_episode_data: String,
    active_episode_index: Option<usize>,
    active_link_index: usize,
    last_state: AppState,
    play_generation: u64,
    play_task: Option<tokio::task::AbortHandle>,
    /// What the player showed before the play request in progress.
    url_before_play: Option<String>,
}

impl UiSession {
    /// Drop the play request in progress, if any, and ignore its result.
    fn cancel_play(&mut self) {
        self.play_generation = self.play_generation.wrapping_add(1);
        if let Some(handle) = self.play_task.take() {
            handle.abort();
        }
    }
}

fn episode_index(state: &AppState, data: &str) -> Option<usize> {
    state.detail.as_ref()?.episodes.iter().position(|e| e.data == data)
}

fn format_loading_title(session: &UiSession, data: &str) -> String {
    let Some(detail) = session.last_state.detail.as_ref() else {
        return "Checking sources...".into();
    };
    if let Some(ep_name) = episode_index(&session.last_state, data)
        .and_then(|i| detail.episodes.get(i))
        .and_then(|e| e.name.as_deref())
        .filter(|n| !n.is_empty())
    {
        return format!("{} · {}", detail.name, ep_name);
    }
    detail.name.clone()
}

fn dispatch_async(
    rt: &tokio::runtime::Handle,
    ctrl: &Arc<AppController>,
    http: &HttpClient,
    cache: &ImageCache,
    ui_weak: slint::Weak<AppWindow>,
    session: &Arc<Mutex<UiSession>>,
    event: AppEvent,
    open_detail: bool,
    toast: Option<String>,
) {
    let headline = match &event {
        AppEvent::PlayEpisode { .. } | AppEvent::SelectLink { .. } => LINKS_FAILED.to_string(),
        AppEvent::InstallPlugin { internal_name, .. } => format!("Could not load {internal_name}"),
        AppEvent::StartDownload { .. } => "Download Failed".into(),
        _ => "Error".into(),
    };
    let play_data = match &event {
        AppEvent::PlayEpisode { data, .. } => Some(data.clone()),
        _ => None,
    };
    let play_gen = if let Some(data) = &play_data {
        let (gen, title) = {
            let mut s = session.lock().unwrap();
            if s.play_task.is_none() {
                s.url_before_play = s.last_state.playback.active_url.clone();
            }
            s.cancel_play();
            (s.play_generation, format_loading_title(&s, data))
        };
        if let Some(ui) = ui_weak.upgrade() {
            ui.set_sources_loading_title(title.into());
            ui.set_sources_loading(true);
        }
        Some(gen)
    } else {
        None
    };

    let rt_c = rt.clone();
    let ctrl = Arc::clone(ctrl);
    let http = http.clone();
    let cache = Arc::clone(cache);
    let session_c = Arc::clone(session);
    let ui_weak_c = ui_weak.clone();
    // Held until the handle is stored, so a play that ends at once cannot leave a stale handle.
    let mut play_session = play_gen.map(|_| session.lock().unwrap());
    let handle = rt.spawn(async move {
        let res = ctrl.dispatch(event).await;
        if let Some(gen) = play_gen {
            let mut s = session_c.lock().unwrap();
            if s.play_generation != gen {
                return;
            }
            s.play_task = None;
        }
        match res {
            Ok(state) => {
                let mut now_playing = None;
                let link_idx = {
                    let mut s = session_c.lock().unwrap();
                    s.last_state = state.clone();
                    // Only now does the player show this episode; until here the old one kept
                    // running, and a failed load must leave its position and number alone.
                    if let Some(data) = play_data {
                        s.active_episode_index = episode_index(&state, &data);
                        s.active_episode_data = data;
                        now_playing = Some(s.active_episode_index);
                    }
                    if let Some(i) = state
                        .links
                        .iter()
                        .position(|l| Some(&l.url) == state.playback.active_url.as_ref())
                    {
                        s.active_link_index = i;
                    }
                    s.active_link_index
                };
                spawn_missing_posters(&rt_c, &http, &cache, &session_c, &ui_weak_c, &state);
                let cache_ui = Arc::clone(&cache);
                let _ = slint::invoke_from_event_loop(move || {
                    if let Some(ui) = ui_weak_c.upgrade() {
                        if play_gen.is_some() {
                            ui.set_sources_loading(false);
                        }
                        if let Some(idx) = now_playing {
                            let count = state.detail.as_ref().map_or(0, |d| d.episodes.len());
                            ui.set_player_active_episode_index(idx.map_or(-1, |i| i as i32));
                            ui.set_has_prev_episode(idx.is_some_and(|i| i > 0));
                            ui.set_has_next_episode(idx.is_some_and(|i| i + 1 < count));
                        }
                        sync_state_to_ui(&ui, &state, &cache_ui, open_detail, link_idx);
                        if open_detail {
                            ui.invoke_update_episode_view();
                        }
                        if let Some(msg) = toast {
                            set_timed_toast(&ui, msg.into());
                        }
                    }
                });
            }
            Err(err) => {
                let msg = error_toast(&headline, &err);
                let _ = slint::invoke_from_event_loop(move || {
                    if let Some(ui) = ui_weak_c.upgrade() {
                        if play_gen.is_some() {
                            ui.set_sources_loading(false);
                        }
                        if let Some(msg) = msg {
                            set_timed_toast(&ui, msg.into());
                        }
                    }
                });
            }
        }
    });
    if let Some(s) = play_session.as_mut() {
        s.play_task = Some(handle.abort_handle());
    }
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?;

    let data_dir = app_data_dir();
    std::fs::create_dir_all(&data_dir)?;
    let Some(_instance_lock) = lock_instance(&data_dir)? else {
        focus_running_instance();
        return Ok(());
    };
    log_to_file(&data_dir);
    let db_path = data_dir.join("ruststream.db");
    let plugins_dir = data_dir.join("plugins");

    let storage = Arc::new(Storage::open(&db_path)?);
    let mpv_backend = LibmpvBackend::new_embedded().ok().map(Arc::new);
    let (player, engine_label): (Arc<dyn PlayerBackend>, &'static str) = match &mpv_backend {
        Some(mpv) => (Arc::clone(mpv) as Arc<dyn PlayerBackend>, "libmpv (embedded GL)"),
        None => (Arc::new(UnavailablePlayer::default()), "Unavailable (libmpv not found)"),
    };
    let player_ref = Arc::clone(&player);

    let confirmer = Arc::new(UiInstallConfirmer::new());
    let ctrl = Arc::new(rt.block_on(async {
        let ctrl = AppController::new_with_plugins_dir(storage, player, plugins_dir)
            .await?
            .with_install_confirmer(Arc::clone(&confirmer) as Arc<dyn InstallConfirmer>);
        #[cfg(windows)]
        let ctrl = ctrl.with_challenge_solver(Arc::new(challenge::WebViewSolver::new(
            data_dir.clone(),
        )));
        if ctrl.state().await.providers.is_empty() {
            ctrl.register_provider(Arc::new(SampleCatalog)).await;
        }
        Ok::<_, RustStreamError>(ctrl)
    })?);

    let initial_state = rt.block_on(ctrl.state());
    let session = Arc::new(Mutex::new(UiSession {
        last_state: initial_state.clone(),
        ..Default::default()
    }));
    let image_http = HttpClient::new(HttpConfig::default())?;
    let image_cache: ImageCache = Arc::new(Mutex::new(HashMap::new()));

    let _ = slint::BackendSelector::new()
        // Not the default OpenGL ES: on AMD drivers mpv fails to draw subtitles there.
        .require_opengl()
        .renderer_name("femtovg".into())
        .select();
    let ui = AppWindow::new()?;
    *confirmer.ui_weak.lock().unwrap() = Some(ui.as_weak());
    {
        let confirmer_c = Arc::clone(&confirmer);
        let weak = ui.as_weak();
        ui.on_confirm_install_respond(move |accepted| {
            if let Some(ui) = weak.upgrade() {
                ui.set_confirm_install_open(false);
            }
            confirmer_c.respond(accepted);
        });
    }
    ui.set_player_engine_label(engine_label.into());
    ui.global::<Tr>().on_t(|text, _| lang::t(&text).into());
    ui.global::<PlayerFormat>().on_time(|ms| format_ms(ms.max(0) as u64).into());
    apply_theme(&ui, &initial_state.settings);
    sync_state_to_ui(&ui, &initial_state, &image_cache, false, 0);

    if let Some(mpv) = mpv_backend {
        let mut render_ctx: Option<MpvRenderContext> = None;
        let weak_gl = ui.as_weak();
        let sess_gl = Arc::clone(&session);
        let _ = ui.window().set_rendering_notifier(move |state, graphics_api| {
            match state {
                slint::RenderingState::RenderingSetup => {
                    if let slint::GraphicsAPI::NativeOpenGL { get_proc_address } = graphics_api {
                        let weak_upd = weak_gl.clone();
                        let on_update = Box::new(move || {
                            let weak_inner = weak_upd.clone();
                            let _ = slint::invoke_from_event_loop(move || {
                                if let Some(ui) = weak_inner.upgrade() {
                                    ui.window().request_redraw();
                                }
                            });
                        });
                        match mpv.create_render_context(get_proc_address, on_update) {
                            Ok(ctx) => render_ctx = Some(ctx),
                            Err(e) => {
                                let msg = format!("Player GL init failed: {e}");
                                let weak_err = weak_gl.clone();
                                let _ = slint::invoke_from_event_loop(move || {
                                    if let Some(ui) = weak_err.upgrade() {
                                        ui.set_toast_message(msg.into());
                                    }
                                });
                            }
                        }
                    }
                }
                slint::RenderingState::BeforeRendering => {
                    let active = sess_gl
                        .lock()
                        .unwrap()
                        .last_state
                        .playback
                        .active_url
                        .is_some();
                    if active {
                        if let (Some(ctx), Some(ui)) = (&render_ctx, weak_gl.upgrade()) {
                            let sz = ui.window().size();
                            ctx.render(0, sz.width as i32, sz.height as i32);
                        }
                    }
                }
                slint::RenderingState::RenderingTeardown => {
                    render_ctx = None;
                }
                _ => {}
            }
        });
    }

    let rt_handle = rt.handle().clone();
    let ctx = ext::Ctx {
        rt: rt_handle.clone(),
        ctrl: Arc::clone(&ctrl),
        http: image_http.clone(),
        cache: Arc::clone(&image_cache),
        session: Arc::clone(&session),
        ui: ui.as_weak(),
    };
    let mut repos_loading = None;

    if !initial_state.repos.is_empty() {
        let h_bg = rt_handle.clone();
        let ctrl_bg = Arc::clone(&ctrl);
        let http_bg = image_http.clone();
        let cache_bg = Arc::clone(&image_cache);
        let sess_bg = Arc::clone(&session);
        let weak_bg = ui.as_weak();
        let saved_repos = initial_state.repos.clone();
        repos_loading = Some(rt_handle.spawn(async move {
            let mut latest = None;
            for repo_url in saved_repos {
                if let Ok(Ok(state)) = tokio::time::timeout(
                    Duration::from_secs(15),
                    ctrl_bg.dispatch(AppEvent::AddRepo { url: repo_url }),
                )
                .await
                {
                    latest = Some(state);
                }
            }
            if let Some(state) = latest {
                let link_idx = {
                    let mut s = sess_bg.lock().unwrap();
                    s.last_state = state.clone();
                    s.active_link_index
                };
                spawn_missing_posters(&h_bg, &http_bg, &cache_bg, &sess_bg, &weak_bg, &state);
                let cache_ui = Arc::clone(&cache_bg);
                let _ = slint::invoke_from_event_loop(move || {
                    if let Some(ui) = weak_bg.upgrade() {
                        sync_state_to_ui(&ui, &state, &cache_ui, false, link_idx);
                    }
                });
            }
        }));
    }

    spawn_missing_posters(
        &rt_handle,
        &image_http,
        &image_cache,
        &session,
        &ui.as_weak(),
        &initial_state,
    );

    // Loaded in the background so a slow or offline provider cannot delay the window.
    if let Some(provider) = initial_state.active_provider.clone() {
        dispatch_async(
            &rt_handle,
            &ctrl,
            &image_http,
            &image_cache,
            ui.as_weak(),
            &session,
            AppEvent::LoadHome { provider, page: 1 },
            false,
            None,
        );
    }

    let _downloads_timer = ext::start(&ctx, &ui, repos_loading);

    // Wire UI callbacks
    {
        let h = rt_handle.clone();
        let ctrl_c = Arc::clone(&ctrl);
        let http_c = image_http.clone();
        let cache_c = Arc::clone(&image_cache);
        let sess_c = Arc::clone(&session);
        let weak = ui.as_weak();
        ui.on_select_provider(move |provider| {
            ext::home_opened();
            dispatch_async(
                &h,
                &ctrl_c,
                &http_c,
                &cache_c,
                weak.clone(),
                &sess_c,
                AppEvent::LoadHome {
                    provider: provider.into(),
                    page: 1,
                },
                false,
                None,
            );
        });
    }

    {
        let cache_c = Arc::clone(&image_cache);
        let sess_c = Arc::clone(&session);
        let weak = ui.as_weak();
        ui.on_select_home_filter(move |filter| {
            if let Some(ui) = weak.upgrade() {
                ui.set_selected_home_filter(filter);
                let (state, link_idx) = {
                    let s = sess_c.lock().unwrap();
                    (s.last_state.clone(), s.active_link_index)
                };
                sync_state_to_ui(&ui, &state, &cache_c, false, link_idx);
            }
        });
    }

    {
        let h = rt_handle.clone();
        let ctrl_c = Arc::clone(&ctrl);
        let http_c = image_http.clone();
        let cache_c = Arc::clone(&image_cache);
        let sess_c = Arc::clone(&session);
        let weak = ui.as_weak();
        ui.on_open_detail(move |provider, url| {
            dispatch_async(
                &h,
                &ctrl_c,
                &http_c,
                &cache_c,
                weak.clone(),
                &sess_c,
                AppEvent::LoadDetail {
                    provider: provider.into(),
                    url: url.into(),
                },
                true,
                None,
            );
        });
    }

    {
        let weak = ui.as_weak();
        ui.on_close_detail(move || {
            if let Some(ui) = weak.upgrade() {
                ui.set_showing_detail(false);
            }
        });
    }

    {
        let ctx = ctx.clone();
        ui.on_run_search(move |query| {
            if let Some(ui) = ctx.ui.upgrade() {
                ext::run_search(&ctx, &ui, &query, 1);
            }
        });
    }

    {
        let h = rt_handle.clone();
        let ctrl_c = Arc::clone(&ctrl);
        let http_c = image_http.clone();
        let cache_c = Arc::clone(&image_cache);
        let sess_c = Arc::clone(&session);
        let weak = ui.as_weak();
        ui.on_play_episode(move |provider, data| {
            dispatch_async(
                &h,
                &ctrl_c,
                &http_c,
                &cache_c,
                weak.clone(),
                &sess_c,
                AppEvent::PlayEpisode {
                    provider: provider.into(),
                    data: data.into(),
                },
                false,
                None,
            );
        });
    }

    {
        let h = rt_handle.clone();
        let ctrl_c = Arc::clone(&ctrl);
        let sess_c = Arc::clone(&session);
        let weak = ui.as_weak();
        ui.on_cancel_play_loading(move || {
            let before = {
                let mut s = sess_c.lock().unwrap();
                s.cancel_play();
                s.url_before_play.clone()
            };
            if let Some(ui) = weak.upgrade() {
                ui.set_sources_loading(false);
            }
            let ctrl = Arc::clone(&ctrl_c);
            let sess = Arc::clone(&sess_c);
            let weak = weak.clone();
            h.spawn(async move {
                // The player may already be opening the cancelled stream; it would play unseen.
                let Ok(mut state) = ctrl.dispatch(AppEvent::SyncPlayback).await else { return };
                if state.playback.active_url == before {
                    return;
                }
                if let Ok(stopped) = ctrl.dispatch(AppEvent::StopPlayback).await {
                    state = stopped;
                }
                sess.lock().unwrap().last_state = state.clone();
                let _ = slint::invoke_from_event_loop(move || {
                    if let Some(ui) = weak.upgrade() {
                        sync_playback_to_ui(&ui, &state);
                    }
                });
            });
        });
    }


    {
        let h = rt_handle.clone();
        let ctrl_c = Arc::clone(&ctrl);
        let http_c = image_http.clone();
        let cache_c = Arc::clone(&image_cache);
        let sess_c = Arc::clone(&session);
        let weak = ui.as_weak();
        ui.on_add_repo(move |url| {
            let raw: String = url.into();
            let trimmed = raw.trim().to_string();
            if trimmed.is_empty() {
                if let Some(ui) = weak.upgrade() {
                    set_timed_toast(&ui, "Enter a repository URL".into());
                }
                return;
            }
            if let Some(ui) = weak.upgrade() {
                if ui.get_repo_loading() {
                    return;
                }
                ui.set_repo_loading(true);
                ui.set_toast_message("Loading repository…".into());
            }
            let h_c = h.clone();
            let ctrl_cc = Arc::clone(&ctrl_c);
            let http_cc = http_c.clone();
            let cache_cc = Arc::clone(&cache_c);
            let sess_cc = Arc::clone(&sess_c);
            let weak_c = weak.clone();
            h.spawn(async move {
                let res = tokio::time::timeout(
                    Duration::from_secs(25),
                    ctrl_cc.dispatch(AppEvent::AddRepo { url: trimmed }),
                )
                .await;
                match res {
                    Ok(Ok(state)) => {
                        let link_idx = {
                            let mut s = sess_cc.lock().unwrap();
                            s.last_state = state.clone();
                            s.active_link_index
                        };
                        spawn_missing_posters(&h_c, &http_cc, &cache_cc, &sess_cc, &weak_c, &state);
                        let cache_ui = Arc::clone(&cache_cc);
                        let _ = slint::invoke_from_event_loop(move || {
                            if let Some(ui) = weak_c.upgrade() {
                                sync_state_to_ui(&ui, &state, &cache_ui, false, link_idx);
                                ui.set_repo_loading(false);
                                ui.set_repo_url_input("".into());
                                set_timed_toast(&ui, "Repository Added".into());
                            }
                        });
                    }
                    Ok(Err(err)) => {
                        let msg = error_toast("Could not add repository", &err).unwrap_or_default();
                        let _ = slint::invoke_from_event_loop(move || {
                            if let Some(ui) = weak_c.upgrade() {
                                ui.set_repo_loading(false);
                                set_timed_toast(&ui, msg.into());
                            }
                        });
                    }
                    Err(_) => {
                        let _ = slint::invoke_from_event_loop(move || {
                            if let Some(ui) = weak_c.upgrade() {
                                ui.set_repo_loading(false);
                                set_timed_toast(&ui, "Repository not found, check the URL and try VPN".into());
                            }
                        });
                    }
                }
            });
        });
    }

    {
        let h = rt_handle.clone();
        let ctrl_c = Arc::clone(&ctrl);
        let cache_c = Arc::clone(&image_cache);
        let sess_c = Arc::clone(&session);
        let weak = ui.as_weak();
        ui.on_refresh_plugins(move || {
            if let Some(ui) = weak.upgrade() {
                if ui.get_repo_loading() {
                    return;
                }
                ui.set_repo_loading(true);
                ui.set_plugins_refreshing(true);
            }
            let ctrl = Arc::clone(&ctrl_c);
            let cache = Arc::clone(&cache_c);
            let sess = Arc::clone(&sess_c);
            let weak = weak.clone();
            h.spawn(async move {
                let msg = match ctrl.refresh_plugins().await {
                    Ok(0) => Some("Extensions refreshed".to_string()),
                    Ok(1) => Some("1 plugin updated".to_string()),
                    Ok(n) => Some(format!("{n} plugins updated")),
                    Err(err) => error_toast("Could not refresh everything", &err),
                };
                let state = ctrl.state().await;
                let link_idx = {
                    let mut s = sess.lock().unwrap();
                    s.last_state = state.clone();
                    s.active_link_index
                };
                let _ = slint::invoke_from_event_loop(move || {
                    if let Some(ui) = weak.upgrade() {
                        ui.set_repo_loading(false);
                        ui.set_plugins_refreshing(false);
                        sync_state_to_ui(&ui, &state, &cache, false, link_idx);
                        if let Some(msg) = msg {
                            set_timed_toast(&ui, msg.into());
                        }
                    }
                });
            });
        });
    }

    {
        let h = rt_handle.clone();
        let ctrl_c = Arc::clone(&ctrl);
        let http_c = image_http.clone();
        let cache_c = Arc::clone(&image_cache);
        let sess_c = Arc::clone(&session);
        let weak = ui.as_weak();
        ui.on_remove_repo(move |url| {
            dispatch_async(
                &h,
                &ctrl_c,
                &http_c,
                &cache_c,
                weak.clone(),
                &sess_c,
                AppEvent::RemoveRepo { url: url.into() },
                false,
                Some("Repository Deleted".into()),
            );
        });
    }

    {
        let h = rt_handle.clone();
        let ctrl_c = Arc::clone(&ctrl);
        let http_c = image_http.clone();
        let cache_c = Arc::clone(&image_cache);
        let sess_c = Arc::clone(&session);
        let weak = ui.as_weak();
        ui.on_install_plugin(move |internal_name, url, sha256| {
            let sha: String = sha256.into();
            dispatch_async(
                &h,
                &ctrl_c,
                &http_c,
                &cache_c,
                weak.clone(),
                &sess_c,
                AppEvent::InstallPlugin {
                    internal_name: internal_name.into(),
                    url: url.into(),
                    sha256: if sha.is_empty() { None } else { Some(sha) },
                },
                false,
                Some("Plugin Loaded".into()),
            );
        });
    }

    {
        let h = rt_handle.clone();
        let ctrl_c = Arc::clone(&ctrl);
        let http_c = image_http.clone();
        let cache_c = Arc::clone(&image_cache);
        let sess_c = Arc::clone(&session);
        let weak = ui.as_weak();
        ui.on_uninstall_plugin(move |internal_name| {
            dispatch_async(
                &h,
                &ctrl_c,
                &http_c,
                &cache_c,
                weak.clone(),
                &sess_c,
                AppEvent::UninstallPlugin {
                    internal_name: internal_name.into(),
                },
                false,
                Some("Plugin Deleted".into()),
            );
        });
    }

    // Player controls
    {
        let h = rt_handle.clone();
        let ctrl_c = Arc::clone(&ctrl);
        let sess_c = Arc::clone(&session);
        let weak = ui.as_weak();
        ui.on_player_toggle_play(move || {
            let (is_playing, ended) = {
                let s = sess_c.lock().unwrap();
                (s.last_state.playback.is_playing, s.last_state.playback.eof_reached)
            };
            let ev = if is_playing {
                AppEvent::PausePlayback
            } else {
                AppEvent::ResumePlayback
            };
            let ctrl = Arc::clone(&ctrl_c);
            let sess = Arc::clone(&sess_c);
            let weak = weak.clone();
            h.spawn(async move {
                // The player ignores "play" at the end of a video, so start over.
                if ended && !is_playing {
                    let _ = ctrl.dispatch(AppEvent::SeekPlayback { position_ms: 0 }).await;
                }
                if let Ok(state) = ctrl.dispatch(ev).await {
                    sess.lock().unwrap().last_state = state.clone();
                    let _ = slint::invoke_from_event_loop(move || {
                        if let Some(ui) = weak.upgrade() {
                            sync_playback_to_ui(&ui, &state);
                        }
                    });
                }
            });
        });
    }

    {
        let h = rt_handle.clone();
        let ctrl_c = Arc::clone(&ctrl);
        let sess_c = Arc::clone(&session);
        let weak = ui.as_weak();
        let ctx = ctx.clone();
        ui.on_player_stop(move || {
            if let Some(ui) = weak.upgrade() {
                ui.set_sources_loading(false);
                set_fullscreen(&ui, false);
                ext::player_closed(&ctx, &ui);
            }
            let (playing, pos, dur) = {
                let mut s = sess_c.lock().unwrap();
                s.cancel_play();
                (
                    ext::now_playing(&s.last_state, &s.active_episode_data),
                    s.last_state.playback.position_ms,
                    s.last_state.playback.duration_ms,
                )
            };
            let ctrl = Arc::clone(&ctrl_c);
            let sess = Arc::clone(&sess_c);
            let weak = weak.clone();
            h.spawn(async move {
                if let (Some((media_url, episode_data)), true) = (playing, dur > 0) {
                    let _ = ctrl
                        .dispatch(AppEvent::SaveResume {
                            media_url,
                            episode_data,
                            position_ms: pos,
                            duration_ms: dur,
                        })
                        .await;
                }
                if let Ok(state) = ctrl.dispatch(AppEvent::StopPlayback).await {
                    sess.lock().unwrap().last_state = state.clone();
                    let _ = slint::invoke_from_event_loop(move || {
                        if let Some(ui) = weak.upgrade() {
                            sync_playback_to_ui(&ui, &state);
                            ui.invoke_update_episode_view();
                        }
                    });
                }
            });
        });
    }


    {
        let h = rt_handle.clone();
        let ctrl_c = Arc::clone(&ctrl);
        let sess_c = Arc::clone(&session);
        let weak = ui.as_weak();
        ui.on_player_seek_fraction(move |frac| {
            let dur = sess_c.lock().unwrap().last_state.playback.duration_ms;
            let target = (dur as f64 * frac.clamp(0.0, 1.0) as f64) as u64;
            seek_to(&h, &ctrl_c, &sess_c, &weak, target);
        });
    }

    {
        let h = rt_handle.clone();
        let ctrl_c = Arc::clone(&ctrl);
        let sess_c = Arc::clone(&session);
        let weak = ui.as_weak();
        ui.on_player_set_volume(move |vol| {
            let v = vol.clamp(0, 100) as u8;
            let ctrl = Arc::clone(&ctrl_c);
            let sess = Arc::clone(&sess_c);
            let weak = weak.clone();
            h.spawn(async move {
                if let Ok(state) = ctrl.dispatch(AppEvent::SetVolume { volume: v }).await {
                    sess.lock().unwrap().last_state = state.clone();
                    let _ = slint::invoke_from_event_loop(move || {
                        if let Some(ui) = weak.upgrade() {
                            sync_playback_to_ui(&ui, &state);
                        }
                    });
                }
            });
        });
    }

    {
        let h = rt_handle.clone();
        let ctrl_c = Arc::clone(&ctrl);
        let http_c = image_http.clone();
        let cache_c = Arc::clone(&image_cache);
        let sess_c = Arc::clone(&session);
        let weak = ui.as_weak();
        ui.on_player_select_link(move |idx, sub_id| {
            dispatch_async(
                &h,
                &ctrl_c,
                &http_c,
                &cache_c,
                weak.clone(),
                &sess_c,
                AppEvent::SelectLink {
                    index: idx.max(0) as usize,
                    subtitle_id: (sub_id >= 0).then_some(sub_id as i64),
                },
                false,
                None,
            );
        });
    }
    {
        let h = rt_handle.clone();
        let ctrl_c = Arc::clone(&ctrl);
        let http_c = image_http.clone();
        let cache_c = Arc::clone(&image_cache);
        let sess_c = Arc::clone(&session);
        let weak = ui.as_weak();
        ui.on_select_theme(move |idx| {
            let Some(&base) = BaseTheme::ALL.get(idx.max(0) as usize) else {
                return;
            };
            let mut settings = sess_c.lock().unwrap().last_state.settings.clone();
            settings.theme = base;
            if let Some(ui) = weak.upgrade() {
                apply_theme(&ui, &settings);
            }
            dispatch_async(
                &h,
                &ctrl_c,
                &http_c,
                &cache_c,
                weak.clone(),
                &sess_c,
                AppEvent::UpdateSettings { settings },
                false,
                None,
            );
        });
    }
    {
        let h = rt_handle.clone();
        let ctrl_c = Arc::clone(&ctrl);
        let http_c = image_http.clone();
        let cache_c = Arc::clone(&image_cache);
        let sess_c = Arc::clone(&session);
        let weak = ui.as_weak();
        ui.on_change_setting(move |key, value| {
            let mut settings = sess_c.lock().unwrap().last_state.settings.clone();
            if !change_setting(&mut settings, &key, &value) {
                return;
            }
            if let Some(ui) = weak.upgrade() {
                apply_theme(&ui, &settings);
            }
            dispatch_async(
                &h,
                &ctrl_c,
                &http_c,
                &cache_c,
                weak.clone(),
                &sess_c,
                AppEvent::UpdateSettings { settings },
                false,
                None,
            );
        });
    }
    {
        let h = rt_handle.clone();
        let http_c = image_http.clone();
        let cache_c = Arc::clone(&image_cache);
        let sess_c = Arc::clone(&session);
        let weak = ui.as_weak();
        let ctx = ctx.clone();
        ui.on_update_episode_view(move || {
            let Some(ui) = weak.upgrade() else { return; };
            ext::detail_opened(&ctx, &ui);
            let state = sess_c.lock().unwrap().last_state.clone();
            let Some(d) = &state.detail else { return; };
            sync_episode_view(&ui, &state, d, &cache_c);
            // Only the stills on show: a long series has more than the image cache holds.
            let stills = episode_view(&ui, &state, d)
                .rows
                .iter()
                .filter_map(|&i| d.episodes[i].poster_url.clone())
                .filter(|u| u.starts_with("http"))
                .collect();
            spawn_posters(&h, &http_c, &cache_c, &sess_c, &weak, stills);
        });
    }
    {
        let ctx = ctx.clone();
        ui.on_download_episode(move |provider, data, title| {
            ctx.download(provider.into(), data.into(), title.into(), None);
        });
    }
    {
        let h = rt_handle.clone();
        let ctrl_c = Arc::clone(&ctrl);
        let http_c = image_http.clone();
        let cache_c = Arc::clone(&image_cache);
        let sess_c = Arc::clone(&session);
        let weak = ui.as_weak();
        ui.on_player_prev_episode(move || {
            let (provider, data) = {
                let s = sess_c.lock().unwrap();
                let Some(idx) = s.active_episode_index.filter(|&i| i > 0) else {
                    return;
                };
                let new_idx = idx - 1;
                let Some(d) = &s.last_state.detail else { return; };
                let Some(ep) = d.episodes.get(new_idx) else { return; };
                (d.api_name.clone(), ep.data.clone())
            };
            dispatch_async(
                &h,
                &ctrl_c,
                &http_c,
                &cache_c,
                weak.clone(),
                &sess_c,
                AppEvent::PlayEpisode {
                    provider,
                    data,
                },
                false,
                None,
            );
        });
    }
    {
        let h = rt_handle.clone();
        let ctrl_c = Arc::clone(&ctrl);
        let http_c = image_http.clone();
        let cache_c = Arc::clone(&image_cache);
        let sess_c = Arc::clone(&session);
        let weak = ui.as_weak();
        ui.on_player_next_episode(move || {
            let (provider, data) = {
                let s = sess_c.lock().unwrap();
                let Some(idx) = s.active_episode_index else { return; };
                let new_idx = idx + 1;
                let Some(d) = &s.last_state.detail else { return; };
                let Some(ep) = d.episodes.get(new_idx) else { return; };
                (d.api_name.clone(), ep.data.clone())
            };
            dispatch_async(
                &h,
                &ctrl_c,
                &http_c,
                &cache_c,
                weak.clone(),
                &sess_c,
                AppEvent::PlayEpisode {
                    provider,
                    data,
                },
                false,
                None,
            );
        });
    }
    {
        let h = rt_handle.clone();
        let ctrl_c = Arc::clone(&ctrl);
        let http_c = image_http.clone();
        let cache_c = Arc::clone(&image_cache);
        let sess_c = Arc::clone(&session);
        let weak = ui.as_weak();
        ui.on_player_select_audio_track(move |id| {
            dispatch_async(
                &h,
                &ctrl_c,
                &http_c,
                &cache_c,
                weak.clone(),
                &sess_c,
                AppEvent::SelectAudioTrack {
                    id: (id >= 0).then_some(id as i64),
                },
                false,
                None,
            );
        });
    }
    {
        let h = rt_handle.clone();
        let ctrl_c = Arc::clone(&ctrl);
        let http_c = image_http.clone();
        let cache_c = Arc::clone(&image_cache);
        let sess_c = Arc::clone(&session);
        let weak = ui.as_weak();
        ui.on_player_select_subtitle_track(move |id| {
            dispatch_async(
                &h,
                &ctrl_c,
                &http_c,
                &cache_c,
                weak.clone(),
                &sess_c,
                AppEvent::SelectSubtitleTrack {
                    id: (id >= 0).then_some(id as i64),
                },
                false,
                None,
            );
        });
    }
    {
        let h = rt_handle.clone();
        let ctrl_c = Arc::clone(&ctrl);
        let http_c = image_http.clone();
        let cache_c = Arc::clone(&image_cache);
        let sess_c = Arc::clone(&session);
        let weak = ui.as_weak();
        ui.on_player_select_video_track(move |id| {
            dispatch_async(
                &h,
                &ctrl_c,
                &http_c,
                &cache_c,
                weak.clone(),
                &sess_c,
                AppEvent::SelectVideoTrack {
                    id: (id >= 0).then_some(id as i64),
                },
                false,
                None,
            );
        });
    }
    {
        let h = rt_handle.clone();
        let ctrl_c = Arc::clone(&ctrl);
        let http_c = image_http.clone();
        let cache_c = Arc::clone(&image_cache);
        let sess_c = Arc::clone(&session);
        let weak = ui.as_weak();
        ui.on_select_accent(move |idx| {
            let Some(&accent) = AccentColor::ALL.get(idx.max(0) as usize) else {
                return;
            };
            let mut settings = sess_c.lock().unwrap().last_state.settings.clone();
            settings.accent = accent;
            if let Some(ui) = weak.upgrade() {
                apply_theme(&ui, &settings);
            }
            dispatch_async(
                &h,
                &ctrl_c,
                &http_c,
                &cache_c,
                weak.clone(),
                &sess_c,
                AppEvent::UpdateSettings { settings },
                false,
                None,
            );
        });
    }
    {
        let h = rt_handle.clone();
        let ctrl_c = Arc::clone(&ctrl);
        let http_c = image_http.clone();
        let cache_c = Arc::clone(&image_cache);
        let sess_c = Arc::clone(&session);
        let weak = ui.as_weak();
        ui.on_player_cycle_resize(move || {
            let next = match sess_c.lock().unwrap().last_state.settings.resize_mode {
                PlayerResize::Fit => PlayerResize::Fill,
                PlayerResize::Fill => PlayerResize::Zoom,
                PlayerResize::Zoom => PlayerResize::Fit,
            };
            if let Some(ui) = weak.upgrade() {
                ui.set_player_resize_text(format!("{next:?}").into());
            }
            dispatch_async(
                &h,
                &ctrl_c,
                &http_c,
                &cache_c,
                weak.clone(),
                &sess_c,
                AppEvent::CycleResize,
                false,
                Some(format!("Resize: {next:?}")),
            );
        });
    }
    {
        // Not `root.minimized = true` in Slint: a running animation resets that before it is applied.
        let weak = ui.as_weak();
        ui.on_minimize_window(move || {
            if let Some(ui) = weak.upgrade() {
                ui.window().set_minimized(true);
            }
        });
    }
    {
        let weak = ui.as_weak();
        ui.on_player_toggle_fullscreen(move || {
            if let Some(ui) = weak.upgrade() {
                set_fullscreen(&ui, !ui.window().is_fullscreen());
            }
        });
    }
    {
        let h = rt_handle.clone();
        let ctrl_c = Arc::clone(&ctrl);
        let http_c = image_http.clone();
        let cache_c = Arc::clone(&image_cache);
        let sess_c = Arc::clone(&session);
        let weak = ui.as_weak();
        let before_mute = std::cell::Cell::new(100u8);
        ui.on_player_toggle_mute(move || {
            // Not last_state: swipe and wheel changes reach it only with the next poll.
            let cur_vol = weak.upgrade().map_or(100, |ui| ui.get_player_volume() as u8);
            let new_vol = if cur_vol > 0 {
                before_mute.set(cur_vol);
                0
            } else {
                before_mute.get()
            };
            if let Some(ui) = weak.upgrade() {
                ui.set_player_volume(new_vol as f32);
            }
            dispatch_async(
                &h,
                &ctrl_c,
                &http_c,
                &cache_c,
                weak.clone(),
                &sess_c,
                AppEvent::SetVolume { volume: new_vol },
                false,
                Some(if new_vol == 0 { "Muted".into() } else { "Unmuted".into() }),
            );
        });
    }

    // CloudStream player UI timers & gestures (§8, §9, §10, §12)
    let auto_hide_timer = Rc::new(slint::Timer::default());
    let scrim_timer = Rc::new(slint::Timer::default());
    let hold_speed_timer = Rc::new(slint::Timer::default());
    let hud_timer = Rc::new(slint::Timer::default());
    let saved_speed: Rc<std::cell::Cell<Option<f32>>> = Rc::new(std::cell::Cell::new(None));

    let schedule_auto_hide = {
        let timer = Rc::clone(&auto_hide_timer);
        let weak = ui.as_weak();
        Rc::new(move || {
            let weak_c = weak.clone();
            timer.start(
                slint::TimerMode::SingleShot,
                Duration::from_millis(spec::AUTO_HIDE_DELAY_MS),
                move || {
                    if let Some(ui) = weak_c.upgrade() {
                        // When the controls stop being busy the UI starts this timer again.
                        if ui.get_player_active() && ui.get_player_playing() && !ui.get_player_busy() {
                            ui.set_player_controls_visible(false);
                        }
                    }
                },
            );
        })
    };

    let schedule_scrim = {
        let timer = Rc::clone(&scrim_timer);
        let weak = ui.as_weak();
        Rc::new(move || {
            let weak_c = weak.clone();
            timer.start(
                slint::TimerMode::SingleShot,
                Duration::from_millis(spec::PAUSED_SCRIM_DELAY_MS),
                move || {
                    if let Some(ui) = weak_c.upgrade() {
                        if ui.get_player_active() && !ui.get_player_playing() && !ui.get_player_busy() {
                            ui.set_player_show_scrim(true);
                            ui.set_player_controls_visible(false);
                        }
                    }
                },
            );
        })
    };

    let show_hud_briefly = {
        let timer = Rc::clone(&hud_timer);
        let weak = ui.as_weak();
        Rc::new(move || {
            let weak_c = weak.clone();
            timer.start(
                slint::TimerMode::SingleShot,
                Duration::from_millis(1200),
                move || {
                    if let Some(ui) = weak_c.upgrade() {
                        ui.set_player_show_volume_bar(false);
                        ui.set_player_show_brightness_bar(false);
                        ui.set_player_seek_indicator("".into());
                    }
                },
            );
        })
    };

    {
        let sched_hide = Rc::clone(&schedule_auto_hide);
        let sched_scrim = Rc::clone(&schedule_scrim);
        let scrim_t = Rc::clone(&scrim_timer);
        let weak = ui.as_weak();
        ui.on_player_user_interaction(move || {
            if let Some(ui) = weak.upgrade() {
                ui.set_player_controls_visible(true);
                ui.set_player_show_scrim(false);
                if ui.get_player_playing() {
                    scrim_t.stop();
                    sched_hide();
                } else {
                    sched_scrim();
                }
            }
        });
    }
    {
        let sched_hide = Rc::clone(&schedule_auto_hide);
        let sched_scrim = Rc::clone(&schedule_scrim);
        let scrim_t = Rc::clone(&scrim_timer);
        let weak = ui.as_weak();
        ui.on_player_video_clicked(move || {
            if let Some(ui) = weak.upgrade() {
                let next = !ui.get_player_controls_visible();
                ui.set_player_controls_visible(next);
                ui.set_player_show_scrim(false);
                if next && ui.get_player_playing() {
                    scrim_t.stop();
                    sched_hide();
                } else if !ui.get_player_playing() {
                    sched_scrim();
                }
            }
        });
    }
    {
        let h = rt_handle.clone();
        let p = Arc::clone(&player_ref);
        ui.on_player_chrome_changed(move |visible| {
            let margin = if visible { spec::SUBTITLE_CONTROLS_ELEVATION } else { spec::SUBTITLE_DEFAULT_ELEVATION };
            let p_c = Arc::clone(&p);
            h.spawn(async move {
                let _ = p_c.send(PlayerCommand::SetSubtitleMarginY(margin)).await;
            });
        });
    }
    {
        let sched_hide = Rc::clone(&schedule_auto_hide);
        let weak = ui.as_weak();
        ui.on_player_toggle_lock(move || {
            if let Some(ui) = weak.upgrade() {
                let next = !ui.get_player_locked();
                ui.set_player_locked(next);
                ui.set_player_controls_visible(true);
                if ui.get_player_playing() {
                    sched_hide();
                }
            }
        });
    }
    {
        let h = rt_handle.clone();
        let ctrl_c = Arc::clone(&ctrl);
        let http_c = image_http.clone();
        let cache_c = Arc::clone(&image_cache);
        let sess_c = Arc::clone(&session);
        let weak = ui.as_weak();
        ui.on_player_set_speed(move |speed| {
            // Shown at once so repeated clicks on + and − add up.
            if let Some(ui) = weak.upgrade() {
                ui.set_player_speed_value(speed);
            }
            dispatch_async(
                &h,
                &ctrl_c,
                &http_c,
                &cache_c,
                weak.clone(),
                &sess_c,
                AppEvent::SetSpeed { speed },
                false,
                None,
            );
        });
    }
    {
        let weak = ui.as_weak();
        ui.on_player_skip_op(move || {
            if let Some(ui) = weak.upgrade() {
                ui.invoke_player_seek_delta((spec::SKIP_OP_SEEK_MS / 1000) as i32);
            }
        });
    }
    {
        let h = rt_handle.clone();
        let ctrl_c = Arc::clone(&ctrl);
        let sess_c = Arc::clone(&session);
        let weak = ui.as_weak();
        let hud = Rc::clone(&show_hud_briefly);
        ui.on_player_seek_delta(move |delta_secs| {
            let target = {
                let s = sess_c.lock().unwrap();
                let pb = &s.last_state.playback;
                seek_target(pb.position_ms, pb.duration_ms, delta_secs as i64 * 1000)
            };
            if let Some(ui) = weak.upgrade() {
                ui.set_player_seek_indicator(format!("{delta_secs:+}s").into());
                hud();
            }
            seek_to(&h, &ctrl_c, &sess_c, &weak, target);
        });
    }
    {
        let h = rt_handle.clone();
        let ctrl_c = Arc::clone(&ctrl);
        let sess_c = Arc::clone(&session);
        let weak = ui.as_weak();
        ui.on_player_skip_chapter(move || {
            let target = {
                let s = sess_c.lock().unwrap();
                let pb = &s.last_state.playback;
                active_skip_chapter(&pb.chapters, pb.position_ms)
                    .or_else(|| ext::online_segment(pb.position_ms, pb.duration_ms))
                .map(|(_, end_ms)| end_ms)
            };
            if let Some(position_ms) = target {
                seek_to(&h, &ctrl_c, &sess_c, &weak, position_ms);
            }
        });
    }
    {
        let h = rt_handle.clone();
        let ctrl_c = Arc::clone(&ctrl);
        let http_c = image_http.clone();
        let cache_c = Arc::clone(&image_cache);
        let sess_c = Arc::clone(&session);
        let weak = ui.as_weak();
        ui.on_player_adjust_sub_delay(move |delta| {
            let delta_ms = if delta == 0 {
                let cur = weak
                    .upgrade()
                    .map(|u| u.get_player_sub_delay_ms())
                    .unwrap_or(0);
                if let Some(u) = weak.upgrade() {
                    u.set_player_sub_delay_ms(0);
                }
                -(cur as i64)
            } else {
                if let Some(u) = weak.upgrade() {
                    u.set_player_sub_delay_ms(u.get_player_sub_delay_ms() + delta);
                }
                delta as i64
            };
            dispatch_async(
                &h,
                &ctrl_c,
                &http_c,
                &cache_c,
                weak.clone(),
                &sess_c,
                AppEvent::AdjustSubDelay { delta_ms },
                false,
                None,
            );
        });
    }
    {
        let weak = ui.as_weak();
        let h = rt_handle.clone();
        let p = Arc::clone(&player_ref);
        ui.on_player_toggle_compressor(move || {
            if let Some(ui) = weak.upgrade() {
                let next = !ui.get_player_compressor();
                ui.set_player_compressor(next);
                set_timed_toast(
                    &ui,
                    if next { "Audio compressor: On" } else { "Audio compressor: Off" }.into(),
                );
                let p_c = Arc::clone(&p);
                h.spawn(async move {
                    let _ = p_c.send(PlayerCommand::SetCompressor(next)).await;
                });
            }
        });
    }
    {
        let weak = ui.as_weak();
        let sess_c = Arc::clone(&session);
        let h = rt_handle.clone();
        let ctrl_c = Arc::clone(&ctrl);
        let http_c = image_http.clone();
        let cache_c = Arc::clone(&image_cache);
        ui.on_player_select_episode(move |idx| {
            let (provider, data) = {
                let s = sess_c.lock().unwrap();
                let Some(d) = s.last_state.detail.as_ref() else { return; };
                let Some(ep) = d.episodes.get(idx as usize) else { return; };
                (d.api_name.clone(), ep.data.clone())
            };
            dispatch_async(
                &h,
                &ctrl_c,
                &http_c,
                &cache_c,
                weak.clone(),
                &sess_c,
                AppEvent::PlayEpisode {
                    provider,
                    data,
                },
                false,
                None,
            );
        });
    }
    {
        let timer = Rc::clone(&hold_speed_timer);
        let saved = Rc::clone(&saved_speed);
        let weak = ui.as_weak();
        let sess_c = Arc::clone(&session);
        let h = rt_handle.clone();
        let p = Arc::clone(&player_ref);
        ui.on_player_hold_speed_start(move || {
            let weak_c = weak.clone();
            let saved_c = Rc::clone(&saved);
            let sess_inner = Arc::clone(&sess_c);
            let h_c = h.clone();
            let p_c = Arc::clone(&p);
            timer.start(
                slint::TimerMode::SingleShot,
                Duration::from_millis(spec::HOLD_SPEED_UP_DELAY_MS),
                move || {
                    if let Some(ui) = weak_c.upgrade() {
                        if ui.get_player_active() && ui.get_player_playing() {
                            let cur = sess_inner.lock().unwrap().last_state.playback.speed;
                            saved_c.set(Some(cur));
                            ui.set_player_speed_up(true);
                            ui.set_player_controls_visible(false);
                            let p_send = Arc::clone(&p_c);
                            h_c.spawn(async move {
                                let _ = p_send.send(PlayerCommand::SetSpeed(spec::HOLD_SPEED_UP_RATE)).await;
                            });
                        }
                    }
                },
            );
        });
    }
    {
        let timer = Rc::clone(&hold_speed_timer);
        let saved = Rc::clone(&saved_speed);
        let weak = ui.as_weak();
        let h = rt_handle.clone();
        let p = Arc::clone(&player_ref);
        ui.on_player_hold_speed_end(move || {
            timer.stop();
            if let Some(prev) = saved.take() {
                if let Some(ui) = weak.upgrade() {
                    ui.set_player_speed_up(false);
                }
                let p_c = Arc::clone(&p);
                h.spawn(async move {
                    let _ = p_c.send(PlayerCommand::SetSpeed(prev)).await;
                });
            }
        });
    }
    {
        let weak = ui.as_weak();
        let hud = Rc::clone(&show_hud_briefly);
        let h = rt_handle.clone();
        let p = Arc::clone(&player_ref);
        ui.on_player_swipe_volume(move |vol| {
            let v = vol.round().clamp(0.0, 150.0) as u8;
            if let Some(ui) = weak.upgrade() {
                ui.set_player_volume(v as f32);
                ui.set_player_show_volume_bar(true);
                hud();
            }
            let p_c = Arc::clone(&p);
            h.spawn(async move {
                let _ = p_c.send(PlayerCommand::SetVolume(v)).await;
            });
        });
    }
    {
        let weak = ui.as_weak();
        let hud = Rc::clone(&show_hud_briefly);
        let h = rt_handle.clone();
        let p = Arc::clone(&player_ref);
        ui.on_player_wheel_volume(move |delta| {
            if let Some(ui) = weak.upgrade() {
                let v = (ui.get_player_volume() + delta as f32).round().clamp(0.0, 150.0) as u8;
                ui.set_player_volume(v as f32);
                ui.set_player_show_volume_bar(true);
                hud();
                let p_c = Arc::clone(&p);
                h.spawn(async move {
                    let _ = p_c.send(PlayerCommand::SetVolume(v)).await;
                });
            }
        });
    }
    {
        let weak = ui.as_weak();
        let hud = Rc::clone(&show_hud_briefly);
        ui.on_player_swipe_brightness(move |b| {
            if let Some(ui) = weak.upgrade() {
                ui.set_player_brightness(b.clamp(0.1, 1.0));
                ui.set_player_show_brightness_bar(true);
                hud();
            }
        });
    }
    {
        let weak = ui.as_weak();
        let sess_c = Arc::clone(&session);
        let hud = Rc::clone(&show_hud_briefly);
        ui.on_player_swipe_seek_preview(move |secs| {
            if let Some(ui) = weak.upgrade() {
                let target = {
                    let s = sess_c.lock().unwrap();
                    let pb = &s.last_state.playback;
                    seek_target(pb.position_ms, pb.duration_ms, secs as i64 * 1000)
                };
                ui.set_player_seek_indicator(format!("{secs:+}s • {}", format_ms(target)).into());
                hud();
            }
        });
    }
    {
        let weak = ui.as_weak();
        ui.on_player_swipe_seek_commit(move |secs| {
            if let Some(ui) = weak.upgrade() {
                ui.invoke_player_seek_delta(secs);
            }
        });
    }
    {
        let h = rt_handle.clone();
        let ctrl_c = Arc::clone(&ctrl);
        let http_c = image_http.clone();
        let cache_c = Arc::clone(&image_cache);
        let sess_c = Arc::clone(&session);
        let weak = ui.as_weak();
        ui.on_complete_setup(move || {
            let mut settings = sess_c.lock().unwrap().last_state.settings.clone();
            settings.setup_completed = true;
            if let Some(ui) = weak.upgrade() {
                apply_theme(&ui, &settings);
            }
            dispatch_async(
                &h,
                &ctrl_c,
                &http_c,
                &cache_c,
                weak.clone(),
                &sess_c,
                AppEvent::UpdateSettings { settings },
                false,
                None,
            );
        });
    }
    {
        let h = rt_handle.clone();
        let ctrl_c = Arc::clone(&ctrl);
        let http_c = image_http.clone();
        let cache_c = Arc::clone(&image_cache);
        let sess_c = Arc::clone(&session);
        let weak = ui.as_weak();
        ui.on_redo_setup(move || {
            let mut settings = sess_c.lock().unwrap().last_state.settings.clone();
            settings.setup_completed = false;
            if let Some(ui) = weak.upgrade() {
                apply_theme(&ui, &settings);
            }
            dispatch_async(
                &h,
                &ctrl_c,
                &http_c,
                &cache_c,
                weak.clone(),
                &sess_c,
                AppEvent::UpdateSettings { settings },
                false,
                None,
            );
        });
    }

    // Poll libmpv playback state every 500ms while active
    let sync_timer = slint::Timer::default();
    let tick_count = Arc::new(std::sync::atomic::AtomicU64::new(0));
    let was_eof = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let shown_error = Arc::new(Mutex::new(None::<String>));
    {
        let h = rt_handle.clone();
        let ctrl_c = Arc::clone(&ctrl);
        let sess_c = Arc::clone(&session);
        let weak = ui.as_weak();
        let ticks = Arc::clone(&tick_count);
        let ctx = ctx.clone();
        sync_timer.start(slint::TimerMode::Repeated, Duration::from_millis(500), move || {
            let (active, ep_data, switching) = {
                let s = sess_c.lock().unwrap();
                (
                    s.last_state.playback.active_url.is_some(),
                    s.active_episode_data.clone(),
                    // The player may already be on the next video: its position is not this episode's.
                    s.play_task.is_some(),
                )
            };
            if !active {
                return;
            }
            let n = ticks.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            let ctrl = Arc::clone(&ctrl_c);
            let sess = Arc::clone(&sess_c);
            let weak = weak.clone();
            let was_eof = Arc::clone(&was_eof);
            let shown_error = Arc::clone(&shown_error);
            let ctx = ctx.clone();
            h.spawn(async move {
                if let Ok(state) = ctrl.dispatch(AppEvent::SyncPlayback).await {
                    if n % 10 == 0 && !switching && state.playback.is_playing && state.playback.position_ms > 0 {
                        if let Some((media_url, episode_data)) = ext::now_playing(&state, &ep_data) {
                            let _ = ctrl
                                .dispatch(AppEvent::SaveResume {
                                    media_url,
                                    episode_data,
                                    position_ms: state.playback.position_ms,
                                    duration_ms: state.playback.duration_ms,
                                })
                                .await;
                        }
                    }
                    sess.lock().unwrap().last_state = state.clone();
                    let _ = slint::invoke_from_event_loop(move || {
                        if let Some(ui) = weak.upgrade() {
                            sync_playback_to_ui(&ui, &state);
                            if !switching {
                                ext::tick(&ctx, &ui, &state, &ep_data);
                            }
                            // Once per error: the player keeps reporting it until the next load.
                            let err = state.playback.last_error.clone();
                            let previous = std::mem::replace(&mut *shown_error.lock().unwrap(), err.clone());
                            if let Some(err) = err.filter(|e| previous.as_ref() != Some(e)) {
                                eprintln!("Source error: {err}");
                                set_timed_toast(&ui, "Source error\nTry another source".into());
                            }
                            // Advance once per ended episode: the player keeps reporting the end
                            // for as long as the next episode is loading.
                            let eof = state.playback.eof_reached;
                            let seen = was_eof.swap(eof, std::sync::atomic::Ordering::Relaxed);
                            if eof
                                && !seen
                                && state.settings.autoplay_next
                                && ui.get_has_next_episode()
                            {
                                ui.invoke_player_next_episode();
                            }
                        }
                    });
                }
            });
        });
    }

    let res = ui.run();
    ext::stop();
    Ok(res?)
}

#[cfg(test)]
mod tests {
    use super::{
        active_skip_chapter, build_track_items, change_setting, error_toast, format_ms, language_name, link_item, model_rc, same_items,
        seek_target,
    };
    use ruststream_core::error::RustStreamError;
    use ruststream_core::models::ExtractorLink;
    use ruststream_player::{MediaTrack, VideoChapter};

    #[test]
    fn only_one_instance_holds_the_lock() {
        let dir = std::env::temp_dir().join(format!("ruststream_lock_test_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let first = super::lock_instance(&dir).unwrap();
        assert!(first.is_some());
        assert!(super::lock_instance(&dir).unwrap().is_none());
        drop(first);
        assert!(super::lock_instance(&dir).unwrap().is_some());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn error_toasts_are_short_and_skip_user_cancels() {
        let failed = RustStreamError::ErrorLoading("no working links: network error: HTTP 403".into());
        assert_eq!(error_toast(super::LINKS_FAILED, &failed).as_deref(), Some("Error Loading Links"));
        let none = RustStreamError::NotFound("no playable links".into());
        assert_eq!(error_toast(super::LINKS_FAILED, &none).as_deref(), Some("No Links Found"));
        let android = RustStreamError::Unsupported(".cs3 plugins are only supported on Android".into());
        assert_eq!(
            error_toast("Could not load Foo", &android).as_deref(),
            Some("Could not load Foo\n.cs3 plugins are only supported on Android")
        );
        let cancelled = RustStreamError::ErrorLoading("plugin installation cancelled by user".into());
        assert_eq!(error_toast("Could not load Foo", &cancelled), None);
    }

    #[test]
    fn unchanged_lists_are_not_replaced() {
        let current = model_rc(vec![1, 2]);
        assert!(same_items(&current, &[1, 2]));
        assert!(!same_items(&current, &[1, 3]));
        assert!(!same_items(&current, &[1]));
    }

    #[test]
    fn change_setting_applies_values_and_rejects_bad_ones() {
        let mut s = ruststream_storage::Settings::default();
        for (key, value) in [("speed", "1.50x"), ("subsize", "52"), ("seeksecs", "30"), ("resize", "Zoom"), ("layout", "Tv"), ("doh", "none")] {
            assert!(change_setting(&mut s, key, value), "{key}");
        }
        assert_eq!((s.playback_speed, s.sub_font_size, s.double_tap_seek_secs), (1.5, 52, 30));
        assert_eq!((s.resize_mode, s.layout, s.doh_provider.as_str()), (super::PlayerResize::Zoom, super::AppLayout::Tv, "none"));

        let autoplay = s.autoplay_next;
        assert!(change_setting(&mut s, "autoplay", ""));
        assert_eq!(s.autoplay_next, !autoplay);

        let before = s.clone();
        for (key, value) in [("speed", "fast"), ("subsize", ""), ("resize", "Wide"), ("nope", "1")] {
            assert!(!change_setting(&mut s, key, value), "{key}");
        }
        assert_eq!(s, before);
    }

    #[test]
    fn format_ms_renders_mm_ss() {
        assert_eq!(format_ms(0), "00:00");
        assert_eq!(format_ms(65_000), "01:05");
        assert_eq!(format_ms(3_600_000), "1:00:00");
        assert_eq!(format_ms(7_384_000), "2:03:04");
    }

    #[test]
    fn seek_target_stays_inside_the_video() {
        assert_eq!(seek_target(5_000, 60_000, -10_000), 0);
        assert_eq!(seek_target(55_000, 60_000, 10_000), 60_000);
        // Unknown duration must not send the player back to the start.
        assert_eq!(seek_target(55_000, 0, 85_000), 140_000);
    }

    #[test]
    fn link_item_splits_source_provider_and_quality_without_duplication() {
        let mut link = ExtractorLink::new("VidSrc", "StreamX", "https://example.com/v.m3u8", true);
        link.quality = 1080;
        let item = link_item(&link, 0);
        assert_eq!((item.label.as_str(), item.detail.as_str(), item.quality.as_str()), ("VidSrc", "StreamX", "1080p"));

        let same = ExtractorLink::new("StreamX", "StreamX", "https://example.com/v.mp4", false);
        let item = link_item(&same, 0);
        assert_eq!((item.label.as_str(), item.detail.as_str(), item.quality.as_str()), ("StreamX", "", ""));
    }

    #[test]
    fn language_name_maps_iso_codes_and_builds_track_items() {
        assert_eq!(language_name("eng"), "English");
        assert_eq!(language_name("ja-JP"), "Japanese");

        let tracks = vec![
            MediaTrack {
                id: 1,
                track_type: "video".into(),
                title: None,
                lang: None,
                codec: Some("h264".into()),
                width: Some(1920),
                height: Some(1080),
                channels: None,
                selected: true,
                external: false,
            },
            MediaTrack {
                id: 1,
                track_type: "audio".into(),
                title: None,
                lang: Some("jpn".into()),
                codec: Some("aac".into()),
                width: None,
                height: None,
                channels: Some(2),
                selected: true,
                external: false,
            },
            MediaTrack {
                id: 2,
                track_type: "sub".into(),
                title: Some("Signs".into()),
                lang: Some("en".into()),
                codec: None,
                width: None,
                height: None,
                channels: None,
                selected: false,
                external: true,
            },
        ];
        let (subs, audio, video) = build_track_items(&tracks);
        assert_eq!(subs[0].label.as_str(), "No Subtitles");
        assert!(subs[0].selected);
        assert_eq!((subs[1].label.as_str(), subs[1].detail.as_str()), ("English", "Signs • Online"));
        assert_eq!((audio[0].label.as_str(), audio[0].detail.as_str()), ("Japanese", "Stereo • AAC"));
        assert_eq!((video[0].label.as_str(), video[0].detail.as_str()), ("1920x1080", "H264"));
    }

    #[test]
    fn active_skip_chapter_only_matches_inside_skip_chapters() {
        let chapters = vec![
            VideoChapter {
                title: "Opening".into(),
                start_ms: 90_000,
                end_ms: 180_000,
            },
            VideoChapter {
                title: "Main Episode".into(),
                start_ms: 180_000,
                end_ms: 1200_000,
            },
        ];
        assert_eq!(active_skip_chapter(&chapters, 30_000), None);
        assert_eq!(
            active_skip_chapter(&chapters, 100_000),
            Some(("Skip Opening", 180_000))
        );
        assert_eq!(active_skip_chapter(&chapters, 200_000), None);
    }
}
