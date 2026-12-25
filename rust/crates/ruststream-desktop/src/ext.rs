//! Everything behind `Ext.action`: menus, prompts, lists and the settings that need no Slint of their own.
use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::future::Future;
use std::path::PathBuf;

use ruststream_app::cast::{self, CastCommand, CastTarget};
use ruststream_app::features::{direct_link, external_player_args, Extras, SkipSegment};
use ruststream_app::link_loader::CachedLinks;
use ruststream_app::trackers::{Tracker, ANILIST_REDIRECT, MAL_REDIRECT};
use ruststream_app::DirectMedia;
use ruststream_core::models::{DubStatus, ExtractorLink, SearchResponse, ShowStatus, SiteClone, TvType};
use ruststream_downloads::{DownloadJob, DownloadSource, DownloadState};
use ruststream_player::FrameGrabber;
use ruststream_subtitles::{SubtitleHit, SubtitleSearchQuery, SubtitleService};
use ruststream_sync::{SyncScore, TrackedTitle};

use super::*;

const STATUSES: [(&str, WatchStatus); 5] = [
    ("Watching", WatchStatus::Watching),
    ("Completed", WatchStatus::Completed),
    ("On hold", WatchStatus::OnHold),
    ("Dropped", WatchStatus::Dropped),
    ("Plan to watch", WatchStatus::PlanToWatch),
];
const FAVORITES: &str = "Favorites";
const SUBSCRIPTIONS: &str = "Subscriptions";
const SORTS: [&str; 3] = ["Recently updated", "Name A to Z", "Name Z to A"];
const PROJECT: &str = "https://github.com/Sartuck/ruststream";

/// Shows what is on screen; only the UI thread touches it.
#[derive(Default)]
struct UiState {
    library_tab: String,
    library_sort: usize,
    library_query: String,
    tracker_lists: HashMap<&'static str, Vec<TrackedTitle>>,
    accounts: Vec<(Tracker, String)>,
    subtitle_keys: Vec<SubtitleService>,
    sections: Vec<Section>,
    dub: Option<DubStatus>,
    detail_for: String,
    extras_for: String,
    extras: Extras,
    fillers: HashSet<u32>,
    episode: (String, String), // data and title of the episode whose menu is open
    links: Option<CachedLinks>,
    hits: Vec<SubtitleHit>,
    targets: Vec<CastTarget>,
    casting: Option<CastTarget>,
    segments: Vec<SkipSegment>,
    segments_for: String,
    auto_skipped: Option<u64>,
    grabber: Option<Arc<FrameGrabber>>,
    preview_busy: bool,
    preview_want: Option<u64>,
    search_page: u32,
    home_page: u32,
    typed: u64,
    card: (String, String),
    tracked: Option<(Tracker, String, Option<SyncScore>)>,
    found: Vec<TrackedTitle>,
    profile: String,
    before_pip: Option<(bool, slint::PhysicalSize, slint::PhysicalPosition)>,
}

thread_local!(static UI: RefCell<UiState> = RefCell::default());

fn with<T>(f: impl FnOnce(&mut UiState) -> T) -> T {
    UI.with_borrow_mut(f)
}

#[derive(Clone)]
pub(crate) struct Ctx {
    pub rt: tokio::runtime::Handle,
    pub ctrl: Arc<AppController>,
    pub http: HttpClient,
    pub cache: ImageCache,
    pub session: Arc<Mutex<UiSession>>,
    pub ui: slint::Weak<AppWindow>,
}

impl Ctx {
    fn state(&self) -> AppState {
        self.session.lock().unwrap().last_state.clone()
    }

    fn dispatch(&self, event: AppEvent, open_detail: bool, toast: Option<&str>) {
        let toast = toast.map(str::to_string);
        dispatch_async(&self.rt, &self.ctrl, &self.http, &self.cache, self.ui.clone(), &self.session, event, open_detail, toast);
    }

    /// Do slow work in the background, then finish on the UI thread. A failure becomes a toast.
    fn run<T: Send + 'static>(
        &self,
        headline: &'static str,
        work: impl Future<Output = Result<T, RustStreamError>> + Send + 'static,
        done: impl FnOnce(&Ctx, &AppWindow, T) + Send + 'static,
    ) {
        let ctx = self.clone();
        self.rt.spawn(async move {
            let res = work.await;
            let state = ctx.ctrl.state().await;
            ctx.session.lock().unwrap().last_state = state.clone();
            spawn_missing_posters(&ctx.rt, &ctx.http, &ctx.cache, &ctx.session, &ctx.ui, &state);
            let _ = slint::invoke_from_event_loop(move || {
                let Some(ui) = ctx.ui.upgrade() else { return };
                match res {
                    Ok(value) => done(&ctx, &ui, value),
                    Err(e) => {
                        if let Some(msg) = error_toast(headline, &e) {
                            set_timed_toast(&ui, msg.into());
                        }
                    }
                }
                ctx.refresh(&ui);
            });
        });
    }

    /// Like `run`, for work that only needs a message at the end.
    fn run_toast<T: Send + 'static>(
        &self,
        headline: &'static str,
        work: impl Future<Output = Result<T, RustStreamError>> + Send + 'static,
        message: &'static str,
    ) {
        self.run(headline, work, move |_, ui, _| set_timed_toast(ui, message.into()));
    }

    fn refresh(&self, ui: &AppWindow) {
        let (state, link) = {
            let s = self.session.lock().unwrap();
            (s.last_state.clone(), s.active_link_index)
        };
        sync_state_to_ui(ui, &state, &self.cache, false, link);
    }

    fn change(&self, ui: &AppWindow, change: impl FnOnce(&mut Settings)) {
        let mut settings = self.state().settings;
        change(&mut settings);
        apply_theme(ui, &settings);
        // Kept here too, so that a second click before the first is saved adds to it.
        self.session.lock().unwrap().last_state.settings = settings.clone();
        self.dispatch(AppEvent::UpdateSettings { settings }, false, None);
    }

    pub fn download(&self, provider: String, data: String, title: String, link: Option<ExtractorLink>) {
        let detail = self.state().detail;
        let source = DownloadSource {
            provider,
            media_url: detail.as_ref().map(|d| d.url.clone()).unwrap_or_default(),
            episode_data: data,
            title: title.trim_end_matches(".mp4").to_string(),
            poster_url: detail.and_then(|d| d.poster_url),
        };
        let ctrl = Arc::clone(&self.ctrl);
        self.run_toast("Download Failed", async move { ctrl.download_episode(source, link).await }, "Download Started");
    }

    fn play_direct(&self, link: ExtractorLink, title: String) {
        let media = DirectMedia { title, media_url: link.url.clone(), episode_data: String::new() };
        let ctrl = Arc::clone(&self.ctrl);
        self.start_direct(async move { ctrl.play_direct(link, Vec::new(), media).await.map(|_| ()) });
    }

    fn start_direct(&self, work: impl Future<Output = Result<(), RustStreamError>> + Send + 'static) {
        self.session.lock().unwrap().cancel_play();
        self.run(LINKS_FAILED, work, |ctx, ui, ()| {
            {
                let mut s = ctx.session.lock().unwrap();
                s.active_episode_index = None;
                s.active_link_index = 0;
                s.active_episode_data.clear();
            }
            ui.set_player_active_episode_index(-1);
            ui.set_has_prev_episode(false);
            ui.set_has_next_episode(false);
        });
    }

    fn external(&self, link: ExtractorLink, start_ms: u64) {
        let player = self.state().settings.external_player;
        let Some(ui) = self.ui.upgrade() else { return };
        if player.is_empty() {
            set_timed_toast(&ui, "Choose a player in Settings, Player first".into());
            return;
        }
        if let Err(e) = std::process::Command::new(&player).args(external_player_args(&player, &link, start_ms)).spawn() {
            set_timed_toast(&ui, format!("Could not start the player\n{e}").into());
        }
    }

    fn cast_to(&self, target: CastTarget, link: ExtractorLink, position_ms: u64) {
        let to = target.clone();
        self.run(
            "Casting failed",
            async move {
                tokio::task::spawn_blocking(move || cast::play(&to, &link, position_ms))
                    .await
                    .map_err(|e| RustStreamError::ErrorLoading(e.to_string()))?
            },
            move |ctx, ui, ()| {
                set_timed_toast(ui, format!("Playing on {}", target.name).into());
                ui.global::<Ext>().set_casting(target.name.clone().into());
                with(|s| s.casting = Some(target));
                if ui.get_player_playing() {
                    ui.invoke_player_toggle_play();
                }
                let _ = ctx;
            },
        );
    }
}

// --- dialogs ---

fn item(label: impl Into<SharedString>, value: impl Into<SharedString>) -> MenuItem {
    MenuItem { label: label.into(), value: value.into(), ..Default::default() }
}

fn menu(ui: &AppWindow, key: &str, title: &str, items: Vec<MenuItem>) {
    let e = ui.global::<Ext>();
    e.set_menu_multi(false);
    e.set_menu_title(title.into());
    e.set_menu_items(model_rc(items));
    e.set_menu_key(key.into());
}

struct Prompt<'a> {
    key: &'a str,
    title: &'a str,
    hint: &'a str,
    labels: [&'a str; 2],
    text: &'a str,
    secret: bool,
}

impl Default for Prompt<'_> {
    fn default() -> Self {
        Self { key: "", title: "", hint: "", labels: ["", ""], text: "", secret: false }
    }
}

impl Prompt<'_> {
    fn open(self, ui: &AppWindow) {
        let e = ui.global::<Ext>();
        e.set_prompt_title(self.title.into());
        e.set_prompt_hint(self.hint.into());
        e.set_prompt_label(self.labels[0].into());
        e.set_prompt_label2(self.labels[1].into());
        e.set_prompt_text(self.text.into());
        e.set_prompt_text2("".into());
        e.set_prompt_secret(self.secret);
        e.set_prompt_key(self.key.into());
    }
}

fn info(ui: &AppWindow, title: &str, text: &str) {
    let e = ui.global::<Ext>();
    e.set_info_text(text.into());
    e.set_info_title(title.into());
}

fn copy(ui: &AppWindow, text: &str) {
    let msg = match arboard::Clipboard::new().and_then(|mut c| c.set_text(text)) {
        Ok(()) => "Copied".to_string(),
        Err(e) => format!("Could not copy\n{e}"),
    };
    set_timed_toast(ui, msg.into());
}

/// Providers supply some of these addresses, so only web pages are opened.
fn browse(ui: &AppWindow, url: &str) {
    let web = url.starts_with("https://") || url.starts_with("http://");
    if !web || webbrowser::open(url).is_err() {
        set_timed_toast(ui, "Could not open the browser".into());
    }
}

// --- settings ---

#[derive(PartialEq, Clone)]
struct Section {
    category: i32,
    title: &'static str,
    rows: Vec<PrefEntry>,
}

fn switch<'a>(s: &'a mut Settings, key: &str) -> Option<&'a mut bool> {
    Some(match key {
        "github_proxy" => &mut s.github_proxy,
        "nsfw" => &mut s.nsfw_enabled,
        "show_sub" => &mut s.show_sub,
        "show_dub" => &mut s.show_dub,
        "torrents" => &mut s.torrents_enabled,
        "confirm_exit" => &mut s.confirm_exit,
        "check_updates" => &mut s.check_updates,
        "prerelease" => &mut s.prerelease_updates,
        "sub_bold" => &mut s.sub_style.bold,
        "sub_italic" => &mut s.sub_style.italic,
        "sub_captions" => &mut s.sub_style.remove_captions,
        "disk_cache" => &mut s.disk_cache,
        "skip_times" => &mut s.skip_times,
        "auto_skip" => &mut s.auto_skip,
        "double_tap_pause" => &mut s.double_tap_pause,
        "seek_preview" => &mut s.seek_preview,
        "player_title" => &mut s.show_player_title,
        "player_info" => &mut s.show_player_info,
        "player_labels" => &mut s.show_player_labels,
        "poster_titles" => &mut s.poster_titles,
        "poster_badges" => &mut s.poster_badges,
        "show_cast" => &mut s.show_cast,
        "show_trailers" => &mut s.show_trailers,
        "show_fillers" => &mut s.show_fillers,
        "random" => &mut s.random_button,
        "group_search" => &mut s.group_search,
        "suggestions" => &mut s.search_suggestions,
        "save_history" => &mut s.save_search_history,
        "choose_profile" => &mut s.choose_profile_at_start,
        "track_progress" => &mut s.track_progress,
        "auto_update" => &mut s.auto_update_plugins,
        "auto_download" => &mut s.auto_download_plugins,
        _ => return None,
    })
}

struct Picker {
    title: &'static str,
    multi: bool,
    /// Label and value
    items: Vec<(String, String)>,
    chosen: Vec<String>,
}

