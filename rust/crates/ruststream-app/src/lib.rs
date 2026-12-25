pub mod cast;
pub mod features;
pub mod link_loader;
pub mod torrent;
pub mod trackers;

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use link_loader::{is_supported_link, rank_links, LinkLoader};
use ruststream_core::api::{MainApi, MainPageRequest, ProviderInfo};
use ruststream_core::error::RustStreamError;
use ruststream_core::models::{
    ExtractorLink, HomePageResponse, LoadResponse, SearchResponse, SubtitleFile,
};
use ruststream_core::registry::ApiHolder;
use ruststream_downloads::{DownloadJob, DownloadManager, DownloadSource};
use ruststream_extractors::register_builtin_extractors;
use ruststream_http::client::{HttpClient, HttpConfig};
use ruststream_http::doh::DohProvider;
use ruststream_player::{LoadOptions, MediaTrack, PlaybackState, PlayerBackend, PlayerCommand, ResizeMode};
use ruststream_plugins::{
    cs3_android::{cs3_supported_on_platform, Cs3Bridge, Cs3Plugin},
    safe_plugin_name, sha256_hex, validate_media_url, verify_sha256, ChallengeSolver, Challenges, HostHttpPolicy,
    PluginEntry, PluginManager, WasmPlugin,
};
use ruststream_storage::{Bookmark, PlayerResize, ResumePosition, Settings, Storage, WatchStatus};
use serde::{Deserialize, Serialize};
use tokio::sync::{watch, Notify, RwLock};

/// What plays when it is not an episode of the open title: a download, a file or a typed address.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DirectMedia {
    pub title: String,
    pub media_url: String,
    pub episode_data: String,
}

/// Immutable MVI UI state snapshot rendered by Desktop and Android clients.
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct AppState {
    pub providers: Vec<ProviderInfo>,
    pub active_provider: Option<String>,
    pub home: Option<HomePageResponse>,
    pub search_results: Vec<SearchResponse>,
    pub detail: Option<LoadResponse>,
    pub links: Vec<ExtractorLink>,
    pub subtitles: Vec<SubtitleFile>,
    pub playback: PlaybackState,
    pub bookmarks: Vec<Bookmark>,
    pub history: Vec<ResumePosition>,
    /// Watched episodes of the open `detail`, newest first.
    #[serde(default)]
    pub episode_progress: Vec<ResumePosition>,
    #[serde(default)]
    pub direct: Option<DirectMedia>,
    #[serde(default)]
    pub favorites: Vec<SearchResponse>,
    #[serde(default)]
    pub subscriptions: Vec<SearchResponse>,
    /// Name and poster of the watched titles in `history`, by URL.
    #[serde(default)]
    pub titles: HashMap<String, SearchResponse>,
    /// Newest first.
    #[serde(default)]
    pub search_history: Vec<String>,
    pub downloads: Vec<DownloadJob>,
    pub repos: Vec<String>,
    pub available_plugins: Vec<PluginEntry>,
    pub installed_plugins: Vec<String>,
    pub settings: Settings,
    /// Subtitle shift for the episode being played; it fixes one file, so it is not a saved setting.
    #[serde(default)]
    pub sub_delay_ms: i64,
    #[serde(default)]
    pub loading: bool,
    #[serde(default)]
    pub errored_links: Vec<String>,
    pub error: Option<String>,
}

/// Singular MVI event enum dispatched from the UI or CLI.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "camelCase", rename_all_fields = "camelCase")]
pub enum AppEvent {
    LoadHome { provider: String, page: u32 },
    Search { query: String, page: u32 },
    LoadDetail { provider: String, url: String },
    PlayEpisode { provider: String, data: String },
    PausePlayback,
    ResumePlayback,
    StopPlayback,
    SeekPlayback { position_ms: u64 },
    SetVolume { volume: u8 },
    SetSpeed { speed: f32 },
    SelectAudioTrack { id: Option<i64> },
    SelectSubtitleTrack { id: Option<i64> },
    SelectVideoTrack { id: Option<i64> },
    CycleResize,
    AdjustSubDelay { delta_ms: i64 },
    /// `subtitle_id` is the wanted track of the current source (`None`: off); it is matched to the
    /// same track of the new source.
    SelectLink {
        index: usize,
        #[serde(default)]
        subtitle_id: Option<i64>,
    },
    SkipLoading,
    FailoverNext,
    PreloadEpisode { provider: String, data: String },
    SyncPlayback,
    SaveResume {
        media_url: String,
        episode_data: String,
        position_ms: u64,
        duration_ms: u64,
    },
    ToggleBookmark { status: WatchStatus },
    AddRepo { url: String },
    RemoveRepo { url: String },
    InstallPlugin {
        internal_name: String,
        url: String,
        #[serde(default)]
        sha256: Option<String>,
    },
    UninstallPlugin { internal_name: String },
    RefreshLibrary,
    UpdateSettings { settings: Settings },
    StartDownload {
        #[serde(default)]
        provider: String,
        url: String,
        filename: String,
    },
}

/// Native-layer user confirmation hook required before installing any plugin.
#[async_trait::async_trait]
pub trait InstallConfirmer: Send + Sync {
    async fn confirm_install(&self, entry: &PluginEntry) -> bool;
}

/// Fail-closed default confirmer that denies plugin installation unless a native confirmer is wired.
pub struct DenyAllConfirmer;

#[async_trait::async_trait]
impl InstallConfirmer for DenyAllConfirmer {
    async fn confirm_install(&self, _entry: &PluginEntry) -> bool {
        false
    }
}

/// Confirmer that allows all installations (for automated tests or explicit CLI `--yes`).
pub struct AllowAllConfirmer;

#[async_trait::async_trait]
impl InstallConfirmer for AllowAllConfirmer {
    async fn confirm_install(&self, _entry: &PluginEntry) -> bool {
        true
    }
}

/// Central MVI controller orchestrating providers, extractors, storage, plugins, player, and downloads.
pub struct AppController {
    http: HttpClient,
    holder: ApiHolder,
    storage: Arc<Storage>,
    player: Arc<dyn PlayerBackend>,
    downloads: DownloadManager,
    plugins_dir: PathBuf,
    install_confirmer: Arc<dyn InstallConfirmer>,
    challenges: Arc<Challenges>,
    cs3_bridge: Option<Arc<dyn Cs3Bridge>>,
    link_loader: Arc<LinkLoader>,
    torrents: Arc<torrent::Torrents>,
    /// Source picked by the user for the next episode to load.
    chosen_link: tokio::sync::Mutex<Option<String>>,
    skip_notify: Arc<Notify>,
    state: Arc<RwLock<AppState>>,
    state_tx: watch::Sender<AppState>,
}

impl AppController {
    pub async fn new_with_deps(
        storage: Arc<Storage>,
        player: Arc<dyn PlayerBackend>,
    ) -> Result<Self, RustStreamError> {
        let plugins_dir = std::env::temp_dir().join(format!("ruststream_plugins_{}", std::process::id()));
        Self::new_with_plugins_dir(storage, player, plugins_dir).await
    }

    pub async fn new_with_plugins_dir(
        storage: Arc<Storage>,
        player: Arc<dyn PlayerBackend>,
        plugins_dir: impl Into<PathBuf>,
    ) -> Result<Self, RustStreamError> {
        let plugins_dir = plugins_dir.into();
        let settings = storage.load_settings();
        let doh_provider = match settings.doh_provider.to_ascii_lowercase().as_str() {
            "cloudflare" => DohProvider::Cloudflare,
            "google" => DohProvider::Google,
            "quad9" => DohProvider::Quad9,
            "adguard" => DohProvider::AdGuard,
            "dns.sb" => DohProvider::DnsSb,
            "canadian shield" => DohProvider::CanadianShield,
            _ => DohProvider::None,
        };
        let http = HttpClient::new(HttpConfig {
            doh_provider,
            github_proxy: settings.github_proxy,
            ..HttpConfig::default()
        })?;
        let holder = ApiHolder::new();
        register_builtin_extractors(&holder, http.clone()).await;
        let downloads = DownloadManager::with_store(Some(
            plugins_dir.parent().unwrap_or(&plugins_dir).join(format!(
                "{}-downloads.json",
                plugins_dir.file_name().unwrap_or_default().to_string_lossy()
            )),
        ))?;
        let torrents = Arc::new(torrent::Torrents::new(plugins_dir.with_extension("torrents")));
        downloads.set_opener(torrents.clone());
        downloads.set_limits(usize::from(settings.parallel_downloads), 3).await;

        let challenges = Arc::new(Challenges::default());
        let mgr = PluginManager::new(&plugins_dir)?.with_challenges(Arc::clone(&challenges));
        let installed_plugins = mgr.list_installed()?;
        let mut plugins = mgr.load_all(&holder)?;
        plugins.extend(mgr.load_clones(&holder, &settings.site_clones)?);
        for plugin in plugins {
            holder.register_provider(plugin).await;
        }

        let providers: Vec<ProviderInfo> = holder
            .all_providers()
            .await
            .into_iter()
            .map(|p| p.info())
            .collect();
        let active_provider = providers.first().map(|p| p.name.clone());
        let repos = load_repos(&storage)?;


        let mut initial_state = AppState {
            providers,
            active_provider,
            repos,
            installed_plugins,
            settings,
            downloads: downloads.list().await,
            ..Default::default()
        };
        features::load_profile_data(&storage, &mut initial_state)?;
        let (state_tx, _) = watch::channel(initial_state.clone());

        Ok(Self {
            http,
            holder,
            storage,
            player,
            downloads,
            plugins_dir,
            install_confirmer: Arc::new(DenyAllConfirmer),
            challenges,
            cs3_bridge: None,
            link_loader: Arc::new(LinkLoader::default()),
            torrents,
            chosen_link: Default::default(),
            skip_notify: Arc::new(Notify::new()),
            state: Arc::new(RwLock::new(initial_state)),
            state_tx,
        })
    }

