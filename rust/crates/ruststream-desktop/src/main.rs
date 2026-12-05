mod catalog;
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
use ruststream_player::{InMemoryPlayer, LibmpvBackend, PlayerBackend, PlayerCommand};
use ruststream_plugins::PluginEntry;
use ruststream_storage::{AccentColor, AppLayout, BaseTheme, PlayerResize, Settings, Storage, WatchStatus};
use slint::{ComponentHandle, Image, ModelRc, Rgba8Pixel, SharedPixelBuffer, SharedString, VecModel};

slint::include_modules!();

struct NativeInstallConfirmer;

#[async_trait]
impl InstallConfirmer for NativeInstallConfirmer {
    async fn confirm_install(&self, entry: &PluginEntry) -> bool {
        let domains = if entry.permissions.allowed_domains.is_empty() {
            "Any HTTPS domain (unrestricted)".to_string()
        } else {
            entry.permissions.allowed_domains.join(", ")
        };
        let msg = format!(
            "Install RustStream plugin?\n\nName: {} (v{})\nURL: {}\nSHA-256: {}\nAllowed Domains: {}\nCookies: {} | Storage: {}",
            entry.name,
            entry.version,
            entry.url,
            entry.sha256.as_deref().unwrap_or("<missing>"),
            domains,
            entry.permissions.allow_cookies,
            entry.permissions.allow_storage,
        );
        tokio::task::spawn_blocking(move || confirm_native_dialog("RustStream Plugin Install", &msg))
            .await
            .unwrap_or(false)
    }
}

#[cfg(target_os = "windows")]
fn confirm_native_dialog(title: &str, message: &str) -> bool {
    #[link(name = "user32")]
    extern "system" {
        fn MessageBoxW(hwnd: isize, text: *const u16, caption: *const u16, utype: u32) -> i32;
    }
    const MB_YESNO: u32 = 0x0000_0004;
    const MB_ICONQUESTION: u32 = 0x0000_0020;
    const IDYES: i32 = 6;
    let text_w: Vec<u16> = message.encode_utf16().chain(std::iter::once(0)).collect();
    let title_w: Vec<u16> = title.encode_utf16().chain(std::iter::once(0)).collect();
    unsafe { MessageBoxW(0, text_w.as_ptr(), title_w.as_ptr(), MB_YESNO | MB_ICONQUESTION) == IDYES }
}

#[cfg(not(target_os = "windows"))]
fn confirm_native_dialog(_title: &str, _message: &str) -> bool {
    false
}

