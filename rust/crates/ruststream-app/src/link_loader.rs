use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use ruststream_core::api::{LinkEvent, MainApi};
use ruststream_core::models::{ExtractorLink, LinkType, SubtitleFile};
use ruststream_core::registry::ApiHolder;
use tokio::sync::{Mutex, RwLock};
use tokio::task::JoinHandle;

pub const CACHE_TTL: Duration = Duration::from_secs(20 * 60);
pub const MAX_LINKS_PER_LOAD: usize = 200;
pub const MAX_SUBS_PER_LOAD: usize = 200;
const MAX_STRING_LEN: usize = 4096;
const MAX_URL_LEN: usize = 64 * 1024;

#[derive(Debug, Clone)]
pub struct CachedLinks {
    pub links: Vec<ExtractorLink>,
    pub subtitles: Vec<SubtitleFile>,
    pub complete: bool,
    pub created_at: Instant,
}

#[derive(Default)]
pub struct LinkCache {
    inner: RwLock<HashMap<(String, String), CachedLinks>>,
}

impl LinkCache {
    pub async fn get(&self, provider: &str, data: &str) -> Option<CachedLinks> {
        let key = (provider.to_string(), data.to_string());
        let guard = self.inner.read().await;
        let entry = guard.get(&key)?;
        if entry.created_at.elapsed() > CACHE_TTL {
            return None;
        }
        Some(entry.clone())
    }

    pub async fn insert(
        &self,
        provider: &str,
        data: &str,
        links: Vec<ExtractorLink>,
        subtitles: Vec<SubtitleFile>,
        complete: bool,
    ) {
        let key = (provider.to_string(), data.to_string());
        let mut inner = self.inner.write().await;
        inner.retain(|_, entry| entry.created_at.elapsed() <= CACHE_TTL);
        inner.insert(
            key,
            CachedLinks {
                links,
                subtitles,
                complete,
                created_at: Instant::now(),
            },
        );
    }

    pub async fn invalidate(&self, provider: &str, data: &str) {
        self.inner
            .write()
            .await
            .remove(&(provider.to_string(), data.to_string()));
    }
}

fn truncate_str(s: &mut String) {
    if s.len() > MAX_STRING_LEN {
        let mut end = MAX_STRING_LEN;
        while !s.is_char_boundary(end) && end > 0 {
            end -= 1;
        }
        s.truncate(end);
    }
}

pub fn push_unique_link(links: &mut Vec<ExtractorLink>, mut link: ExtractorLink) -> bool {
    // A cut-off URL can never play, so drop oversized ones instead of truncating.
    if links.len() >= MAX_LINKS_PER_LOAD || link.url.trim().is_empty() || link.url.len() > MAX_URL_LEN {
        return false;
    }
    truncate_str(&mut link.name);
    truncate_str(&mut link.source);
    truncate_str(&mut link.referer);
    if links.iter().any(|existing| existing.url == link.url) {
        return false;
    }
    links.push(link);
    true
}

pub fn push_unique_subtitle(subs: &mut Vec<SubtitleFile>, mut sub: SubtitleFile) -> bool {
    if subs.len() >= MAX_SUBS_PER_LOAD || sub.url.trim().is_empty() || sub.url.len() > MAX_URL_LEN {
        return false;
    }
    truncate_str(&mut sub.lang);
    if subs.iter().any(|existing| existing.url == sub.url) {
        return false;
    }
    let base_lang = if sub.lang.trim().is_empty() {
        "Subtitle".to_string()
    } else {
        sub.lang.trim().to_string()
    };
    let mut candidate = base_lang.clone();
    let mut n = 2usize;
    while subs.iter().any(|existing| existing.lang == candidate) {
        candidate = format!("{base_lang} ({n})");
        n += 1;
    }
    sub.lang = candidate;
    subs.push(sub);
    true
}

pub fn rank_links(
    mut links: Vec<ExtractorLink>,
    errored_urls: &HashSet<String>,
    preferred_quality: u32,
    source_priority: &HashMap<String, i32>,
) -> Vec<ExtractorLink> {
    let priority = |l: &ExtractorLink| source_priority.get(&l.source).copied().unwrap_or(0);
    links.sort_by(|a, b| {
        let a_err = errored_urls.contains(&a.url);
        let b_err = errored_urls.contains(&b.url);
        a_err.cmp(&b_err).then_with(|| priority(b).cmp(&priority(a))).then_with(|| {
            let qa = if a.quality == 0 { 400 } else { a.quality };
            let qb = if b.quality == 0 { 400 } else { b.quality };
            if preferred_quality > 0 {
                let da = qa.abs_diff(preferred_quality);
                let db = qb.abs_diff(preferred_quality);
                da.cmp(&db).then_with(|| qb.cmp(&qa))
            } else {
                qb.cmp(&qa)
            }
        })
    });
    links
}

pub fn is_supported_link(link: &ExtractorLink) -> bool {
    let lower = link.url.trim().to_ascii_lowercase();
    !lower.starts_with("magnet:")
        && !lower.ends_with(".torrent")
        && link.effective_link_type() != LinkType::Dash
}

pub struct LinkLoader {
    generation: Arc<AtomicU64>,
    active_task: Mutex<Option<JoinHandle<()>>>,
    pub cache: Arc<LinkCache>,
}

impl Default for LinkLoader {
    fn default() -> Self {
        Self {
            generation: Arc::new(AtomicU64::new(0)),
            active_task: Mutex::new(None),
            cache: Arc::new(LinkCache::default()),
        }
    }
}