    pub fn subscribe(&self) -> watch::Receiver<AppState> {
        self.state_tx.subscribe()
    }

    fn emit_state(&self, st: &AppState) {
        let _ = self.state_tx.send(st.clone());
    }

    #[cfg(test)]
    pub(crate) fn with_http(mut self, http: HttpClient) -> Self {
        self.http = http;
        self
    }

    pub fn with_install_confirmer(mut self, confirmer: Arc<dyn InstallConfirmer>) -> Self {
        self.install_confirmer = confirmer;
        self
    }

    pub fn with_challenge_solver(self, solver: Arc<dyn ChallengeSolver>) -> Self {
        self.challenges.set_solver(solver);
        self
    }

    /// For loading plugins: they share the sessions of solved Cloudflare challenges.
    pub(crate) fn plugin_manager(&self) -> Result<PluginManager, RustStreamError> {
        Ok(PluginManager::new(&self.plugins_dir)?.with_challenges(Arc::clone(&self.challenges)))
    }

    pub fn with_cs3_bridge(mut self, bridge: Arc<dyn Cs3Bridge>) -> Self {
        self.cs3_bridge = Some(bridge);
        self
    }

    pub fn storage(&self) -> &Arc<Storage> {
        &self.storage
    }

    pub async fn register_provider(&self, provider: Arc<dyn MainApi>) {
        self.holder.register_provider(provider).await;
        self.refresh_providers().await;
    }

    async fn refresh_providers(&self) {
        let providers: Vec<ProviderInfo> = self
            .holder
            .all_providers()
            .await
            .into_iter()
            .map(|p| p.info())
            .collect();
        let mut st = self.state.write().await;
        if st.active_provider.is_none() {
            st.active_provider = providers.first().map(|p| p.name.clone());
        }
        st.providers = providers;
    }

    /// Fetch every saved repository again, restart the installed providers, and install the listed
    /// version of each plugin whose file differs from it (asking first, like any install).
    /// Returns the number of updated plugins. One failure does not stop the rest; the last is returned.
    pub async fn refresh_plugins(&self) -> Result<usize, RustStreamError> {
        let mut last_err = None;
        for url in self.state().await.repos {
            let fetch = self.dispatch(AppEvent::AddRepo { url: url.clone() });
            match tokio::time::timeout(Duration::from_secs(25), fetch).await {
                Ok(Ok(_)) => {}
                Ok(Err(e)) => last_err = Some(e),
                Err(_) => last_err = Some(RustStreamError::Network(format!("{url} timed out"))),
            }
        }

        let mgr = self.plugin_manager()?;
        for provider in mgr.load_all(&self.holder)? {
            self.register_provider(provider).await;
        }
        self.reload_clones(None).await?;

        let mut updated = 0;
        let available = self.state().await.available_plugins;
        for name in mgr.list_installed()? {
            let Ok(bytes) = std::fs::read(self.plugins_dir.join(format!("{name}.wasm"))) else {
                continue;
            };
            let installed = sha256_hex(&bytes);
            let listed: Vec<(&PluginEntry, &str)> = available
                .iter()
                .filter(|p| safe_plugin_name(&p.internal_name) == name && p.url.to_ascii_lowercase().ends_with(".wasm"))
                .filter_map(|p| Some((p, p.sha256.as_deref()?.trim())))
                .collect();
            if listed.iter().any(|(_, sha)| sha.eq_ignore_ascii_case(&installed)) {
                continue;
            }
            let Some((entry, sha)) = listed.into_iter().max_by_key(|(p, _)| p.version) else {
                continue;
            };
            let install = AppEvent::InstallPlugin {
                internal_name: entry.internal_name.clone(),
                url: entry.url.clone(),
                sha256: Some(sha.to_string()),
            };
            match self.dispatch(install).await {
                Ok(_) => updated += 1,
                Err(e) if e.to_string().ends_with("cancelled by user") => {}
                Err(e) => last_err = Some(e),
            }
        }
        self.emit_state(&self.state().await);
        last_err.map_or(Ok(updated), Err)
    }

    pub async fn state(&self) -> AppState {
        self.state.read().await.clone()
    }