fn apply_theme(ui: &AppWindow, settings: &Settings) {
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
    ui.set_setting_nsfw(settings.nsfw_enabled);
    ui.set_setting_doh(settings.doh_provider.clone().into());
    ui.set_setting_profile(settings.active_profile.clone().into());
    ui.set_setting_layout(format!("{:?}", settings.layout).into());
    ui.set_setting_sub_size(settings.sub_font_size.to_string().into());
    ui.set_player_resize_text(format!("{:?}", settings.resize_mode).into());
    ui.set_show_setup(!settings.setup_completed);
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
    let mins = total_secs / 60;
    let secs = total_secs % 60;
    format!("{mins:02}:{secs:02}")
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
    let pending: Vec<String> = {
        let mut guard = cache.lock().unwrap();
        let mut urls = Vec::new();
        for u in collect_poster_urls(state) {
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

    let home_rows: Vec<HomeRow> = state
        .home
        .as_ref()
        .map(|h| {
            h.items
                .iter()
                .map(|row| HomeRow {
                    name: row.name.clone().into(),
                    cards: model_rc(
                        row.list
                            .iter()
                            .map(|item| MediaCard {
                                name: item.name.clone().into(),
                                url: item.url.clone().into(),
                                api_name: item.api_name.clone().into(),
                                media_type: format!("{:?}", item.tv_type).into(),
                                quality: item.quality.clone().unwrap_or_default().into(),
                                year: item.year.map(|y| y.to_string()).unwrap_or_default().into(),
                                poster: cached_poster(cache, item.poster_url.as_deref()),
                            })
                            .collect(),
                    ),
                })
                .collect()
        })
        .unwrap_or_default();

    if let Some(first_card) = state
        .home
        .as_ref()
        .and_then(|h| h.items.first())
        .and_then(|r| r.list.first())
    {
        ui.set_has_hero(true);
        ui.set_hero_item(MediaCard {
            name: first_card.name.clone().into(),
            url: first_card.url.clone().into(),
            api_name: first_card.api_name.clone().into(),
            media_type: format!("{:?}", first_card.tv_type).into(),
            quality: first_card.quality.clone().unwrap_or_default().into(),
            year: first_card
                .year
                .map(|y| y.to_string())
                .unwrap_or_default()
                .into(),
            poster: cached_poster(cache, first_card.poster_url.as_deref()),
        });
    } else {
        ui.set_has_hero(false);
    }
    ui.set_home_rows(model_rc(home_rows));

    let search_cards: Vec<MediaCard> = state
        .search_results
        .iter()
        .map(|item| MediaCard {
            name: item.name.clone().into(),
            url: item.url.clone().into(),
            api_name: item.api_name.clone().into(),
            media_type: format!("{:?}", item.tv_type).into(),
            quality: item.quality.clone().unwrap_or_default().into(),
            year: item.year.map(|y| y.to_string()).unwrap_or_default().into(),
            poster: cached_poster(cache, item.poster_url.as_deref()),
        })
        .collect();
    ui.set_search_results(model_rc(search_cards));

    let status_filter = match ui.get_library_filter() {
        1 => Some(WatchStatus::Watching),
        2 => Some(WatchStatus::Completed),
        3 => Some(WatchStatus::OnHold),
        4 => Some(WatchStatus::Dropped),
        5 => Some(WatchStatus::PlanToWatch),
        _ => None,
    };
    let bookmark_cards: Vec<MediaCard> = state
        .bookmarks
        .iter()
        .filter(|b| status_filter.is_none_or(|s| b.watch_status == s))
        .map(|b| MediaCard {
            name: b.name.clone().into(),
            url: b.url.clone().into(),
            api_name: b.api_name.clone().into(),
            media_type: format!("{:?}", b.tv_type).into(),
            quality: format!("{:?}", b.watch_status).into(),
            year: "".into(),
            poster: cached_poster(cache, b.poster_url.as_deref()),
        })
        .collect();
    ui.set_bookmarks(model_rc(bookmark_cards));

    let downloads: Vec<DownloadItem> = state
        .downloads
        .iter()
        .map(|d| DownloadItem {
            url: d.url.clone().into(),
            status: format!("{} bytes · {:?}", d.downloaded_bytes, d.state).into(),
        })
        .collect();
    ui.set_downloads(model_rc(downloads));

    let avail_plugins: Vec<PluginItem> = state
        .available_plugins
        .iter()
        .map(|p| PluginItem {
            name: p.name.clone().into(),
            internal_name: p.internal_name.clone().into(),
            version: p.version.to_string().into(),
            language: p.language.clone().unwrap_or_else(|| "universal".into()).into(),
            url: p.url.clone().into(),
            sha256: p.sha256.clone().unwrap_or_default().into(),
            is_cs3: p.url.to_ascii_lowercase().ends_with(".cs3"),
            installed: state.installed_plugins.contains(&p.internal_name),
        })
        .collect();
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
            ui.set_showing_detail(true);
        }
    }

    let links: Vec<LinkItem> = state
        .links
        .iter()
        .enumerate()
        .map(|(i, l)| LinkItem {
            label: if l.quality == 0 {
                format!("{} #{}", l.name, i + 1).into()
            } else {
                format!("{} ({}p)", l.name, l.quality).into()
            },
            index: i as i32,
        })
        .collect();
    ui.set_player_links(model_rc(links));
    ui.set_active_link_index(active_link_idx as i32);

    sync_playback_to_ui(ui, state);
}