const COLORS: [(&str, &str); 7] = [
    ("White", "#FFFFFF"),
    ("Yellow", "#FFEB3B"),
    ("Cyan", "#4DD0E1"),
    ("Green", "#8BC34A"),
    ("Pink", "#F48FB1"),
    ("Gray", "#BDBDBD"),
    ("Black", "#000000"),
];
const LANGUAGES: [&str; 20] = [
    "en", "ja", "es", "fr", "de", "it", "pt", "ru", "ko", "zh", "ar", "hi", "tr", "pl", "nl", "sv", "id", "vi", "th", "uk",
];
const TYPES: [(&str, TvType); 14] = [
    ("Movies", TvType::Movie),
    ("TV shows", TvType::TvSeries),
    ("Anime", TvType::Anime),
    ("Anime movies", TvType::AnimeMovie),
    ("OVA", TvType::Ova),
    ("Cartoons", TvType::Cartoon),
    ("Documentaries", TvType::Documentary),
    ("Asian drama", TvType::AsianDrama),
    ("Live", TvType::Live),
    ("Torrents", TvType::Torrent),
    ("Audio", TvType::Audio),
    ("Audiobooks", TvType::AudioBook),
    ("Podcasts", TvType::Podcast),
    ("Other", TvType::Others),
];

fn picker(key: &str, st: &AppState) -> Option<Picker> {
    let s = &st.settings;
    let plain = |items: &[&str]| items.iter().map(|i| (i.to_string(), i.to_string())).collect::<Vec<_>>();
    let numbers = |unit: &str, items: &[u32]| {
        items.iter().map(|n| (format!("{n}{unit}"), n.to_string())).collect::<Vec<_>>()
    };
    let colors = || COLORS.map(|(l, v)| (l.to_string(), v.to_string())).to_vec();
    let languages = || LANGUAGES.map(|l| (language_name(l), l.to_string())).to_vec();
    let one = |title, items, chosen: String| Picker { title, multi: false, items, chosen: vec![chosen] };
    let many = |title, items, chosen: &[String]| Picker { title, multi: true, items, chosen: chosen.to_vec() };
    Some(match key {
        "parallel" => one("Parallel downloads", numbers("", &[1, 2, 3, 4, 6, 8]), s.parallel_downloads.to_string()),
        "sub_font" => one(
            "Subtitle font",
            plain(&["sans-serif", "serif", "monospace", "Arial", "Verdana", "Trebuchet MS", "Georgia", "Comic Sans MS"]),
            s.sub_style.font.clone(),
        ),
        "sub_color" => one("Subtitle color", colors(), s.sub_style.color.clone()),
        "sub_outline_color" => one("Outline color", colors(), s.sub_style.outline_color.clone()),
        "sub_outline" => one("Outline width", plain(&["0", "1", "1.5", "2.5", "4", "6"]), s.sub_style.outline.to_string()),
        "sub_shadow" => one("Shadow", plain(&["0", "1", "2", "4"]), s.sub_style.shadow.to_string()),
        "sub_background" => {
            one("Background", numbers("%", &[0, 25, 50, 75, 100]), s.sub_style.background_opacity.to_string())
        }
        "sub_elevation" => one("Distance from the bottom", numbers("", &[0, 20, 40, 60, 100, 150]), s.sub_style.elevation.to_string()),
        "sub_lang" => one("Preferred subtitle language", languages(), s.prefer_sub_lang.clone()),
        "audio_lang" => one("Preferred audio language", languages(), s.prefer_audio_lang.clone()),
        "quality" => {
            let mut items = vec![("Best available".to_string(), "0".to_string())];
            items.extend(numbers("p", &[2160, 1440, 1080, 720, 480, 360]));
            one("Preferred quality", items, s.preferred_quality.to_string())
        }
        "cache_mb" => one("Buffer size", numbers(" MB", &[50, 100, 150, 300, 500, 1000]), s.cache_mb.to_string()),
        "cache_secs" => one("Buffer length", numbers(" s", &[30, 60, 120, 300, 600]), s.cache_secs.to_string()),
        "media_types" => many(
            "Preferred media",
            TYPES.map(|(label, t)| (label.to_string(), format!("{t:?}"))).to_vec(),
            &s.media_types,
        ),
        "hidden_qualities" => many(
            "Hide these qualities",
            plain(&["Cam", "CamRip", "HdCam", "Telesync", "WorkPrint", "Telecine", "SD", "DVD", "HQ", "HD", "HDR", "BlueRay", "WebRip", "UHD"]),
            &s.hidden_qualities,
        ),
        "provider_langs" => {
            let mut langs: Vec<String> = st.providers.iter().map(|p| p.lang.clone()).filter(|l| !l.is_empty()).collect();
            langs.extend(s.provider_langs.clone());
            langs.sort();
            langs.dedup();
            many("Provider languages", langs.into_iter().map(|l| (language_name(&l), l)).collect(), &s.provider_langs)
        }
        "language" => {
            let mut items = vec![("English".to_string(), "en".to_string())];
            items.extend(lang::LANGUAGES.map(|(code, name)| (name.to_string(), code.to_string())));
            one("App language", items, s.language.clone())
        }
        "poster_width" => one(
            "Poster size",
            vec![("Small".into(), "120".into()), ("Medium".into(), "150".into()), ("Large".into(), "190".into()), ("Huge".into(), "240".into())],
            s.poster_width.to_string(),
        ),
        "backup_every" => one(
            "Automatic backup",
            vec![("Never".into(), "0".into()), ("Every 6 hours".into(), "6".into()), ("Every day".into(), "24".into()), ("Every week".into(), "168".into())],
            s.backup_every_hours.to_string(),
        ),
        _ => return None,
    })
}

fn pick(s: &mut Settings, key: &str, value: &str) {
    fn flip(list: &mut Vec<String>, value: &str) {
        match list.iter().position(|v| v == value) {
            Some(i) => drop(list.remove(i)),
            None => list.push(value.into()),
        }
    }
    fn number<T: std::str::FromStr>(slot: &mut T, value: &str) {
        if let Ok(v) = value.parse() {
            *slot = v;
        }
    }
    match key {
        "parallel" => number(&mut s.parallel_downloads, value),
        "sub_font" => s.sub_style.font = value.into(),
        "sub_color" => s.sub_style.color = value.into(),
        "sub_outline_color" => s.sub_style.outline_color = value.into(),
        "sub_outline" => number(&mut s.sub_style.outline, value),
        "sub_shadow" => number(&mut s.sub_style.shadow, value),
        "sub_background" => number(&mut s.sub_style.background_opacity, value),
        "sub_elevation" => number(&mut s.sub_style.elevation, value),
        "sub_lang" => s.prefer_sub_lang = value.into(),
        "audio_lang" => s.prefer_audio_lang = value.into(),
        "quality" => number(&mut s.preferred_quality, value),
        "cache_mb" => number(&mut s.cache_mb, value),
        "cache_secs" => number(&mut s.cache_secs, value),
        "language" => s.language = value.into(),
        "poster_width" => number(&mut s.poster_width, value),
        "backup_every" => number(&mut s.backup_every_hours, value),
        "media_types" => flip(&mut s.media_types, value),
        "hidden_qualities" => flip(&mut s.hidden_qualities, value),
        "provider_langs" => flip(&mut s.provider_langs, value),
        _ => {}
    }
}

fn open_picker(ui: &AppWindow, key: &str, st: &AppState) {
    let Some(p) = picker(key, st) else { return };
    let items = p
        .items
        .into_iter()
        .map(|(label, value)| MenuItem {
            checked: p.chosen.contains(&value),
            label: label.into(),
            value: value.into(),
            ..Default::default()
        })
        .collect();
    menu(ui, &format!("set:{key}"), p.title, items);
    ui.global::<Ext>().set_menu_multi(p.multi);
}

fn sections(st: &AppState, ui: &UiState) -> Vec<Section> {
    let mut s = st.settings.clone();
    let mut toggle = |key: &str, title: &str, summary: &str| PrefEntry {
        key: key.into(),
        title: title.into(),
        summary: summary.into(),
        kind: 1,
        checked: switch(&mut s, key).is_some_and(|v| *v),
        ..Default::default()
    };
    let choice = |key: &str, title: &str, summary: &str| {
        let value = picker(key, st).map_or(String::new(), |p| {
            let names: Vec<&str> =
                p.items.iter().filter(|(_, v)| p.chosen.contains(v)).map(|(l, _)| l.as_str()).collect();
            match names.len() {
                0 if p.multi => if key == "hidden_qualities" { "None".into() } else { "All".into() },
                0 => p.chosen.join(""),
                1..=2 => names.join(", "),
                n => format!("{n} chosen"),
            }
        });
        PrefEntry { key: key.into(), title: title.into(), summary: summary.into(), value: value.into(), ..Default::default() }
    };
    let action = |key: &str, title: &str, summary: &str, value: &str| PrefEntry {
        key: key.into(),
        title: title.into(),
        summary: summary.into(),
        value: value.into(),
        ..Default::default()
    };
    let set = &st.settings;
    let folder = |dir: &Option<String>| dir.clone().unwrap_or_else(|| "In the app's data folder".into());
    let mut out = Vec::new();
    let mut add = |category, title, rows| out.push(Section { category, title, rows });

    add(0, "Content", vec![
        choice("media_types", "Preferred media", "Hides other kinds of titles and providers in search"),
        choice("provider_langs", "Provider languages", "Search only providers in these languages"),
        choice("hidden_qualities", "Hide qualities in search", "Leaves out results marked with them"),
        toggle("show_sub", "Show subbed anime", ""),
        toggle("show_dub", "Show dubbed anime", ""),
        toggle("nsfw", "Show adult content", "Includes providers and results marked as adult"),
    ]);
    add(0, "Downloads", vec![
        action("download_dir", "Download folder", &folder(&set.download_dir), ""),
        choice("parallel", "Parallel downloads", "How many files download at the same time"),
    ]);
    add(0, "Network and torrents", vec![
        toggle("github_proxy", "Fetch GitHub files through jsDelivr", "For networks that block GitHub. Applies after a restart."),
        toggle("torrents", "Play and download torrents", "Other people can see your IP address, and parts of the video are uploaded to them while you watch or download it"),
    ]);
    add(0, "App", vec![
        toggle("confirm_exit", "Ask before closing", ""),
        toggle("check_updates", "Check for updates at start", ""),
        toggle("prerelease", "Include test versions", ""),
        action("update", "Check for updates now", "", concat!("v", env!("CARGO_PKG_VERSION"))),
        action("log", "Show log", "Errors since the app was started", ""),
        action("legal", "Legal notice", "", ""),
        action("project", "Project page", PROJECT, ""),
    ]);
    add(1, "Subtitle style", vec![
        choice("sub_font", "Font", ""),
        choice("sub_color", "Text color", ""),
        choice("sub_outline_color", "Outline color", ""),
        choice("sub_outline", "Outline width", ""),
        choice("sub_shadow", "Shadow", ""),
        choice("sub_background", "Background", ""),
        choice("sub_elevation", "Distance from the bottom", ""),
        toggle("sub_bold", "Bold", ""),
        toggle("sub_italic", "Italic", ""),
        toggle("sub_captions", "Remove sound descriptions", "Leaves out lines such as [door slams]"),
    ]);
    add(1, "Languages and sources", vec![
        choice("sub_lang", "Preferred subtitle language", "Also downloaded with a video"),
        choice("audio_lang", "Preferred audio language", ""),
        choice("quality", "Preferred quality", "The closest source plays first"),
        action("priority", "Source priority", "Which sources to try first", ""),
        action("external", "External player", if set.external_player.is_empty() { "Off: videos open in RustStream" } else { &set.external_player }, ""),
    ]);
    add(1, "Subtitle search", SubtitleService::ALL.iter().filter(|s| s.needs_key()).map(|service| {
        let known = ui.subtitle_keys.contains(service);
        action(&format!("key:{}", service.label()), service.label(), "Needs a free API key from your own account there", if known { "Key saved" } else { "Add key" })
    }).collect());
    add(1, "Buffering", vec![
        choice("cache_mb", "Buffer size", ""),
        choice("cache_secs", "Buffer length", ""),
        toggle("disk_cache", "Buffer on disk", "Saves memory; the file is deleted when the video closes"),
    ]);
    add(1, "Skipping and screen", vec![
        toggle("skip_times", "Look up openings and endings", "Asks AniSkip or TheIntroDB for the episode you play"),
        toggle("auto_skip", "Skip them automatically", ""),
        toggle("seek_preview", "Preview pictures on the seek bar", "Opens the video a second time while you point at the bar"),
        toggle("double_tap_pause", "Double-click the middle to pause", ""),
        toggle("player_title", "Show the title", ""),
        toggle("player_info", "Show resolution and codec", ""),
        toggle("player_labels", "Show names on the player buttons", ""),
    ]);
    add(2, "Tools", vec![action("test", "Test providers", "Tries a search, a title and its links on each", "")]);
    let mut clones: Vec<PrefEntry> = set
        .site_clones
        .iter()
        .map(|c| action(&format!("clone:{}", c.name), &c.name, &format!("{} on {}", c.provider, c.url), "Remove"))
        .collect();
    clones.push(action("clone_add", "Add a site clone", "Uses a provider on another address, for a mirror or a site that moved", ""));
    add(2, "Site clones", clones);
    add(3, "Language", vec![choice("language", "App language", "Names from providers and some messages stay in their own language")]);
    add(3, "Posters", vec![
        choice("poster_width", "Poster size", ""),
        toggle("poster_titles", "Names under posters", ""),
        toggle("poster_badges", "Labels on posters", ""),
    ]);
    add(3, "Title page and home", vec![
        toggle("show_cast", "Show cast", ""),
        toggle("show_trailers", "Show trailers", ""),
        toggle("show_fillers", "Mark filler episodes", "Asks Jikan (MyAnimeList) about each anime you open"),
        toggle("random", "Random button", "Opens a random title from the home page"),
    ]);
    add(3, "Search", vec![
        toggle("group_search", "Group results by provider", ""),
        toggle("suggestions", "Suggestions while typing", "Sends what you type to IMDb"),
        toggle("save_history", "Remember searches", ""),
    ]);
    add(4, "Automatic backup", vec![
        choice("backup_every", "Automatic backup", ""),
        action("backup_dir", "Backup folder", &folder(&set.backup_dir), ""),
    ]);
    add(5, "This profile", vec![
        action("profile_add", "Add a profile", "", ""),
        action("profile_rename", "Rename this profile", "", ""),
        action("profile_pin", "PIN for this profile", "Keeps others out of the profile in this app. It does not encrypt anything.", ""),
        action("profile_delete", "Delete this profile", "Deletes its library and history", ""),
        toggle("choose_profile", "Choose a profile at start", ""),
    ]);
    let mut trackers: Vec<PrefEntry> = Tracker::ALL
        .iter()
        .map(|t| {
            let name = ui.accounts.iter().find(|(a, _)| a == t).map(|(_, n)| n.as_str());
            action(&format!("tracker:{}", t.label()), t.label(), if name.is_some() { "Signed in" } else { "" }, name.unwrap_or("Sign in"))
        })
        .collect();
    trackers.push(toggle("track_progress", "Update progress", "Tells signed-in trackers when you finish an episode"));
    add(5, "Trackers", trackers);
    add(6, "Automatic", vec![
        toggle("auto_update", "Update plugins at start", "Asks before installing each one"),
        toggle("auto_download", "Offer new plugins at start", "Asks before installing each one"),
    ]);
    out
}