    pub async fn dispatch(&self, event: AppEvent) -> Result<AppState, RustStreamError> {
        match event {
            AppEvent::LoadHome { provider, page } => {
                let api = self.get_provider(&provider).await?;
                let main_pages = api.info().main_pages;
                let mut home = if main_pages.is_empty() {
                    api.get_main_page(page, &MainPageRequest::default()).await?
                } else {
                    let mut items = Vec::new();
                    let mut has_next = false;
                    let mut last_err = None;
                    for req in &main_pages {
                        match api.get_main_page(page, req).await {
                            Ok(mut resp) => {
                                has_next |= resp.has_next;
                                for row in &mut resp.items {
                                    if row.name.is_empty() {
                                        row.name = req.name.clone();
                                    }
                                }
                                items.extend(resp.items);
                            }
                            Err(e) => last_err = Some(e),
                        }
                    }
                    if items.is_empty() {
                        if let Some(e) = last_err {
                            return Err(e);
                        }
                    }
                    HomePageResponse { items, has_next }
                };
                for row in &mut home.items {
                    fill_api_name(&mut row.list, &provider);
                }
                let mut st = self.state.write().await;
                let same = st.active_provider.as_ref() == Some(&provider);
                match &mut st.home {
                    // Later pages continue the rows that are already shown.
                    Some(shown) if page > 1 && same => {
                        for row in home.items {
                            match shown.items.iter_mut().find(|r| r.name == row.name) {
                                Some(old) => {
                                    let new = row.list.into_iter().filter(|c| !old.list.iter().any(|o| o.url == c.url));
                                    let new: Vec<_> = new.collect();
                                    old.list.extend(new);
                                }
                                None => shown.items.push(row),
                            }
                        }
                        shown.has_next = home.has_next;
                    }
                    _ => st.home = Some(home),
                }
                st.active_provider = Some(provider);
                st.error = None;
            }
            AppEvent::Search { query, page } => {
                let mut results = self.search_all(&query, page).await;
                let save = self.state.read().await.settings.save_search_history;
                if save && page == 1 && !query.trim().is_empty() {
                    self.remember_search(&query)?;
                }
                let mut st = self.state.write().await;
                if page > 1 {
                    let mut shown = std::mem::take(&mut st.search_results);
                    results.retain(|r| !shown.iter().any(|s| s.url == r.url && s.api_name == r.api_name));
                    shown.append(&mut results);
                    results = shown;
                }
                st.search_results = results;
                features::load_profile_data(&self.storage, &mut st)?;
                st.error = None;
            }
            AppEvent::LoadDetail { provider, url } => {
                let api = self.get_provider(&provider).await?;
                let mut detail = api.load(&url).await?;
                // Playback looks the provider up by this name, so do not trust the plugin to set it.
                detail.api_name = provider;
                let episode_progress = self.storage.list_episode_progress(&detail.url)?;
                let mut st = self.state.write().await;
                st.episode_progress = episode_progress;
                st.detail = Some(detail);
                st.error = None;
            }
            AppEvent::PlayEpisode { provider, data } => {
                let api = self.get_provider(&provider).await?;
                let allow_lan = api.allow_lan();
                let gen = self.link_loader.cancel().await;
                let ensure_current = || {
                    if self.link_loader.current_generation() == gen {
                        Ok(())
                    } else {
                        Err(RustStreamError::ErrorLoading("playback cancelled".into()))
                    }
                };

                {
                    let mut st = self.state.write().await;
                    st.errored_links.clear();
                    st.links.clear();
                    st.subtitles.clear();
                    st.loading = true;
                    st.error = None;
                    self.emit_state(&st);
                }

                let (mut collected_links, collected_subs, stream_done) =
                    if let Some(cached) = self.link_loader.cache.get(&provider, &data).await {
                        if cached.complete {
                            (cached.links, cached.subtitles, true)
                        } else {
                            LinkLoader::collect_stream(Arc::clone(&api), self.holder.clone(), data.clone()).await
                        }
                    } else {
                        LinkLoader::collect_stream(Arc::clone(&api), self.holder.clone(), data.clone()).await
                    };

                if stream_done && !collected_links.is_empty() {
                    self.link_loader
                        .cache
                        .insert(&provider, &data, collected_links.clone(), collected_subs.clone(), true)
                        .await;
                }

                ensure_current()?;
                if collected_links.is_empty() {
                    let mut st = self.state.write().await;
                    st.loading = false;
                    self.emit_state(&st);
                    return Err(RustStreamError::NotFound("no playable links".into()));
                }

                let (saved_pos, settings) = {
                    let st = self.state.read().await;
                    let media_url = st.detail.as_ref().map(|d| d.url.as_str()).unwrap_or("");
                    let resume = self.storage.get_resume(media_url, &data).ok().flatten();
                    (
                        resume
                            // Watched to the end: start over instead of resuming at the credits.
                            .filter(|r| r.duration_ms == 0 || r.position_ms < r.duration_ms / 100 * 95)
                            .map(|r| r.position_ms)
                            .filter(|&ms| ms > 5_000)
                            .unwrap_or(0),
                        st.settings.clone(),
                    )
                };

                self.apply_settings(&settings).await;
                let mut errored_set: HashSet<String> = HashSet::new();
                collected_links = rank_links(collected_links, &errored_set, settings.preferred_quality, &settings.source_priority);
                if let Some(url) = self.chosen_link.lock().await.take() {
                    collected_links.sort_by_key(|l| l.url != url);
                }
                let mut last_err = None;
                let mut loaded = false;
                for link in &mut collected_links {
                    ensure_current()?;
                    match self.open_link(link, &collected_subs, saved_pos, allow_lan).await {
                        Ok(url) => {
                            link.url = url;
                            loaded = true;
                            break;
                        }
                        Err(e) => {
                            errored_set.insert(link.url.clone());
                            last_err = Some(e);
                        }
                    }
                }
                ensure_current()?;
                if !loaded {
                    self.link_loader.cache.invalidate(&provider, &data).await;
                    let mut st = self.state.write().await;
                    st.loading = false;
                    st.errored_links = errored_set.into_iter().collect();
                    self.emit_state(&st);
                    let detail = last_err
                        .map(|e| e.to_string())
                        .unwrap_or_else(|| "all links failed".into());
                    return Err(RustStreamError::ErrorLoading(format!(
                        "no working links: {detail}"
                    )));
                }
                self.apply_playback_settings(&settings).await;
                let playback = self.player.state().await;
                let mut st = self.state.write().await;
                st.sub_delay_ms = 0;
                st.direct = None;
                st.links = collected_links;
                st.subtitles = collected_subs;
                st.errored_links = errored_set.into_iter().collect();
                st.loading = false;
                st.playback = playback;
                st.error = None;
            }
            AppEvent::PausePlayback => {
                self.player.send(PlayerCommand::Pause).await?;
                self.state.write().await.playback = self.player.state().await;
            }
            AppEvent::ResumePlayback => {
                self.player.send(PlayerCommand::Play).await?;
                self.state.write().await.playback = self.player.state().await;
            }
            AppEvent::StopPlayback => {
                self.link_loader.cancel().await;
                self.player.send(PlayerCommand::Stop).await?;
                self.torrents.stop().await;
                let mut st = self.state.write().await;
                st.loading = false;
                st.playback = self.player.state().await;
            }
            AppEvent::SeekPlayback { position_ms } => {
                self.player.send(PlayerCommand::SeekMs(position_ms)).await?;
                let mut playback = self.player.state().await;
                // The player seeks in the background and still reports the old position here.
                playback.position_ms = position_ms;
                self.state.write().await.playback = playback;
            }
            AppEvent::SetVolume { volume } => {
                self.player.send(PlayerCommand::SetVolume(volume)).await?;
                self.state.write().await.playback = self.player.state().await;
            }
            AppEvent::SetSpeed { speed } => {
                self.player.send(PlayerCommand::SetSpeed(speed.clamp(0.1, 2.0))).await?;
                self.state.write().await.playback = self.player.state().await;
            }
            AppEvent::SelectAudioTrack { id } => {
                self.player.send(PlayerCommand::SetAudioTrack(id)).await?;
            }
            AppEvent::SelectSubtitleTrack { id } => {
                self.player.send(PlayerCommand::SetSubtitleTrack(id)).await?;
            }
            AppEvent::SelectVideoTrack { id } => {
                self.player.send(PlayerCommand::SetVideoTrack(id)).await?;
            }
            AppEvent::CycleResize => {
                let mut settings = self.state.read().await.settings.clone();
                settings.resize_mode = match settings.resize_mode {
                    PlayerResize::Fit => PlayerResize::Fill,
                    PlayerResize::Fill => PlayerResize::Zoom,
                    PlayerResize::Zoom => PlayerResize::Fit,
                };
                let mode = match settings.resize_mode {
                    PlayerResize::Fit => ResizeMode::Fit,
                    PlayerResize::Fill => ResizeMode::Fill,
                    PlayerResize::Zoom => ResizeMode::Zoom,
                };
                self.player.send(PlayerCommand::SetResize(mode)).await?;
                self.storage.save_settings(&settings)?;
                self.state.write().await.settings = settings;
            }
            AppEvent::AdjustSubDelay { delta_ms } => {
                let mut st = self.state.write().await;
                let delay = (st.sub_delay_ms + delta_ms).clamp(-30_000, 30_000);
                self.player.send(PlayerCommand::SetSubtitleDelayMs(delay)).await?;
                st.sub_delay_ms = delay;
            }
            AppEvent::SelectLink { index, subtitle_id } => {
                let (link, subs, pos_ms, old_tracks) = {
                    let st = self.state.read().await;
                    let l = st
                        .links
                        .get(index)
                        .cloned()
                        .ok_or_else(|| RustStreamError::NotFound("link index out of range".into()))?;
                    (l, st.subtitles.clone(), st.playback.position_ms, st.playback.tracks.clone())
                };
                let url = self.open_link(&link, &subs, pos_ms, self.playing_allows_lan().await).await?;
                if let Some(l) = self.state.write().await.links.get_mut(index) {
                    l.url = url;
                }
                // Track ids belong to one source, so look the subtitle up again in the new one.
                let new_id = match subtitle_id {
                    Some(id) => matching_subtitle(&old_tracks, id, &self.player.state().await.tracks),
                    None => None,
                };
                if new_id.is_some() || subtitle_id.is_none() {
                    let _ = self.player.send(PlayerCommand::SetSubtitleTrack(new_id)).await;
                }
                self.state.write().await.playback = self.player.state().await;
            }
            AppEvent::SkipLoading => {
                self.skip_notify.notify_waiters();
            }
            AppEvent::FailoverNext => {
                let (links, subs, mut errored, pos_ms, settings) = {
                    let st = self.state.read().await;
                    let mut err_set: HashSet<String> = st.errored_links.iter().cloned().collect();
                    if let Some(ref cur) = st.playback.active_url {
                        err_set.insert(cur.clone());
                    }
                    (
                        st.links.clone(),
                        st.subtitles.clone(),
                        err_set,
                        st.playback.position_ms,
                        st.settings.clone(),
                    )
                };
                let allow_lan = self.playing_allows_lan().await;
                let ranked = rank_links(links, &errored, settings.preferred_quality, &settings.source_priority);
                let mut loaded = false;
                let mut last_err = None;
                for link in &ranked {
                    if errored.contains(&link.url) {
                        continue;
                    }
                    match self.open_link(link, &subs, pos_ms, allow_lan).await {
                        Ok(url) => {
                            let mut st = self.state.write().await;
                            st.links.iter_mut().filter(|l| l.url == link.url).for_each(|l| l.url = url.clone());
                            loaded = true;
                            break;
                        }
                        Err(e) => {
                            errored.insert(link.url.clone());
                            last_err = Some(e);
                        }
                    }
                }
                let mut st = self.state.write().await;
                st.errored_links = errored.into_iter().collect();
                if !loaded {
                    let _ = self.player.send(PlayerCommand::Stop).await;
                    st.playback = self.player.state().await;
                    let msg = last_err
                        .map(|e| e.to_string())
                        .unwrap_or_else(|| "no working links remaining".into());
                    return Err(RustStreamError::ErrorLoading(format!(
                        "no working links: {msg}"
                    )));
                }
                st.playback = self.player.state().await;
            }
            AppEvent::PreloadEpisode { provider, data } => {
                if self.link_loader.cache.get(&provider, &data).await.is_none() {
                    let api = self.get_provider(&provider).await?;
                    let holder = self.holder.clone();
                    let cache = Arc::clone(&self.link_loader.cache);
                    tokio::spawn(async move {
                        let (links, subs, complete) =
                            LinkLoader::collect_stream(api, holder, data.clone()).await;
                        if !links.is_empty() {
                            cache.insert(&provider, &data, links, subs, complete).await;
                        }
                    });
                }
            }
            AppEvent::SyncPlayback => {
                self.state.write().await.playback = self.player.state().await;
            }
            AppEvent::SaveResume {
                media_url,
                episode_data,
                position_ms,
                duration_ms,
            } => {
                let done = |position: u64, duration: u64| duration > 0 && position >= duration / 100 * 90;
                let before = self.storage.get_resume(&media_url, &episode_data)?;
                let finished = done(position_ms, duration_ms)
                    && !before.is_some_and(|r| done(r.position_ms, r.duration_ms));
                let detail = self.state.read().await.detail.clone().filter(|d| d.url == media_url);
                if let Some(d) = &detail {
                    self.remember_title(d)?;
                }
                self.storage.set_resume(
                    &media_url,
                    &episode_data,
                    position_ms,
                    duration_ms,
                    unix_now(),
                )?;
                if finished {
                    self.report_watched(&media_url, &episode_data).await;
                }
                features::load_profile_data(&self.storage, &mut *self.state.write().await)?;
            }
            AppEvent::ToggleBookmark { status } => {
                let detail = self
                    .state
                    .read()
                    .await
                    .detail
                    .clone()
                    .ok_or_else(|| RustStreamError::NotFound("no active detail".into()))?;
                let exists = self
                    .storage
                    .list_bookmarks(None)?
                    .iter()
                    .any(|b| b.url == detail.url);
                if exists {
                    self.storage.remove_bookmark(&detail.url)?;
                } else {
                    self.storage.upsert_bookmark(&Bookmark {
                        url: detail.url,
                        api_name: detail.api_name,
                        name: detail.name,
                        tv_type: detail.tv_type,
                        poster_url: detail.poster_url,
                        watch_status: status,
                        updated_at: unix_now(),
                    })?;
                }
                self.state.write().await.bookmarks = self.storage.list_bookmarks(None)?;
            }
            AppEvent::AddRepo { url } => {
                let url = url.trim().to_string();
                if url.is_empty() {
                    return Err(RustStreamError::Parse("repository URL cannot be empty".into()));
                }
                let mgr = PluginManager::new(&self.plugins_dir)?;
                let repo = mgr.fetch_repo_smart(&self.http, &url).await?;
                let mut entries = Vec::new();
                let mut last_err = None;
                for list_url in &repo.plugin_lists {
                    match mgr.fetch_plugin_list(&self.http, list_url).await {
                        Ok(mut list) => entries.append(&mut list),
                        Err(e) => last_err = Some(e),
                    }
                }
                if entries.is_empty() {
                    if let Some(err) = last_err {
                        return Err(err);
                    }
                }
                let mut repos = self.state.read().await.repos.clone();
                if !repos.contains(&url) {
                    repos.push(url.clone());
                }
                let repos_json =
                    serde_json::to_string(&repos).map_err(|e| RustStreamError::Parse(e.to_string()))?;
                self.storage.set_setting("repos", &repos_json)?;
                let mut st = self.state.write().await;
                st.repos = repos;
                // Plugins the repo no longer lists go away, unless part of the listing failed to load.
                if last_err.is_none() {
                    st.available_plugins.retain(|p| p.repo != url);
                }
                for mut entry in entries {
                    entry.repo = url.clone();
                    if let Some(existing) = st
                        .available_plugins
                        .iter_mut()
                        .find(|p| {
                            p.internal_name == entry.internal_name && p.url == entry.url && p.repo == entry.repo
                        })
                    {
                        *existing = entry;
                    } else {
                        st.available_plugins.push(entry);
                    }
                }
            }
            AppEvent::RemoveRepo { url } => {
                let mut repos = self.state.read().await.repos.clone();
                repos.retain(|r| r != &url);
                let repos_json =
                    serde_json::to_string(&repos).map_err(|e| RustStreamError::Parse(e.to_string()))?;
                self.storage.set_setting("repos", &repos_json)?;
                let mut st = self.state.write().await;
                st.repos = repos;
                st.available_plugins.retain(|p| p.repo != url);
            }
            AppEvent::InstallPlugin {
                internal_name,
                url,
                sha256,
            } => {
                let is_cs3 = url.to_ascii_lowercase().ends_with(".cs3");
                if is_cs3 && !cs3_supported_on_platform() {
                    return Err(RustStreamError::Unsupported(
                        ".cs3 plugins are only supported on Android".into(),
                    ));
                }
                let entry = {
                    let st = self.state.read().await;
                    st.available_plugins
                        .iter()
                        .find(|p| p.internal_name == internal_name && p.url == url)
                        .cloned()
                        .unwrap_or_else(|| PluginEntry {
                            name: internal_name.clone(),
                            internal_name: internal_name.clone(),
                            url: url.clone(),
                            sha256: sha256.clone(),
                            ..Default::default()
                        })
                };
                let expected_sha256 = entry
                    .sha256
                    .as_deref()
                    .or(sha256.as_deref())
                    .ok_or_else(|| {
                        RustStreamError::ErrorLoading(
                            "plugin installation requires a sha256 digest in plugins.json".into(),
                        )
                    })?
                    .to_string();

                if !self.install_confirmer.confirm_install(&entry).await {
                    return Err(RustStreamError::ErrorLoading(
                        "plugin installation cancelled by user".into(),
                    ));
                }

                let bytes = self.http.get_bytes(&url).await?;
                let mgr = PluginManager::new(&self.plugins_dir)?;
                if is_cs3 {
                    let bridge = self.cs3_bridge.clone().ok_or_else(|| {
                        RustStreamError::Unsupported("Android Cs3Bridge not initialized".into())
                    })?;
                    let path = mgr.install_cs3_bytes_verified(&internal_name, &bytes, &expected_sha256)?;
                    mgr.save_permissions(&internal_name, &entry.permissions)?;
                    let plugin = Cs3Plugin::from_path(&internal_name, &path, bridge).await?;
                    self.register_provider(Arc::new(plugin)).await;
                } else {
                    // Load it before writing, so a broken update never replaces a working plugin.
                    verify_sha256(&bytes, &expected_sha256)?;
                    let policy = HostHttpPolicy::from_permissions(&entry.permissions);
                    let plugin = WasmPlugin::from_bytes_with_solver(
                        &bytes,
                        self.http.clone(),
                        policy,
                        Arc::clone(&self.challenges),
                    )?
                        .with_holder(Arc::new(self.holder.clone()));
                    mgr.install_bytes(&internal_name, &bytes)?;
                    mgr.save_permissions(&internal_name, &entry.permissions)?;
                    let name = plugin.info().name;
                    self.register_provider(Arc::new(plugin)).await;
                    self.reload_clones(Some(&name)).await?;
                }
                self.state.write().await.installed_plugins = mgr.list_installed()?;
            }
            AppEvent::UninstallPlugin { internal_name } => {
                let mgr = PluginManager::new(&self.plugins_dir)?;
                // If internal_name is a .wasm stem whose ProviderInfo.name differs, unregister both.
                let wasm_path = self.plugins_dir.join(format!("{}.wasm", safe_plugin_name(&internal_name)));
                if let Ok(bytes) = std::fs::read(&wasm_path) {
                    if let Ok(p) = WasmPlugin::from_bytes(&bytes) {
                        let info_name = p.info().name;
                        if info_name != internal_name {
                            self.holder.unregister_provider(&info_name).await;
                        }
                    }
                }
                mgr.uninstall(&internal_name)?;
                // Also remove any .wasm file whose ProviderInfo.name matches internal_name.
                for stem in mgr.list_installed()? {
                    let p = self.plugins_dir.join(format!("{stem}.wasm"));
                    if let Ok(bytes) = std::fs::read(&p) {
                        if let Ok(plugin) = WasmPlugin::from_bytes(&bytes) {
                            if plugin.info().name == internal_name {
                                mgr.uninstall(&stem)?;
                            }
                        }
                    }
                }
                for clone in self.state.read().await.settings.site_clones.clone() {
                    // Without its original a clone cannot start again.
                    if self.holder.get_provider(&clone.provider).await.is_none() || clone.provider == internal_name {
                        self.holder.unregister_provider(&clone.name).await;
                    }
                }
                self.holder.unregister_provider(&internal_name).await;
                let providers: Vec<ProviderInfo> = self
                    .holder
                    .all_providers()
                    .await
                    .into_iter()
                    .map(|p| p.info())
                    .collect();
                let mut state = self.state.write().await;
                state.installed_plugins = mgr.list_installed()?;
                state.providers = providers;
                if !state
                    .active_provider
                    .as_deref()
                    .is_some_and(|a| state.providers.iter().any(|p| p.name == a))
                {
                    state.active_provider = state.providers.first().map(|p| p.name.clone());
                    state.home = None;
                }
            }
            AppEvent::RefreshLibrary => {
                let downloads = self.downloads.list().await;
                let settings = self.storage.load_settings();
                let repos = load_repos(&self.storage)?;
                let mut st = self.state.write().await;
                st.settings = settings;
                st.repos = repos;
                features::load_profile_data(&self.storage, &mut st)?;
                st.downloads = downloads;
            }
            AppEvent::UpdateSettings { settings } => {
                self.storage.save_settings(&settings)?;
                self.apply_settings(&settings).await;
                self.state.write().await.settings = settings;
            }
            AppEvent::StartDownload {
                provider,
                url,
                filename,
            } => {
                let (link, allow_lan) = if provider.is_empty() {
                    (features::direct_link(&url), false)
                } else {
                    let allow_lan = self.get_provider(&provider).await?.allow_lan();
                    let found = self.find_links(&provider, &url).await?;
                    let link = found.links.into_iter().find(is_supported_link).ok_or_else(|| {
                        RustStreamError::Unsupported("no source of this video can be downloaded".into())
                    })?;
                    (link, allow_lan)
                };
                validate_media_url(&link.url, allow_lan).await?;
                let source = DownloadSource { provider, title: filename.clone(), ..Default::default() };
                self.enqueue(link, &filename, Vec::new(), source).await?;
            }
        }
        let snapshot = self.state().await;
        self.emit_state(&snapshot);
        Ok(snapshot)
    }

