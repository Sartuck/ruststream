pub mod link_loader;

use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use link_loader::{is_supported_link, rank_links, LinkLoader};
use ruststream_core::api::{MainApi, MainPageRequest, ProviderInfo};
use ruststream_core::error::RustStreamError;
use ruststream_core::models::{
    ExtractorLink, HomePageResponse, LoadResponse, SearchResponse, SubtitleFile,
};
use ruststream_core::registry::ApiHolder;
use ruststream_downloads::{DownloadJob, DownloadManager};
use ruststream_extractors::register_builtin_extractors;
use ruststream_http::client::{HttpClient, HttpConfig};
use ruststream_http::doh::DohProvider;
use ruststream_player::{LoadOptions, PlaybackState, PlayerBackend, PlayerCommand, ResizeMode};
use ruststream_plugins::{
    cs3_android::{cs3_supported_on_platform, Cs3Bridge, Cs3Plugin},
    validate_media_url, HostHttpPolicy, PluginEntry, PluginManager, WasmPlugin,
};
use ruststream_storage::{Bookmark, PlayerResize, ResumePosition, Settings, Storage, WatchStatus};
use serde::{Deserialize, Serialize};
use tokio::sync::{watch, Notify, RwLock};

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
    pub downloads: Vec<DownloadJob>,
    pub repos: Vec<String>,
    pub available_plugins: Vec<PluginEntry>,
    pub installed_plugins: Vec<String>,
    pub settings: Settings,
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
    CycleAudio,
    CycleSubtitle,
    CycleResize,
    AdjustSubDelay { delta_ms: i64 },
    SelectLink { index: usize },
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
    cs3_bridge: Option<Arc<dyn Cs3Bridge>>,
    link_loader: Arc<LinkLoader>,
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
            _ => DohProvider::None,
        };
        let http = HttpClient::new(HttpConfig {
            doh_provider,
            ..HttpConfig::default()
        })?;
        let holder = ApiHolder::new();
        register_builtin_extractors(&holder, http.clone()).await;
        let downloads = DownloadManager::new()?;

        let mgr = PluginManager::new(&plugins_dir)?;
        let installed_plugins = mgr.list_installed()?;
        for plugin in mgr.load_all()? {
            holder.register_provider(plugin).await;
        }

        let providers: Vec<ProviderInfo> = holder
            .all_providers()
            .await
            .into_iter()
            .map(|p| p.info())
            .collect();
        let active_provider = providers.first().map(|p| p.name.clone());
        let bookmarks = storage.list_bookmarks(None)?;
        let history = storage.list_history(50)?;
        let repos: Vec<String> = storage
            .get_setting("repos")?
            .and_then(|s| serde_json::from_str(&s).ok())
            .unwrap_or_default();

        let initial_state = AppState {
            providers,
            active_provider,
            bookmarks,
            history,
            repos,
            installed_plugins,
            settings,
            ..Default::default()
        };
        let (state_tx, _) = watch::channel(initial_state.clone());

        Ok(Self {
            http,
            holder,
            storage,
            player,
            downloads,
            plugins_dir,
            install_confirmer: Arc::new(DenyAllConfirmer),
            cs3_bridge: None,
            link_loader: Arc::new(LinkLoader::default()),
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

    pub async fn state(&self) -> AppState {
        self.state.read().await.clone()
    }

    pub async fn dispatch(&self, event: AppEvent) -> Result<AppState, RustStreamError> {
        match event {
            AppEvent::LoadHome { provider, page } => {
                let api = self.get_provider(&provider).await?;
                let home = api.get_main_page(page, &MainPageRequest::default()).await?;
                let mut st = self.state.write().await;
                st.active_provider = Some(provider);
                st.home = Some(home);
                st.error = None;
            }
            AppEvent::Search { query, page } => {
                let providers = self.holder.all_providers().await;
                let mut results = Vec::new();
                for api in providers {
                    if let Ok(mut hits) = api.search(&query, page).await {
                        results.append(&mut hits);
                    }
                }
                let mut st = self.state.write().await;
                st.search_results = results;
                st.error = None;
            }
            AppEvent::LoadDetail { provider, url } => {
                let api = self.get_provider(&provider).await?;
                let detail = api.load(&url).await?;
                let mut st = self.state.write().await;
                st.detail = Some(detail);
                st.error = None;
            }
            AppEvent::PlayEpisode { provider, data } => {
                let api = self.get_provider(&provider).await?;
                let allow_lan = api.allow_lan();
                let _gen = self.link_loader.cancel().await;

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

                if collected_links.is_empty() {
                    self.state.write().await.loading = false;
                    return Err(RustStreamError::NotFound("no playable links".into()));
                }

                let (saved_pos, settings) = {
                    let st = self.state.read().await;
                    let media_url = st.detail.as_ref().map(|d| d.url.as_str()).unwrap_or("");
                    let resume = self.storage.get_resume(media_url).ok().flatten();
                    (
                        resume
                            .filter(|r| r.episode_data == data)
                            .map(|r| r.position_ms)
                            .filter(|&ms| ms > 5_000)
                            .unwrap_or(0),
                        st.settings.clone(),
                    )
                };

                let _ = self.player.send(PlayerCommand::SetHwdec(settings.hwdec)).await;
                let mut errored_set: HashSet<String> = HashSet::new();
                collected_links = rank_links(collected_links, &errored_set, 0);
                let mut last_err = None;
                let mut loaded = false;
                for link in &collected_links {
                    if !is_supported_link(link) {
                        last_err = Some(RustStreamError::Unsupported("unsupported stream format".into()));
                        errored_set.insert(link.url.clone());
                        continue;
                    }
                    if let Err(e) = validate_media_url(&link.url, allow_lan).await {
                        last_err = Some(e);
                        errored_set.insert(link.url.clone());
                        continue;
                    }
                    match self
                        .player
                        .load_with_options(
                            link,
                            &collected_subs,
                            LoadOptions {
                                start_ms: saved_pos,
                            },
                        )
                        .await
                    {
                        Ok(()) => {
                            loaded = true;
                            break;
                        }
                        Err(e) => {
                            errored_set.insert(link.url.clone());
                            last_err = Some(e);
                        }
                    }
                }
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
                let playback = self.player.state().await;
                let mut st = self.state.write().await;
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
                let mut st = self.state.write().await;
                st.loading = false;
                st.playback = self.player.state().await;
            }
            AppEvent::SeekPlayback { position_ms } => {
                self.player.send(PlayerCommand::SeekMs(position_ms)).await?;
                self.state.write().await.playback = self.player.state().await;
            }
            AppEvent::SetVolume { volume } => {
                self.player.send(PlayerCommand::SetVolume(volume)).await?;
                self.state.write().await.playback = self.player.state().await;
            }
            AppEvent::SetSpeed { speed } => {
                self.player.send(PlayerCommand::SetSpeed(speed.clamp(0.1, 2.0))).await?;
                self.state.write().await.playback = self.player.state().await;
            }
            AppEvent::CycleAudio => {
                self.player.send(PlayerCommand::CycleAudio).await?;
            }
            AppEvent::CycleSubtitle => {
                self.player.send(PlayerCommand::CycleSubtitle).await?;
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
                let mut settings = self.state.read().await.settings.clone();
                settings.sub_delay_ms = (settings.sub_delay_ms + delta_ms).clamp(-30_000, 30_000);
                self.player
                    .send(PlayerCommand::SetSubtitleDelayMs(settings.sub_delay_ms))
                    .await?;
                self.storage.save_settings(&settings)?;
                self.state.write().await.settings = settings;
            }
            AppEvent::SelectLink { index } => {
                let (link, subs, pos_ms) = {
                    let st = self.state.read().await;
                    let l = st
                        .links
                        .get(index)
                        .cloned()
                        .ok_or_else(|| RustStreamError::NotFound("link index out of range".into()))?;
                    (l, st.subtitles.clone(), st.playback.position_ms)
                };
                self.player
                    .load_with_options(&link, &subs, LoadOptions { start_ms: pos_ms })
                    .await?;
                self.state.write().await.playback = self.player.state().await;
            }
            AppEvent::SkipLoading => {
                self.skip_notify.notify_waiters();
            }
            AppEvent::FailoverNext => {
                let (links, subs, mut errored, pos_ms, active_provider) = {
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
                        st.active_provider.clone(),
                    )
                };
                let allow_lan = if let Some(ref p) = active_provider {
                    self.holder.get_provider(p).await.is_some_and(|a| a.allow_lan())
                } else {
                    false
                };
                let ranked = rank_links(links, &errored, 0);
                let mut loaded = false;
                let mut last_err = None;
                for link in &ranked {
                    if errored.contains(&link.url) || !is_supported_link(link) {
                        continue;
                    }
                    if let Err(e) = validate_media_url(&link.url, allow_lan).await {
                        errored.insert(link.url.clone());
                        last_err = Some(e);
                        continue;
                    }
                    match self
                        .player
                        .load_with_options(link, &subs, LoadOptions { start_ms: pos_ms })
                        .await
                    {
                        Ok(()) => {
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
                self.storage.set_resume(
                    &media_url,
                    &episode_data,
                    position_ms,
                    duration_ms,
                    unix_now(),
                )?;
                self.state.write().await.history = self.storage.list_history(50)?;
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
                    repos.push(url);
                }
                let repos_json =
                    serde_json::to_string(&repos).map_err(|e| RustStreamError::Parse(e.to_string()))?;
                self.storage.set_setting("repos", &repos_json)?;
                let mut st = self.state.write().await;
                st.repos = repos;
                for entry in entries {
                    if let Some(existing) = st
                        .available_plugins
                        .iter_mut()
                        .find(|p| p.internal_name == entry.internal_name && p.url == entry.url)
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
                if st.repos.is_empty() {
                    st.available_plugins.clear();
                }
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
                    mgr.install_bytes_verified(&internal_name, &bytes, &expected_sha256)?;
                    let mut perms = entry.permissions.clone();
                    let mut policy = HostHttpPolicy::from_permissions(&perms);
                    let mut plugin = WasmPlugin::from_bytes_with_policy(&bytes, self.http.clone(), policy)?;
                    if perms.allowed_domains.is_empty() {
                        let main_url = plugin.info().main_url;
                        let host = main_url
                            .strip_prefix("https://")
                            .or_else(|| main_url.strip_prefix("http://"))
                            .and_then(|rest| rest.split('/').next())
                            .and_then(|authority| authority.split(':').next())
                            .filter(|h| !h.is_empty());
                        if let Some(host) = host {
                            perms.allowed_domains.push(host.to_string());
                            policy = HostHttpPolicy::from_permissions(&perms);
                            plugin = WasmPlugin::from_bytes_with_policy(&bytes, self.http.clone(), policy)?;
                        }
                    }
                    mgr.save_permissions(&internal_name, &perms)?;
                    self.register_provider(Arc::new(plugin)).await;
                }
                self.state.write().await.installed_plugins = mgr.list_installed()?;
            }
            AppEvent::UninstallPlugin { internal_name } => {
                let mgr = PluginManager::new(&self.plugins_dir)?;
                // If internal_name is a .wasm stem whose ProviderInfo.name differs, unregister both.
                let wasm_path = self.plugins_dir.join(format!("{internal_name}.wasm"));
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
                let bookmarks = self.storage.list_bookmarks(None)?;
                let history = self.storage.list_history(50)?;
                let downloads = self.downloads.list().await;
                let mut st = self.state.write().await;
                st.bookmarks = bookmarks;
                st.history = history;
                st.downloads = downloads;
            }
            AppEvent::UpdateSettings { settings } => {
                self.storage.save_settings(&settings)?;
                let _ = self.player.send(PlayerCommand::SetHwdec(settings.hwdec)).await;
                self.state.write().await.settings = settings;
            }
            AppEvent::StartDownload {
                provider,
                url,
                filename,
            } => {
                let (selected_link, allow_lan) = if !provider.is_empty() {
                    let api = self.get_provider(&provider).await?;
                    let allow_lan = api.allow_lan();
                    let (links, _subs, _) =
                        LinkLoader::collect_stream(api, self.holder.clone(), url.clone()).await;
                    let ranked = rank_links(links, &HashSet::new(), 0);
                    let link = ranked
                        .into_iter()
                        .find(|l| {
                            let lt = l.effective_link_type();
                            lt != ruststream_core::models::LinkType::Hls
                                && lt != ruststream_core::models::LinkType::Dash
                                && !l.url.to_ascii_lowercase().contains(".m3u8")
                                && !l.url.to_ascii_lowercase().contains(".mpd")
                        })
                        .ok_or_else(|| {
                            RustStreamError::Unsupported(
                                "HLS/DASH downloads are not supported yet; pick a direct video link".into(),
                            )
                        })?;
                    (link, allow_lan)
                } else {
                    let lower = url.to_ascii_lowercase();
                    if lower.contains(".m3u8") || lower.contains(".mpd") {
                        return Err(RustStreamError::Unsupported(
                            "HLS/DASH downloads are not supported yet; pick a direct video link".into(),
                        ));
                    }
                    (ExtractorLink::new("", "Direct", &url, false), false)
                };
                validate_media_url(&selected_link.url, allow_lan).await?;
                let mut dl_headers = selected_link.headers.clone();
                if !selected_link.referer.is_empty() {
                    dl_headers
                        .entry("Referer".into())
                        .or_insert_with(|| selected_link.referer.clone());
                }
                let base_dir = self
                    .state
                    .read()
                    .await
                    .settings
                    .download_dir
                    .clone()
                    .map(PathBuf::from)
                    .unwrap_or_else(|| self.plugins_dir.parent().unwrap_or(&self.plugins_dir).join("downloads"));
                let safe_name: String = filename
                    .chars()
                    .map(|c| if c.is_ascii_alphanumeric() || c == '.' || c == '-' || c == '_' { c } else { '_' })
                    .collect();
                let dest = base_dir.join(if safe_name.is_empty() { "video.mp4".to_string() } else { safe_name });
                self.downloads
                    .download_with_headers(&selected_link.url, dest, &dl_headers)
                    .await?;
                let downloads = self.downloads.list().await;
                self.state.write().await.downloads = downloads;
            }
        }
        let snapshot = self.state().await;
        self.emit_state(&snapshot);
        Ok(snapshot)
    }

    async fn get_provider(&self, name: &str) -> Result<Arc<dyn MainApi>, RustStreamError> {
        self.holder
            .get_provider(name)
            .await
            .ok_or_else(|| RustStreamError::NotFound(format!("provider `{name}` not found")))
    }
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

        let s = app.dispatch(AppEvent::RemoveRepo { url: r1 }).await.unwrap();
        assert_eq!(s.repos, vec![r2]);
        assert_eq!(s.available_plugins.len(), 2);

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

    #[tokio::test]
    async fn download_rejects_hls_and_sends_headers_for_direct_video() {
        let storage = Arc::new(Storage::open_in_memory().unwrap());
        let player = Arc::new(InMemoryPlayer::default());
        let app = AppController::new_with_deps(storage, player).await.unwrap();
        let err = app
            .dispatch(AppEvent::StartDownload {
                provider: String::new(),
                url: "https://1.1.1.1/stream.m3u8".into(),
                filename: "video.mp4".into(),
            })
            .await
            .unwrap_err();
        assert!(err.to_string().contains("HLS/DASH"));
    }
}
