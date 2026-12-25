//! What the app does beyond the core event loop: filters, lists, downloads, online lookups, upkeep.
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use ruststream_core::api::{MainApi, ProviderInfo};
use ruststream_core::error::RustStreamError;
use ruststream_core::models::{
    DubStatus, ExtractorLink, LinkType, LoadResponse, SearchResponse, SiteClone, SubtitleFile, SyncIdName, TvType,
};
use ruststream_core::utils::to_ietf_lang_tag;
use ruststream_downloads::{DownloadJob, DownloadSource};
use ruststream_http::client::HttpClient;
use ruststream_player::{LoadOptions, PlayerCommand};
use ruststream_plugins::{sha256_hex, validate_media_url};
use ruststream_storage::{Bookmark, Item, ItemKind, Profile, Settings, Storage, WatchStatus, DEFAULT_PROFILE};
use ruststream_subtitles::{download_subtitle, search_subtitles, SubtitleHit, SubtitleSearchQuery, SubtitleService};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use url::Url;

use crate::link_loader::{is_supported_link, rank_links, CachedLinks, LinkLoader};
use crate::torrent::is_torrent;
use crate::trackers::Trackers;
use crate::{unix_now, AppController, AppEvent, AppState, DirectMedia};

const PROVIDER_TIME: Duration = Duration::from_secs(30);
const RELEASES: &str = "https://api.github.com/repos/Sartuck/ruststream/releases?per_page=10";