    /// Check a provider's link and open it. Returns the address that plays, which differs for a torrent.
    async fn open_link(
        &self,
        link: &ExtractorLink,
        subs: &[SubtitleFile],
        start_ms: u64,
        allow_lan: bool,
    ) -> Result<String, RustStreamError> {
        let mut link = link.clone();
        if !self.torrents.serves(&link.url).await {
            // A magnet link has no host to check.
            if !link.url.trim().to_ascii_lowercase().starts_with("magnet:") {
                validate_media_url(&link.url, allow_lan).await?;
            }
            if torrent::is_torrent(&link.url) {
                if !self.state.read().await.settings.torrents_enabled {
                    return Err(RustStreamError::Unsupported("torrents are turned off in Settings".into()));
                }
                link.url = self.torrents.stream(&link.url).await?;
                link.link_type = Some(ruststream_core::models::LinkType::Video);
            }
        }
        if !is_supported_link(&link) {
            return Err(RustStreamError::Unsupported("unsupported stream format".into()));
        }
        self.player.load_with_options(&link, subs, LoadOptions { start_ms }).await?;
        Ok(link.url)
    }

    /// Settings that belong to an open file, so they are sent after loading it.
    pub(crate) async fn apply_playback_settings(&self, settings: &Settings) {
        if (settings.playback_speed - 1.0).abs() > 0.01 {
            let _ = self.player.send(PlayerCommand::SetSpeed(settings.playback_speed)).await;
        }
        let resize = match settings.resize_mode {
            PlayerResize::Fit => ResizeMode::Fit,
            PlayerResize::Fill => ResizeMode::Fill,
            PlayerResize::Zoom => ResizeMode::Zoom,
        };
        let _ = self.player.send(PlayerCommand::SetResize(resize)).await;
        let _ = self.player.send(PlayerCommand::SetSubtitleFontSize(settings.sub_font_size)).await;
        let _ = self.player.send(PlayerCommand::SetSubtitleDelayMs(0)).await;
    }