// --- filling the screens ---

pub(crate) fn to_card(cache: &ImageCache, r: &SearchResponse) -> MediaCard {
    let versions = [(DubStatus::Dubbed, "Dub"), (DubStatus::Subbed, "Sub")];
    let versions: Vec<String> = versions
        .iter()
        .filter_map(|(d, name)| r.episodes.get(d).map(|n| if *n > 0 { format!("{name} {n}") } else { name.to_string() }))
        .collect();
    MediaCard {
        name: r.name.clone().into(),
        url: r.url.clone().into(),
        api_name: r.api_name.clone().into(),
        media_type: if versions.is_empty() { format!("{:?}", r.tv_type) } else { versions.join(" · ") }.into(),
        quality: r.quality.clone().unwrap_or_default().into(),
        year: r.year.map(|y| y.to_string()).unwrap_or_default().into(),
        poster: cached_poster(cache, r.poster_url.as_deref()),
        progress: 0.0,
    }
}

/// Titles with something left to watch, the last one first.
fn unfinished(st: &AppState) -> Vec<(&SearchResponse, f32)> {
    let mut seen = HashSet::new();
    st.history
        .iter()
        .filter(|h| seen.insert(&h.media_url))
        .filter_map(|h| {
            let title = st.titles.get(&h.media_url)?;
            let progress = if h.duration_ms > 0 { h.position_ms as f32 / h.duration_ms as f32 } else { 0.0 };
            let single = matches!(title.tv_type, TvType::Movie | TvType::AnimeMovie);
            (progress < 0.95 || !single).then_some((title, progress))
        })
        .collect()
}

pub(crate) fn continue_row(st: &AppState, cache: &ImageCache) -> Option<HomeRow> {
    let cards: Vec<MediaCard> =
        unfinished(st).into_iter().map(|(t, progress)| MediaCard { progress, ..to_card(cache, t) }).collect();
    (!cards.is_empty()).then(|| HomeRow { name: "Continue watching".into(), cards: model_rc(cards) })
}

pub(crate) fn extra_posters(st: &AppState) -> Vec<String> {
    let recommended = st.detail.iter().flat_map(|d| &d.recommendations);
    let titles = unfinished(st).into_iter().map(|(t, _)| t);
    st.favorites
        .iter()
        .chain(&st.subscriptions)
        .chain(titles)
        .chain(recommended)
        .filter_map(|c| c.poster_url.clone())
        .collect()
}

fn library_cards(st: &AppState, ui: &UiState, cache: &ImageCache) -> Vec<MediaCard> {
    let mut cards: Vec<MediaCard> = match ui.library_tab.as_str() {
        FAVORITES => st.favorites.iter().map(|c| to_card(cache, c)).collect(),
        SUBSCRIPTIONS => st.subscriptions.iter().map(|c| to_card(cache, c)).collect(),
        tab if Tracker::from_label(tab).is_some() => ui
            .tracker_lists
            .get(tab)
            .into_iter()
            .flatten()
            .map(|t| {
                let entry = t.entry.as_ref();
                let status = entry.and_then(|e| STATUSES.iter().find(|(_, s)| *s == e.status)).map_or("", |(l, _)| l);
                let seen = entry.and_then(|e| e.watched_episodes).unwrap_or(0);
                MediaCard {
                    name: t.title.clone().into(),
                    api_name: tab.into(),
                    // Opening it searches the providers for this name.
                    url: t.title.clone().into(),
                    quality: status.into(),
                    year: t.episodes.map(|n| format!("{seen} / {n}")).unwrap_or_default().into(),
                    poster: cached_poster(cache, t.poster_url.as_deref()),
                    ..Default::default()
                }
            })
            .collect(),
        tab => {
            let wanted = STATUSES.iter().find(|(l, _)| *l == tab).map(|(_, s)| *s);
            st.bookmarks
                .iter()
                .filter(|b| wanted.is_none_or(|s| b.watch_status == s))
                .map(|b| MediaCard {
                    name: b.name.clone().into(),
                    url: b.url.clone().into(),
                    api_name: b.api_name.clone().into(),
                    media_type: format!("{:?}", b.tv_type).into(),
                    quality: STATUSES.iter().find(|(_, s)| *s == b.watch_status).map_or("", |(l, _)| l).into(),
                    poster: cached_poster(cache, b.poster_url.as_deref()),
                    ..Default::default()
                })
                .collect()
        }
    };
    let query = ui.library_query.trim().to_lowercase();
    cards.retain(|c| c.name.to_lowercase().contains(&query));
    match ui.library_sort {
        1 => cards.sort_by_key(|c| c.name.to_lowercase()),
        2 => cards.sort_by_key(|c| std::cmp::Reverse(c.name.to_lowercase())),
        _ => {}
    }
    cards
}

/// The episode the play button starts: the unfinished one, else the one after the last finished.
fn next_up(d: &LoadResponse, progress: &[ruststream_storage::ResumePosition]) -> (usize, bool) {
    let Some(last) = progress.first() else { return (0, false) };
    let Some(i) = d.episodes.iter().position(|e| e.data == last.episode_data) else { return (0, false) };
    if last.duration_ms > 0 && last.position_ms >= last.duration_ms / 100 * 95 {
        if i + 1 < d.episodes.len() { (i + 1, true) } else { (0, false) }
    } else {
        (i, true)
    }
}

fn download_row(d: &DownloadJob) -> DownloadRow {
    let mb = |bytes: u64| format!("{:.1}", bytes as f64 / 1_000_000.0);
    let size = match (d.total_bytes, d.segments) {
        _ if d.state == DownloadState::Completed => format!("{} MB", mb(d.downloaded_bytes)),
        (_, Some((done, total))) => format!("{} MB, part {done} of {total}", mb(d.downloaded_bytes)),
        (Some(total), _) => format!("{} of {} MB", mb(d.downloaded_bytes), mb(total)),
        _ => format!("{} MB", mb(d.downloaded_bytes)),
    };
    let state = match &d.state {
        DownloadState::Queued => "Waiting".to_string(),
        DownloadState::Downloading => format!("Downloading {:.0}%", d.progress() * 100.0),
        DownloadState::Paused => "Paused".into(),
        DownloadState::Completed => "Completed".into(),
        DownloadState::Failed(e) => format!("Failed: {e}"),
    };
    let file = d.dest_path.file_stem().map(|n| n.to_string_lossy().into_owned());
    DownloadRow {
        id: d.id.to_string().into(),
        name: file.unwrap_or_else(|| d.url.clone()).into(),
        status: format!("{size} · {state}").into(),
        progress: d.progress(),
        state: match d.state {
            DownloadState::Queued | DownloadState::Downloading => 0,
            DownloadState::Paused | DownloadState::Failed(_) => 1,
            DownloadState::Completed => 2,
        },
    }
}

fn sync_downloads(ui: &AppWindow, st: &AppState) {
    let rows: Vec<DownloadRow> = st.downloads.iter().rev().map(download_row).collect();
    let e = ui.global::<Ext>();
    let shown = e.get_downloads();
    if shown.row_count() == rows.len() && shown.iter().zip(&rows).all(|(a, b)| a.id == b.id) {
        // Updated in place, so a click during a download is not lost.
        for (i, row) in rows.into_iter().enumerate() {
            if shown.row_data(i).as_ref() != Some(&row) {
                shown.set_row_data(i, row);
            }
        }
    } else {
        e.set_downloads(model_rc(rows));
    }
}

fn strings(items: impl IntoIterator<Item = String>) -> ModelRc<SharedString> {
    model_rc(items.into_iter().map(SharedString::from).collect())
}

/// Called whenever the state changes.
pub(crate) fn sync(ui: &AppWindow, st: &AppState, cache: &ImageCache) {
    let e = ui.global::<Ext>();
    let s = &st.settings;
    sync_downloads(ui, st);

    let mut rows: Vec<(String, Vec<MediaCard>)> = Vec::new();
    for r in &st.search_results {
        match rows.iter_mut().find(|(name, _)| *name == r.api_name) {
            Some((_, cards)) => cards.push(to_card(cache, r)),
            None => rows.push((r.api_name.clone(), vec![to_card(cache, r)])),
        }
    }
    let rows = rows.into_iter().map(|(name, cards)| HomeRow { name: name.into(), cards: model_rc(cards) }).collect();
    ui.set_search_rows(model_rc(rows));
    ui.set_search_results(model_rc(st.search_results.iter().map(|r| to_card(cache, r)).collect()));
    e.set_search_history(strings(st.search_history.iter().cloned()));
    e.set_grouped(s.group_search);
    e.set_more_home(st.home.as_ref().is_some_and(|h| h.has_next));
    e.set_random_button(s.random_button);
    e.set_poster_width(f32::from(s.poster_width));
    e.set_poster_titles(s.poster_titles);
    e.set_poster_badges(s.poster_badges);
    e.set_show_title(s.show_player_title);
    e.set_show_info(s.show_player_info);
    e.set_show_labels(s.show_player_labels);
    e.set_double_tap_pause(s.double_tap_pause);
    ui.set_profile_initial(s.active_profile.chars().next().unwrap_or('?').to_uppercase().to_string().into());

    with(|u| {
        let sections = sections(st, u);
        if sections != u.sections {
            let rows = |s: &Section| PrefSection { category: s.category, title: s.title.into(), rows: model_rc(s.rows.clone()) };
            e.set_prefs(model_rc(sections.iter().map(rows).collect()));
            u.sections = sections;
        }

        let mut tabs = vec!["All".to_string()];
        tabs.extend(STATUSES.iter().map(|(l, _)| l.to_string()));
        tabs.extend([FAVORITES.to_string(), SUBSCRIPTIONS.to_string()]);
        tabs.extend(u.accounts.iter().map(|(t, _)| t.label().to_string()));
        if !tabs.contains(&u.library_tab) {
            u.library_tab = "All".into();
        }
        e.set_library_tabs(strings(tabs));
        e.set_library_tab(u.library_tab.clone().into());
        e.set_library_sort(SORTS[u.library_sort].into());
        ui.set_bookmarks(model_rc(library_cards(st, u, cache)));

        let Some(d) = &st.detail else { return };
        if u.detail_for != d.url {
            u.detail_for = d.url.clone();
            (u.extras, u.fillers, u.dub) = Default::default();
        }
        let mut facts = Vec::new();
        facts.extend(d.rating.filter(|r| *r > 0.0).map(|r| format!("★ {r:.1}")));
        facts.extend(d.duration.filter(|m| *m > 0).map(|m| episodes::readable_minutes(m.into())));
        facts.extend(d.status.map(|s| if s == ShowStatus::Ongoing { "Ongoing".to_string() } else { "Completed".into() }));
        e.set_facts(facts.join("  ·  ").into());
        e.set_tags(strings(d.tags.iter().take(6).cloned()));
        e.set_cast(if s.show_cast { d.actors.iter().take(12).cloned().collect::<Vec<_>>().join(", ") } else { String::new() }.into());
        e.set_next_airing(
            u.extras.next_airing.map(|(n, at)| format!("Episode {n}: {}", episodes::air_date(at * 1000, now_ms()))).unwrap_or_default().into(),
        );
        e.set_favorite(st.favorites.iter().any(|c| c.url == d.url));
        e.set_subscribed(st.subscriptions.iter().any(|c| c.url == d.url));
        let status = st.bookmarks.iter().find(|b| b.url == d.url).map(|b| b.watch_status);
        e.set_watch_status(status.and_then(|s| STATUSES.iter().find(|(_, w)| *w == s)).map_or("", |(l, _)| l).into());
        ui.set_recommendations(model_rc(
            d.recommendations
                .iter()
                .map(|r| SearchResponse { api_name: if r.api_name.is_empty() { d.api_name.clone() } else { r.api_name.clone() }, ..r.clone() })
                .map(|r| to_card(cache, &r))
                .collect(),
        ));
        let versions = dub_versions(d);
        e.set_dub_choice(match (versions.len() > 1, u.dub) {
            (false, _) => "",
            (_, None) => "Sub and dub",
            (_, Some(DubStatus::Subbed)) => "Subbed",
            (_, Some(DubStatus::Dubbed)) => "Dubbed",
        }.into());
        let (i, resumed) = next_up(d, &st.episode_progress);
        let number = d.episodes.get(i).map_or(1, |e| episodes::number(e, i));
        e.set_resume_label(match (resumed, d.episodes.len() > 1) {
            (true, true) => format!("Resume episode {number}"),
            (true, false) => "Resume".into(),
            _ => "Play".into(),
        }.into());
    });
}