/// A part of the video that can be skipped.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SkipSegment {
    pub label: String,
    pub start_ms: u64,
    /// `None` = to the end of the video.
    pub end_ms: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Extras {
    pub trailer: Option<String>,
    /// Episode number and Unix time.
    pub next_airing: Option<(u32, i64)>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Update {
    pub version: String,
    pub url: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct Subscription {
    #[serde(flatten)]
    card: SearchResponse,
    known_episodes: usize,
}

fn to_json<T: Serialize>(value: &T) -> Result<String, RustStreamError> {
    serde_json::to_string(value).map_err(|e| RustStreamError::Parse(e.to_string()))
}

fn parse(raw: &str) -> Result<Value, RustStreamError> {
    serde_json::from_str(raw).map_err(|e| RustStreamError::Parse(e.to_string()))
}

fn card(d: &LoadResponse) -> SearchResponse {
    SearchResponse {
        name: d.name.clone(),
        url: d.url.clone(),
        api_name: d.api_name.clone(),
        tv_type: d.tv_type,
        poster_url: d.poster_url.clone(),
        year: d.year,
        ..Default::default()
    }
}

fn cards(storage: &Storage, kind: ItemKind) -> Result<Vec<SearchResponse>, RustStreamError> {
    Ok(storage.list_items(kind)?.iter().filter_map(|i| serde_json::from_str(&i.json).ok()).collect())
}

/// Put everything that belongs to the active profile into `st`.
pub(crate) fn load_profile_data(storage: &Storage, st: &mut AppState) -> Result<(), RustStreamError> {
    st.bookmarks = storage.list_bookmarks(None)?;
    st.history = storage.list_history(50)?;
    st.favorites = cards(storage, ItemKind::Favorite)?;
    st.subscriptions = cards(storage, ItemKind::Subscription)?;
    st.titles = cards(storage, ItemKind::Title)?.into_iter().map(|c| (c.url.clone(), c)).collect();
    st.search_history = storage.list_items(ItemKind::Search)?.into_iter().map(|i| i.key).take(20).collect();
    st.episode_progress = match &st.detail {
        Some(d) => storage.list_episode_progress(&d.url)?,
        None => Vec::new(),
    };
    Ok(())
}

/// mpv properties for the subtitle style and the buffer.
pub(crate) fn player_properties(s: &Settings) -> Vec<(&'static str, String)> {
    let yes_no = |b: bool| if b { "yes" } else { "no" }.to_string();
    let style = &s.sub_style;
    let alpha = u32::from(style.background_opacity.min(100)) * 255 / 100;
    vec![
        ("slang", s.prefer_sub_lang.clone()),
        ("alang", s.prefer_audio_lang.clone()),
        ("sub-font", style.font.clone()),
        ("sub-color", style.color.clone()),
        ("sub-border-color", style.outline_color.clone()),
        ("sub-border-size", style.outline.to_string()),
        ("sub-shadow-offset", style.shadow.to_string()),
        ("sub-border-style", if alpha > 0 { "background-box" } else { "outline-and-shadow" }.into()),
        ("sub-back-color", format!("#{alpha:02X}000000")),
        ("sub-bold", yes_no(style.bold)),
        ("sub-italic", yes_no(style.italic)),
        ("sub-margin-y", style.elevation.to_string()),
        ("sub-filter-sdh", yes_no(style.remove_captions)),
        ("demuxer-max-bytes", format!("{}MiB", s.cache_mb)),
        ("cache-secs", s.cache_secs.to_string()),
        ("cache-on-disk", yes_no(s.disk_cache)),
    ]
}

pub fn provider_visible(p: &ProviderInfo, s: &Settings) -> bool {
    let adult_only = !p.supported_types.is_empty() && p.supported_types.iter().all(|t| *t == TvType::Nsfw);
    (s.nsfw_enabled || !adult_only)
        && (s.provider_langs.is_empty() || p.lang.is_empty() || s.provider_langs.contains(&p.lang))
        && (s.media_types.is_empty()
            || p.supported_types.is_empty()
            || p.supported_types.iter().any(|t| s.media_types.contains(&format!("{t:?}"))))
}

pub(crate) fn result_visible(r: &SearchResponse, s: &Settings) -> bool {
    let dubs = |d| r.episodes.contains_key(&d);
    let wanted_dub = r.episodes.is_empty()
        || (s.show_sub && dubs(DubStatus::Subbed))
        || (s.show_dub && dubs(DubStatus::Dubbed));
    (s.nsfw_enabled || r.tv_type != TvType::Nsfw)
        && (s.media_types.is_empty() || s.media_types.contains(&format!("{:?}", r.tv_type)))
        && !r.quality.as_ref().is_some_and(|q| s.hidden_qualities.iter().any(|h| h.eq_ignore_ascii_case(q)))
        && wanted_dub
}

pub(crate) fn safe_file_name(name: &str) -> String {
    let clean: String = name
        .chars()
        .map(|c| if c.is_control() || "<>:\"/\\|?*".contains(c) { '_' } else { c })
        .take(150)
        .collect();
    // Windows drops trailing dots and spaces, and `..` would leave the folder.
    let clean = clean.trim().trim_end_matches(['.', ' ']);
    if clean.is_empty() { "video".into() } else { clean.into() }
}

/// A link for an address the user typed, whose kind only shows in its path.
pub fn direct_link(url: &str) -> ExtractorLink {
    let path = url.split(['?', '#']).next().unwrap_or_default().to_ascii_lowercase();
    let mut link = ExtractorLink::new("", "Direct", url.trim(), path.contains(".m3u8"));
    if path.contains(".mpd") {
        (link.is_dash, link.link_type) = (true, Some(LinkType::Dash));
    }
    link
}

impl AppController {
    pub fn http(&self) -> &HttpClient {
        &self.http
    }

    pub fn trackers(&self) -> Trackers {
        Trackers::new(self.http.clone(), Arc::clone(&self.storage))
    }

    async fn open_detail(&self) -> Result<LoadResponse, RustStreamError> {
        let detail = self.state.read().await.detail.clone();
        detail.ok_or_else(|| RustStreamError::NotFound("no title is open".into()))
    }

    async fn publish(&self, change: impl FnOnce(&mut AppState)) -> AppState {
        let mut st = self.state.write().await;
        change(&mut st);
        self.emit_state(&st);
        st.clone()
    }

    pub(crate) async fn change_settings(&self, change: impl FnOnce(&mut Settings)) -> Result<AppState, RustStreamError> {
        let mut settings = self.state.read().await.settings.clone();
        change(&mut settings);
        self.dispatch(AppEvent::UpdateSettings { settings }).await
    }

    pub(crate) async fn apply_settings(&self, s: &Settings) {
        // Each HLS download fetches three parts at once; more makes some hosts refuse.
        self.downloads.set_limits(usize::from(s.parallel_downloads), 3).await;
        let _ = self.player.send(PlayerCommand::SetHwdec(s.hwdec)).await;
        let _ = self.player.send(PlayerCommand::SetProperties(player_properties(s))).await;
    }

    // --- search ---

    /// Ask every visible provider at the same time; slow ones are left out after a while.
    pub(crate) async fn search_all(&self, query: &str, page: u32) -> Vec<SearchResponse> {
        let settings = self.state.read().await.settings.clone();
        let mut tasks = tokio::task::JoinSet::new();
        for (order, api) in self.holder.all_providers().await.into_iter().enumerate() {
            let info = api.info();
            if !provider_visible(&info, &settings) {
                continue;
            }
            let query = query.to_string();
            tasks.spawn(async move {
                let hits = tokio::time::timeout(PROVIDER_TIME, api.search(&query, page)).await;
                let mut hits = match hits {
                    Ok(Ok(hits)) => hits,
                    Ok(Err(e)) => {
                        eprintln!("search on {}: {e}", info.name);
                        Vec::new()
                    }
                    Err(_) => Vec::new(),
                };
                crate::fill_api_name(&mut hits, &info.name);
                (order, hits)
            });
        }
        let mut found = Vec::new();
        while let Some(done) = tasks.join_next().await {
            found.extend(done);
        }
        found.sort_by_key(|(order, _)| *order);
        found.into_iter().flat_map(|(_, hits)| hits).filter(|r| result_visible(r, &settings)).collect()
    }

    pub(crate) fn remember_search(&self, query: &str) -> Result<(), RustStreamError> {
        let item = Item { key: query.trim().into(), json: String::new(), updated_at: unix_now() };
        self.storage.put_item(ItemKind::Search, &item)
    }

    /// `None` clears the whole history.
    pub async fn forget_search(&self, query: Option<&str>) -> Result<AppState, RustStreamError> {
        match query {
            Some(q) => self.storage.remove_item(ItemKind::Search, q)?,
            None => self.storage.clear_items(ItemKind::Search)?,
        }
        self.reload().await
    }

    pub async fn suggestions(&self, query: &str) -> Result<Vec<String>, RustStreamError> {
        let encoded: String = url::form_urlencoded::byte_serialize(query.trim().to_lowercase().as_bytes()).collect();
        let url = format!("https://v3.sg.media-imdb.com/suggestion/x/{}.json", encoded.replace('+', "%20"));
        let v = parse(&self.http.get_text(&url, None).await?)?;
        let mut out: Vec<String> = Vec::new();
        for hit in v["d"].as_array().into_iter().flatten() {
            // Entries without a type are people or links.
            if let (Some(name), true) = (hit["l"].as_str(), hit.get("qid").is_some()) {
                if !out.iter().any(|o| o == name) {
                    out.push(name.into());
                }
            }
        }
        Ok(out)
    }

    // --- lists ---

    pub async fn reload(&self) -> Result<AppState, RustStreamError> {
        let mut fresh = self.state().await;
        load_profile_data(&self.storage, &mut fresh)?;
        fresh.downloads = self.downloads.list().await;
        Ok(self
            .publish(|st| {
                st.bookmarks = fresh.bookmarks;
                st.history = fresh.history;
                st.favorites = fresh.favorites;
                st.subscriptions = fresh.subscriptions;
                st.titles = fresh.titles;
                st.search_history = fresh.search_history;
                st.episode_progress = fresh.episode_progress;
                st.downloads = fresh.downloads;
            })
            .await)
    }

    pub async fn toggle_favorite(&self) -> Result<bool, RustStreamError> {
        let detail = self.open_detail().await?;
        self.toggle(ItemKind::Favorite, &detail.url, to_json(&card(&detail))?).await
    }

    pub async fn toggle_subscription(&self) -> Result<bool, RustStreamError> {
        let detail = self.open_detail().await?;
        let sub = Subscription { card: card(&detail), known_episodes: detail.episodes.len() };
        self.toggle(ItemKind::Subscription, &detail.url, to_json(&sub)?).await
    }

    async fn toggle(&self, kind: ItemKind, url: &str, json: String) -> Result<bool, RustStreamError> {
        let exists = self.storage.list_items(kind)?.iter().any(|i| i.key == url);
        if exists {
            self.storage.remove_item(kind, url)?;
        } else {
            self.storage.put_item(kind, &Item { key: url.into(), json, updated_at: unix_now() })?;
        }
        self.reload().await?;
        Ok(!exists)
    }

    /// Look for new episodes. Returns each title that has some, and how many.
    pub async fn check_subscriptions(&self) -> Result<Vec<(String, usize)>, RustStreamError> {
        let mut news = Vec::new();
        for item in self.storage.list_items(ItemKind::Subscription)? {
            let Ok(mut sub) = serde_json::from_str::<Subscription>(&item.json) else { continue };
            let Some(api) = self.holder.get_provider(&sub.card.api_name).await else { continue };
            let Ok(Ok(detail)) = tokio::time::timeout(PROVIDER_TIME, api.load(&sub.card.url)).await else { continue };
            let count = detail.episodes.len();
            if count > sub.known_episodes {
                news.push((sub.card.name.clone(), count - sub.known_episodes));
                sub.known_episodes = count;
                self.storage.put_item(
                    ItemKind::Subscription,
                    &Item { json: to_json(&sub)?, updated_at: unix_now(), ..item },
                )?;
            }
        }
        if !news.is_empty() {
            self.reload().await?;
        }
        Ok(news)
    }

    /// `None` takes the title off the list.
    pub async fn set_watch_status(&self, status: Option<WatchStatus>) -> Result<AppState, RustStreamError> {
        let d = self.open_detail().await?;
        match status {
            None => self.storage.remove_bookmark(&d.url)?,
            Some(watch_status) => self.storage.upsert_bookmark(&Bookmark {
                url: d.url,
                api_name: d.api_name,
                name: d.name,
                tv_type: d.tv_type,
                poster_url: d.poster_url,
                watch_status,
                updated_at: unix_now(),
            })?,
        }
        self.reload().await
    }

    pub async fn mark_watched(&self, episodes: &[String], watched: bool) -> Result<AppState, RustStreamError> {
        let detail = self.open_detail().await?;
        for data in episodes {
            if watched {
                let length = self.storage.get_resume(&detail.url, data)?.map_or(0, |r| r.duration_ms).max(1000);
                self.storage.set_resume(&detail.url, data, length, length, unix_now())?;
            } else {
                self.storage.remove_resume(&detail.url, Some(data))?;
            }
        }
        self.remember_title(&detail)?;
        self.reload().await
    }

    pub(crate) fn remember_title(&self, detail: &LoadResponse) -> Result<(), RustStreamError> {
        let item = Item { key: detail.url.clone(), json: to_json(&card(detail))?, updated_at: unix_now() };
        self.storage.put_item(ItemKind::Title, &item)
    }

    pub async fn remove_history(&self, media_url: &str) -> Result<AppState, RustStreamError> {
        self.storage.remove_resume(media_url, None)?;
        self.storage.remove_item(ItemKind::Title, media_url)?;
        self.reload().await
    }

    // --- links and playback ---

    /// Every playable source of an episode, best first.
    pub async fn find_links(&self, provider: &str, data: &str) -> Result<CachedLinks, RustStreamError> {
        let api = self.get_provider(provider).await?;
        let mut found = match self.link_loader.cache.get(provider, data).await.filter(|c| c.complete) {
            Some(cached) => cached,
            None => {
                let (links, subtitles, complete) =
                    LinkLoader::collect_stream(api, self.holder.clone(), data.to_string()).await;
                if complete && !links.is_empty() {
                    let (l, s) = (links.clone(), subtitles.clone());
                    self.link_loader.cache.insert(provider, data, l, s, true).await;
                }
                CachedLinks { links, subtitles, complete, created_at: std::time::Instant::now() }
            }
        };
        let settings = self.state.read().await.settings.clone();
        found.links = rank_links(found.links, &HashSet::new(), settings.preferred_quality, &settings.source_priority);
        if found.links.is_empty() {
            return Err(RustStreamError::NotFound("no playable links".into()));
        }
        Ok(found)
    }

    /// Play this source first the next time an episode loads.
    pub async fn choose_link(&self, url: String) {
        *self.chosen_link.lock().await = Some(url);
    }

    /// Start the copies of one provider, or of all of them, again.
    pub(crate) async fn reload_clones(&self, of: Option<&str>) -> Result<(), RustStreamError> {
        let mut clones = self.state.read().await.settings.site_clones.clone();
        clones.retain(|c| of.is_none_or(|name| c.provider == name));
        for provider in self.plugin_manager()?.load_clones(&self.holder, &clones)? {
            self.register_provider(provider).await;
        }
        Ok(())
    }

    /// Copy a provider to another address, for a mirror or a site that moved.
    pub async fn add_site_clone(&self, clone: SiteClone) -> Result<AppState, RustStreamError> {
        let clone = SiteClone { name: clone.name.trim().into(), url: clone.url.trim().into(), ..clone };
        if clone.name.is_empty() || self.holder.get_provider(&clone.name).await.is_some() {
            return Err(RustStreamError::Unsupported("choose a name that no provider has".into()));
        }
        if !clone.url.starts_with("https://") {
            return Err(RustStreamError::Unsupported("the address must start with https://".into()));
        }
        let made = self.plugin_manager()?.load_clones(&self.holder, std::slice::from_ref(&clone))?;
        let Some(provider) = made.into_iter().next() else {
            return Err(RustStreamError::Unsupported("this provider cannot be copied to that address".into()));
        };
        self.register_provider(provider).await;
        self.change_settings(|s| s.site_clones.push(clone)).await
    }

    pub async fn remove_site_clone(&self, name: &str) -> Result<AppState, RustStreamError> {
        if !self.state.read().await.settings.site_clones.iter().any(|c| c.name == name) {
            return Err(RustStreamError::NotFound(name.into()));
        }
        self.holder.unregister_provider(name).await;
        self.publish(|st| {
            st.providers.retain(|p| p.name != name);
            if st.active_provider.as_deref() == Some(name) {
                st.active_provider = st.providers.first().map(|p| p.name.clone());
                st.home = None;
            }
        })
        .await;
        self.change_settings(|s| s.site_clones.retain(|c| c.name != name)).await
    }

    /// Whether a link may be opened: a provider must not reach into the user's own network.
    pub async fn check_link(&self, provider: &str, link: &ExtractorLink) -> Result<(), RustStreamError> {
        // A magnet link has no host to check.
        if link.url.trim().to_ascii_lowercase().starts_with("magnet:") {
            return Ok(());
        }
        let allow_lan = self.holder.get_provider(provider).await.is_some_and(|p| p.allow_lan());
        validate_media_url(&link.url, allow_lan).await.map(|_| ())
    }

    /// Play something the user chose themself: a file, an address they typed, or a download.
    pub async fn play_direct(
        &self,
        mut link: ExtractorLink,
        subtitles: Vec<SubtitleFile>,
        media: DirectMedia,
    ) -> Result<AppState, RustStreamError> {
        let address = link.url.trim();
        let web = Url::parse(address).is_ok_and(|u| matches!(u.scheme(), "http" | "https" | "magnet"));
        if !web && !Path::new(address).is_file() {
            return Err(RustStreamError::Unsupported("enter an http(s) address or choose a video file".into()));
        }
        if is_torrent(address) {
            if !self.state.read().await.settings.torrents_enabled {
                return Err(RustStreamError::Unsupported("torrents are turned off in Settings".into()));
            }
            link.url = self.torrents.stream(address).await?;
        }
        self.link_loader.cancel().await;
        let settings = self.state.read().await.settings.clone();
        self.apply_settings(&settings).await;
        let start_ms = self
            .storage
            .get_resume(&media.media_url, &media.episode_data)?
            .filter(|r| r.position_ms > 5_000 && r.position_ms < r.duration_ms / 100 * 95)
            .map_or(0, |r| r.position_ms);
        self.player.load_with_options(&link, &subtitles, LoadOptions { start_ms }).await?;
        self.apply_playback_settings(&settings).await;
        let playback = self.player.state().await;
        Ok(self
            .publish(|st| {
                st.direct = Some(media);
                st.links = vec![link];
                st.subtitles = subtitles;
                st.errored_links.clear();
                st.sub_delay_ms = 0;
                st.loading = false;
                st.playback = playback;
                st.error = None;
            })
            .await)
    }

    pub async fn play_download(&self, id: u64) -> Result<(DownloadJob, AppState), RustStreamError> {
        let job = self
            .downloads
            .get(id)
            .await
            .ok_or_else(|| RustStreamError::NotFound("this download is gone".into()))?;
        let mut link = ExtractorLink::new("Download", "Download", job.dest_path.to_string_lossy(), false);
        link.audio_tracks = job
            .audio_path
            .iter()
            .map(|p| ruststream_core::models::AudioFile {
                url: p.to_string_lossy().into_owned(),
                ..Default::default()
            })
            .collect();
        let media = DirectMedia {
            title: job.source.title.clone(),
            media_url: job.source.media_url.clone(),
            episode_data: job.source.episode_data.clone(),
        };
        let subs = job
            .subtitle_files()
            .into_iter()
            .map(|(lang, path)| SubtitleFile { lang, url: path.to_string_lossy().into_owned(), ..Default::default() })
            .collect();
        let state = self.play_direct(link, subs, media).await?;
        Ok((job, state))
    }

    pub async fn add_track(&self, audio: bool, url: String, title: String, lang: String) -> Result<AppState, RustStreamError> {
        self.player.send(PlayerCommand::AddTrack { audio, url, title, lang }).await?;
        self.dispatch(AppEvent::SyncPlayback).await
    }

    // --- downloads ---

    pub async fn download_dir(&self) -> PathBuf {
        let dir = self.state.read().await.settings.download_dir.clone();
        dir.map(PathBuf::from)
            .unwrap_or_else(|| self.plugins_dir.parent().unwrap_or(&self.plugins_dir).join("downloads"))
    }

    /// Download an episode: `link` when the user picked a source, else the best one that can be saved.
    pub async fn download_episode(
        &self,
        source: DownloadSource,
        link: Option<ExtractorLink>,
    ) -> Result<u64, RustStreamError> {
        let torrents_on = self.state.read().await.settings.torrents_enabled;
        let found = self.find_links(&source.provider, &source.episode_data).await?;
        let link = link
            .or_else(|| {
                let torrent = found.links.iter().find(|l| torrents_on && is_torrent(&l.url)).cloned();
                found.links.into_iter().find(is_supported_link).or(torrent)
            })
            .ok_or_else(|| RustStreamError::Unsupported("no source of this video can be downloaded".into()))?;
        self.check_link(&source.provider, &link).await?;
        let wanted = to_ietf_lang_tag(&self.state.read().await.settings.prefer_sub_lang);
        let subtitles = found
            .subtitles
            .iter()
            .filter(|s| to_ietf_lang_tag(s.lang.split(" (").next().unwrap_or_default()) == wanted)
            .take(2)
            .map(|s| (s.lang.clone(), s.url.clone()))
            .collect();
        let name = format!("{}.mp4", safe_file_name(&source.title));
        self.enqueue(link, &name, subtitles, source).await
    }

    pub(crate) async fn enqueue(
        &self,
        link: ExtractorLink,
        filename: &str,
        subtitles: Vec<(String, String)>,
        source: DownloadSource,
    ) -> Result<u64, RustStreamError> {
        let kind = link.effective_link_type();
        if is_torrent(&link.url) {
            if !self.state.read().await.settings.torrents_enabled {
                return Err(RustStreamError::Unsupported("torrents are turned off in Settings".into()));
            }
        } else if kind == LinkType::Dash || !is_supported_link(&link) {
            return Err(RustStreamError::Unsupported("this kind of stream cannot be downloaded".into()));
        }
        let mut headers = link.headers.clone();
        if !link.referer.is_empty() {
            headers.entry("Referer".into()).or_insert_with(|| link.referer.clone());
        }
        let job = DownloadJob {
            hls: kind == LinkType::Hls && !is_torrent(&link.url),
            dest_path: self.download_dir().await.join(safe_file_name(filename)),
            url: link.url,
            headers,
            subtitles,
            source,
            ..Default::default()
        };
        let id = self.downloads.enqueue(job).await?;
        self.sync_downloads().await;
        Ok(id)
    }

    pub async fn sync_downloads(&self) -> AppState {
        let list = self.downloads.list().await;
        self.publish(|st| st.downloads = list).await
    }

    pub async fn pause_download(&self, id: u64) -> AppState {
        self.downloads.pause(id).await;
        self.sync_downloads().await
    }

    pub async fn resume_download(&self, id: u64) -> AppState {
        self.downloads.resume(id).await;
        self.sync_downloads().await
    }

    pub async fn remove_download(&self, id: u64) -> Result<AppState, RustStreamError> {
        let res = self.downloads.remove(id).await;
        let st = self.sync_downloads().await;
        res.map(|()| st)
    }

    // --- subtitles ---

    pub fn subtitle_key(&self, service: SubtitleService) -> Option<String> {
        self.storage.get_credential(service.label()).ok().flatten().filter(|k| !k.is_empty())
    }

    pub fn set_subtitle_key(&self, service: SubtitleService, key: &str) -> Result<(), RustStreamError> {
        self.storage.set_credential(service.label(), key.trim())
    }

    /// Search every service that has a key or needs none. Fails only when all of them do.
    pub async fn search_subtitles(&self, query: &SubtitleSearchQuery) -> Result<Vec<SubtitleHit>, RustStreamError> {
        let mut hits = Vec::new();
        let mut error = None;
        for service in SubtitleService::ALL {
            let key = self.subtitle_key(service).unwrap_or_default();
            if key.is_empty() && service.needs_key() {
                continue;
            }
            match search_subtitles(&self.http, service, &key, query).await {
                Ok(found) => hits.extend(found),
                Err(e) => error = Some(e),
            }
        }
        match error {
            Some(e) if hits.is_empty() => Err(e),
            _ => Ok(hits),
        }
    }

    pub async fn use_subtitle(&self, hit: &SubtitleHit, episode: Option<u32>) -> Result<AppState, RustStreamError> {
        let key = self.subtitle_key(hit.service).unwrap_or_default();
        let (ext, bytes) = download_subtitle(&self.http, hit, &key, episode).await?;
        let dir = std::env::temp_dir().join("ruststream_subtitles");
        let path = dir.join(format!("{}.{ext}", &sha256_hex(&bytes)[..16]));
        let io = |e: std::io::Error| RustStreamError::ErrorLoading(format!("could not save the subtitle: {e}"));
        std::fs::create_dir_all(&dir).map_err(io)?;
        std::fs::write(&path, bytes).map_err(io)?;
        self.add_track(false, path.to_string_lossy().into_owned(), hit.release.clone(), hit.lang.clone()).await
    }

    // --- online lookups for the open title ---

    /// Openings, endings and recaps of an episode, from AniSkip (anime) or TheIntroDB (by TMDB id).
    pub async fn find_skip_segments(&self, episode_data: &str, duration_ms: u64) -> Result<Vec<SkipSegment>, RustStreamError> {
        let detail = self.open_detail().await?;
        let Some(ep) = detail.episodes.iter().find(|e| e.data == episode_data) else { return Ok(Vec::new()) };
        let Some(number) = ep.episode else { return Ok(Vec::new()) };
        if let Some(tmdb) = detail.sync_ids.get(&SyncIdName::Tmdb).filter(|id| id.chars().all(|c| c.is_ascii_digit())) {
            let season = ep.season.unwrap_or(1);
            let url = format!("https://api.theintrodb.org/v2/media?tmdb_id={tmdb}&season={season}&episode={number}");
            let found = parse_introdb(&parse(&self.http.get_text(&url, None).await?)?);
            if !found.is_empty() {
                return Ok(found);
            }
        }
        let Some(mal) = self.trackers().mal_id(&detail.sync_ids).await? else { return Ok(Vec::new()) };
        if !mal.chars().all(|c| c.is_ascii_digit()) {
            return Ok(Vec::new());
        }
        let url = format!(
            "https://api.aniskip.com/v2/skip-times/{mal}/{number}?types[]=op&types[]=ed&types[]=mixed-op&types[]=mixed-ed&types[]=recap&episodeLength={}",
            duration_ms / 1000
        );
        Ok(parse_aniskip(&parse(&self.http.get_text(&url, None).await?)?))
    }

    /// Trailer and next episode, from AniList. Only for titles with an AniList or MyAnimeList id.
    pub async fn find_extras(&self) -> Result<Extras, RustStreamError> {
        let detail = self.open_detail().await?;
        let (field, id) = match (detail.sync_ids.get(&SyncIdName::AniList), detail.sync_ids.get(&SyncIdName::MyAnimeList)) {
            (Some(id), _) => ("id", id),
            (None, Some(id)) => ("idMal", id),
            _ => return Ok(Extras::default()),
        };
        let id: u64 = id.parse().map_err(|_| RustStreamError::Parse("bad AniList id".into()))?;
        let body = serde_json::json!({
            "query": format!("query($id:Int){{Media({field}:$id,type:ANIME){{trailer{{id site}} nextAiringEpisode{{airingAt episode}}}}}}"),
            "variables": { "id": id },
        });
        Ok(parse_extras(&parse(&self.http.post_json("https://graphql.anilist.co", &body, None).await?)?))
    }

    /// Numbers of the filler episodes, from MyAnimeList through Jikan.
    pub async fn find_fillers(&self) -> Result<HashSet<u32>, RustStreamError> {
        let detail = self.open_detail().await?;
        let mut fillers = HashSet::new();
        let Some(mal) = self.trackers().mal_id(&detail.sync_ids).await? else { return Ok(fillers) };
        let mal: u64 = mal.parse().map_err(|_| RustStreamError::Parse("bad MyAnimeList id".into()))?;
        for page in 1..=20 {
            let url = format!("https://api.jikan.moe/v4/anime/{mal}/episodes?page={page}");
            let v = parse(&self.http.get_text(&url, None).await?)?;
            for e in v["data"].as_array().into_iter().flatten().filter(|e| e["filler"] == true) {
                fillers.extend(e["mal_id"].as_u64().map(|n| n as u32));
            }
            if v["pagination"]["has_next_page"] != true {
                break;
            }
            tokio::time::sleep(Duration::from_millis(400)).await; // Jikan allows three requests a second
        }
        Ok(fillers)
    }

    /// After an episode is finished, tell the trackers in the background.
    pub(crate) async fn report_watched(&self, media_url: &str, episode_data: &str) {
        let st = self.state.read().await;
        let Some(d) = st.detail.as_ref().filter(|d| d.url == media_url && st.settings.track_progress) else { return };
        let number = d.episodes.iter().find(|e| e.data == episode_data).and_then(|e| e.episode).unwrap_or(1);
        let total = matches!(d.status, Some(ruststream_core::models::ShowStatus::Completed))
            .then(|| d.episodes.iter().filter_map(|e| e.episode).max())
            .flatten();
        let (trackers, ids, url) = (self.trackers(), d.sync_ids.clone(), media_url.to_string());
        tokio::spawn(async move { trackers.watched(&url, &ids, number, total).await });
    }

    // --- profiles ---

    pub async fn switch_profile(&self, name: &str, pin: &str) -> Result<AppState, RustStreamError> {
        let profiles = self.state.read().await.settings.profiles.clone();
        let profile = find_profile(&profiles, name)?;
        if !profile.pin_hash.is_empty() && profile.pin_hash != sha256_hex(pin.as_bytes()) {
            return Err(RustStreamError::Unsupported("wrong PIN".into()));
        }
        self.storage.set_profile(name);
        self.change_settings(|s| s.active_profile = name.into()).await?;
        self.reload().await
    }

    pub async fn add_profile(&self, name: &str) -> Result<AppState, RustStreamError> {
        let name = self.new_profile_name(name).await?;
        self.change_settings(|s| s.profiles.push(Profile { name, ..Default::default() })).await
    }

    async fn new_profile_name(&self, name: &str) -> Result<String, RustStreamError> {
        let name = name.trim();
        if name.is_empty() || name.chars().count() > 30 {
            return Err(RustStreamError::Parse("a profile name has 1 to 30 characters".into()));
        }
        if self.state.read().await.settings.profiles.iter().any(|p| p.name.eq_ignore_ascii_case(name)) {
            return Err(RustStreamError::Parse("there is already a profile with this name".into()));
        }
        Ok(name.into())
    }

    /// Renames, deletes and PIN changes only touch the active profile, whose PIN was already entered.
    pub async fn rename_profile(&self, to: &str) -> Result<AppState, RustStreamError> {
        let from = self.state.read().await.settings.active_profile.clone();
        if from == DEFAULT_PROFILE {
            return Err(RustStreamError::Unsupported("the default profile keeps its name".into()));
        }
        let to = self.new_profile_name(to).await?;
        self.storage.rename_profile(&from, &to)?;
        self.storage.set_profile(&to);
        self.change_settings(|s| {
            s.profiles.iter_mut().filter(|p| p.name == from).for_each(|p| p.name = to.clone());
            s.active_profile = to.clone();
        })
        .await
    }

    pub async fn delete_profile(&self) -> Result<AppState, RustStreamError> {
        let name = self.state.read().await.settings.active_profile.clone();
        if name == DEFAULT_PROFILE {
            return Err(RustStreamError::Unsupported("the default profile cannot be deleted".into()));
        }
        self.storage.set_profile(DEFAULT_PROFILE);
        self.change_settings(|s| {
            s.profiles.retain(|p| p.name != name);
            s.active_profile = DEFAULT_PROFILE.into();
        })
        .await?;
        self.storage.delete_profile(&name)?;
        self.reload().await
    }

    /// An empty PIN removes it.
    pub async fn set_pin(&self, pin: &str) -> Result<AppState, RustStreamError> {
        if !pin.is_empty() && (pin.len() < 4 || !pin.chars().all(|c| c.is_ascii_digit())) {
            return Err(RustStreamError::Parse("a PIN has at least 4 digits".into()));
        }
        let hash = if pin.is_empty() { String::new() } else { sha256_hex(pin.as_bytes()) };
        self.change_settings(|s| {
            let active = s.active_profile.clone();
            s.profiles.iter_mut().filter(|p| p.name == active).for_each(|p| p.pin_hash = hash.clone());
        })
        .await
    }

    // --- upkeep ---

    /// Write a backup when the last one is older than the user's interval.
    pub async fn backup_if_due(&self) -> Result<Option<PathBuf>, RustStreamError> {
        let s = self.state.read().await.settings.clone();
        let last: i64 = self.storage.get_setting("last_backup")?.and_then(|v| v.parse().ok()).unwrap_or(0);
        let now = unix_now();
        if s.backup_every_hours == 0 || now - last < i64::from(s.backup_every_hours) * 3600 {
            return Ok(None);
        }
        let dir = s
            .backup_dir
            .map(PathBuf::from)
            .unwrap_or_else(|| self.plugins_dir.parent().unwrap_or(&self.plugins_dir).join("backups"));
        let io = |e: std::io::Error| RustStreamError::ErrorLoading(format!("automatic backup: {e}"));
        std::fs::create_dir_all(&dir).map_err(io)?;
        let path = dir.join(format!("ruststream-backup-{now}.json"));
        std::fs::write(&path, self.storage.export_backup()?).map_err(io)?;
        self.storage.set_setting("last_backup", &now.to_string())?;
        Ok(Some(path))
    }

    /// A newer release of the app, if there is one.
    pub async fn check_update(&self) -> Result<Option<Update>, RustStreamError> {
        let pre = self.state.read().await.settings.prerelease_updates;
        let v = parse(&self.http.get_text(RELEASES, None).await?)?;
        Ok(newest_release(&v, env!("CARGO_PKG_VERSION"), pre))
    }

    /// Try each step on every provider: a search, a title and its links.
    pub async fn test_providers(&self) -> Vec<(String, Result<String, String>)> {
        let mut tasks = tokio::task::JoinSet::new();
        for api in self.holder.all_providers().await {
            tasks.spawn(async move { (api.info().name, test_provider(api).await) });
        }
        let mut out = Vec::new();
        while let Some(done) = tasks.join_next().await {
            out.extend(done);
        }
        out.sort_by(|a: &(String, _), b| a.0.cmp(&b.0));
        out
    }
}

async fn test_provider(api: Arc<dyn MainApi>) -> Result<String, String> {
    async fn step<T>(
        name: &str,
        work: impl std::future::Future<Output = Result<T, RustStreamError>>,
    ) -> Result<T, String> {
        match tokio::time::timeout(PROVIDER_TIME, work).await {
            Ok(res) => res.map_err(|e| format!("{name}: {e}")),
            Err(_) => Err(format!("{name}: no answer in time")),
        }
    }
    let hits = step("search", api.search("the", 1)).await?;
    let hit = hits.first().ok_or("search: nothing found for \"the\"")?;
    let detail = step("title", api.load(&hit.url)).await?;
    let data = detail
        .episodes
        .first()
        .map(|e| e.data.clone())
        .or(detail.stream_url)
        .ok_or("title: it has nothing to play")?;
    let links = step("links", api.load_links(&data)).await?;
    if links.is_empty() {
        return Err("links: none found".into());
    }
    Ok(format!("{} results, {} links", hits.len(), links.len()))
}

fn find_profile<'a>(profiles: &'a [Profile], name: &str) -> Result<&'a Profile, RustStreamError> {
    profiles.iter().find(|p| p.name == name).ok_or_else(|| RustStreamError::NotFound("no such profile".into()))
}