fn sync_playback_to_ui(ui: &AppWindow, state: &AppState) {
    let pb = &state.playback;
    ui.set_player_active(pb.active_url.is_some());
    ui.set_player_playing(pb.is_playing);
    ui.set_player_buffering(pb.buffering);
    ui.set_player_title(
        state
            .detail
            .as_ref()
            .map(|d| d.name.clone())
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
    ui.set_player_position_text(format_ms(pb.position_ms).into());
    ui.set_player_duration_text(format_ms(pb.duration_ms).into());
    ui.set_player_time_text(
        format!(
            "{} / {}",
            format_ms(pb.position_ms),
            format_ms(pb.duration_ms)
        )
        .into(),
    );
    let frac = if pb.duration_ms > 0 {
        (pb.position_ms as f32 / pb.duration_ms as f32).clamp(0.0, 1.0)
    } else {
        0.0
    };
    let buf_frac = if pb.duration_ms > 0 {
        (pb.buffered_ms as f32 / pb.duration_ms as f32).clamp(0.0, 1.0)
    } else {
        0.0
    };
    ui.set_player_progress(frac);
    ui.set_player_buffered_progress(buf_frac);
    let speed_str = format!(
        "{}x",
        format!("{:.2}", pb.speed)
            .trim_end_matches('0')
            .trim_end_matches('.')
    );
    ui.set_player_speed_text(speed_str.into());
    ui.set_player_volume(pb.volume as f32);
}

#[derive(Default)]
struct UiSession {
    active_episode_data: String,
    active_episode_index: Option<usize>,
    active_link_index: usize,
    last_state: AppState,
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
    let rt_c = rt.clone();
    let ctrl = Arc::clone(ctrl);
    let http = http.clone();
    let cache = Arc::clone(cache);
    let session = Arc::clone(session);
    rt.spawn(async move {
        match ctrl.dispatch(event).await {
            Ok(state) => {
                let link_idx = {
                    let mut s = session.lock().unwrap();
                    s.last_state = state.clone();
                    s.active_link_index
                };
                spawn_missing_posters(&rt_c, &http, &cache, &session, &ui_weak, &state);
                let cache_ui = Arc::clone(&cache);
                let _ = slint::invoke_from_event_loop(move || {
                    if let Some(ui) = ui_weak.upgrade() {
                        sync_state_to_ui(&ui, &state, &cache_ui, open_detail, link_idx);
                        if let Some(msg) = toast {
                            ui.set_toast_message(msg.into());
                        }
                    }
                });
            }
            Err(err) => {
                let msg = err.to_string();
                let _ = slint::invoke_from_event_loop(move || {
                    if let Some(ui) = ui_weak.upgrade() {
                        ui.set_toast_message(msg.into());
                    }
                });
            }
        }
    });
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?;

    let data_dir = app_data_dir();
    std::fs::create_dir_all(&data_dir)?;
    let db_path = data_dir.join("ruststream.db");
    let plugins_dir = data_dir.join("plugins");

    let storage = Arc::new(Storage::open(&db_path)?);
    let mpv_backend = LibmpvBackend::new_embedded().ok().map(Arc::new);
    let (player, engine_label): (Arc<dyn PlayerBackend>, &'static str) = match &mpv_backend {
        Some(mpv) => (Arc::clone(mpv) as Arc<dyn PlayerBackend>, "libmpv (embedded GL)"),
        None => (Arc::new(InMemoryPlayer::default()), "InMemory (libmpv not found)"),
    };
    let player_ref = Arc::clone(&player);

    let ctrl = Arc::new(rt.block_on(async {
        let ctrl = AppController::new_with_plugins_dir(storage, player, plugins_dir)
            .await?
            .with_install_confirmer(Arc::new(NativeInstallConfirmer));
        if ctrl.state().await.providers.is_empty() {
            ctrl.register_provider(Arc::new(SampleCatalog)).await;
        }
        if let Some(active) = ctrl.state().await.active_provider.clone() {
            let _ = ctrl
                .dispatch(AppEvent::LoadHome {
                    provider: active,
                    page: 1,
                })
                .await;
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
        .renderer_name("femtovg".into())
        .select();
    let ui = AppWindow::new()?;
    ui.set_player_engine_label(engine_label.into());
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
    spawn_missing_posters(
        &rt_handle,
        &image_http,
        &image_cache,
        &session,
        &ui.as_weak(),
        &initial_state,
    );

    // Wire UI callbacks
    {
        let h = rt_handle.clone();
        let ctrl_c = Arc::clone(&ctrl);
        let http_c = image_http.clone();
        let cache_c = Arc::clone(&image_cache);
        let sess_c = Arc::clone(&session);
        let weak = ui.as_weak();
        ui.on_select_provider(move |provider| {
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
        let h = rt_handle.clone();
        let ctrl_c = Arc::clone(&ctrl);
        let http_c = image_http.clone();
        let cache_c = Arc::clone(&image_cache);
        let sess_c = Arc::clone(&session);
        let weak = ui.as_weak();
        ui.on_run_search(move |query| {
            dispatch_async(
                &h,
                &ctrl_c,
                &http_c,
                &cache_c,
                weak.clone(),
                &sess_c,
                AppEvent::Search {
                    query: query.into(),
                    page: 1,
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
        ui.on_play_episode(move |provider, data| {
            let ep_data: String = data.into();
            {
                let mut s = sess_c.lock().unwrap();
                s.active_episode_data = ep_data.clone();
                s.active_link_index = 0;
                s.active_episode_index = s
                    .last_state
                    .detail
                    .as_ref()
                    .and_then(|d| d.episodes.iter().position(|e| e.data == ep_data));
            }
            if let Some(ui) = weak.upgrade() {
                let (has_prev, has_next) = {
                    let s = sess_c.lock().unwrap();
                    let len = s.last_state.detail.as_ref().map(|d| d.episodes.len()).unwrap_or(0);
                    match s.active_episode_index {
                        Some(i) => (i > 0, i + 1 < len),
                        None => (false, false),
                    }
                };
                ui.set_has_prev_episode(has_prev);
                ui.set_has_next_episode(has_next);
            }
            dispatch_async(
                &h,
                &ctrl_c,
                &http_c,
                &cache_c,
                weak.clone(),
                &sess_c,
                AppEvent::PlayEpisode {
                    provider: provider.into(),
                    data: ep_data,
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
        ui.on_toggle_bookmark(move || {
            dispatch_async(
                &h,
                &ctrl_c,
                &http_c,
                &cache_c,
                weak.clone(),
                &sess_c,
                AppEvent::ToggleBookmark {
                    status: ruststream_storage::WatchStatus::Watching,
                },
                false,
                Some("Updated library bookmark".into()),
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
        ui.on_add_repo(move |url| {
            dispatch_async(
                &h,
                &ctrl_c,
                &http_c,
                &cache_c,
                weak.clone(),
                &sess_c,
                AppEvent::AddRepo { url: url.into() },
                false,
                Some("Repository loaded".into()),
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
                Some("Plugin installed".into()),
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
                Some("Plugin uninstalled".into()),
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
            let is_playing = sess_c.lock().unwrap().last_state.playback.is_playing;
            let ev = if is_playing {
                AppEvent::PausePlayback
            } else {
                AppEvent::ResumePlayback
            };
            let ctrl = Arc::clone(&ctrl_c);
            let sess = Arc::clone(&sess_c);
            let weak = weak.clone();
            h.spawn(async move {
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
        ui.on_player_stop(move || {
            let (detail_url, ep_data, pos, dur) = {
                let s = sess_c.lock().unwrap();
                (
                    s.last_state.detail.as_ref().map(|d| d.url.clone()),
                    s.active_episode_data.clone(),
                    s.last_state.playback.position_ms,
                    s.last_state.playback.duration_ms,
                )
            };
            let ctrl = Arc::clone(&ctrl_c);
            let sess = Arc::clone(&sess_c);
            let weak = weak.clone();
            h.spawn(async move {
                if let (Some(media_url), true) = (detail_url, dur > 0) {
                    let _ = ctrl
                        .dispatch(AppEvent::SaveResume {
                            media_url,
                            episode_data: ep_data,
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
        ui.on_player_seek_delta(move |delta_secs| {
            let (pos, dur) = {
                let s = sess_c.lock().unwrap();
                (
                    s.last_state.playback.position_ms,
                    s.last_state.playback.duration_ms,
                )
            };
            let target = if delta_secs < 0 {
                pos.saturating_sub((-delta_secs as u64) * 1000)
            } else {
                let next = pos.saturating_add((delta_secs as u64) * 1000);
                if dur > 0 {
                    next.min(dur)
                } else {
                    next
                }
            };
            let ctrl = Arc::clone(&ctrl_c);
            let sess = Arc::clone(&sess_c);
            let weak = weak.clone();
            h.spawn(async move {
                if let Ok(state) = ctrl
                    .dispatch(AppEvent::SeekPlayback {
                        position_ms: target,
                    })
                    .await
                {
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
        ui.on_player_seek_fraction(move |frac| {
            let dur = sess_c.lock().unwrap().last_state.playback.duration_ms;
            let target = ((dur as f32) * frac.clamp(0.0, 1.0)) as u64;
            let ctrl = Arc::clone(&ctrl_c);
            let sess = Arc::clone(&sess_c);
            let weak = weak.clone();
            h.spawn(async move {
                if let Ok(state) = ctrl
                    .dispatch(AppEvent::SeekPlayback {
                        position_ms: target,
                    })
                    .await
                {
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
        ui.on_player_select_link(move |idx| {
            let idx_usize = idx.max(0) as usize;
            sess_c.lock().unwrap().active_link_index = idx_usize;
            dispatch_async(
                &h,
                &ctrl_c,
                &http_c,
                &cache_c,
                weak.clone(),
                &sess_c,
                AppEvent::SelectLink { index: idx_usize },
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
        let cache_c = Arc::clone(&image_cache);
        let sess_c = Arc::clone(&session);
        let weak = ui.as_weak();
        ui.on_select_library_filter(move |idx| {
            if let Some(ui) = weak.upgrade() {
                ui.set_library_filter(idx);
                let (last_state, link_idx) = {
                    let s = sess_c.lock().unwrap();
                    (s.last_state.clone(), s.active_link_index)
                };
                sync_state_to_ui(&ui, &last_state, &cache_c, false, link_idx);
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
        ui.on_toggle_setting(move |key| {
            let mut settings = sess_c.lock().unwrap().last_state.settings.clone();
            match key.as_str() {
                "autoplay" => settings.autoplay_next = !settings.autoplay_next,
                "hwdec" => settings.hwdec = !settings.hwdec,
                "nsfw" => settings.nsfw_enabled = !settings.nsfw_enabled,
                "doh" => {
                    settings.doh_provider = match settings.doh_provider.as_str() {
                        "cloudflare" => "google".into(),
                        "google" => "quad9".into(),
                        _ => "cloudflare".into(),
                    };
                }
                "profile" => {
                    settings.active_profile = match settings.active_profile.as_str() {
                        "Default" => "Kids".into(),
                        "Kids" => "Guest".into(),
                        _ => "Default".into(),
                    };
                }
                "layout" => {
                    settings.layout = match settings.layout {
                        AppLayout::Auto => AppLayout::Desktop,
                        AppLayout::Desktop => AppLayout::Tv,
                        AppLayout::Tv => AppLayout::Auto,
                    };
                }
                "subsize" => {
                    settings.sub_font_size = match settings.sub_font_size {
                        42 => 52,
                        52 => 32,
                        _ => 42,
                    };
                }
                _ => return,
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
        let ctrl_c = Arc::clone(&ctrl);
        let weak = ui.as_weak();
        ui.on_export_backup(move || {
            let path = app_data_dir().join("ruststream-backup.json");
            let msg = match ctrl_c.storage().export_backup() {
                Ok(json) => match std::fs::write(&path, json) {
                    Ok(()) => format!("Exported backup to {}", path.display()),
                    Err(e) => format!("Backup write failed: {e}"),
                },
                Err(e) => format!("Backup export failed: {e}"),
            };
            if let Some(ui) = weak.upgrade() {
                ui.set_toast_message(msg.into());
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
        ui.on_import_backup(move || {
            let path = app_data_dir().join("ruststream-backup.json");
            match std::fs::read_to_string(&path) {
                Ok(json) => {
                    if let Err(e) = ctrl_c.storage().import_backup(&json) {
                        if let Some(ui) = weak.upgrade() {
                            ui.set_toast_message(format!("Import failed: {e}").into());
                        }
                        return;
                    }
                    let settings = ctrl_c.storage().load_settings();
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
                        Some("Backup restored".into()),
                    );
                }
                Err(e) => {
                    if let Some(ui) = weak.upgrade() {
                        ui.set_toast_message(format!("No backup found: {e}").into());
                    }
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
        ui.on_download_episode(move |provider, url, filename| {
            dispatch_async(
                &h,
                &ctrl_c,
                &http_c,
                &cache_c,
                weak.clone(),
                &sess_c,
                AppEvent::StartDownload {
                    provider: provider.into(),
                    url: url.into(),
                    filename: filename.into(),
                },
                false,
                Some("Download complete".into()),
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
        ui.on_player_prev_episode(move || {
            let next_ep = {
                let mut s = sess_c.lock().unwrap();
                let Some(idx) = s.active_episode_index.filter(|&i| i > 0) else {
                    return;
                };
                let new_idx = idx - 1;
                let Some(d) = &s.last_state.detail else { return; };
                let Some(ep) = d.episodes.get(new_idx) else { return; };
                let res = (d.api_name.clone(), ep.data.clone(), new_idx, d.episodes.len());
                s.active_episode_index = Some(new_idx);
                s.active_episode_data = res.1.clone();
                res
            };
            if let Some(ui) = weak.upgrade() {
                ui.set_has_prev_episode(next_ep.2 > 0);
                ui.set_has_next_episode(next_ep.2 + 1 < next_ep.3);
            }
            dispatch_async(
                &h,
                &ctrl_c,
                &http_c,
                &cache_c,
                weak.clone(),
                &sess_c,
                AppEvent::PlayEpisode {
                    provider: next_ep.0,
                    data: next_ep.1,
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
            let next_ep = {
                let mut s = sess_c.lock().unwrap();
                let Some(idx) = s.active_episode_index else { return; };
                let new_idx = idx + 1;
                let Some(d) = &s.last_state.detail else { return; };
                let Some(ep) = d.episodes.get(new_idx) else { return; };
                let res = (d.api_name.clone(), ep.data.clone(), new_idx, d.episodes.len());
                s.active_episode_index = Some(new_idx);
                s.active_episode_data = res.1.clone();
                res
            };
            if let Some(ui) = weak.upgrade() {
                ui.set_has_prev_episode(next_ep.2 > 0);
                ui.set_has_next_episode(next_ep.2 + 1 < next_ep.3);
            }
            dispatch_async(
                &h,
                &ctrl_c,
                &http_c,
                &cache_c,
                weak.clone(),
                &sess_c,
                AppEvent::PlayEpisode {
                    provider: next_ep.0,
                    data: next_ep.1,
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
        ui.on_player_cycle_speed(move || {
            const SPEEDS: [f32; 6] = [1.0, 1.25, 1.5, 2.0, 0.5, 0.75];
            let cur = sess_c.lock().unwrap().last_state.playback.speed;
            let idx = SPEEDS
                .iter()
                .position(|&s| (s - cur).abs() < 0.05)
                .map(|i| (i + 1) % SPEEDS.len())
                .unwrap_or(0);
            let next = SPEEDS[idx];
            dispatch_async(
                &h,
                &ctrl_c,
                &http_c,
                &cache_c,
                weak.clone(),
                &sess_c,
                AppEvent::SetSpeed { speed: next },
                false,
                Some(format!("Speed: {next}x")),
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
        ui.on_player_cycle_audio(move || {
            dispatch_async(
                &h,
                &ctrl_c,
                &http_c,
                &cache_c,
                weak.clone(),
                &sess_c,
                AppEvent::CycleAudio,
                false,
                Some("Cycled audio track".into()),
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
        ui.on_player_cycle_subtitle(move || {
            dispatch_async(
                &h,
                &ctrl_c,
                &http_c,
                &cache_c,
                weak.clone(),
                &sess_c,
                AppEvent::CycleSubtitle,
                false,
                Some("Cycled subtitle track".into()),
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
        let cache_c = Arc::clone(&image_cache);
        let sess_c = Arc::clone(&session);
        let weak = ui.as_weak();
        ui.on_select_library_filter(move |idx| {
            if let Some(ui) = weak.upgrade() {
                ui.set_library_filter(idx);
                let (last_state, link_idx) = {
                    let s = sess_c.lock().unwrap();
                    (s.last_state.clone(), s.active_link_index)
                };
                sync_state_to_ui(&ui, &last_state, &cache_c, false, link_idx);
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
        ui.on_toggle_setting(move |key| {
            let mut settings = sess_c.lock().unwrap().last_state.settings.clone();
            match key.as_str() {
                "autoplay" => settings.autoplay_next = !settings.autoplay_next,
                "hwdec" => settings.hwdec = !settings.hwdec,
                "nsfw" => settings.nsfw_enabled = !settings.nsfw_enabled,
                "doh" => {
                    settings.doh_provider = match settings.doh_provider.as_str() {
                        "cloudflare" => "google".into(),
                        "google" => "quad9".into(),
                        _ => "cloudflare".into(),
                    };
                }
                "profile" => {
                    settings.active_profile = match settings.active_profile.as_str() {
                        "Default" => "Kids".into(),
                        "Kids" => "Guest".into(),
                        _ => "Default".into(),
                    };
                }
                "layout" => {
                    settings.layout = match settings.layout {
                        AppLayout::Auto => AppLayout::Desktop,
                        AppLayout::Desktop => AppLayout::Tv,
                        AppLayout::Tv => AppLayout::Auto,
                    };
                }
                "subsize" => {
                    settings.sub_font_size = match settings.sub_font_size {
                        42 => 52,
                        52 => 32,
                        _ => 42,
                    };
                }
                _ => return,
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
        let ctrl_c = Arc::clone(&ctrl);
        let weak = ui.as_weak();
        ui.on_export_backup(move || {
            let path = app_data_dir().join("ruststream-backup.json");
            let msg = match ctrl_c.storage().export_backup() {
                Ok(json) => match std::fs::write(&path, json) {
                    Ok(()) => format!("Exported backup to {}", path.display()),
                    Err(e) => format!("Backup write failed: {e}"),
                },
                Err(e) => format!("Backup export failed: {e}"),
            };
            if let Some(ui) = weak.upgrade() {
                ui.set_toast_message(msg.into());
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
        ui.on_import_backup(move || {
            let path = app_data_dir().join("ruststream-backup.json");
            match std::fs::read_to_string(&path) {
                Ok(json) => {
                    if let Err(e) = ctrl_c.storage().import_backup(&json) {
                        if let Some(ui) = weak.upgrade() {
                            ui.set_toast_message(format!("Import failed: {e}").into());
                        }
                        return;
                    }
                    let settings = ctrl_c.storage().load_settings();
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
                        Some("Backup restored".into()),
                    );
                }
                Err(e) => {
                    if let Some(ui) = weak.upgrade() {
                        ui.set_toast_message(format!("No backup found: {e}").into());
                    }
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
        ui.on_download_episode(move |provider, url, filename| {
            dispatch_async(
                &h,
                &ctrl_c,
                &http_c,
                &cache_c,
                weak.clone(),
                &sess_c,
                AppEvent::StartDownload {
                    provider: provider.into(),
                    url: url.into(),
                    filename: filename.into(),
                },
                false,
                Some("Download complete".into()),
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
        ui.on_player_prev_episode(move || {
            let next_ep = {
                let mut s = sess_c.lock().unwrap();
                let Some(idx) = s.active_episode_index.filter(|&i| i > 0) else {
                    return;
                };
                let new_idx = idx - 1;
                let Some(d) = &s.last_state.detail else { return; };
                let Some(ep) = d.episodes.get(new_idx) else { return; };
                let res = (d.api_name.clone(), ep.data.clone(), new_idx, d.episodes.len());
                s.active_episode_index = Some(new_idx);
                s.active_episode_data = res.1.clone();
                res
            };
            if let Some(ui) = weak.upgrade() {
                ui.set_has_prev_episode(next_ep.2 > 0);
                ui.set_has_next_episode(next_ep.2 + 1 < next_ep.3);
            }
            dispatch_async(
                &h,
                &ctrl_c,
                &http_c,
                &cache_c,
                weak.clone(),
                &sess_c,
                AppEvent::PlayEpisode {
                    provider: next_ep.0,
                    data: next_ep.1,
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
            let next_ep = {
                let mut s = sess_c.lock().unwrap();
                let Some(idx) = s.active_episode_index else { return; };
                let new_idx = idx + 1;
                let Some(d) = &s.last_state.detail else { return; };
                let Some(ep) = d.episodes.get(new_idx) else { return; };
                let res = (d.api_name.clone(), ep.data.clone(), new_idx, d.episodes.len());
                s.active_episode_index = Some(new_idx);
                s.active_episode_data = res.1.clone();
                res
            };
            if let Some(ui) = weak.upgrade() {
                ui.set_has_prev_episode(next_ep.2 > 0);
                ui.set_has_next_episode(next_ep.2 + 1 < next_ep.3);
            }
            dispatch_async(
                &h,
                &ctrl_c,
                &http_c,
                &cache_c,
                weak.clone(),
                &sess_c,
                AppEvent::PlayEpisode {
                    provider: next_ep.0,
                    data: next_ep.1,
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
        ui.on_player_cycle_speed(move || {
            const SPEEDS: [f32; 6] = [1.0, 1.25, 1.5, 2.0, 0.5, 0.75];
            let cur = sess_c.lock().unwrap().last_state.playback.speed;
            let idx = SPEEDS
                .iter()
                .position(|&s| (s - cur).abs() < 0.05)
                .map(|i| (i + 1) % SPEEDS.len())
                .unwrap_or(0);
            let next = SPEEDS[idx];
            dispatch_async(
                &h,
                &ctrl_c,
                &http_c,
                &cache_c,
                weak.clone(),
                &sess_c,
                AppEvent::SetSpeed { speed: next },
                false,
                Some(format!("Speed: {next}x")),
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
        ui.on_player_cycle_audio(move || {
            dispatch_async(
                &h,
                &ctrl_c,
                &http_c,
                &cache_c,
                weak.clone(),
                &sess_c,
                AppEvent::CycleAudio,
                false,
                Some("Cycled audio track".into()),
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
        ui.on_player_cycle_subtitle(move || {
            dispatch_async(
                &h,
                &ctrl_c,
                &http_c,
                &cache_c,
                weak.clone(),
                &sess_c,
                AppEvent::CycleSubtitle,
                false,
                Some("Cycled subtitle track".into()),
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
        let weak = ui.as_weak();
        ui.on_player_toggle_fullscreen(move || {
            if let Some(ui) = weak.upgrade() {
                let fs = ui.window().is_fullscreen();
                ui.window().set_fullscreen(!fs);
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
        ui.on_player_toggle_mute(move || {
            let cur_vol = sess_c.lock().unwrap().last_state.playback.volume;
            let new_vol = if cur_vol > 0 { 0 } else { 100 };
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
        let h = rt_handle.clone();
        let p = Arc::clone(&player_ref);
        Rc::new(move || {
            let weak_c = weak.clone();
            let h_c = h.clone();
            let p_c = Arc::clone(&p);
            timer.start(
                slint::TimerMode::SingleShot,
                Duration::from_millis(spec::AUTO_HIDE_DELAY_MS),
                move || {
                    if let Some(ui) = weak_c.upgrade() {
                        if ui.get_player_active() && ui.get_player_playing() {
                            ui.set_player_controls_visible(false);
                            let p_inner = Arc::clone(&p_c);
                            h_c.spawn(async move {
                                let _ = p_inner
                                    .send(PlayerCommand::SetSubtitleMarginY(spec::SUBTITLE_DEFAULT_ELEVATION))
                                    .await;
                            });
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
                        if ui.get_player_active() && !ui.get_player_playing() {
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
        let h = rt_handle.clone();
        let p = Arc::clone(&player_ref);
        ui.on_player_user_interaction(move || {
            if let Some(ui) = weak.upgrade() {
                ui.set_player_show_scrim(false);
                if ui.get_player_playing() {
                    scrim_t.stop();
                    sched_hide();
                } else {
                    sched_scrim();
                }
                let margin = if ui.get_player_controls_visible() { 70 } else { spec::SUBTITLE_DEFAULT_ELEVATION };
                let p_c = Arc::clone(&p);
                h.spawn(async move {
                    let _ = p_c.send(PlayerCommand::SetSubtitleMarginY(margin)).await;
                });
            }
        });
    }
    {
        let sched_hide = Rc::clone(&schedule_auto_hide);
        let sched_scrim = Rc::clone(&schedule_scrim);
        let scrim_t = Rc::clone(&scrim_timer);
        let weak = ui.as_weak();
        let h = rt_handle.clone();
        let p = Arc::clone(&player_ref);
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
                let margin = if next { 70 } else { spec::SUBTITLE_DEFAULT_ELEVATION };
                let p_c = Arc::clone(&p);
                h.spawn(async move {
                    let _ = p_c.send(PlayerCommand::SetSubtitleMarginY(margin)).await;
                });
            }
        });
    }
    {
        let weak = ui.as_weak();
        ui.on_player_toggle_lock(move || {
            if let Some(ui) = weak.upgrade() {
                let next = !ui.get_player_locked();
                ui.set_player_locked(next);
                ui.set_player_controls_visible(true);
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
            dispatch_async(
                &h,
                &ctrl_c,
                &http_c,
                &cache_c,
                weak.clone(),
                &sess_c,
                AppEvent::SetSpeed { speed },
                false,
                Some(format!("Speed: {speed:.2}x")),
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
        let hud = Rc::clone(&show_hud_briefly);
        ui.on_player_skip_op(move || {
            let pos = sess_c.lock().unwrap().last_state.playback.position_ms as i64;
            let dur = sess_c.lock().unwrap().last_state.playback.duration_ms as i64;
            let target = (pos + spec::SKIP_OP_SEEK_MS).min(dur.max(0)) as u64;
            if let Some(ui) = weak.upgrade() {
                ui.set_player_seek_indicator("+85s".into());
                hud();
            }
            dispatch_async(
                &h,
                &ctrl_c,
                &http_c,
                &cache_c,
                weak.clone(),
                &sess_c,
                AppEvent::SeekPlayback { position_ms: target },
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
                ui.set_toast_message(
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
            let idx = idx as usize;
            let (provider, ep_data, has_next) = {
                let mut s = sess_c.lock().unwrap();
                let Some(d) = s.last_state.detail.as_ref() else { return; };
                let Some(ep) = d.episodes.get(idx) else { return; };
                let api_name = d.api_name.clone();
                let ep_data = ep.data.clone();
                let has_next = idx + 1 < d.episodes.len();
                s.active_episode_data = ep_data.clone();
                s.active_episode_index = Some(idx);
                (api_name, ep_data, has_next)
            };
            if let Some(ui) = weak.upgrade() {
                ui.set_player_active_episode_index(idx as i32);
                ui.set_has_next_episode(has_next);
            }
            dispatch_async(
                &h,
                &ctrl_c,
                &http_c,
                &cache_c,
                weak.clone(),
                &sess_c,
                AppEvent::PlayEpisode {
                    provider,
                    data: ep_data,
                },
                false,
                Some("Loading episode...".into()),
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
        let hud = Rc::clone(&show_hud_briefly);
        ui.on_player_swipe_seek_preview(move |secs| {
            if let Some(ui) = weak.upgrade() {
                let label = if secs >= 0 { format!("+{secs}s") } else { format!("{secs}s") };
                ui.set_player_seek_indicator(label.into());
                hud();
            }
        });
    }
    {
        let weak = ui.as_weak();
        let hud = Rc::clone(&show_hud_briefly);
        ui.on_player_swipe_seek_commit(move |secs| {
            if let Some(ui) = weak.upgrade() {
                ui.set_player_seek_indicator("".into());
                hud();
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
    {
        let h = rt_handle.clone();
        let ctrl_c = Arc::clone(&ctrl);
        let sess_c = Arc::clone(&session);
        let weak = ui.as_weak();
        let ticks = Arc::clone(&tick_count);
        sync_timer.start(slint::TimerMode::Repeated, Duration::from_millis(500), move || {
            let (active, ep_data) = {
                let s = sess_c.lock().unwrap();
                (
                    s.last_state.playback.active_url.is_some(),
                    s.active_episode_data.clone(),
                )
            };
            if !active {
                return;
            }
            let n = ticks.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            let ctrl = Arc::clone(&ctrl_c);
            let sess = Arc::clone(&sess_c);
            let weak = weak.clone();
            h.spawn(async move {
                if let Ok(state) = ctrl.dispatch(AppEvent::SyncPlayback).await {
                    if n % 10 == 0 && state.playback.is_playing && state.playback.position_ms > 0 {
                        if let Some(media_url) = state.detail.as_ref().map(|d| d.url.clone()) {
                            let _ = ctrl
                                .dispatch(AppEvent::SaveResume {
                                    media_url,
                                    episode_data: ep_data,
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
                            if let Some(err) = &state.playback.last_error {
                                ui.set_toast_message(format!("Player error: {err}").into());
                            }
                            if state.playback.eof_reached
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

    ui.run()?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::format_ms;

    #[test]
    fn format_ms_renders_mm_ss() {
        assert_eq!(format_ms(0), "00:00");
        assert_eq!(format_ms(65_000), "01:05");
        assert_eq!(format_ms(3_600_000), "60:00");
    }
}