fn dub_versions(d: &LoadResponse) -> HashSet<DubStatus> {
    d.episodes.iter().filter_map(|e| e.dub_status).collect()
}

/// Whether the episode is of the version picked on the title page.
pub(crate) fn shows_episode(e: &ruststream_core::models::Episode) -> bool {
    with(|u| u.dub.is_none() || e.dub_status.is_none() || e.dub_status == u.dub)
}

pub(crate) fn is_filler(number: u32) -> bool {
    with(|u| u.fillers.contains(&number))
}

pub(crate) fn now_ms() -> i64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |t| t.as_millis() as i64)
}

/// Address and episode under which the position of the current video is kept.
pub(crate) fn now_playing(st: &AppState, episode_data: &str) -> Option<(String, String)> {
    match &st.direct {
        Some(d) => Some((d.media_url.clone(), d.episode_data.clone())),
        None => st.detail.as_ref().map(|d| (d.url.clone(), episode_data.to_string())),
    }
}

/// An opening or ending found online, when the video itself has no chapter for it.
pub(crate) fn online_segment(position_ms: u64, duration_ms: u64) -> Option<(&'static str, u64)> {
    with(|u| segment_at(&u.segments, position_ms, duration_ms))
}

fn segment_at(segments: &[SkipSegment], position_ms: u64, duration_ms: u64) -> Option<(&'static str, u64)> {
    segments.iter().find_map(|s| {
        let end = s.end_ms.unwrap_or(duration_ms).min(duration_ms);
        let label = match s.label.as_str() {
            "Opening" => "Skip Opening",
            "Ending" => "Skip Ending",
            _ => "Skip Recap",
        };
        // A second before the end the button would only get in the way.
        (position_ms >= s.start_ms && position_ms + 1000 < end).then_some((label, end))
    })
}

/// Runs with every poll of the player.
pub(crate) fn tick(ctx: &Ctx, ui: &AppWindow, st: &AppState, episode_data: &str) {
    let s = &st.settings;
    let pb = &st.playback;
    let playing = format!("{}|{episode_data}", pb.active_url.as_deref().unwrap_or_default());
    let fetch = with(|u| {
        if pb.duration_ms == 0 || u.segments_for == playing {
            return false;
        }
        u.segments_for = playing.clone();
        u.segments.clear();
        u.auto_skipped = None;
        s.skip_times && st.direct.is_none()
    });
    if fetch {
        let (ctx, data, duration) = (ctx.clone(), episode_data.to_string(), pb.duration_ms);
        ctx.rt.clone().spawn(async move {
            match ctx.ctrl.find_skip_segments(&data, duration).await {
                Ok(found) => {
                    let _ = slint::invoke_from_event_loop(move || {
                        with(|u| {
                            if u.segments_for == playing {
                                u.segments = found;
                            }
                        })
                    });
                }
                Err(e) => eprintln!("no skip times: {e}"),
            }
        });
    }
    if s.auto_skip && pb.is_playing {
        let target = active_skip_chapter(&pb.chapters, pb.position_ms).or_else(|| online_segment(pb.position_ms, pb.duration_ms));
        // Once per segment, so that going back to watch it works.
        if let Some((label, end)) = target.filter(|(_, end)| with(|u| u.auto_skipped.replace(*end)) != Some(*end)) {
            let _ = end;
            ui.invoke_player_skip_chapter();
            set_timed_toast(ui, label.replacen("Skip", "Skipped", 1).into());
        }
    }
}

pub(crate) fn player_closed(ctx: &Ctx, ui: &AppWindow) {
    if ui.global::<Ext>().get_pip() {
        toggle_pip(ui);
    }
    ui.global::<Ext>().set_preview(Image::default());
    if let Some(grabber) = with(|u| {
        u.preview_want = None;
        u.grabber.clone()
    }) {
        ctx.rt.spawn(async move { grabber.close().await });
    }
}

/// A small window that stays above the others.
fn toggle_pip(ui: &AppWindow) {
    let e = ui.global::<Ext>();
    let window = ui.window();
    if e.get_pip() {
        e.set_pip(false);
        if let Some((maximized, size, position)) = with(|u| u.before_pip.take()) {
            window.set_size(size);
            window.set_position(position);
            window.set_maximized(maximized);
        }
        return;
    }
    if !ui.get_player_active() {
        return;
    }
    set_fullscreen(ui, false);
    let maximized = window.is_maximized();
    window.set_maximized(false);
    e.set_pip(true);
    let weak = ui.as_weak();
    // After the window has its normal size and the lower minimum.
    slint::Timer::single_shot(Duration::from_millis(80), move || {
        let Some(ui) = weak.upgrade().filter(|ui| ui.global::<Ext>().get_pip()) else { return };
        let window = ui.window();
        let (size, position) = (window.size(), window.position());
        with(|u| u.before_pip = Some((maximized, size, position)));
        let small = slint::LogicalSize::new(480.0, 270.0).to_physical(window.scale_factor());
        window.set_size(small);
        window.set_position(slint::PhysicalPosition::new(
            position.x + size.width as i32 - small.width as i32,
            position.y + size.height as i32 - small.height as i32,
        ));
    });
}

fn pump_preview(ctx: &Ctx) {
    let st = ctx.state();
    let Some(link) = st.links.iter().find(|l| Some(&l.url) == st.playback.active_url.as_ref()).cloned() else { return };
    let job = with(|u| {
        if u.preview_busy {
            return None;
        }
        let at = u.preview_want.take()?;
        u.preview_busy = true;
        Some((at, u.grabber.clone()))
    });
    let Some((at, grabber)) = job else { return };
    let ctx = ctx.clone();
    ctx.rt.clone().spawn(async move {
        let frame = async {
            let grabber = match grabber {
                Some(g) => g,
                None => Arc::new(FrameGrabber::new()?),
            };
            let path = std::env::temp_dir().join(format!("ruststream_preview_{}.jpg", std::process::id()));
            grabber.grab(&link, at, &path).await?;
            let bytes = std::fs::read(&path).map_err(|e| RustStreamError::ErrorLoading(e.to_string()))?;
            let _ = std::fs::remove_file(&path);
            let picture = image::load_from_memory(&bytes).map_err(|e| RustStreamError::Parse(e.to_string()))?.to_rgba8();
            Ok::<_, RustStreamError>((grabber, picture))
        }
        .await;
        let _ = slint::invoke_from_event_loop(move || {
            let Some(ui) = ctx.ui.upgrade() else { return };
            let e = ui.global::<Ext>();
            match frame {
                Ok((grabber, p)) => {
                    with(|u| u.grabber = Some(grabber));
                    let buf = SharedPixelBuffer::<Rgba8Pixel>::clone_from_slice(p.as_raw(), p.width(), p.height());
                    e.set_preview(Image::from_rgba8(buf));
                }
                Err(err) => {
                    eprintln!("no seek preview: {err}");
                    e.set_preview(Image::default());
                }
            }
            with(|u| u.preview_busy = false);
            pump_preview(&ctx);
        });
    });
}

// --- actions ---

/// Lets go of the preview player. Windows ends its thread before thread locals are dropped,
/// and joining it then would crash.
pub(crate) fn stop() {
    with(|u| *u = UiState::default());
}

/// The returned timer must be dropped before the app exits: it holds the player.
pub(crate) fn start(ctx: &Ctx, ui: &AppWindow, repos_loading: Option<tokio::task::JoinHandle<()>>) -> slint::Timer {
    load_accounts(ctx);
    ctx.refresh(ui);
    {
        let ctx = ctx.clone();
        ui.global::<Ext>().on_action(move |name, a, b| {
            if let Some(ui) = ctx.ui.upgrade() {
                action(&ctx, &ui, &name, &a, &b);
            }
        });
    }
    {
        let ctx = ctx.clone();
        ui.window().on_close_requested(move || {
            if let Some(ui) = ctx.ui.upgrade() {
                action(&ctx, &ui, "close", "", "");
            }
            slint::CloseRequestResponse::KeepWindowShown
        });
    }
    let settings = ctx.state().settings;
    if settings.choose_profile_at_start && settings.setup_completed {
        action(ctx, ui, "profiles", "", "");
    }
    let c = ctx.clone();
    ctx.rt.spawn(async move {
        // Backups first: they must not wait for the network.
        let ctx = c.clone();
        c.rt.spawn(async move {
            loop {
                if let Err(e) = ctx.ctrl.backup_if_due().await {
                    ctx.toast(error_toast("Automatic backup failed", &e).unwrap_or_default());
                }
                tokio::time::sleep(Duration::from_secs(1800)).await;
            }
        });
        if settings.check_updates {
            if let Ok(Some(update)) = c.ctrl.check_update().await {
                let c = c.clone();
                let _ = slint::invoke_from_event_loop(move || {
                    if let Some(ui) = c.ui.upgrade() {
                        offer_update(&ui, &update);
                    }
                });
            }
        }
        match c.ctrl.check_subscriptions().await {
            Ok(news) if !news.is_empty() => {
                let lines: Vec<String> = news.iter().take(5).map(|(name, n)| format!("{name}: {n} new")).collect();
                c.toast(format!("New episodes\n{}", lines.join("\n")));
            }
            Ok(_) => {}
            Err(e) => eprintln!("subscriptions: {e}"),
        }
        if let Some(repos) = repos_loading {
            let _ = repos.await;
        }
        if settings.auto_update_plugins {
            if let Err(e) = c.ctrl.refresh_plugins().await {
                eprintln!("plugin update: {e}");
            }
        }
        if settings.auto_download_plugins {
            c.offer_new_plugins().await;
        }
    });

    // Downloads report no events, so look while one is running.
    let timer = slint::Timer::default();
    let ctx = ctx.clone();
    timer.start(slint::TimerMode::Repeated, Duration::from_secs(1), move || {
        let before = ctx.state().downloads;
        let running = |j: &DownloadJob| matches!(j.state, DownloadState::Queued | DownloadState::Downloading);
        if !before.iter().any(running) {
            return;
        }
        let ctx = ctx.clone();
        ctx.rt.clone().spawn(async move {
            let downloads = ctx.ctrl.sync_downloads().await.downloads;
            ctx.session.lock().unwrap().last_state.downloads = downloads;
            let _ = slint::invoke_from_event_loop(move || {
                let Some(ui) = ctx.ui.upgrade() else { return };
                let st = ctx.state();
                sync_downloads(&ui, &st);
                for old in before.iter().filter(|j| running(j)) {
                    let now = st.downloads.iter().find(|j| j.id == old.id).map(|j| &j.state);
                    match now {
                        Some(DownloadState::Completed) => set_timed_toast(&ui, format!("Download Done\n{}", download_row(old).name).into()),
                        Some(DownloadState::Failed(e)) => set_timed_toast(&ui, format!("Download Failed\n{e}").into()),
                        _ => {}
                    }
                }
            });
        });
    });
    timer
}

impl Ctx {
    fn toast(&self, msg: String) {
        let ui = self.ui.clone();
        let _ = slint::invoke_from_event_loop(move || {
            if let Some(ui) = ui.upgrade().filter(|_| !msg.is_empty()) {
                set_timed_toast(&ui, msg.into());
            }
        });
    }

    /// Offer plugins this computer has not been offered before.
    async fn offer_new_plugins(&self) {
        let storage = self.ctrl.storage();
        let known: HashSet<String> = storage
            .get_setting("offered_plugins")
            .ok()
            .flatten()
            .map(|s| s.lines().map(str::to_string).collect())
            .unwrap_or_default();
        let st = self.ctrl.state().await;
        let mut all = known.clone();
        for p in st.available_plugins.iter().filter(|p| p.url.to_ascii_lowercase().ends_with(".wasm") && p.sha256.is_some()) {
            if !all.insert(p.internal_name.clone()) || st.installed_plugins.contains(&safe_plugin_name(&p.internal_name)) {
                continue;
            }
            let install = AppEvent::InstallPlugin {
                internal_name: p.internal_name.clone(),
                url: p.url.clone(),
                sha256: p.sha256.clone(),
            };
            if let Err(e) = self.ctrl.dispatch(install).await {
                eprintln!("plugin {}: {e}", p.name);
            }
        }
        if all != known {
            let list: Vec<String> = all.into_iter().collect();
            let _ = storage.set_setting("offered_plugins", &list.join("\n"));
        }
    }
}