fn parse_aniskip(v: &Value) -> Vec<SkipSegment> {
    v["results"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|r| {
            let at = |key: &str| r["interval"][key].as_f64().filter(|s| *s >= 0.0).map(|s| (s * 1000.0) as u64);
            let label = match r["skipType"].as_str()? {
                "op" | "mixed-op" => "Opening",
                "ed" | "mixed-ed" => "Ending",
                "recap" => "Recap",
                _ => return None,
            };
            let (start_ms, end_ms) = (at("startTime")?, at("endTime")?);
            (end_ms > start_ms).then(|| SkipSegment { label: label.into(), start_ms, end_ms: Some(end_ms) })
        })
        .collect()
}

fn parse_introdb(v: &Value) -> Vec<SkipSegment> {
    [("intro", "Opening"), ("recap", "Recap"), ("credits", "Ending")]
        .into_iter()
        .flat_map(|(key, label)| v[key].as_array().into_iter().flatten().map(move |s| (label, s)))
        .filter_map(|(label, s)| {
            // An opening may start at the very beginning, which the service sends as null.
            let start_ms = s["start_ms"].as_u64().unwrap_or(0);
            let end_ms = s["end_ms"].as_u64();
            let valid = end_ms.map_or(label == "Ending" && start_ms > 0, |e| e > start_ms);
            valid.then(|| SkipSegment { label: label.into(), start_ms, end_ms })
        })
        .collect()
}