    /// Whether the provider of the open title may use private/LAN addresses.
    async fn playing_allows_lan(&self) -> bool {
        let name = self.state.read().await.detail.as_ref().map(|d| d.api_name.clone());
        match name {
            Some(n) => self.holder.get_provider(&n).await.is_some_and(|p| p.allow_lan()),
            None => false,
        }
    }

    async fn get_provider(&self, name: &str) -> Result<Arc<dyn MainApi>, RustStreamError> {
        self.holder
            .get_provider(name)
            .await
            .ok_or_else(|| RustStreamError::NotFound(format!("provider `{name}` not found")))
    }
}

fn fill_api_name(items: &mut [SearchResponse], provider: &str) {
    for item in items.iter_mut().filter(|i| i.api_name.is_empty()) {
        item.api_name = provider.to_string();
    }
}

/// Find the subtitle track of a new source that corresponds to track `id` of the old one.
fn matching_subtitle(old: &[MediaTrack], id: i64, new: &[MediaTrack]) -> Option<i64> {
    let wanted = old.iter().find(|t| t.track_type == "sub" && t.id == id)?;
    let same = |t: &&MediaTrack| {
        t.track_type == "sub" && t.lang == wanted.lang && t.title == wanted.title && t.external == wanted.external
    };
    // Several tracks can carry the same name: keep the position among them.
    let nth = old.iter().filter(same).position(|t| t.id == id)?;
    new.iter().filter(same).nth(nth).or_else(|| new.iter().find(same)).map(|t| t.id)
}

fn load_repos(storage: &Storage) -> Result<Vec<String>, RustStreamError> {
    Ok(storage
        .get_setting("repos")?
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_default())
}