fn load_accounts(ctx: &Ctx) {
    let trackers = ctx.ctrl.trackers();
    let accounts = Tracker::ALL.iter().filter_map(|t| Some((*t, trackers.account(*t)?.user_name))).collect();
    let keys = SubtitleService::ALL.into_iter().filter(|s| ctx.ctrl.subtitle_key(*s).is_some()).collect();
    with(|u| (u.accounts, u.subtitle_keys) = (accounts, keys));
}

fn offer_update(ui: &AppWindow, update: &ruststream_app::features::Update) {
    let items = vec![item("Open the download page", update.url.as_str()), item("Later", "")];
    menu(ui, "update-open", &format!("RustStream {} is available", update.version), items);
}

/// Looks up what the provider does not know, once per title.
pub(crate) fn detail_opened(ctx: &Ctx, ui: &AppWindow) {
    let st = ctx.state();
    let url = st.detail.as_ref().map(|d| d.url.clone()).unwrap_or_default();
    if with(|u| std::mem::replace(&mut u.extras_for, url.clone()) == url) {
        return;
    }
    ui.global::<Ext>().set_has_trailer(st.settings.show_trailers);
    let (ctrl, fillers) = (Arc::clone(&ctx.ctrl), st.settings.show_fillers);
    let ctx = ctx.clone();
    ctx.rt.clone().spawn(async move {
        let extras = ctrl.find_extras().await.unwrap_or_default();
        let fillers = if fillers { ctrl.find_fillers().await.unwrap_or_default() } else { HashSet::new() };
        if extras == Extras::default() && fillers.is_empty() {
            return;
        }
        let _ = slint::invoke_from_event_loop(move || {
            let Some(ui) = ctx.ui.upgrade() else { return };
            if with(|u| u.detail_for == url && { (u.extras, u.fillers) = (extras, fillers); true }) {
                ctx.refresh(&ui);
            }
        });
    });
}

fn link_items(links: &[ExtractorLink]) -> Vec<MenuItem> {
    links
        .iter()
        .enumerate()
        .map(|(i, l)| {
            let shown = link_item(l, i);
            let detail: Vec<&str> = [shown.quality.as_str(), shown.detail.as_str()].into_iter().filter(|s| !s.is_empty()).collect();
            MenuItem { label: shown.label.clone(), detail: detail.join(" · ").into(), value: i.to_string().into(), checked: false }
        })
        .collect()
}

fn pick_link(ctx: &Ctx, purpose: &str) {
    let st = ctx.state();
    let Some(provider) = st.detail.map(|d| d.api_name) else { return };
    let data = with(|u| u.episode.0.clone());
    let (ctrl, key) = (Arc::clone(&ctx.ctrl), format!("link:{purpose}"));
    if let Some(ui) = ctx.ui.upgrade() {
        set_timed_toast(&ui, "Loading links...".into());
    }
    ctx.run(LINKS_FAILED, async move { ctrl.find_links(&provider, &data).await }, move |_, ui, found| {
        ui.set_toast_message("".into());
        menu(ui, &key, "Choose a source", link_items(&found.links));
        with(|u| u.links = Some(found));
    });
}

fn find_receivers(ctx: &Ctx) {
    if let Some(ui) = ctx.ui.upgrade() {
        set_timed_toast(&ui, "Looking for receivers...".into());
    }
    ctx.run(
        "Casting failed",
        async { tokio::task::spawn_blocking(cast::discover).await.map_err(|e| RustStreamError::ErrorLoading(e.to_string()))? },
        |_, ui, found| {
            if found.is_empty() {
                set_timed_toast(ui, "No Chromecast or FCast receiver found on this network".into());
                return;
            }
            let items = found
                .iter()
                .enumerate()
                .map(|(i, t)| MenuItem { detail: format!("{:?}", t.kind).into(), ..item(t.name.as_str(), i.to_string()) })
                .collect();
            menu(ui, "cast-to", "Play on", items);
            with(|u| u.targets = found);
        },
    );
}

fn playing_link(st: &AppState) -> Option<ExtractorLink> {
    st.links.iter().find(|l| Some(&l.url) == st.playback.active_url.as_ref()).cloned()
}

fn search_for(ctx: &Ctx, query: &str) {
    if let Some(ui) = ctx.ui.upgrade() {
        ui.invoke_run_search_now(query.into());
    }
}

fn track(ctx: &Ctx, tracker: Tracker) {
    let Some(d) = ctx.state().detail else { return };
    let trackers = ctx.ctrl.trackers();
    ctx.run(
        "Tracker",
        async move {
            let Some(id) = trackers.find_id(tracker, &d.url, &d.sync_ids).await? else {
                return Ok((d.name.clone(), None, trackers.search(tracker, &d.name).await?));
            };
            let entry = trackers.status(tracker, &id).await?;
            Ok((d.name, Some((id, entry)), Vec::new()))
        },
        move |_, ui, (name, known, found)| match known {
            Some((id, entry)) => {
                with(|u| u.tracked = Some((tracker, id, entry)));
                show_track(ui);
            }
            None => show_found(ui, tracker, &name, found),
        },
    );
}

fn show_found(ui: &AppWindow, tracker: Tracker, name: &str, found: Vec<TrackedTitle>) {
    let mut items: Vec<MenuItem> = found
        .iter()
        .map(|t| MenuItem {
            detail: t.episodes.map(|n| format!("{n} episodes")).unwrap_or_default().into(),
            ..item(t.title.as_str(), t.id.as_str())
        })
        .collect();
    items.push(item("Search for another name...", "search"));
    menu(ui, "track-link", &format!("Which one is \"{name}\" on {}?", tracker.label()), items);
    with(|u| {
        u.found = found;
        u.tracked = Some((tracker, String::new(), None));
    });
}

fn show_track(ui: &AppWindow) {
    let Some((tracker, _, entry)) = with(|u| u.tracked.clone()) else { return };
    let status = entry.as_ref().map(|e| e.status);
    let mut items: Vec<MenuItem> =
        STATUSES.iter().map(|(l, s)| MenuItem { checked: Some(*s) == status, ..item(*l, *l) }).collect();
    if let Some(e) = &entry {
        items.push(item(format!("Score: {}", e.score.map_or("none".into(), |s| s.to_string())), "score"));
        items.push(item(format!("Episodes watched: {}", e.watched_episodes.unwrap_or(0)), "episodes"));
    }
    items.push(item("This is the wrong title...", "relink"));
    menu(ui, "track-set", tracker.label(), items);
}

fn save_track(ctx: &Ctx, change: impl FnOnce(&mut SyncScore)) {
    let Some((tracker, id, entry)) = with(|u| u.tracked.clone()) else { return };
    let mut entry = entry.unwrap_or(SyncScore { status: WatchStatus::PlanToWatch, score: None, watched_episodes: None });
    change(&mut entry);
    let trackers = ctx.ctrl.trackers();
    ctx.run_toast("Tracker", async move { trackers.update(tracker, &id, &entry).await }, "Tracker updated");
}

fn show_priorities(ctx: &Ctx, ui: &AppWindow) {
    let st = ctx.state();
    let mut names: Vec<String> = st.links.iter().map(|l| l.source.clone()).chain(st.settings.source_priority.keys().cloned()).collect();
    names.retain(|n| !n.is_empty());
    names.sort();
    names.dedup();
    if names.is_empty() {
        set_timed_toast(ui, "Play something first: its sources are listed here".into());
        return;
    }
    let label = |n: &str| match st.settings.source_priority.get(n).copied().unwrap_or(0) {
        1.. => "First",
        0 => "Normal",
        _ => "Last",
    };
    let items = names.iter().map(|n| MenuItem { detail: label(n).into(), ..item(n.as_str(), n.as_str()) }).collect();
    menu(ui, "priority", "Click a source to change its place", items);
    ui.global::<Ext>().set_menu_multi(true);
}

fn ready_subtitle_search(ctx: &Ctx) -> Option<(SubtitleSearchQuery, bool)> {
    let st = ctx.state();
    let lang = Some(st.settings.prefer_sub_lang.clone());
    if let Some(d) = &st.direct {
        return Some((SubtitleSearchQuery { query: d.title.clone(), lang, ..Default::default() }, false));
    }
    let d = st.detail.as_ref()?;
    let ep = ctx.session.lock().unwrap().active_episode_index.and_then(|i| d.episodes.get(i).cloned());
    let series = d.episodes.len() > 1;
    let numbers = ep.filter(|_| series);
    Some((
        SubtitleSearchQuery {
            query: d.name.clone(),
            lang,
            imdb_id: d.sync_ids.get(&ruststream_core::models::SyncIdName::Imdb).cloned(),
            season: numbers.as_ref().map(|e| e.season.unwrap_or(1)),
            episode: numbers.and_then(|e| e.episode),
            ..Default::default()
        },
        true,
    ))
}

