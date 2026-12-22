use async_trait::async_trait;
use ruststream_core::api::{MainApi, MainPageRequest, ProviderInfo};
use ruststream_core::error::RustStreamError;
use ruststream_core::models::{
    Episode, ExtractorLink, HomePageList, HomePageResponse, LoadResponse, SearchResponse, TvType,
};

pub struct SampleCatalog;

impl SampleCatalog {
    fn catalog() -> Vec<(&'static str, &'static str, &'static str, &'static str, i32, &'static str)> {
        vec![
            (
                "Big Buck Bunny",
                "https://sample.ruststream.app/bbb",
                "https://commondatastorage.googleapis.com/gtv-videos-bucket/sample/BigBuckBunny.mp4",
                "https://commondatastorage.googleapis.com/gtv-videos-bucket/sample/images/BigBuckBunny.jpg",
                2008,
                "A giant rabbit with a heart bigger than himself deals with three bullying rodents.",
            ),
            (
                "Sintel",
                "https://sample.ruststream.app/sintel",
                "https://commondatastorage.googleapis.com/gtv-videos-bucket/sample/Sintel.mp4",
                "https://commondatastorage.googleapis.com/gtv-videos-bucket/sample/images/Sintel.jpg",
                2010,
                "A lonely young woman searches for her lost baby dragon across a dangerous world.",
            ),
            (
                "Tears of Steel",
                "https://sample.ruststream.app/tos",
                "https://commondatastorage.googleapis.com/gtv-videos-bucket/sample/TearsOfSteel.mp4",
                "https://commondatastorage.googleapis.com/gtv-videos-bucket/sample/images/TearsOfSteel.jpg",
                2012,
                "A group of warriors and scientists gather in Amsterdam to save the world from robots.",
            ),
            (
                "Elephants Dream",
                "https://sample.ruststream.app/ed",
                "https://commondatastorage.googleapis.com/gtv-videos-bucket/sample/ElephantsDream.mp4",
                "https://commondatastorage.googleapis.com/gtv-videos-bucket/sample/images/ElephantsDream.jpg",
                2006,
                "Two strange characters explore a surreal, infinite mechanical machine.",
            ),
        ]
    }
}

#[async_trait]
impl MainApi for SampleCatalog {
    fn info(&self) -> ProviderInfo {
        ProviderInfo {
            name: "OpenMovies".into(),
            main_url: "https://sample.ruststream.app".into(),
            lang: "en".into(),
            supported_types: vec![TvType::Movie],
            has_main_page: true,
            main_pages: Vec::new(),
        }
    }

    async fn get_main_page(
        &self,
        _page: u32,
        _req: &MainPageRequest,
    ) -> Result<HomePageResponse, RustStreamError> {
        let items: Vec<SearchResponse> = Self::catalog()
            .into_iter()
            .map(|(name, url, _, poster, year, _)| SearchResponse {
                name: name.into(),
                url: url.into(),
                api_name: "OpenMovies".into(),
                tv_type: TvType::Movie,
                poster_url: Some(poster.into()),
                quality: Some("1080p".into()),
                year: Some(year),
                ..Default::default()
            })
            .collect();
        Ok(HomePageResponse {
            items: vec![
                HomePageList {
                    name: "Featured Open Movies".into(),
                    list: items.clone(),
                    is_horizontal_images: false,
                },
                HomePageList {
                    name: "Popular This Week".into(),
                    list: items.into_iter().rev().collect(),
                    is_horizontal_images: false,
                },
            ],
            has_next: false,
        })
    }

    async fn search(&self, query: &str, _page: u32) -> Result<Vec<SearchResponse>, RustStreamError> {
        let q = query.to_ascii_lowercase();
        Ok(Self::catalog()
            .into_iter()
            .filter(|(name, ..)| name.to_ascii_lowercase().contains(&q))
            .map(|(name, url, _, poster, year, _)| SearchResponse {
                name: name.into(),
                url: url.into(),
                api_name: "OpenMovies".into(),
                tv_type: TvType::Movie,
                poster_url: Some(poster.into()),
                quality: Some("1080p".into()),
                year: Some(year),
                ..Default::default()
            })
            .collect())
    }

    async fn load(&self, url: &str) -> Result<LoadResponse, RustStreamError> {
        let (name, _, stream, poster, year, plot) = Self::catalog()
            .into_iter()
            .find(|(_, u, ..)| *u == url)
            .ok_or_else(|| RustStreamError::NotFound(url.into()))?;
        Ok(LoadResponse {
            name: name.into(),
            url: url.into(),
            api_name: "OpenMovies".into(),
            tv_type: TvType::Movie,
            poster_url: Some(poster.into()),
            plot: Some(plot.into()),
            year: Some(year),
            episodes: vec![Episode {
                data: stream.into(),
                name: Some("Full Movie (1080p)".into()),
                season: Some(1),
                episode: Some(1),
                ..Default::default()
            }],
            ..Default::default()
        })
    }

    async fn load_links(&self, data: &str) -> Result<Vec<ExtractorLink>, RustStreamError> {
        Ok(vec![ExtractorLink::new("OpenMovies", "1080p", data, false)])
    }
}
