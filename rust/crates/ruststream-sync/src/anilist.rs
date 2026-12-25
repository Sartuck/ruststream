use async_trait::async_trait;
use ruststream_core::error::RustStreamError;
use ruststream_core::models::SyncIdName;
use ruststream_http::client::HttpClient;
use ruststream_storage::WatchStatus;
use serde_json::{json, Value};
use url::form_urlencoded;

use crate::{bearer, count, items, json as parse, numeric, score, text, Account, SyncApi, SyncScore, TrackedTitle};

const API: &str = "https://graphql.anilist.co";

pub struct AniListSync {
    http: HttpClient,
    account: Account,
}

impl AniListSync {
    pub fn new(http: HttpClient, account: Account) -> Self {
        Self { http, account }
    }

    async fn query(&self, query: &str, variables: Value) -> Result<Value, RustStreamError> {
        let headers = bearer(&self.account.access_token)?;
        let body = json!({ "query": query, "variables": variables });
        parse(&self.http.post_json(API, &body, Some(&headers)).await?)
    }

    /// AniList knows the MyAnimeList id of its titles. Needs no account.
    pub async fn id_from_mal(http: &HttpClient, mal_id: &str) -> Result<Option<String>, RustStreamError> {
        let body = json!({ "query": "query($id:Int){Media(idMal:$id,type:ANIME){id}}", "variables": { "id": numeric(mal_id)? } });
        Ok(text(&parse(&http.post_json(API, &body, None).await?)?, "/data/Media/id"))
    }

    pub async fn mal_from_id(http: &HttpClient, id: &str) -> Result<Option<String>, RustStreamError> {
        let body = json!({ "query": "query($id:Int){Media(id:$id){idMal}}", "variables": { "id": numeric(id)? } });
        Ok(text(&parse(&http.post_json(API, &body, None).await?)?, "/data/Media/idMal"))
    }
}

fn entry(v: &Value) -> Option<SyncScore> {
    let status = match v.get("status")?.as_str()? {
        "CURRENT" | "REPEATING" => WatchStatus::Watching,
        "COMPLETED" => WatchStatus::Completed,
        "PAUSED" => WatchStatus::OnHold,
        "DROPPED" => WatchStatus::Dropped,
        _ => WatchStatus::PlanToWatch,
    };
    Some(SyncScore { status, score: score(v, "/score"), watched_episodes: count(v, "/progress") })
}

fn title(media: &Value, entry: Option<SyncScore>) -> Option<TrackedTitle> {
    Some(TrackedTitle {
        id: text(media, "/id")?,
        title: text(media, "/title/userPreferred")?,
        poster_url: text(media, "/coverImage/large"),
        episodes: count(media, "/episodes"),
        entry,
    })
}

pub fn parse_anilist_entry(raw: &str) -> Result<Option<SyncScore>, RustStreamError> {
    Ok(parse(raw)?.pointer("/data/Media/mediaListEntry").and_then(entry))
}

pub(crate) fn parse_library(v: &Value) -> Vec<TrackedTitle> {
    items(v, "/data/MediaListCollection/lists")
        .flat_map(|list| items(list, "/entries"))
        .filter_map(|e| title(&e["media"], entry(e)))
        .collect()
}

#[async_trait]
impl SyncApi for AniListSync {
    fn id_name(&self) -> SyncIdName {
        SyncIdName::AniList
    }

    fn name(&self) -> &str {
        "AniList"
    }

    /// The redirect is part of the registration; AniList rejects it in this flow.
    fn authorize_url(&self, _redirect_uri: &str) -> Option<String> {
        let qs = form_urlencoded::Serializer::new(String::new())
            .append_pair("client_id", &self.account.client_id)
            .append_pair("response_type", "token")
            .finish();
        Some(format!("https://anilist.co/api/v2/oauth/authorize?{qs}"))
    }

    async fn get_status(&self, id: &str) -> Result<Option<SyncScore>, RustStreamError> {
        let v = self
            .query(
                "query($id:Int){Media(id:$id){mediaListEntry{status score(format:POINT_10_DECIMAL) progress}}}",
                json!({ "id": numeric(id)? }),
            )
            .await?;
        Ok(v.pointer("/data/Media/mediaListEntry").and_then(entry))
    }

    async fn update_status(&self, id: &str, new: &SyncScore) -> Result<(), RustStreamError> {
        let status = match new.status {
            WatchStatus::Watching => "CURRENT",
            WatchStatus::Completed => "COMPLETED",
            WatchStatus::OnHold => "PAUSED",
            WatchStatus::Dropped => "DROPPED",
            WatchStatus::PlanToWatch => "PLANNING",
        };
        // Left out rather than null: null would clear what the user has there.
        let mut variables = json!({ "id": numeric(id)?, "s": status });
        if let Some(n) = new.watched_episodes {
            variables["p"] = n.into();
        }
        if let Some(n) = new.score {
            variables["sc"] = ((n * 10.0).round() as u32).into();
        }
        self.query(
            "mutation($id:Int,$s:MediaListStatus,$p:Int,$sc:Int){SaveMediaListEntry(mediaId:$id,status:$s,progress:$p,scoreRaw:$sc){id}}",
            variables,
        )
        .await?;
        Ok(())
    }

    async fn user_name(&self) -> Result<String, RustStreamError> {
        let v = self.query("{Viewer{name}}", json!({})).await?;
        text(&v, "/data/Viewer/name").ok_or_else(|| RustStreamError::Parse("AniList did not accept the token".into()))
    }

    async fn library(&self) -> Result<Vec<TrackedTitle>, RustStreamError> {
        let name = self.user_name().await?;
        let v = self
            .query(
                "query($n:String){MediaListCollection(userName:$n,type:ANIME){lists{isCustomList entries{status score(format:POINT_10_DECIMAL) progress media{id episodes title{userPreferred} coverImage{large}}}}}}",
                json!({ "n": name }),
            )
            .await?;
        let mut all = parse_library(&v);
        // Custom lists repeat titles.
        let mut seen = std::collections::HashSet::new();
        all.retain(|t| seen.insert(t.id.clone()));
        Ok(all)
    }

    async fn search(&self, query: &str) -> Result<Vec<TrackedTitle>, RustStreamError> {
        let v = self
            .query(
                "query($q:String){Page(perPage:10){media(search:$q,type:ANIME){id episodes title{userPreferred} coverImage{large}}}}",
                json!({ "q": query }),
            )
            .await?;
        Ok(items(&v, "/data/Page/media").filter_map(|m| title(m, None)).collect())
    }
}