fn unix_now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::time::Duration;
    use super::*;
    use ruststream_core::api::{LinkEvent, MainApi, MainPageRequest, ProviderInfo};
    use ruststream_core::error::RustStreamError;
    use ruststream_core::models::{
        Episode, ExtractorLink, HomePageList, HomePageResponse, LoadResponse, SearchResponse, TvType,
    };
    use ruststream_player::InMemoryPlayer;
    use ruststream_storage::{Storage, WatchStatus};

    struct TestProvider;

    #[async_trait::async_trait]
    impl MainApi for TestProvider {
        fn info(&self) -> ProviderInfo {
            ProviderInfo {
                name: "TestProv".into(),
                main_url: "https://test.prov".into(),
                lang: "en".into(),
                supported_types: vec![TvType::Movie],
                has_main_page: true,
                main_pages: Vec::new(),
            }
        }
        async fn get_main_page(&self, _page: u32, _req: &MainPageRequest) -> Result<HomePageResponse, RustStreamError> {
            Ok(HomePageResponse {
                items: vec![HomePageList {
                    name: "Trending".into(),
                    list: vec![SearchResponse {
                        name: "Hero Movie".into(),
                        url: "https://test.prov/m/1".into(),
                        api_name: "TestProv".into(),
                        tv_type: TvType::Movie,
                        ..Default::default()
                    }],
                    is_horizontal_images: false,
                }],
                has_next: false,
            })
        }
        async fn search(&self, query: &str, _page: u32) -> Result<Vec<SearchResponse>, RustStreamError> {
            Ok(vec![SearchResponse {
                name: format!("Hit: {query}"),
                url: "https://test.prov/m/1".into(),
                api_name: "TestProv".into(),
                tv_type: TvType::Movie,
                ..Default::default()
            }])
        }
        async fn load(&self, url: &str) -> Result<LoadResponse, RustStreamError> {
            Ok(LoadResponse {
                name: "Hero Movie".into(),
                url: url.into(),
                api_name: "TestProv".into(),
                tv_type: TvType::Movie,
                episodes: vec![Episode {
                    data: "ep-1".into(),
                    name: Some("Full".into()),
                    ..Default::default()
                }],
                ..Default::default()
            })
        }
        async fn load_links(&self, _data: &str) -> Result<Vec<ExtractorLink>, RustStreamError> {
            Ok(vec![ExtractorLink::new("TestCDN", "1080p", "https://1.1.1.1/1080.m3u8", true)])
        }
    }

    #[tokio::test]
    async fn mvi_controller_drives_home_search_load_play_and_bookmark() {
        let storage = Arc::new(Storage::open_in_memory().unwrap());
        let player = Arc::new(InMemoryPlayer::default());
        let app = AppController::new_with_deps(storage, player).await.unwrap();
        app.register_provider(Arc::new(TestProvider)).await;

        let s1 = app.dispatch(AppEvent::LoadHome { provider: "TestProv".into(), page: 1 }).await.unwrap();
        assert_eq!(s1.home.as_ref().unwrap().items[0].name, "Trending");

        let s2 = app.dispatch(AppEvent::Search { query: "hero".into(), page: 1 }).await.unwrap();
        assert_eq!(s2.search_results[0].name, "Hit: hero");

        let s3 = app.dispatch(AppEvent::LoadDetail {
            provider: "TestProv".into(),
            url: "https://test.prov/m/1".into(),
        }).await.unwrap();
        assert_eq!(s3.detail.as_ref().unwrap().name, "Hero Movie");

        let s4 = app.dispatch(AppEvent::PlayEpisode {
            provider: "TestProv".into(),
            data: "ep-1".into(),
        }).await.unwrap();
        assert!(s4.playback.is_playing);
        assert_eq!(s4.links.len(), 1);

        let s5 = app.dispatch(AppEvent::ToggleBookmark {
            status: WatchStatus::Watching,
        }).await.unwrap();
        assert_eq!(s5.bookmarks.len(), 1);

        let s6 = app.dispatch(AppEvent::SaveResume {
            media_url: "https://test.prov/m/1".into(),
            episode_data: "ep-1".into(),
            position_ms: 42_000,
            duration_ms: 120_000,
        }).await.unwrap();
        assert_eq!(s6.history.len(), 1);
        assert_eq!(s6.history[0].position_ms, 42_000);
    }

    #[tokio::test]
    async fn install_plugin_requires_confirmation_and_sha256() {
        let storage = Arc::new(Storage::open_in_memory().unwrap());
        let player = Arc::new(InMemoryPlayer::default());
        let app_deny = AppController::new_with_deps(storage.clone(), player.clone())
            .await
            .unwrap();
        let err = app_deny
            .dispatch(AppEvent::InstallPlugin {
                internal_name: "Test".into(),
                url: "https://example.com/test.wasm".into(),
                sha256: Some("0".repeat(64)),
            })
            .await
            .unwrap_err();
        assert!(err.to_string().contains("cancelled by user"));

        let app_allow = AppController::new_with_deps(storage, player)
            .await
            .unwrap()
            .with_install_confirmer(Arc::new(AllowAllConfirmer));
        let err_hash = app_allow
            .dispatch(AppEvent::InstallPlugin {
                internal_name: "Test".into(),
                url: "https://example.com/test.wasm".into(),
                sha256: None,
            })
            .await
            .unwrap_err();
        assert!(err_hash.to_string().contains("sha256"));
    }

    #[tokio::test]
    async fn m3_three_lawful_providers_work_end_to_end_with_playback() {
        use ruststream_plugins::declarative::{DeclarativeProvider, DeclarativeSpec};
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            for _ in 0..3 {
                if let Ok((mut sock, _)) = listener.accept().await {
                    let mut buf = [0u8; 512];
                    let _ = sock.read(&mut buf).await;
                    let body = "<html><body><h1>Index of /movies/</h1><pre><a href=\"/movies/bbb.mp4\">bbb.mp4</a></pre></body></html>";
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        body.len(),
                        body
                    );
                    let _ = sock.write_all(resp.as_bytes()).await;
                }
            }
        });

        let storage = Arc::new(Storage::open_in_memory().unwrap());
        let player = Arc::new(InMemoryPlayer::default());
        let app = AppController::new_with_deps(storage, player).await.unwrap();

        // 1. Tier 2 WASM (inline WAT test fixture; no bundled .wasm files in repo)
        let info_json = r#"{"name":"SampleWasmProvider","mainUrl":"https://sample.ruststream.app","lang":"en","supportedTypes":["Movie"],"hasMainPage":true}"#;
        let home_json = r#"{"items":[{"name":"Featured","list":[{"name":"Big Buck Bunny","url":"https://sample.ruststream.app/bbb","apiName":"SampleWasmProvider","type":"Movie"}],"isHorizontalImages":false}],"hasNext":false}"#;
        let load_json = r#"{"name":"Big Buck Bunny","url":"https://sample.ruststream.app/bbb","apiName":"SampleWasmProvider","type":"Movie","episodes":[{"data":"https://sample.ruststream.app/bbb.mp4","name":"Full Movie","season":1,"episode":1}]}"#;
        let links_json = r#"[{"source":"SampleWasmProvider","name":"1080p","url":"https://1.1.1.1/bbb.mp4","referer":"","quality":1080,"isM3u8":false,"headers":{}}]"#;
        let wat_src = format!(
            r#"(module
                (memory (export "memory") 1)
                (data (i32.const 1024) "{info}")
                (data (i32.const 2048) "{home}")
                (data (i32.const 3072) "{load}")
                (data (i32.const 4096) "{links}")
                (func (export "alloc") (param i32) (result i32) (i32.const 8192))
                (func (export "rs_abi_version") (result i32) (i32.const 1))
                (func (export "rs_info") (result i64)
                    (i64.or (i64.shl (i64.const 1024) (i64.const 32)) (i64.const {info_len})))
                (func (export "rs_get_main_page") (param i32 i32) (result i64)
                    (i64.or (i64.shl (i64.const 2048) (i64.const 32)) (i64.const {home_len})))
                (func (export "rs_search") (param i32 i32) (result i64)
                    (i64.or (i64.shl (i64.const 2048) (i64.const 32)) (i64.const {home_len})))
                (func (export "rs_load") (param i32 i32) (result i64)
                    (i64.or (i64.shl (i64.const 3072) (i64.const 32)) (i64.const {load_len})))
                (func (export "rs_load_links") (param i32 i32) (result i64)
                    (i64.or (i64.shl (i64.const 4096) (i64.const 32)) (i64.const {links_len})))
            )"#,
            info = info_json.replace('"', "\\\""),
            info_len = info_json.len(),
            home = home_json.replace('"', "\\\""),
            home_len = home_json.len(),
            load = load_json.replace('"', "\\\""),
            load_len = load_json.len(),
            links = links_json.replace('"', "\\\""),
            links_len = links_json.len(),
        );
        let sample_wasm = wat::parse_str(&wat_src).unwrap();
        app.register_provider(Arc::new(WasmPlugin::from_bytes(&sample_wasm).unwrap()))
            .await;

        // 2. Tier 1 Declarative: NginxAutoindex
        let nginx_json = include_str!("../../../extensions/declarative/nginx-autoindex.provider.json")
            .replace("https://media.example.org", &format!("http://{addr}"));
        let mut spec = DeclarativeSpec::from_json(&nginx_json).unwrap();
        spec.allow_lan = true;
        let http = HttpClient::new(HttpConfig {
            use_system_proxy: false,
            ..Default::default()
        })
        .unwrap();
        app.register_provider(Arc::new(DeclarativeProvider::from_spec(spec, http).unwrap()))
            .await;

        // Drive SampleWasmProvider end-to-end
        let s = app
            .dispatch(AppEvent::LoadHome {
                provider: "SampleWasmProvider".into(),
                page: 1,
            })
            .await
            .unwrap();
        let first_url = s.home.unwrap().items[0].list[0].url.clone();
        let s = app
            .dispatch(AppEvent::LoadDetail {
                provider: "SampleWasmProvider".into(),
                url: first_url,
            })
            .await
            .unwrap();
        let ep_data = s.detail.unwrap().episodes[0].data.clone();
        let s = app
            .dispatch(AppEvent::PlayEpisode {
                provider: "SampleWasmProvider".into(),
                data: ep_data,
            })
            .await
            .unwrap();
        assert!(s.playback.is_playing);
        assert!(s.links[0].url.ends_with(".mp4"));

        // Drive NginxAutoindex Tier 1 end-to-end -> playback
        let s = app
            .dispatch(AppEvent::LoadHome {
                provider: "NginxAutoindex".into(),
                page: 1,
            })
            .await
            .unwrap();
        let nginx_url = s.home.unwrap().items[0].list[0].url.clone();
        let s = app
            .dispatch(AppEvent::LoadDetail {
                provider: "NginxAutoindex".into(),
                url: nginx_url,
            })
            .await
            .unwrap();
        let nginx_ep = s.detail.unwrap().episodes[0].data.clone();
        let s = app
            .dispatch(AppEvent::PlayEpisode {
                provider: "NginxAutoindex".into(),
                data: nginx_ep,
            })
            .await
            .unwrap();
        assert!(s.playback.is_playing);
        assert!(s.links[0].url.ends_with("/movies/bbb.mp4"));
    }

    #[tokio::test]
    async fn cs3_install_is_rejected_on_desktop() {
        let storage = Arc::new(Storage::open_in_memory().unwrap());
        let player = Arc::new(InMemoryPlayer::default());
        let app = AppController::new_with_deps(storage, player)
            .await
            .unwrap()
            .with_install_confirmer(Arc::new(AllowAllConfirmer));
        let err = app
            .dispatch(AppEvent::InstallPlugin {
                internal_name: "Legacy".into(),
                url: "https://example.com/Legacy.cs3".into(),
                sha256: Some("0".repeat(64)),
            })
            .await
            .unwrap_err();
        if !cs3_supported_on_platform() {
            assert!(err.to_string().contains("only supported on Android"));
        }
    }

    #[tokio::test]
    async fn uninstall_plugin_removes_wasm_and_unregisters_provider() {
        let dir = std::env::temp_dir().join(format!("ruststream_uninstall_test_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let info_json = r#"{"name":"Removable","mainUrl":"https://rem.test","lang":"en","supportedTypes":["Movie"],"hasMainPage":false}"#;
        let wat_src = format!(
            r#"(module (memory (export "memory") 1) (data (i32.const 1024) "{info}")
                (func (export "alloc") (param i32) (result i32) (i32.const 2048))
                (func (export "rs_abi_version") (result i32) (i32.const 1))
                (func (export "rs_info") (result i64) (i64.or (i64.shl (i64.const 1024) (i64.const 32)) (i64.const {len}))))"#,
            info = info_json.replace('"', "\\\""),
            len = info_json.len(),
        );
        std::fs::write(dir.join("Removable.wasm"), wat::parse_str(&wat_src).unwrap()).unwrap();

        let storage = Arc::new(Storage::open_in_memory().unwrap());
        let app = AppController::new_with_plugins_dir(storage, Arc::new(InMemoryPlayer::default()), &dir)
            .await
            .unwrap();
        assert_eq!(app.state().await.installed_plugins, vec!["Removable"]);
        assert_eq!(app.state().await.providers.len(), 1);

        let copy = |name: &str, url: &str| ruststream_core::models::SiteClone {
            name: name.into(),
            provider: "Removable".into(),
            url: url.into(),
        };
        assert!(app.add_site_clone(copy("Removable", "https://b.test")).await.is_err(), "name in use");
        assert!(app.add_site_clone(copy("B", "http://b.test")).await.is_err(), "not https");
        app.add_site_clone(copy("B", "https://b.test/x")).await.unwrap();
        app.add_site_clone(copy("C", "https://c.test")).await.unwrap();
        let s = app.remove_site_clone("C").await.unwrap();
        assert_eq!((s.providers.len(), s.settings.site_clones.len()), (2, 1));
        assert!(s.providers.iter().any(|p| p.name == "B" && p.main_url == "https://b.test"));

        let s = app
            .dispatch(AppEvent::UninstallPlugin {
                internal_name: "Removable".into(),
            })
            .await
            .unwrap();
        assert!(s.installed_plugins.is_empty());
        assert!(s.providers.is_empty());
        assert!(s.active_provider.is_none());
        assert!(!dir.join("Removable.wasm").exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn refresh_updates_changed_plugins_and_drops_delisted_ones() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        let wasm = |provider: &str| {
            let info = format!(r#"{{"name":"{provider}","mainUrl":"https://up.test","lang":"en","supportedTypes":["Movie"],"hasMainPage":false}}"#);
            wat::parse_str(format!(
                r#"(module (memory (export "memory") 1) (data (i32.const 1024) "{data}")
                    (func (export "alloc") (param i32) (result i32) (i32.const 2048))
                    (func (export "rs_abi_version") (result i32) (i32.const 1))
                    (func (export "rs_info") (result i64) (i64.or (i64.shl (i64.const 1024) (i64.const 32)) (i64.const {len}))))"#,
                data = info.replace('"', "\\\""),
                len = info.len(),
            ))
            .unwrap()
        };
        let (old, new) = (wasm("Old"), wasm("New"));

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let entry = |name: &str, sha: String| {
            format!(r#"{{"name":"{name}","internalName":"{name}","version":2,"url":"http://{addr}/up.wasm","sha256":"{sha}"}}"#)
        };
        let list = Arc::new(std::sync::Mutex::new(format!(
            "[{},{}]",
            entry("up", sha256_hex(&old)),
            entry("gone", "0".repeat(64))
        )));
        let (list_srv, new_srv) = (Arc::clone(&list), new.clone());
        tokio::spawn(async move {
            while let Ok((mut sock, _)) = listener.accept().await {
                let mut buf = [0u8; 1024];
                let n = sock.read(&mut buf).await.unwrap_or(0);
                let req = String::from_utf8_lossy(&buf[..n]).to_string();
                let body = match req.split_whitespace().nth(1).unwrap_or("/") {
                    "/repo.json" => format!(
                        r#"{{"name":"R","manifestVersion":1,"pluginLists":["http://{addr}/list.json"]}}"#
                    )
                    .into_bytes(),
                    "/list.json" => list_srv.lock().unwrap().clone().into_bytes(),
                    _ => new_srv.clone(),
                };
                let head = format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", body.len());
                let _ = sock.write_all(head.as_bytes()).await;
                let _ = sock.write_all(&body).await;
            }
        });

        let dir = std::env::temp_dir().join(format!("ruststream_refresh_test_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("up.wasm"), &old).unwrap();
        let http = HttpClient::new(HttpConfig { use_system_proxy: false, ..Default::default() }).unwrap();
        let storage = Arc::new(Storage::open_in_memory().unwrap());
        let app = AppController::new_with_plugins_dir(storage, Arc::new(InMemoryPlayer::default()), &dir)
            .await
            .unwrap()
            .with_http(http);
        app.dispatch(AppEvent::AddRepo { url: format!("http://{addr}/repo.json") }).await.unwrap();

        // Up to date: nothing to install.
        assert_eq!(app.refresh_plugins().await.unwrap(), 0);
        assert_eq!(app.state().await.available_plugins.len(), 2);

        *list.lock().unwrap() = format!("[{}]", entry("up", sha256_hex(&new)));
        // Declined by the user (the default confirmer): the old plugin stays, without an error.
        assert_eq!(app.refresh_plugins().await.unwrap(), 0);
        assert_eq!(std::fs::read(dir.join("up.wasm")).unwrap(), old);

        let app = app.with_install_confirmer(Arc::new(AllowAllConfirmer));
        assert_eq!(app.refresh_plugins().await.unwrap(), 1);
        assert_eq!(std::fs::read(dir.join("up.wasm")).unwrap(), new);
        let s = app.state().await;
        assert!(s.providers.iter().any(|p| p.name == "New"));
        assert_eq!(s.available_plugins.len(), 1);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn add_and_remove_repo_persists_and_merges_plugins() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            loop {
                let Ok((mut sock, _)) = listener.accept().await else {
                    break;
                };
                tokio::spawn(async move {
                    let mut buf = [0u8; 1024];
                    let n = sock.read(&mut buf).await.unwrap_or(0);
                    let req = String::from_utf8_lossy(&buf[..n]);
                    let path = req
                        .lines()
                        .next()
                        .and_then(|l| l.split_whitespace().nth(1))
                        .unwrap_or("/");
                    let body = match path {
                        "/repo1.json" => format!(
                            r#"{{"name":"R1","manifestVersion":1,"pluginLists":["http://{addr}/list1.json"]}}"#
                        ),
                        "/list1.json" => {
                            r#"[{"name":"P1","internalName":"p1","version":1,"url":"https://example.com/p1.wasm"}]"#.to_string()
                        }
                        "/mirror.json" => format!(
                            r#"{{"name":"M","manifestVersion":1,"pluginLists":["http://{addr}/list1.json"]}}"#
                        ),
                        "/repo2.json" => format!(
                            r#"{{"name":"R2","manifestVersion":1,"pluginLists":["http://{addr}/list2.json"]}}"#
                        ),
                        "/list2.json" => {
                            r#"[{"name":"P2","internalName":"p2","version":2,"url":"https://example.com/p2.wasm"}]"#.to_string()
                        }
                        _ => "[]".to_string(),
                    };
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        body.len(),
                        body
                    );
                    let _ = sock.write_all(resp.as_bytes()).await;
                });
            }
        });

        let dir = std::env::temp_dir().join(format!("ruststream_repo_test_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let storage = Arc::new(Storage::open_in_memory().unwrap());
        let app = AppController::new_with_plugins_dir(storage.clone(), Arc::new(InMemoryPlayer::default()), &dir)
            .await
            .unwrap()
            .with_http(
                HttpClient::new(HttpConfig {
                    use_system_proxy: false,
                    ..Default::default()
                })
                .unwrap(),
            );

        let r1 = format!("http://{addr}/repo1.json");
        let r2 = format!("http://{addr}/repo2.json");

        let s = app.dispatch(AppEvent::AddRepo { url: r1.clone() }).await.unwrap();
        assert_eq!(s.repos, vec![r1.clone()]);
        assert_eq!(s.available_plugins.len(), 1);

        let s = app.dispatch(AppEvent::AddRepo { url: r2.clone() }).await.unwrap();
        assert_eq!(s.repos, vec![r1.clone(), r2.clone()]);
        assert_eq!(s.available_plugins.len(), 2);

        // A plugin listed by two repos stays until both are removed.
        let mirror = format!("http://{addr}/mirror.json");
        app.dispatch(AppEvent::AddRepo { url: mirror.clone() }).await.unwrap();
        let s = app.dispatch(AppEvent::RemoveRepo { url: mirror }).await.unwrap();
        assert!(s.available_plugins.iter().any(|p| p.internal_name == "p1"));

        let s = app.dispatch(AppEvent::RemoveRepo { url: r1 }).await.unwrap();
        assert_eq!(s.repos, vec![r2]);
        assert_eq!(s.available_plugins.len(), 1);
        assert_eq!(s.available_plugins[0].internal_name, "p2");

        let s = app.dispatch(AppEvent::RemoveRepo { url: s.repos[0].clone() }).await.unwrap();
        assert!(s.repos.is_empty());
        assert!(s.available_plugins.is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn failover_skips_failing_link_and_plays_working_mirror() {
        use ruststream_core::api::LinkSink;
        use tokio::sync::broadcast;

        struct FailBadPlayer {
            state: RwLock<PlaybackState>,
            tx: broadcast::Sender<ruststream_player::PlayerEvent>,
        }
        impl FailBadPlayer {
            fn new() -> Self {
                let (tx, _) = broadcast::channel(16);
                Self {
                    state: RwLock::new(PlaybackState::default()),
                    tx,
                }
            }
        }
        #[async_trait::async_trait]
        impl PlayerBackend for FailBadPlayer {
            async fn load_with_options(
                &self,
                link: &ExtractorLink,
                _subs: &[SubtitleFile],
                opts: LoadOptions,
            ) -> Result<(), RustStreamError> {
                if link.url.contains("bad") {
                    return Err(RustStreamError::ErrorLoading("HTTP 403".into()));
                }
                let mut st = self.state.write().await;
                st.is_playing = true;
                st.position_ms = opts.start_ms;
                st.active_url = Some(link.url.clone());
                Ok(())
            }
            async fn send(&self, cmd: PlayerCommand) -> Result<(), RustStreamError> {
                if let PlayerCommand::SeekMs(ms) = cmd {
                    self.state.write().await.position_ms = ms;
                }
                Ok(())
            }
            async fn state(&self) -> PlaybackState {
                self.state.read().await.clone()
            }
            fn events(&self) -> broadcast::Receiver<ruststream_player::PlayerEvent> {
                self.tx.subscribe()
            }
        }

        struct TwoMirrorProvider;
        #[async_trait::async_trait]
        impl MainApi for TwoMirrorProvider {
            fn info(&self) -> ProviderInfo {
                ProviderInfo {
                    name: "Mirrors".into(),
                    main_url: "https://mirrors.test".into(),
                    lang: "en".into(),
                    supported_types: vec![TvType::Movie],
                    has_main_page: false,
                    main_pages: Vec::new(),
                }
            }
            async fn get_main_page(&self, _: u32, _: &MainPageRequest) -> Result<HomePageResponse, RustStreamError> {
                Ok(HomePageResponse::default())
            }
            async fn search(&self, _: &str, _: u32) -> Result<Vec<SearchResponse>, RustStreamError> {
                Ok(vec![])
            }
            async fn load(&self, _: &str) -> Result<LoadResponse, RustStreamError> {
                Err(RustStreamError::NotFound("none".into()))
            }
            async fn load_links(&self, _: &str) -> Result<Vec<ExtractorLink>, RustStreamError> {
                Ok(vec![])
            }
            async fn load_links_stream(&self, _: &str, sink: LinkSink) -> Result<(), RustStreamError> {
                let _ = sink
                    .send(LinkEvent::Link(ExtractorLink::new("M1", "1080p", "https://1.1.1.1/bad.mp4", false)))
                    .await;
                let _ = sink
                    .send(LinkEvent::Link(ExtractorLink::new("M2", "720p", "https://1.1.1.1/good.mp4", false)))
                    .await;
                let _ = sink
                    .send(LinkEvent::Link(ExtractorLink::new("M3", "480p", "https://1.1.1.1/backup.mp4", false)))
                    .await;
                Ok(())
            }
        }

        let storage = Arc::new(Storage::open_in_memory().unwrap());
        let player = Arc::new(FailBadPlayer::new());
        let app = AppController::new_with_deps(storage, player).await.unwrap();
        app.register_provider(Arc::new(TwoMirrorProvider)).await;

        let s = app
            .dispatch(AppEvent::PlayEpisode {
                provider: "Mirrors".into(),
                data: "ep1".into(),
            })
            .await
            .unwrap();
        assert_eq!(s.playback.active_url.as_deref(), Some("https://1.1.1.1/good.mp4"));
        assert!(s.errored_links.contains(&"https://1.1.1.1/bad.mp4".to_string()));

        app.dispatch(AppEvent::SeekPlayback { position_ms: 42_000 })
            .await
            .unwrap();
        let s = app.dispatch(AppEvent::FailoverNext).await.unwrap();
        assert_eq!(s.playback.active_url.as_deref(), Some("https://1.1.1.1/backup.mp4"));
        assert_eq!(s.playback.position_ms, 42_000);
    }

    #[tokio::test]
    async fn preload_episode_populates_cache_without_starting_playback() {
        let storage = Arc::new(Storage::open_in_memory().unwrap());
        let player = Arc::new(InMemoryPlayer::default());
        let app = AppController::new_with_deps(storage, player).await.unwrap();
        app.register_provider(Arc::new(TestProvider)).await;

        let s = app
            .dispatch(AppEvent::PreloadEpisode {
                provider: "TestProv".into(),
                data: "ep_next".into(),
            })
            .await
            .unwrap();
        assert!(s.playback.active_url.is_none());
        tokio::time::sleep(Duration::from_millis(50)).await;
        let cached = app.link_loader.cache.get("TestProv", "ep_next").await;
        assert!(cached.is_some());
    }

    async fn app() -> (AppController, PathBuf) {
        static N: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        let n = N.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("rs_app_{}_{n}", std::process::id()));
        let storage = Arc::new(Storage::open_in_memory().unwrap());
        let app = AppController::new_with_plugins_dir(storage, Arc::new(InMemoryPlayer::default()), dir.join("plugins"))
            .await
            .unwrap();
        app.register_provider(Arc::new(TestProvider)).await;
        (app, dir)
    }

    #[tokio::test]
    async fn hls_downloads_are_queued_and_dash_is_refused() {
        let (app, dir) = app().await;
        let start = |url: &str| AppEvent::StartDownload {
            provider: String::new(),
            url: url.into(),
            filename: "../video.mp4".into(),
        };
        let st = app.dispatch(start("https://1.1.1.1/stream.m3u8")).await.unwrap();
        assert!(st.downloads[0].hls);
        assert!(st.downloads[0].dest_path.starts_with(dir.join("downloads")));
        assert!(app.remove_download(st.downloads[0].id).await.unwrap().downloads.is_empty());
        assert!(app.dispatch(start("https://1.1.1.1/stream.mpd")).await.is_err());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn lists_and_watched_marks_follow_the_profile() {
        let (app, dir) = app().await;
        app.dispatch(AppEvent::LoadDetail { provider: "TestProv".into(), url: "https://t/1".into() }).await.unwrap();
        let url = app.state().await.detail.unwrap().url;
        assert!(app.toggle_favorite().await.unwrap());
        assert!(app.toggle_subscription().await.unwrap());
        let st = app.mark_watched(&["e1".into()], true).await.unwrap();
        assert_eq!((st.favorites.len(), st.subscriptions.len(), st.episode_progress.len()), (1, 1, 1));
        assert!(st.titles.contains_key(&url));

        app.set_pin("1234").await.unwrap();
        let st = app.switch_profile("Kids", "").await.unwrap();
        assert!(st.favorites.is_empty() && st.history.is_empty() && st.titles.is_empty());
        assert!(app.switch_profile("Default", "9999").await.is_err());
        assert_eq!(app.switch_profile("Default", "1234").await.unwrap().favorites.len(), 1);

        assert!(app.mark_watched(&["e1".into()], false).await.unwrap().episode_progress.is_empty());
        assert!(!app.toggle_favorite().await.unwrap());

        app.add_profile("Ann").await.unwrap();
        assert!(app.add_profile("ann").await.is_err());
        app.switch_profile("Ann", "").await.unwrap();
        app.rename_profile("Bea").await.unwrap();
        let st = app.delete_profile().await.unwrap();
        assert_eq!(st.settings.active_profile, "Default");
        assert!(!st.settings.profiles.iter().any(|p| p.name == "Bea"));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn backups_run_only_when_due() {
        let (app, dir) = app().await;
        assert!(app.backup_if_due().await.unwrap().is_none());
        let to = dir.join("backups").to_string_lossy().into_owned();
        app.change_settings(|s| (s.backup_every_hours, s.backup_dir) = (24, Some(to))).await.unwrap();
        let file = app.backup_if_due().await.unwrap().unwrap();
        assert!(std::fs::read_to_string(file).unwrap().starts_with('{'));
        assert!(app.backup_if_due().await.unwrap().is_none());
        let _ = std::fs::remove_dir_all(dir);
    }

    /// Counts loads and records the start position; `load_links` blocks until released.
    struct SlowProvider(Arc<Notify>);

    #[async_trait::async_trait]
    impl MainApi for SlowProvider {
        fn info(&self) -> ProviderInfo {
            ProviderInfo { name: "Slow".into(), ..Default::default() }
        }
        async fn get_main_page(&self, _: u32, _: &MainPageRequest) -> Result<HomePageResponse, RustStreamError> {
            Ok(HomePageResponse::default())
        }
        async fn search(&self, _: &str, _: u32) -> Result<Vec<SearchResponse>, RustStreamError> {
            Ok(vec![SearchResponse { name: "Hit".into(), ..Default::default() }])
        }
        async fn load(&self, url: &str) -> Result<LoadResponse, RustStreamError> {
            Ok(LoadResponse { url: url.into(), ..Default::default() })
        }
        async fn load_links(&self, _: &str) -> Result<Vec<ExtractorLink>, RustStreamError> {
            self.0.notified().await;
            Ok(vec![ExtractorLink::new("S", "720p", "https://1.1.1.1/a.mp4", false)])
        }
    }

    #[tokio::test]
    async fn stop_while_links_load_does_not_start_playback_later() {
        let release = Arc::new(Notify::new());
        let storage = Arc::new(Storage::open_in_memory().unwrap());
        let app = Arc::new(
            AppController::new_with_deps(storage, Arc::new(InMemoryPlayer::default())).await.unwrap(),
        );
        app.register_provider(Arc::new(SlowProvider(Arc::clone(&release)))).await;
        let app_c = Arc::clone(&app);
        let play = tokio::spawn(async move {
            app_c
                .dispatch(AppEvent::PlayEpisode { provider: "Slow".into(), data: "ep".into() })
                .await
        });
        while !app.state().await.loading {
            tokio::task::yield_now().await;
        }
        app.dispatch(AppEvent::StopPlayback).await.unwrap();
        release.notify_one();
        assert!(play.await.unwrap().is_err());
        let s = app.dispatch(AppEvent::SyncPlayback).await.unwrap();
        assert!(s.playback.active_url.is_none());
    }

    #[tokio::test]
    async fn plugin_without_api_name_still_opens_and_finished_episode_restarts() {
        let release = Arc::new(Notify::new());
        let storage = Arc::new(Storage::open_in_memory().unwrap());
        let app = AppController::new_with_deps(storage, Arc::new(InMemoryPlayer::default()))
            .await
            .unwrap();
        app.register_provider(Arc::new(SlowProvider(Arc::clone(&release)))).await;

        let s = app.dispatch(AppEvent::Search { query: "x".into(), page: 1 }).await.unwrap();
        assert_eq!(s.search_results[0].api_name, "Slow");
        let s = app
            .dispatch(AppEvent::LoadDetail { provider: "Slow".into(), url: "u".into() })
            .await
            .unwrap();
        assert_eq!(s.detail.unwrap().api_name, "Slow");

        release.notify_one();
        for (saved, expected) in [(50_000, 50_000), (99_000, 0)] {
            app.dispatch(AppEvent::SaveResume {
                media_url: "u".into(),
                episode_data: "ep".into(),
                position_ms: saved,
                duration_ms: 100_000,
            })
            .await
            .unwrap();
            let s = app
                .dispatch(AppEvent::PlayEpisode { provider: "Slow".into(), data: "ep".into() })
                .await
                .unwrap();
            assert_eq!(s.playback.position_ms, expected);
        }

        // A second episode adds its own position, and reopening the show brings both back.
        app.dispatch(AppEvent::SaveResume {
            media_url: "u".into(),
            episode_data: "ep2".into(),
            position_ms: 20_000,
            duration_ms: 100_000,
        })
        .await
        .unwrap();
        let s = app
            .dispatch(AppEvent::LoadDetail { provider: "Slow".into(), url: "u".into() })
            .await
            .unwrap();
        let mut saved: Vec<_> =
            s.episode_progress.iter().map(|p| (p.episode_data.as_str(), p.position_ms)).collect();
        saved.sort_unstable();
        assert_eq!(saved, [("ep", 99_000), ("ep2", 20_000)]);
    }

    #[tokio::test]
    async fn select_link_rejects_private_addresses() {
        let storage = Arc::new(Storage::open_in_memory().unwrap());
        let app = AppController::new_with_deps(storage, Arc::new(InMemoryPlayer::default()))
            .await
            .unwrap();
        app.state.write().await.links =
            vec![ExtractorLink::new("S", "720p", "http://192.168.1.1/a.mp4", false)];
        assert!(app.dispatch(AppEvent::SelectLink { index: 0, subtitle_id: None }).await.is_err());
    }

    #[test]
    fn subtitle_choice_is_found_again_in_another_source() {
        let sub = |id, lang: &str, external| MediaTrack {
            id,
            track_type: "sub".into(),
            title: None,
            lang: Some(lang.into()),
            codec: None,
            width: None,
            height: None,
            channels: None,
            selected: false,
            external,
        };
        let old = [sub(1, "en", true), sub(2, "en", true), sub(3, "fr", true)];
        // The new source has one built-in subtitle, which shifts every id.
        let new = [sub(1, "en", false), sub(2, "en", true), sub(3, "en", true), sub(4, "fr", true)];
        assert_eq!(matching_subtitle(&old, 2, &new), Some(3));
        assert_eq!(matching_subtitle(&old, 3, &new), Some(4));
        assert_eq!(matching_subtitle(&old, 3, &new[..2]), None);
    }

    #[tokio::test]
    async fn subtitle_delay_is_reset_for_the_next_episode() {
        let release = Arc::new(Notify::new());
        let storage = Arc::new(Storage::open_in_memory().unwrap());
        let app = AppController::new_with_deps(storage, Arc::new(InMemoryPlayer::default()))
            .await
            .unwrap();
        app.register_provider(Arc::new(SlowProvider(Arc::clone(&release)))).await;
        let s = app.dispatch(AppEvent::AdjustSubDelay { delta_ms: -2_000 }).await.unwrap();
        assert_eq!(s.sub_delay_ms, -2_000);
        release.notify_one();
        let s = app
            .dispatch(AppEvent::PlayEpisode { provider: "Slow".into(), data: "ep".into() })
            .await
            .unwrap();
        assert_eq!(s.sub_delay_ms, 0);
    }
}