fn action(ctx: &Ctx, ui: &AppWindow, name: &str, a: &str, b: &str) {
    let e = ui.global::<Ext>();
    let ctrl = Arc::clone(&ctx.ctrl);
    let st = ctx.state();
    let detail = st.detail.clone();
    let provider = detail.as_ref().map(|d| d.api_name.clone()).unwrap_or_default();
    if let Some(key) = name.strip_prefix("set:") {
        ctx.change(ui, |s| pick(s, key, a));
        if e.get_menu_multi() {
            open_picker(ui, key, &ctx.state());
        }
        return;
    }
    if let Some(purpose) = name.strip_prefix("link:") {
        let Some(found) = with(|u| u.links.clone()) else { return };
        let Some(link) = a.parse::<usize>().ok().and_then(|i| found.links.get(i).cloned()) else { return };
        let (data, title) = with(|u| u.episode.clone());
        let purpose = purpose.to_string();
        if purpose == "copy" {
            return copy(ui, &link.url);
        }
        if purpose == "play" {
            return ctx.run(LINKS_FAILED, async move { ctrl.choose_link(link.url).await; Ok(()) }, move |ctx, _, ()| {
                ctx.dispatch(AppEvent::PlayEpisode { provider, data }, false, None);
            });
        }
        let (p, l) = (provider.clone(), link.clone());
        return ctx.run(LINKS_FAILED, async move { ctrl.check_link(&p, &l).await }, move |ctx, _, ()| match purpose.as_str() {
            "download" => ctx.download(provider, data, title, Some(link)),
            _ => ctx.external(link, 0),
        });
    }
    match name {
        "copy" => copy(ui, a),
        "pref" => preference(ctx, ui, a, &st),

        // Home and search
        "home-more" => {
            let page = with(|u| {
                u.home_page = u.home_page.max(1) + 1;
                u.home_page
            });
            if let Some(provider) = st.active_provider {
                ctx.dispatch(AppEvent::LoadHome { provider, page }, false, None);
            }
        }
        "random" => {
            let cards: Vec<_> = st.home.iter().flat_map(|h| &h.items).flat_map(|r| &r.list).collect();
            if let Some(c) = cards.get(now_ms() as usize % cards.len().max(1)) {
                ui.invoke_open_detail(c.api_name.clone().into(), c.url.clone().into());
            }
        }
        "suggest" => {
            let typed = with(|u| {
                u.typed += 1;
                u.typed
            });
            e.set_suggestions(Default::default());
            let query = a.trim().to_string();
            if !st.settings.search_suggestions || query.chars().count() < 2 {
                return;
            }
            let ctx = ctx.clone();
            slint::Timer::single_shot(Duration::from_millis(350), move || {
                if with(|u| u.typed) != typed {
                    return;
                }
                ctx.rt.clone().spawn(async move {
                    let Ok(found) = ctrl.suggestions(&query).await else { return };
                    let _ = slint::invoke_from_event_loop(move || {
                        if let Some(ui) = ctx.ui.upgrade().filter(|_| with(|u| u.typed) == typed) {
                            ui.global::<Ext>().set_suggestions(strings(found.into_iter().take(6)));
                        }
                    });
                });
            });
        }
        "search-more" => {
            let page = with(|u| {
                u.search_page = u.search_page.max(1) + 1;
                u.search_page
            });
            run_search(ctx, ui, &ui.get_search_query(), page);
        }
        "history-remove" => {
            let q = a.to_string();
            ctx.run("Error", async move { ctrl.forget_search(Some(&q)).await }, |_, _, _| {});
        }
        "history-clear" => ctx.run("Error", async move { ctrl.forget_search(None).await }, |_, _, _| {}),
        "card-menu" => {
            with(|u| u.card = (a.to_string(), b.to_string()));
            let mut items = vec![item("Open", "open"), item("Search other providers", "search"), item("Copy address", "copy")];
            if st.titles.contains_key(b) {
                items.push(item("Remove from history", "forget"));
            }
            menu(ui, "card", "Title", items);
        }
        "card" => {
            let (provider, url) = with(|u| u.card.clone());
            match a {
                "open" => ui.invoke_open_detail(provider.into(), url.into()),
                "copy" => copy(ui, &url),
                "forget" => ctx.run_toast("Error", async move { ctrl.remove_history(&url).await }, "Removed from history"),
                _ => {
                    let lists = [&st.search_results, &st.favorites, &st.subscriptions];
                    let home = st.home.iter().flat_map(|h| &h.items).flat_map(|r| &r.list);
                    let recommended = detail.iter().flat_map(|d| &d.recommendations);
                    let known = lists.into_iter().flatten().chain(home).chain(recommended).chain(st.titles.values());
                    let name = known
                        .map(|c| (&c.url, &c.name))
                        .chain(st.bookmarks.iter().map(|b| (&b.url, &b.name)))
                        .find(|(u, _)| **u == url)
                        .map(|(_, n)| n.clone());
                    search_for(ctx, &name.unwrap_or(url));
                }
            }
        }

        // Library
        "library-tab" => {
            with(|u| u.library_tab = a.into());
            ctx.refresh(ui);
            let Some(tracker) = Tracker::from_label(a) else { return };
            if with(|u| u.tracker_lists.contains_key(tracker.label())) {
                return;
            }
            e.set_library_loading(true);
            let (trackers, weak) = (ctrl.trackers(), ctx.clone());
            ctx.run(
                "Could not load the list",
                async move {
                    let res = trackers.library(tracker).await;
                    let ui = weak.ui.clone();
                    let _ = slint::invoke_from_event_loop(move || {
                        if let Some(ui) = ui.upgrade() {
                            ui.global::<Ext>().set_library_loading(false);
                        }
                    });
                    res
                },
                move |ctx, _, list| {
                    let posters = list.iter().take(100).filter_map(|t| t.poster_url.clone()).collect();
                    spawn_posters(&ctx.rt, &ctx.http, &ctx.cache, &ctx.session, &ctx.ui, posters);
                    with(|u| u.tracker_lists.insert(tracker.label(), list));
                },
            );
        }
        "library-query" => {
            with(|u| u.library_query = a.into());
            ctx.refresh(ui);
        }
        "library-sort-menu" => {
            let now = with(|u| u.library_sort);
            let items = SORTS.iter().enumerate().map(|(i, s)| MenuItem { checked: i == now, ..item(*s, i.to_string()) }).collect();
            menu(ui, "library-sort", "Sort by", items);
        }
        "library-sort" => {
            with(|u| u.library_sort = a.parse().unwrap_or(0).min(SORTS.len() - 1));
            ctx.refresh(ui);
        }

        // Title page
        "play-next" => {
            let Some(d) = detail else { return };
            let (i, _) = next_up(&d, &st.episode_progress);
            if let Some(ep) = d.episodes.get(i) {
                ui.invoke_play_episode(d.api_name.into(), ep.data.clone().into());
            }
        }
        "favorite" => ctx.run("Error", async move { ctrl.toggle_favorite().await }, |_, ui, on| {
            set_timed_toast(ui, if on { "Added to favorites" } else { "Removed from favorites" }.into());
        }),
        "status-menu" => {
            let now = e.get_watch_status();
            let mut items: Vec<MenuItem> = STATUSES.iter().map(|(l, _)| MenuItem { checked: now == *l, ..item(*l, *l) }).collect();
            if !now.is_empty() {
                items.push(item("Remove from library", ""));
            }
            menu(ui, "status", "Library", items);
        }
        "status" => {
            let status = STATUSES.iter().find(|(l, _)| *l == a).map(|(_, s)| *s);
            ctx.run_toast("Error", async move { ctrl.set_watch_status(status).await }, "Library Updated");
        }
        "dub-menu" => {
            let now = with(|u| u.dub);
            let items = [("Sub and dub", None), ("Subbed", Some(DubStatus::Subbed)), ("Dubbed", Some(DubStatus::Dubbed))]
                .map(|(l, d)| MenuItem { checked: d == now, ..item(l, l) });
            menu(ui, "dub", "Version", items.to_vec());
        }
        "dub" => {
            with(|u| {
                u.dub = match a {
                    "Subbed" => Some(DubStatus::Subbed),
                    "Dubbed" => Some(DubStatus::Dubbed),
                    _ => None,
                }
            });
            ctx.refresh(ui);
            ui.invoke_update_episode_view();
        }
        "detail-menu" => {
            let mut items = Vec::new();
            if st.settings.show_trailers {
                items.push(item("Watch the trailer", "trailer"));
            }
            items.push(item(if e.get_subscribed() { "Stop following new episodes" } else { "Tell me about new episodes" }, "subscribe"));
            items.extend(with(|u| u.accounts.iter().map(|(t, _)| item(format!("{}...", t.label()), format!("track:{}", t.label()))).collect::<Vec<_>>()));
            if detail.as_ref().is_some_and(|d| d.episodes.len() > 1) {
                items.push(item("Download the episodes on show", "download-all"));
                items.push(item("Mark the episodes on show as watched", "watched"));
                items.push(item("Mark the episodes on show as not watched", "unwatched"));
            } else {
                items.push(item("More for this video...", "episode"));
            }
            items.extend([item("Search other providers", "search"), item("Open in browser", "browser"), item("Copy address", "copy")]);
            menu(ui, "detail", "More", items);
        }
        "detail" => {
            let Some(d) = detail else { return };
            let shown = || -> Vec<(String, String)> { ui.get_episode_rows().iter().map(|r| (r.data.into(), r.filename.into())).collect() };
            match a {
                "trailer" => {
                    let known = with(|u| u.extras.trailer.clone()).or_else(|| d.trailers.first().cloned());
                    let search = || {
                        let words = format!("{} {} trailer", d.name, d.year.map(|y| y.to_string()).unwrap_or_default());
                        format!("https://www.youtube.com/results?search_query={}", words.split_whitespace().map(encode).collect::<Vec<_>>().join("+"))
                    };
                    browse(ui, &known.unwrap_or_else(search));
                }
                "subscribe" => ctx.run("Error", async move { ctrl.toggle_subscription().await }, |_, ui, on| {
                    set_timed_toast(ui, if on { "You will be told about new episodes when the app starts" } else { "No longer following" }.into());
                }),
                "download-all" => {
                    let items = vec![item(format!("Download {} episodes", shown().len()), "yes"), item("Cancel", "")];
                    menu(ui, "download-all", &d.name, items);
                }
                "watched" | "unwatched" => {
                    let (on, all) = (a == "watched", shown().into_iter().map(|(data, _)| data).collect::<Vec<_>>());
                    ctx.run("Error", async move { ctrl.mark_watched(&all, on).await }, |_, ui, _| ui.invoke_update_episode_view());
                }
                "episode" => {
                    let data = d.episodes.first().map(|e| e.data.clone()).unwrap_or_default();
                    action(ctx, ui, "ep-menu", &data, &d.name);
                }
                "search" => search_for(ctx, &d.name),
                "browser" => browse(ui, &d.url),
                "copy" => copy(ui, &d.url),
                other => {
                    if let Some(t) = other.strip_prefix("track:").and_then(Tracker::from_label) {
                        track(ctx, t);
                    }
                }
            }
        }
        "download-all" => {
            let (Some(d), "yes") = (detail, a) else { return };
            let episodes: Vec<(String, String)> = ui.get_episode_rows().iter().map(|r| (r.data.into(), r.filename.into())).collect();
            let total = episodes.len();
            ctx.run(
                "Download Failed",
                async move {
                    let mut failed = 0;
                    for (data, title) in episodes {
                        let source = DownloadSource {
                            provider: d.api_name.clone(),
                            media_url: d.url.clone(),
                            episode_data: data,
                            title: title.trim_end_matches(".mp4").into(),
                            poster_url: d.poster_url.clone(),
                        };
                        if let Err(e) = ctrl.download_episode(source, None).await {
                            eprintln!("download of {title}: {e}");
                            failed += 1;
                        }
                    }
                    Ok(failed)
                },
                move |_, ui, failed| {
                    let msg = if failed == 0 { format!("{total} downloads started") } else { format!("{failed} of {total} episodes have no source to download") };
                    set_timed_toast(ui, msg.into());
                },
            );
        }
        "ep-menu" => {
            let title = ui.get_episode_rows().iter().find(|r| r.data == a).map_or_else(|| b.to_string(), |r| r.filename.to_string());
            with(|u| u.episode = (a.into(), title));
            let watched = st.episode_progress.iter().any(|p| p.episode_data == a && p.duration_ms > 0 && p.position_ms >= p.duration_ms / 100 * 95);
            let items = vec![
                item("Play", "play"),
                item("Play from a source...", "link:play"),
                item("Play in an external player...", "link:external"),
                item("Download", "download"),
                item("Download from a source...", "link:download"),
                item("Copy a link...", "link:copy"),
                item(if watched { "Mark as not watched" } else { "Mark as watched" }, if watched { "unwatched" } else { "watched" }),
                item("Mark everything up to here as watched", "up-to"),
            ];
            menu(ui, "episode", b, items);
        }
        "episode" => {
            let (data, title) = with(|u| u.episode.clone());
            match a {
                "play" => ui.invoke_play_episode(provider.into(), data.into()),
                "download" => ctx.download(provider, data, title, None),
                "watched" | "unwatched" | "up-to" => {
                    let on = a != "unwatched";
                    let list = match (a, &detail) {
                        ("up-to", Some(d)) => {
                            let end = d.episodes.iter().position(|e| e.data == data).unwrap_or(0);
                            d.episodes[..=end].iter().map(|e| e.data.clone()).collect()
                        }
                        _ => vec![data],
                    };
                    ctx.run("Error", async move { ctrl.mark_watched(&list, on).await }, |_, ui, _| ui.invoke_update_episode_view());
                }
                other => {
                    if let Some(purpose) = other.strip_prefix("link:") {
                        pick_link(ctx, purpose);
                    }
                }
            }
        }

        // Trackers
        "track-link" => {
            let Some((tracker, _, _)) = with(|u| u.tracked.clone()) else { return };
            if a == "search" {
                let name = detail.map(|d| d.name).unwrap_or_default();
                return Prompt { key: "track-search", title: "Search the tracker", labels: ["Name", ""], text: &name, ..Default::default() }.open(ui);
            }
            let Some(d) = detail else { return };
            if let Err(err) = ctrl.trackers().link(tracker, &d.url, a) {
                return set_timed_toast(ui, err.to_string().into());
            }
            track(ctx, tracker);
        }
        "track-search" => {
            let Some((tracker, _, _)) = with(|u| u.tracked.clone()) else { return };
            let (trackers, query) = (ctrl.trackers(), a.to_string());
            ctx.run("Tracker", async move { Ok((trackers.search(tracker, &query).await?, query)) }, move |_, ui, (found, query)| {
                show_found(ui, tracker, &query, found);
            });
        }
        "track-set" => match a {
            "score" => Prompt { key: "track-score", title: "Score", labels: ["0 to 10", ""], ..Default::default() }.open(ui),
            "episodes" => Prompt { key: "track-episodes", title: "Episodes watched", labels: ["Number", ""], ..Default::default() }.open(ui),
            "relink" => action(ctx, ui, "track-link", "search", ""),
            _ => {
                if let Some((_, status)) = STATUSES.iter().find(|(l, _)| *l == a) {
                    save_track(ctx, |t| t.status = *status);
                }
            }
        },
        "track-score" => match a.trim().replace(',', ".").parse::<f32>() {
            Ok(n) if (0.0..=10.0).contains(&n) => save_track(ctx, |t| t.score = Some(n)),
            _ => set_timed_toast(ui, "Enter a number from 0 to 10".into()),
        },
        "track-episodes" => match a.trim().parse::<u32>() {
            Ok(n) => save_track(ctx, |t| t.watched_episodes = Some(n)),
            Err(_) => set_timed_toast(ui, "Enter a number".into()),
        },
        "anilist-id" => {
            let id = a.trim().to_string();
            let Some(url) = ctrl.trackers().anilist_url(&id).filter(|_| !id.is_empty()) else { return };
            browse(ui, &url);
            with(|u| u.profile = id);
            Prompt { key: "anilist-token", title: "AniList", hint: "Allow access in the browser, then paste the code it shows here.", labels: ["Code", ""], secret: true, ..Default::default() }.open(ui);
        }
        "anilist-token" => {
            let (trackers, id, token) = (ctrl.trackers(), with(|u| u.profile.clone()), a.to_string());
            signed_in(ctx, async move { trackers.sign_in_anilist(&id, &token).await });
        }
        "mal-id" => {
            let (trackers, id, weak) = (ctrl.trackers(), a.to_string(), ctx.ui.clone());
            signed_in(ctx, async move {
                trackers
                    .sign_in_mal(&id, |url| {
                        let url = url.to_string();
                        let _ = slint::invoke_from_event_loop(move || {
                            if let Some(ui) = weak.upgrade() {
                                browse(&ui, &url);
                            }
                        });
                    })
                    .await
            });
        }
        "kitsu-login" => {
            let (trackers, email, password) = (ctrl.trackers(), a.to_string(), b.to_string());
            signed_in(ctx, async move { trackers.sign_in_kitsu(&email, &password).await });
        }
        "simkl-id" => {
            let (trackers, id, weak) = (ctrl.trackers(), a.to_string(), ctx.ui.clone());
            signed_in(ctx, async move {
                trackers
                    .sign_in_simkl(&id, |pin| {
                        let (code, url) = (pin.code.clone(), pin.url.clone());
                        let _ = slint::invoke_from_event_loop(move || {
                            if let Some(ui) = weak.upgrade() {
                                browse(&ui, &url);
                                info(&ui, "Simkl", &format!("Enter this code on {url}:\n\n{code}"));
                            }
                        });
                    })
                    .await
            });
        }
        "sign-out" => {
            let Some(tracker) = Tracker::from_label(a) else { return };
            if let Err(err) = ctrl.trackers().sign_out(tracker) {
                set_timed_toast(ui, err.to_string().into());
            }
            with(|u| u.tracker_lists.remove(tracker.label()));
            load_accounts(ctx);
            ctx.refresh(ui);
        }

        // Profiles
        "profiles" => {
            let active = &st.settings.active_profile;
            let items = st
                .settings
                .profiles
                .iter()
                .map(|p| MenuItem {
                    checked: p.name == *active,
                    detail: if p.pin_hash.is_empty() { "" } else { "PIN" }.into(),
                    ..item(p.name.as_str(), p.name.as_str())
                })
                .collect();
            menu(ui, "profile", "Who is watching?", items);
        }
        "profile" => {
            let locked = st.settings.profiles.iter().any(|p| p.name == a && !p.pin_hash.is_empty() && p.name != st.settings.active_profile);
            with(|u| u.profile = a.into());
            if locked {
                Prompt { key: "profile-pin", title: a, labels: ["PIN", ""], secret: true, ..Default::default() }.open(ui);
            } else {
                action(ctx, ui, "profile-pin", "", "");
            }
        }
        "profile-pin" => {
            let (name, pin) = (with(|u| u.profile.clone()), a.to_string());
            if name != st.settings.active_profile {
                ctx.run("Could not switch", async move { ctrl.switch_profile(&name, &pin).await }, |ctx, ui, st| {
                    apply_theme(ui, &st.settings);
                    ctx.dispatch(AppEvent::RefreshLibrary, false, None);
                    ui.invoke_update_episode_view();
                });
            }
        }
        "profile-add" => {
            let name = a.to_string();
            ctx.run_toast("Could not add it", async move { ctrl.add_profile(&name).await }, "Profile added");
        }
        "profile-rename" => {
            let name = a.to_string();
            ctx.run("Could not rename it", async move { ctrl.rename_profile(&name).await }, |_, ui, st| apply_theme(ui, &st.settings));
        }
        "profile-delete" if a == "yes" => {
            ctx.run("Could not delete it", async move { ctrl.delete_profile().await }, |_, ui, st| apply_theme(ui, &st.settings));
        }
        "profile-set-pin" => {
            let (pin, message) = (a.trim().to_string(), if a.trim().is_empty() { "PIN removed" } else { "PIN saved" });
            ctx.run_toast("Could not save the PIN", async move { ctrl.set_pin(&pin).await }, message);
        }

        // Downloads and files
        "dl-play" => {
            let Ok(id) = a.parse() else { return };
            ctx.start_direct(async move { ctrl.play_download(id).await.map(|_| ()) });
        }
        "dl-pause" | "dl-resume" => {
            let Ok(id) = a.parse() else { return };
            let pause = name == "dl-pause";
            ctx.run("Error", async move { Ok(if pause { ctrl.pause_download(id).await } else { ctrl.resume_download(id).await }) }, |_, _, _| {});
        }
        "dl-delete" => menu(ui, "dl-remove", &format!("Delete {b}?"), vec![item("Delete the file", a), item("Keep it", "")]),
        "dl-remove" => {
            let Ok(id) = a.parse() else { return };
            ctx.run_toast("Could not delete it", async move { ctrl.remove_download(id).await }, "Download deleted");
        }
        "dl-folder" => ctx.run("Error", async move { Ok(ctrl.download_dir().await) }, |_, ui, dir| {
            let _ = std::fs::create_dir_all(&dir);
            if webbrowser::open(&dir.to_string_lossy()).is_err() {
                set_timed_toast(ui, dir.to_string_lossy().as_ref().into());
            }
        }),
        "open-url" => Prompt { key: "open-link", title: "Open an address", hint: "A link to a video, an HLS playlist or a torrent.", labels: ["Address", ""], ..Default::default() }.open(ui),
        "open-link" => {
            let link = direct_link(a);
            let title = link.url.split(['?', '#']).next().unwrap_or_default().rsplit('/').next().unwrap_or_default().to_string();
            ctx.play_direct(link, if title.is_empty() { "Video".into() } else { title });
        }
        "open-file" => {
            let picked = rfd::FileDialog::new()
                .add_filter("Video", &["mkv", "mp4", "webm", "avi", "mov", "m4v", "ts", "wmv", "flv", "mp3", "flac", "m4a"])
                .add_filter("All files", &["*"])
                .pick_file();
            if let Some(path) = picked {
                let title = path.file_stem().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
                ctx.play_direct(ExtractorLink::new("File", "File", path.to_string_lossy(), false), title);
            }
        }

        // Player
        "pip" => toggle_pip(ui),
        "preview" => {
            let at: i64 = a.parse().unwrap_or(-1);
            let local = st.playback.active_url.as_deref().is_some_and(|u| u.starts_with("http://127.0.0.1"));
            if at < 0 || local || !st.settings.seek_preview {
                e.set_preview(Image::default());
                return;
            }
            with(|u| u.preview_want = Some(at as u64 * 10_000));
            pump_preview(ctx);
        }
        "player-menu" => {
            let mut items = vec![item("Small window", "pip"), item("Search subtitles online...", "sub-search"), item("Load a subtitle file...", "sub-file")];
            match e.get_casting() {
                to if to.is_empty() => items.push(item("Play on a TV...", "cast")),
                to => {
                    items.push(item(format!("Pause on {to}"), "cast-pause"));
                    items.push(item(format!("Continue on {to}"), "cast-resume"));
                    items.push(item(format!("Stop on {to}"), "cast-stop"));
                }
            }
            items.push(item("Open in an external player", "external"));
            if st.direct.is_none() {
                items.push(item("Download this source", "download"));
            }
            items.push(item("Copy the video address", "copy"));
            menu(ui, "player", "More", items);
        }
        "player" => {
            let at = st.playback.position_ms;
            match a {
                "pip" => toggle_pip(ui),
                "sub-search" => {
                    let Some((q, _)) = ready_subtitle_search(ctx) else { return };
                    Prompt { key: "sub-query", title: "Search subtitles", labels: ["Title", ""], text: &q.query, ..Default::default() }.open(ui);
                }
                "sub-file" => {
                    let picked = rfd::FileDialog::new().add_filter("Subtitles", &["srt", "ass", "ssa", "vtt", "sub"]).pick_file();
                    if let Some(path) = picked {
                        let title = path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
                        let url = path.to_string_lossy().into_owned();
                        ctx.run_toast("Could not load it", async move { ctrl.add_track(false, url, title, String::new()).await }, "Subtitle loaded");
                    }
                }
                "cast" => find_receivers(ctx),
                "external" => {
                    if let Some(link) = playing_link(&st) {
                        if ui.get_player_playing() && !st.settings.external_player.is_empty() {
                            ui.invoke_player_toggle_play();
                        }
                        ctx.external(link, at);
                    }
                }
                "download" => {
                    let (Some(link), Some(d)) = (playing_link(&st), detail) else { return };
                    let data = ctx.session.lock().unwrap().active_episode_data.clone();
                    let row = ui.get_episode_rows().iter().find(|r| r.data == data.as_str()).map(|r| r.filename.to_string());
                    ctx.download(provider, data, row.unwrap_or(d.name), Some(link));
                }
                "copy" => copy(ui, st.playback.active_url.as_deref().unwrap_or_default()),
                _ => {
                    let Some(target) = with(|u| u.casting.clone()) else { return };
                    let command = match a {
                        "cast-pause" => CastCommand::Pause,
                        "cast-resume" => CastCommand::Resume,
                        _ => CastCommand::Stop,
                    };
                    if command == CastCommand::Stop {
                        with(|u| u.casting = None);
                        e.set_casting("".into());
                    }
                    ctx.run(
                        "Casting failed",
                        async move {
                            tokio::task::spawn_blocking(move || cast::control(&target, command))
                                .await
                                .map_err(|e| RustStreamError::ErrorLoading(e.to_string()))?
                        },
                        |_, _, ()| {},
                    );
                }
            }
        }
        "cast-to" => {
            let target = a.parse::<usize>().ok().and_then(|i| with(|u| u.targets.get(i).cloned()));
            if let (Some(target), Some(link)) = (target, playing_link(&st)) {
                if !link.url.starts_with("http") || link.url.starts_with("http://127.0.0.1") {
                    return set_timed_toast(ui, "Files and torrents cannot be played on a TV yet".into());
                }
                ctx.cast_to(target, link, st.playback.position_ms);
            }
        }
        "sub-query" => {
            let Some((mut query, _)) = ready_subtitle_search(ctx) else { return };
            if query.query != a {
                // Another title than the open one, so its id does not apply.
                query.imdb_id = None;
            }
            query.query = a.into();
            set_timed_toast(ui, "Searching...".into());
            ctx.run("Subtitle search failed", async move { ctrl.search_subtitles(&query).await }, |_, ui, hits| {
                if hits.is_empty() {
                    return set_timed_toast(ui, "No subtitles found".into());
                }
                ui.set_toast_message("".into());
                let items = hits
                    .iter()
                    .enumerate()
                    .map(|(i, h)| MenuItem {
                        detail: format!("{} · {}", language_name(&h.lang), h.service.label()).into(),
                        ..item(h.release.as_str(), i.to_string())
                    })
                    .collect();
                menu(ui, "sub-use", "Subtitles", items);
                with(|u| u.hits = hits);
            });
        }
        "sub-use" => {
            let hit = a.parse::<usize>().ok().and_then(|i| with(|u| u.hits.get(i).cloned()));
            let episode = ready_subtitle_search(ctx).and_then(|(q, _)| q.episode);
            if let Some(hit) = hit {
                ctx.run_toast("Could not load it", async move { ctrl.use_subtitle(&hit, episode).await }, "Subtitle loaded");
            }
        }

        // Settings
        "clone-of" => {
            with(|u| u.profile = a.into());
            let hint = "The copy sends its requests to this address. Add only sites you trust.";
            let name = format!("{a} 2");
            Prompt { key: "clone-make", title: a, hint, labels: ["Name", "Address"], text: &name, ..Default::default() }.open(ui);
        }
        "clone-make" => {
            let clone = SiteClone { name: a.into(), provider: with(|u| u.profile.clone()), url: b.into() };
            ctx.run_toast("Could not add it", async move { ctrl.add_site_clone(clone).await }, "Clone added");
        }
        "clone-remove" if !a.is_empty() => {
            let name = a.to_string();
            ctx.run_toast("Could not remove it", async move { ctrl.remove_site_clone(&name).await }, "Clone removed");
        }
        "priority" => {
            ctx.change(ui, |s| {
                let next = match s.source_priority.get(a).copied().unwrap_or(0) {
                    1.. => -1,
                    0 => 1,
                    _ => 0,
                };
                s.source_priority.insert(a.into(), next);
                s.source_priority.retain(|_, p| *p != 0);
            });
            show_priorities(ctx, ui);
        }
        "external-player" => match a {
            "choose" => {
                if let Some(path) = rfd::FileDialog::new().set_title("Choose a video player").pick_file() {
                    ctx.change(ui, |s| s.external_player = path.to_string_lossy().into_owned());
                }
            }
            "off" => ctx.change(ui, |s| s.external_player.clear()),
            _ => {}
        },
        "backup-save" => {
            let Some(path) = rfd::FileDialog::new().set_file_name("ruststream-backup.json").add_filter("Backup", &["json"]).save_file() else { return };
            let res = ctrl.storage().export_backup().map_err(|e| e.to_string()).and_then(|json| std::fs::write(&path, json).map_err(|e| e.to_string()));
            let msg = match res {
                Ok(()) => format!("Backup Saved\n{}", path.display()),
                Err(e) => format!("Error backing up\n{e}"),
            };
            set_timed_toast(ui, msg.into());
        }
        "backup-load" => {
            let Some(path) = rfd::FileDialog::new().add_filter("Backup", &["json"]).pick_file() else { return };
            with(|u| u.profile = path.to_string_lossy().into_owned());
            menu(ui, "backup-replace", "Restore this backup?", vec![item("Restore: replaces your library and settings", "yes"), item("Cancel", "")]);
        }
        "backup-replace" if a == "yes" => {
            let path = PathBuf::from(with(|u| u.profile.clone()));
            let res = std::fs::read_to_string(path).map_err(|e| e.to_string()).and_then(|json| ctrl.storage().import_backup(&json).map_err(|e| e.to_string()));
            if let Err(e) = res {
                return set_timed_toast(ui, format!("Could not restore backup\n{e}").into());
            }
            apply_theme(ui, &ctrl.storage().load_settings());
            ctx.dispatch(AppEvent::RefreshLibrary, false, Some("Backup Restored"));
        }
        "update-open" if !a.is_empty() => browse(ui, a),
        "plugin-info" => {
            let Some(p) = st.available_plugins.iter().find(|p| p.internal_name == a && p.url == b) else { return };
            let list = |items: &[String]| if items.is_empty() { "none given".to_string() } else { items.join(", ") };
            let types: Vec<String> = p.tv_types.iter().map(|t| format!("{t:?}")).collect();
            let status = match p.status {
                0 => "Not working",
                2 => "Slow",
                3 => "Test version",
                _ => "Working",
            };
            info(ui, &p.name, &format!(
                "{}\n\nVersion: {}\nAuthors: {}\nLanguage: {}\nContent: {}\nStatus: {status}\nDomains: {}\nRepository: {}\nFile: {}",
                p.description.as_deref().unwrap_or("No description."),
                p.version,
                list(&p.authors),
                p.language.as_deref().unwrap_or("not given"),
                list(&types),
                list(&p.permissions.allowed_domains),
                p.repo,
                p.url,
            ));
        }
        "close" => {
            let busy = st.downloads.iter().filter(|d| matches!(d.state, DownloadState::Queued | DownloadState::Downloading)).count();
            if busy == 0 && !st.settings.confirm_exit {
                let _ = slint::quit_event_loop();
                return;
            }
            let title = if busy > 0 { "Close RustStream? Downloads will pause." } else { "Close RustStream?" };
            menu(ui, "close-now", title, vec![item("Close", "yes"), item("Stay", "")]);
        }
        "close-now" if a == "yes" => {
            let _ = slint::quit_event_loop();
        }
        _ => {
            if let Some(service) = SubtitleService::ALL.into_iter().find(|s| name == format!("key-{}", s.label())) {
                if let Err(err) = ctrl.set_subtitle_key(service, a) {
                    set_timed_toast(ui, err.to_string().into());
                }
                load_accounts(ctx);
                ctx.refresh(ui);
            }
        }
    }
}