fn parse_extras(v: &Value) -> Extras {
    let media = &v["data"]["Media"];
    let id = media["trailer"]["id"].as_str().filter(|id| id.chars().all(|c| c.is_ascii_alphanumeric() || "-_".contains(c)));
    let trailer = match (media["trailer"]["site"].as_str(), id) {
        (Some("youtube"), Some(id)) => Some(format!("https://www.youtube.com/watch?v={id}")),
        (Some("dailymotion"), Some(id)) => Some(format!("https://www.dailymotion.com/video/{id}")),
        _ => None,
    };
    let next = &media["nextAiringEpisode"];
    let next_airing = next["episode"].as_u64().zip(next["airingAt"].as_i64()).map(|(e, at)| (e as u32, at));
    Extras { trailer, next_airing }
}

fn newest_release(v: &Value, current: &str, prerelease: bool) -> Option<Update> {
    let number = |tag: &str| -> Vec<u64> {
        let plain = tag.trim_start_matches(['v', 'V']);
        plain.split(['-', '+']).next().unwrap_or("").split('.').map(|p| p.parse().unwrap_or(0)).collect()
    };
    v.as_array()?
        .iter()
        .filter(|r| r["draft"] != true && (prerelease || r["prerelease"] != true))
        .filter_map(|r| Some((r["tag_name"].as_str()?, r["html_url"].as_str()?)))
        .filter(|(tag, url)| number(tag) > number(current) && url.starts_with("https://github.com/"))
        .max_by_key(|(tag, _)| number(tag))
        .map(|(tag, url)| Update { version: tag.into(), url: url.into() })
}

