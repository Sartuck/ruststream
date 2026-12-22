use std::time::Duration;
use async_trait::async_trait;
use serde::{Deserialize, Serialize};

use crate::error::RustStreamError;
use crate::models::{ExtractorLink, HomePageResponse, LoadResponse, SearchResponse, SubtitleFile, TvType};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LinkEvent {
    Link(ExtractorLink),
    Subtitle(SubtitleFile),
}

pub type LinkSink = tokio::sync::mpsc::Sender<LinkEvent>;

/// Static metadata describing a `MainApi` provider.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase", default)]
pub struct ProviderInfo {
    pub name: String,
    pub main_url: String,
    pub lang: String,
    pub supported_types: Vec<TvType>,
    pub has_main_page: bool,
    pub main_pages: Vec<MainPageRequest>,
}

/// Request parameters passed to `MainApi::get_main_page`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase", default)]
pub struct MainPageRequest {
    pub name: String,
    pub data: String,
    pub horizontal_images: bool,
}

/// Core content-provider trait (equivalent to CloudStream's `MainAPI`).
#[async_trait]
pub trait MainApi: Send + Sync {
    fn info(&self) -> ProviderInfo;

    async fn get_main_page(
        &self,
        page: u32,
        request: &MainPageRequest,
    ) -> Result<HomePageResponse, RustStreamError>;

    async fn search(&self, query: &str, page: u32) -> Result<Vec<SearchResponse>, RustStreamError>;

    async fn load(&self, url: &str) -> Result<LoadResponse, RustStreamError>;

    async fn load_links(&self, data: &str) -> Result<Vec<ExtractorLink>, RustStreamError>;

    async fn load_links_stream(
        &self,
        data: &str,
        sink: LinkSink,
    ) -> Result<(), RustStreamError> {
        for link in self.load_links(data).await? {
            if sink.send(LinkEvent::Link(link)).await.is_err() {
                break;
            }
        }
        Ok(())
    }

    fn load_links_timeout(&self) -> Option<Duration> {
        None
    }

    fn allow_lan(&self) -> bool {
        false
    }
}

/// Host-specific stream extractor trait (equivalent to CloudStream's `ExtractorApi`).
#[async_trait]
pub trait ExtractorApi: Send + Sync {
    fn name(&self) -> &str;
    fn main_url(&self) -> &str;
    fn requires_referer(&self) -> bool;

    async fn get_url(
        &self,
        url: &str,
        referer: Option<&str>,
    ) -> Result<(Vec<ExtractorLink>, Vec<SubtitleFile>), RustStreamError>;
}