fn encode(word: &str) -> String {
    word.bytes()
        .map(|b| if b.is_ascii_alphanumeric() { (b as char).to_string() } else { format!("%{b:02X}") })
        .collect()
}

fn signed_in(ctx: &Ctx, work: impl Future<Output = Result<String, RustStreamError>> + Send + 'static) {
    ctx.run("Sign-in failed", work, |ctx, ui, name| {
        load_accounts(ctx);
        ui.global::<Ext>().set_info_title("".into());
        set_timed_toast(ui, format!("Signed in as {name}").into());
    });
}

/// A click on a settings row.
fn preference(ctx: &Ctx, ui: &AppWindow, key: &str, st: &AppState) {
    let ctrl = Arc::clone(&ctx.ctrl);
    if switch(&mut Settings::default(), key).is_some() {
        return ctx.change(ui, |s| {
            if let Some(v) = switch(s, key) {
                *v = !*v;
            }
        });
    }
    if picker(key, st).is_some() {
        return open_picker(ui, key, st);
    }
    if let Some(service) = key.strip_prefix("key:") {
        let hint = "Create the key on the service's own site. It stays on this computer. Leave it empty to remove it.";
        return Prompt { key: &format!("key-{service}"), title: service, hint, labels: ["API key", ""], secret: true, ..Default::default() }.open(ui);
    }
    if let Some(tracker) = key.strip_prefix("tracker:").and_then(Tracker::from_label) {
        if with(|u| u.accounts.iter().any(|(t, _)| *t == tracker)) {
            return menu(ui, "sign-out", tracker.label(), vec![item("Sign out", tracker.label()), item("Stay signed in", "")]);
        }
        let register = |site: &str, redirect: &str| format!("Create an app on {site} and enter its client ID here.{}", if redirect.is_empty() { String::new() } else { format!(" As the redirect address, give {redirect}") });
        let title = tracker.label();
        return match tracker {
            Tracker::AniList => Prompt { key: "anilist-id", title, hint: &register("anilist.co/settings/developer", ANILIST_REDIRECT), labels: ["Client ID", ""], ..Default::default() }.open(ui),
            Tracker::MyAnimeList => Prompt { key: "mal-id", title, hint: &register("myanimelist.net/apiconfig (type: other)", MAL_REDIRECT), labels: ["Client ID", ""], ..Default::default() }.open(ui),
            Tracker::Simkl => Prompt { key: "simkl-id", title, hint: &register("simkl.com/settings/developer", ""), labels: ["Client ID", ""], ..Default::default() }.open(ui),
            Tracker::Kitsu => Prompt { key: "kitsu-login", title, hint: "Your password goes to Kitsu only and is not saved.", labels: ["Email", "Password"], secret: true, ..Default::default() }.open(ui),
        };
    }
    if let Some(name) = key.strip_prefix("clone:") {
        return menu(ui, "clone-remove", &format!("Remove {name}?"), vec![item("Remove", name), item("Cancel", "")]);
    }
    match key {
        "clone_add" => {
            let is_clone = |name: &str| st.settings.site_clones.iter().any(|c| c.name == name);
            let items = st
                .providers
                .iter()
                .filter(|p| !is_clone(&p.name))
                .map(|p| MenuItem { detail: p.main_url.clone().into(), ..item(p.name.as_str(), p.name.as_str()) })
                .collect();
            menu(ui, "clone-of", "Copy which provider?", items);
        }
        "download_dir" | "backup_dir" => {
            if let Some(dir) = rfd::FileDialog::new().pick_folder() {
                let dir = Some(dir.to_string_lossy().into_owned());
                ctx.change(ui, |s| if key == "backup_dir" { s.backup_dir = dir } else { s.download_dir = dir });
            }
        }
        "update" => ctx.run("Could not check", async move { ctrl.check_update().await }, |_, ui, found| match found {
            Some(update) => offer_update(ui, &update),
            None => set_timed_toast(ui, "This is the newest version".into()),
        }),
        "log" => {
            let text = std::fs::read(app_data_dir().join(LOG_FILE)).map(|b| String::from_utf8_lossy(&b).into_owned()).unwrap_or_default();
            let start = text.char_indices().rev().nth(20_000).map_or(0, |(i, _)| i);
            let empty = if cfg!(all(windows, not(debug_assertions))) {
                "Nothing has gone wrong since the app was started."
            } else {
                "This build writes its errors to the terminal it was started from."
            };
            info(ui, "Log", if text.trim().is_empty() { empty } else { &text[start..] });
        }
        "legal" => info(ui, "Legal notice", "RustStream hosts no videos and comes with no sources. It only shows what the extensions you install find on other websites, which RustStream does not control.\n\nYou are responsible for the extensions you add and for following the law where you live. Questions about content belong to the site that hosts it."),
        "project" => browse(ui, PROJECT),
        "priority" => show_priorities(ctx, ui),
        "external" => menu(ui, "external-player", "External player", vec![item("Choose a program...", "choose"), item("Use the built-in player", "off")]),
        "test" => {
            set_timed_toast(ui, "Testing providers...".into());
            ctx.run("Error", async move { Ok(ctrl.test_providers().await) }, |_, ui, results| {
                let lines: Vec<String> = results
                    .iter()
                    .map(|(name, res)| match res {
                        Ok(ok) => format!("✓ {name}: {ok}"),
                        Err(e) => format!("✗ {name}: {e}"),
                    })
                    .collect();
                info(ui, "Provider test", &lines.join("\n"));
            });
        }
        "profile_add" => Prompt { key: "profile-add", title: "Add a profile", labels: ["Name", ""], ..Default::default() }.open(ui),
        "profile_rename" => Prompt { key: "profile-rename", title: "Rename this profile", labels: ["Name", ""], text: &st.settings.active_profile, ..Default::default() }.open(ui),
        "profile_pin" => Prompt { key: "profile-set-pin", title: "PIN for this profile", hint: "At least 4 digits. Leave it empty to remove the PIN.", labels: ["New PIN", ""], secret: true, ..Default::default() }.open(ui),
        "profile_delete" => {
            let title = format!("Delete {}?", st.settings.active_profile);
            menu(ui, "profile-delete", &title, vec![item("Delete its library and history for good", "yes"), item("Cancel", "")]);
        }
        _ => {}
    }
}