/// The command line that plays a link in another program.
pub fn external_player_args(player: &str, link: &ExtractorLink, start_ms: u64) -> Vec<String> {
    let name = Path::new(player).file_stem().unwrap_or_default().to_string_lossy().to_ascii_lowercase();
    let mut headers: HashMap<String, String> = link.headers.clone();
    if !link.referer.is_empty() {
        headers.entry("Referer".into()).or_insert_with(|| link.referer.clone());
    }
    let header = |wanted: &str| headers.iter().find(|(k, _)| k.eq_ignore_ascii_case(wanted)).map(|(_, v)| v);
    let seconds = start_ms / 1000;
    let mut args = Vec::new();
    if name.contains("vlc") {
        args.extend(header("Referer").map(|v| format!("--http-referrer={v}")));
        args.extend(header("User-Agent").map(|v| format!("--http-user-agent={v}")));
        args.push(format!("--start-time={seconds}"));
    } else if name.contains("mpv") {
        // One option per header, because the list form splits at the commas inside values.
        args.extend(headers.iter().map(|(k, v)| format!("--http-header-fields-append={k}: {v}")));
        args.push(format!("--start={seconds}"));
    }
    args.push(link.url.clone());
    args
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_the_online_lookups() {
        let v = parse(r#"{"results":[{"interval":{"startTime":1.5,"endTime":91.5},"skipType":"op"},
            {"interval":{"startTime":9,"endTime":3},"skipType":"ed"}]}"#).unwrap();
        let seg = |label: &str, start_ms, end_ms| SkipSegment { label: label.into(), start_ms, end_ms };
        assert_eq!(parse_aniskip(&v), [seg("Opening", 1500, Some(91500))]);
        let v = parse(r#"{"intro":[{"start_ms":null,"end_ms":60000}],"credits":[{"start_ms":900000,"end_ms":null}]}"#).unwrap();
        assert_eq!(parse_introdb(&v), [seg("Opening", 0, Some(60000)), seg("Ending", 900000, None)]);
        let v = parse(r#"{"data":{"Media":{"trailer":{"id":"a-B_1","site":"youtube"},"nextAiringEpisode":{"airingAt":9,"episode":4}}}}"#).unwrap();
        let extras = parse_extras(&v);
        assert_eq!(extras.trailer.as_deref(), Some("https://www.youtube.com/watch?v=a-B_1"));
        assert_eq!(extras.next_airing, Some((4, 9)));
        assert_eq!(parse_extras(&parse(r#"{"data":{"Media":null}}"#).unwrap()), Extras::default());
    }

    #[test]
    fn picks_the_newest_allowed_release() {
        let v = parse(r#"[{"tag_name":"v0.10.0-beta","html_url":"https://github.com/a","prerelease":true},
            {"tag_name":"v0.9.1","html_url":"https://github.com/b"},{"tag_name":"v0.9.0","html_url":"https://github.com/c"}]"#).unwrap();
        assert_eq!(newest_release(&v, "0.9.0", false).unwrap().version, "v0.9.1");
        assert_eq!(newest_release(&v, "0.9.0", true).unwrap().version, "v0.10.0-beta");
        assert!(newest_release(&v, "1.0.0", true).is_none());
    }

    #[test]
    fn hides_what_the_filters_exclude() {
        let mut s = Settings { hidden_qualities: vec!["cam".into()], show_dub: false, ..Default::default() };
        let card = |quality: Option<&str>, tv_type, dub: Option<DubStatus>| SearchResponse {
            quality: quality.map(Into::into),
            tv_type,
            episodes: dub.into_iter().map(|d| (d, 1)).collect(),
            ..Default::default()
        };
        assert!(result_visible(&card(None, TvType::Movie, None), &s));
        assert!(!result_visible(&card(Some("Cam"), TvType::Movie, None), &s));
        assert!(!result_visible(&card(None, TvType::Nsfw, None), &s));
        assert!(!result_visible(&card(None, TvType::Anime, Some(DubStatus::Dubbed)), &s));
        s.media_types = vec!["Anime".into()];
        assert!(!result_visible(&card(None, TvType::Movie, None), &s));
        let info = |lang: &str, t| ProviderInfo { lang: lang.into(), supported_types: vec![t], ..Default::default() };
        s.provider_langs = vec!["en".into()];
        assert!(provider_visible(&info("en", TvType::Anime), &s));
        assert!(!provider_visible(&info("fr", TvType::Anime), &s));
        assert!(!provider_visible(&info("en", TvType::Nsfw), &s));
    }

    #[test]
    fn file_names_stay_in_their_folder() {
        assert_eq!(safe_file_name("..\\..\\a:b?.mp4"), ".._.._a_b_.mp4");
        assert_eq!(safe_file_name(".."), "video");
        assert_eq!(safe_file_name("Show – S01E02."), "Show – S01E02");
    }

    #[test]
    fn external_players_get_headers_and_position() {
        let mut link = ExtractorLink::new("s", "n", "https://x.test/v.mp4", false);
        link.referer = "https://x.test/".into();
        let vlc = external_player_args(r"C:\VLC\vlc.exe", &link, 65_000);
        assert_eq!(vlc, ["--http-referrer=https://x.test/", "--start-time=65", "https://x.test/v.mp4"]);
        assert_eq!(external_player_args("other", &link, 65_000), ["https://x.test/v.mp4"]);
    }
}