impl LinkLoader {
    pub fn current_generation(&self) -> u64 {
        self.generation.load(Ordering::SeqCst)
    }

    pub async fn cancel(&self) -> u64 {
        let gen = self.generation.fetch_add(1, Ordering::SeqCst) + 1;
        if let Some(handle) = self.active_task.lock().await.take() {
            handle.abort();
        }
        gen
    }

    pub async fn set_active_task(&self, handle: JoinHandle<()>) {
        let mut guard = self.active_task.lock().await;
        if let Some(old) = guard.take() {
            old.abort();
        }
        *guard = Some(handle);
    }

    /// Resolve a link through `ApiHolder` extractors (if any), forwarding extractor subtitles too.
    pub async fn resolve_through_extractors(
        holder: &ApiHolder,
        link: ExtractorLink,
    ) -> (Vec<ExtractorLink>, Vec<SubtitleFile>) {
        if let Some(ext) = holder.find_extractor_for_url(&link.url).await {
            let referer = (!link.referer.is_empty()).then_some(link.referer.as_str());
            if let Ok((found, subs)) = ext.get_url(&link.url, referer).await {
                if !found.is_empty() {
                    return (found, subs);
                }
                return (vec![link], subs);
            }
        }
        (vec![link], Vec::new())
    }

    /// Run a provider's `load_links_stream` with timeout, deduping and preserving partial results on error/timeout.
    pub async fn collect_stream(
        api: Arc<dyn MainApi>,
        holder: ApiHolder,
        data: String,
    ) -> (Vec<ExtractorLink>, Vec<SubtitleFile>, bool) {
        let (tx, mut rx) = tokio::sync::mpsc::channel::<LinkEvent>(64);
        let timeout = api
            .load_links_timeout()
            .unwrap_or(Duration::from_secs(120))
            .clamp(Duration::from_secs(5), Duration::from_secs(480));

        let prod_api = Arc::clone(&api);
        let prod_data = data.clone();
        let prod = tokio::spawn(async move {
            tokio::time::timeout(timeout, prod_api.load_links_stream(&prod_data, tx)).await
        });

        let mut links = Vec::new();
        let mut subs = Vec::new();
        while let Some(ev) = rx.recv().await {
            match ev {
                LinkEvent::Link(link) => {
                    let (resolved_links, ext_subs) =
                        Self::resolve_through_extractors(&holder, link).await;
                    for rl in resolved_links {
                        push_unique_link(&mut links, rl);
                    }
                    for s in ext_subs {
                        push_unique_subtitle(&mut subs, s);
                    }
                }
                LinkEvent::Subtitle(sub) => {
                    push_unique_subtitle(&mut subs, sub);
                }
            }
        }

        let complete = matches!(prod.await, Ok(Ok(Ok(()))));
        (links, subs, complete)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use async_trait::async_trait;
    use ruststream_core::api::{LinkSink, MainPageRequest, ProviderInfo};
    use ruststream_core::error::RustStreamError;
    use ruststream_core::models::{HomePageResponse, LoadResponse, SearchResponse, TvType};

    struct PartialSlowProvider;

    #[async_trait]
    impl MainApi for PartialSlowProvider {
        fn info(&self) -> ProviderInfo {
            ProviderInfo {
                name: "Slow".into(),
                main_url: "https://slow.test".into(),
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
                .send(LinkEvent::Link(ExtractorLink::new(
                    "S1",
                    "720p",
                    "https://cdn.test/1.mp4",
                    false,
                )))
                .await;
            let _ = sink
                .send(LinkEvent::Subtitle(SubtitleFile {
                    lang: "English".into(),
                    url: "https://cdn.test/1.vtt".into(),
                    headers: Default::default(),
                }))
                .await;
            let _ = sink
                .send(LinkEvent::Subtitle(SubtitleFile {
                    lang: "English".into(),
                    url: "https://cdn.test/2.vtt".into(),
                    headers: Default::default(),
                }))
                .await;
            Err(RustStreamError::Network("mirror 2 failed".into()))
        }
    }

    #[tokio::test]
    async fn loader_preserves_partial_results_and_dedupes_subtitles() {
        let holder = ApiHolder::new();
        let (links, subs, complete) = LinkLoader::collect_stream(
            Arc::new(PartialSlowProvider),
            holder,
            "ep1".into(),
        )
        .await;
        assert!(!complete);
        assert_eq!(links.len(), 1);
        assert_eq!(subs.len(), 2);
        assert_eq!(subs[0].lang, "English");
        assert_eq!(subs[1].lang, "English (2)");
    }

    #[test]
    fn rank_links_sorts_non_errored_and_quality_desc() {
        let l1 = ExtractorLink::new("A", "480p", "https://a/480.mp4", false);
        let l2 = ExtractorLink::new("B", "1080p", "https://b/1080.mp4", false);
        let l3 = ExtractorLink::new("C", "720p", "https://c/720.mp4", false);
        let mut errored = HashSet::new();
        errored.insert(l2.url.clone());
        let ranked = rank_links(vec![l1, l2, l3], &errored, 0, &HashMap::new());
        assert_eq!(ranked[0].url, "https://c/720.mp4");
        assert_eq!(ranked[1].url, "https://a/480.mp4");
        assert_eq!(ranked[2].url, "https://b/1080.mp4");
    }
}
