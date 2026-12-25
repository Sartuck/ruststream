//! A second copy of a provider that uses another address, for sites that move or have mirrors.
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use ruststream_core::api::{LinkEvent, LinkSink, MainApi, MainPageRequest, ProviderInfo};
use ruststream_core::error::RustStreamError;
use ruststream_core::models::{ExtractorLink, HomePageResponse, LoadResponse, SearchResponse, SiteClone};
use serde::{de::DeserializeOwned, Serialize};
use serde_json::Value;
use url::Url;

/// `scheme://host[:port]` of a web address.
pub(crate) fn origin(address: &str) -> Result<String, RustStreamError> {
    Url::parse(address.trim())
        .ok()
        .filter(|u| matches!(u.scheme(), "https" | "http") && u.has_host())
        .map(|u| u.origin().ascii_serialization())
        .ok_or_else(|| RustStreamError::Parse("enter a full web address, such as https://example.com".into()))
}

/// Move an address from one site to the other; others stay as they are.
pub(crate) fn swap_origin(address: &str, from: &str, to: &str) -> String {
    match address.strip_prefix(from) {
        Some(rest) if rest.is_empty() || rest.starts_with(['/', '?', '#']) => format!("{to}{rest}"),
        _ => address.to_string(),
    }
}

/// `inner` still believes in its own address. Its requests are redirected by its network policy,
/// and this translates what goes in and comes out, so that the two copies never share an address.
pub(crate) struct ClonedProvider {
    pub inner: Arc<dyn MainApi>,
    pub name: String,
    pub original: String,
    pub clone: String,
}

impl ClonedProvider {
    pub fn new(inner: Arc<dyn MainApi>, clone: &SiteClone) -> Result<Self, RustStreamError> {
        let original = origin(&inner.info().main_url)?;
        Ok(Self { original, clone: origin(&clone.url)?, name: clone.name.clone(), inner })
    }

    fn walk(&self, value: &mut Value) {
        match value {
            Value::String(s) => *s = swap_origin(s, &self.original, &self.clone),
            Value::Array(items) => items.iter_mut().for_each(|v| self.walk(v)),
            Value::Object(map) => {
                for (key, v) in map.iter_mut() {
                    if key == "apiName" {
                        *v = Value::String(self.name.clone());
                    } else {
                        self.walk(v);
                    }
                }
            }
            _ => {}
        }
    }

    fn outward<T: Serialize + DeserializeOwned>(&self, answer: T) -> Result<T, RustStreamError> {
        let bad = |e: serde_json::Error| RustStreamError::Parse(e.to_string());
        let mut value = serde_json::to_value(answer).map_err(bad)?;
        self.walk(&mut value);
        serde_json::from_value(value).map_err(bad)
    }

    fn inward(&self, address: &str) -> String {
        swap_origin(address, &self.clone, &self.original)
    }
}

#[async_trait]
impl MainApi for ClonedProvider {
    fn info(&self) -> ProviderInfo {
        ProviderInfo { name: self.name.clone(), main_url: self.clone.clone(), ..self.inner.info() }
    }

    async fn get_main_page(&self, page: u32, request: &MainPageRequest) -> Result<HomePageResponse, RustStreamError> {
        self.outward(self.inner.get_main_page(page, request).await?)
    }

    async fn search(&self, query: &str, page: u32) -> Result<Vec<SearchResponse>, RustStreamError> {
        self.outward(self.inner.search(query, page).await?)
    }

    async fn load(&self, url: &str) -> Result<LoadResponse, RustStreamError> {
        self.outward(self.inner.load(&self.inward(url)).await?)
    }

    async fn load_links(&self, data: &str) -> Result<Vec<ExtractorLink>, RustStreamError> {
        self.outward(self.inner.load_links(&self.inward(data)).await?)
    }

    async fn load_links_stream(&self, data: &str, sink: LinkSink) -> Result<(), RustStreamError> {
        let (tx, mut rx) = tokio::sync::mpsc::channel(16);
        let data = self.inward(data);
        let forward = async {
            while let Some(event) = rx.recv().await {
                let event = match event {
                    LinkEvent::Link(link) => self.outward(link).map(LinkEvent::Link),
                    LinkEvent::Subtitle(sub) => self.outward(sub).map(LinkEvent::Subtitle),
                };
                let Ok(event) = event else { continue };
                if sink.send(event).await.is_err() {
                    break;
                }
            }
            // Closed early when nobody listens any more, which also stops the plugin.
            drop(rx);
        };
        tokio::join!(self.inner.load_links_stream(&data, tx), forward).0
    }

    fn load_links_timeout(&self) -> Option<Duration> {
        self.inner.load_links_timeout()
    }

    fn allow_lan(&self) -> bool {
        self.inner.allow_lan()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Site;

    #[async_trait]
    impl MainApi for Site {
        fn info(&self) -> ProviderInfo {
            ProviderInfo { name: "Site".into(), main_url: "https://old.test/en/".into(), ..Default::default() }
        }
        async fn get_main_page(&self, _: u32, _: &MainPageRequest) -> Result<HomePageResponse, RustStreamError> {
            Ok(HomePageResponse::default())
        }
        async fn search(&self, _: &str, _: u32) -> Result<Vec<SearchResponse>, RustStreamError> {
            Ok(vec![SearchResponse { url: "https://old.test/a".into(), api_name: "Site".into(), ..Default::default() }])
        }
        async fn load(&self, url: &str) -> Result<LoadResponse, RustStreamError> {
            assert_eq!(url, "https://old.test/a");
            Ok(LoadResponse { url: url.into(), api_name: "Site".into(), ..Default::default() })
        }
        async fn load_links(&self, data: &str) -> Result<Vec<ExtractorLink>, RustStreamError> {
            assert_eq!(data, "https://old.test/a/1");
            Ok(vec![
                ExtractorLink::new("Site", "1080p", "https://old.test/v.mp4", false),
                ExtractorLink::new("Cdn", "720p", "https://old.test.cdn.test/v.mp4", false),
            ])
        }
    }

    #[tokio::test]
    async fn a_clone_shows_only_its_own_name_and_address() {
        let wanted = SiteClone { name: "Mirror".into(), provider: "Site".into(), url: "https://new.test/x".into() };
        let c = ClonedProvider::new(Arc::new(Site), &wanted).unwrap();
        assert_eq!((c.info().name.as_str(), c.info().main_url.as_str()), ("Mirror", "https://new.test"));
        let hit = c.search("", 1).await.unwrap().remove(0);
        assert_eq!((hit.url.as_str(), hit.api_name.as_str()), ("https://new.test/a", "Mirror"));
        let d = c.load(&hit.url).await.unwrap();
        assert_eq!((d.url.as_str(), d.api_name.as_str()), ("https://new.test/a", "Mirror"));

        let (tx, mut rx) = tokio::sync::mpsc::channel(4);
        c.load_links_stream("https://new.test/a/1", tx).await.unwrap();
        let mut urls = Vec::new();
        while let Some(LinkEvent::Link(l)) = rx.recv().await {
            urls.push(l.url);
        }
        assert_eq!(urls, ["https://new.test/v.mp4", "https://old.test.cdn.test/v.mp4"]);

        let bad = SiteClone { url: "new.test".into(), ..wanted };
        assert!(ClonedProvider::new(Arc::new(Site), &bad).is_err());
    }
}