pub(crate) fn run_search(ctx: &Ctx, ui: &AppWindow, query: &str, page: u32) {
    let query = query.trim().to_string();
    if query.is_empty() {
        return;
    }
    let e = ui.global::<Ext>();
    if page == 1 {
        with(|u| u.search_page = 1);
    }
    with(|u| u.typed += 1);
    e.set_suggestions(Default::default());
    e.set_searching(true);
    let ctrl = Arc::clone(&ctx.ctrl);
    let ctx2 = ctx.clone();
    ctx.run(
        "Search failed",
        async move {
            let res = ctrl.dispatch(AppEvent::Search { query, page }).await;
            let _ = slint::invoke_from_event_loop(move || {
                if let Some(ui) = ctx2.ui.upgrade() {
                    let e = ui.global::<Ext>();
                    e.set_searching(false);
                    e.set_searched(true);
                }
            });
            res
        },
        |_, _, _| {},
    );
}

pub(crate) fn home_opened() {
    with(|u| u.home_page = 1);
}

#[cfg(test)]
mod tests {
    use super::*;
    use ruststream_core::models::Episode;
    use ruststream_storage::ResumePosition;

    #[test]
    fn every_settings_row_does_something() {
        let st = AppState::default();
        let ui = UiState::default();
        let own = [
            "download_dir", "backup_dir", "update", "log", "legal", "project", "priority", "external", "test", "profile_add",
            "profile_rename", "profile_pin", "profile_delete", "clone_add",
        ];
        for row in sections(&st, &ui).into_iter().flat_map(|s| s.rows) {
            let key = row.key.as_str();
            let known = match row.kind {
                1 => switch(&mut Settings::default(), key).is_some(),
                _ => picker(key, &st).is_some() || own.contains(&key) || key.starts_with("key:") || key.starts_with("tracker:"),
            };
            assert!(known, "{key}");
        }
    }

    #[test]
    fn picking_changes_the_setting_the_picker_shows() {
        let keys = [
            "parallel", "sub_font", "sub_color", "sub_outline_color", "sub_outline", "sub_shadow", "sub_background", "sub_elevation",
            "sub_lang", "audio_lang", "quality", "cache_mb", "cache_secs", "media_types", "hidden_qualities", "poster_width", "backup_every", "language",
        ];
        for key in keys {
            let mut st = AppState::default();
            let p = picker(key, &st).unwrap();
            let (_, value) = p.items.iter().find(|(_, v)| !p.chosen.contains(v)).unwrap().clone();
            pick(&mut st.settings, key, &value);
            assert_eq!(picker(key, &st).unwrap().chosen, [value.clone()], "{key}");
            if p.multi {
                pick(&mut st.settings, key, &value);
                assert!(picker(key, &st).unwrap().chosen.is_empty(), "{key}");
            }
        }
    }

    #[test]
    fn play_button_goes_on_where_the_user_stopped() {
        let ep = |d: &str| Episode { data: d.into(), ..Default::default() };
        let d = LoadResponse { episodes: vec![ep("a"), ep("b")], ..Default::default() };
        let at = |data: &str, position_ms| {
            [ResumePosition { media_url: String::new(), episode_data: data.into(), position_ms, duration_ms: 1000, updated_at: 0 }]
        };
        assert_eq!(next_up(&d, &[]), (0, false));
        assert_eq!(next_up(&d, &at("a", 500)), (0, true));
        assert_eq!(next_up(&d, &at("a", 990)), (1, true));
        assert_eq!(next_up(&d, &at("b", 990)), (0, false));
        assert_eq!(next_up(&d, &at("gone", 500)), (0, false));
    }

    #[test]
    fn online_segments_end_with_the_video() {
        let s = |label: &str, start_ms, end_ms| SkipSegment { label: label.into(), start_ms, end_ms };
        let list = [s("Opening", 0, Some(90_000)), s("Ending", 1_000_000, None)];
        assert_eq!(segment_at(&list, 10, 1_200_000), Some(("Skip Opening", 90_000)));
        assert_eq!(segment_at(&list, 89_500, 1_200_000), None);
        assert_eq!(segment_at(&list, 1_100_000, 1_200_000), Some(("Skip Ending", 1_200_000)));
    }

    #[test]
    fn download_rows_show_name_and_progress() {
        let mut job = DownloadJob {
            id: 1,
            dest_path: "downloads/Night Signal.mp4".into(),
            total_bytes: Some(20_000_000),
            downloaded_bytes: 5_000_000,
            state: DownloadState::Downloading,
            ..Default::default()
        };
        let row = download_row(&job);
        assert_eq!((row.name.as_str(), row.status.as_str(), row.state), ("Night Signal", "5.0 of 20.0 MB · Downloading 25%", 0));
        job.state = DownloadState::Failed("HTTP 403".into());
        assert_eq!((download_row(&job).status.as_str(), download_row(&job).state), ("5.0 of 20.0 MB · Failed: HTTP 403", 1));
        job.segments = Some((3, 12));
        assert_eq!(download_row(&job).status.as_str(), "5.0 MB, part 3 of 12 · Failed: HTTP 403");
    }
}
