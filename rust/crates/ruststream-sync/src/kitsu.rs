use std::collections::HashMap;

use async_trait::async_trait;
use ruststream_core::error::RustStreamError;
use ruststream_core::models::SyncIdName;
use ruststream_http::client::HttpClient;
use ruststream_storage::WatchStatus;
use serde_json::{json as object, Value};
use url::form_urlencoded;

use crate::{bearer, count, form, items, json, numeric, score, text, Account, SyncApi, SyncScore, TrackedTitle};

const API: &str = "https://kitsu.io/api/edge";
const TOKEN_URL: &str = "https://kitsu.io/api/oauth/token";
const JSON_API: &str = "application/vnd.api+json";
const PAGE: usize = 500;

pub struct KitsuSync {
    http: HttpClient,
    account: Account,
}

impl KitsuSync {
    pub fn new(http: HttpClient, account: Account) -> Self {
        Self { http, account }
    }

    /// Kitsu has no browser sign-in. The password is exchanged for a token and not kept.
    pub async fn login(http: &HttpClient, email: &str, password: &str, now: i64) -> Result<Account, RustStreamError> {
        let body = form(&[("grant_type", "password"), ("username", email), ("password", password)]);
        Account::default().with_token_response(&http.post_form(TOKEN_URL, &body, None).await?, now)
    }

    pub async fn refresh(&self, now: i64) -> Result<Account, RustStreamError> {
        let body = form(&[("grant_type", "refresh_token"), ("refresh_token", &self.account.refresh_token)]);
        self.account.with_token_response(&self.http.post_form(TOKEN_URL, &body, None).await?, now)
    }

    /// Needs no account.
    pub async fn id_from_mal(http: &HttpClient, mal_id: &str) -> Result<Option<String>, RustStreamError> {
        let url = format!(
            "{API}/mappings?filter[externalSite]=myanimelist/anime&filter[externalId]={}&include=item",
            numeric(mal_id)?
        );
        let headers = HashMap::from([("Accept".into(), JSON_API.into())]);
        Ok(text(&json(&http.get_text(&url, Some(&headers)).await?)?, "/data/0/relationships/item/data/id"))
    }

    fn headers(&self) -> Result<HashMap<String, String>, RustStreamError> {
        let mut headers = bearer(&self.account.access_token)?;
        headers.insert("Accept".into(), JSON_API.into());
        headers.insert("Content-Type".into(), JSON_API.into());
        Ok(headers)
    }

    async fn get(&self, path: &str) -> Result<Value, RustStreamError> {
        json(&self.http.get_text(&format!("{API}{path}"), Some(&self.headers()?)).await?)
    }

    async fn user(&self) -> Result<(String, String), RustStreamError> {
        let v = self.get("/users?filter[self]=true&fields[users]=name").await?;
        text(&v, "/data/0/id")
            .zip(text(&v, "/data/0/attributes/name"))
            .ok_or_else(|| RustStreamError::Parse("Kitsu sent no user".into()))
    }

    /// The user's list entry for a title: its own id, and what it says.
    async fn find_entry(&self, user: &str, anime: u64) -> Result<Option<(String, SyncScore)>, RustStreamError> {
        let v = self.get(&format!("/library-entries?filter[userId]={user}&filter[animeId]={anime}")).await?;
        Ok(text(&v, "/data/0/id").zip(v.pointer("/data/0/attributes").and_then(entry)))
    }
}

fn entry(v: &Value) -> Option<SyncScore> {
    let status = match v.get("status")?.as_str()? {
        "current" => WatchStatus::Watching,
        "completed" => WatchStatus::Completed,
        "on_hold" => WatchStatus::OnHold,
        "dropped" => WatchStatus::Dropped,
        _ => WatchStatus::PlanToWatch,
    };
    Some(SyncScore {
        status,
        score: score(v, "/ratingTwenty").map(|n| n / 2.0),
        watched_episodes: count(v, "/progress"),
    })
}

fn title(anime: &Value, entry: Option<SyncScore>) -> Option<TrackedTitle> {
    Some(TrackedTitle {
        id: text(anime, "/id")?,
        title: text(anime, "/attributes/canonicalTitle")?,
        poster_url: text(anime, "/attributes/posterImage/small"),
        episodes: count(anime, "/attributes/episodeCount"),
        entry,
    })
}

pub(crate) fn parse_library(v: &Value) -> Vec<TrackedTitle> {
    let anime: HashMap<String, &Value> =
        items(v, "/included").filter_map(|a| Some((text(a, "/id")?, a))).collect();
    items(v, "/data")
        .filter_map(|e| title(anime.get(&text(e, "/relationships/anime/data/id")?)?, entry(&e["attributes"])))
        .collect()
}

#[async_trait]
impl SyncApi for KitsuSync {
    fn id_name(&self) -> SyncIdName {
        SyncIdName::Kitsu
    }

    fn name(&self) -> &str {
        "Kitsu"
    }

    fn authorize_url(&self, _redirect_uri: &str) -> Option<String> {
        None
    }

    async fn get_status(&self, id: &str) -> Result<Option<SyncScore>, RustStreamError> {
        let (user, _) = self.user().await?;
        Ok(self.find_entry(&user, numeric(id)?).await?.map(|(_, e)| e))
    }

    async fn update_status(&self, id: &str, new: &SyncScore) -> Result<(), RustStreamError> {
        let anime = numeric(id)?;
        let (user, _) = self.user().await?;
        let status = match new.status {
            WatchStatus::Watching => "current",
            WatchStatus::Completed => "completed",
            WatchStatus::OnHold => "on_hold",
            WatchStatus::Dropped => "dropped",
            WatchStatus::PlanToWatch => "planned",
        };
        let mut attributes = object!({ "status": status });
        if let Some(n) = new.watched_episodes {
            attributes["progress"] = n.into();
        }
        if let Some(n) = new.score {
            attributes["ratingTwenty"] = ((n * 2.0).round() as u32).clamp(2, 20).into();
        }
        let mut data = object!({ "type": "libraryEntries", "attributes": attributes });
        let (method, url) = match self.find_entry(&user, anime).await? {
            Some((entry, _)) => {
                data["id"] = entry.clone().into();
                ("PATCH", format!("{API}/library-entries/{entry}"))
            }
            None => {
                data["relationships"] = object!({
                    "user": { "data": { "type": "users", "id": user } },
                    "anime": { "data": { "type": "anime", "id": anime.to_string() } },
                });
                ("POST", format!("{API}/library-entries"))
            }
        };
        let body = object!({ "data": data }).to_string();
        self.http.request_text(method, &url, Some(&self.headers()?), Some(&body)).await?;
        Ok(())
    }

    async fn user_name(&self) -> Result<String, RustStreamError> {
        Ok(self.user().await?.1)
    }

    async fn library(&self) -> Result<Vec<TrackedTitle>, RustStreamError> {
        let (user, _) = self.user().await?;
        let mut all = Vec::new();
        for page in 0..20 {
            let v = self
                .get(&format!(
                    "/library-entries?filter[userId]={user}&filter[kind]=anime&include=anime&fields[anime]=canonicalTitle,posterImage,episodeCount&page[limit]={PAGE}&page[offset]={}",
                    page * PAGE
                ))
                .await?;
            all.extend(parse_library(&v));
            if text(&v, "/links/next").is_none() {
                break;
            }
        }
        Ok(all)
    }

    async fn search(&self, query: &str) -> Result<Vec<TrackedTitle>, RustStreamError> {
        let q: String = form_urlencoded::byte_serialize(query.as_bytes()).collect();
        let v = self.get(&format!("/anime?filter[text]={q}&page[limit]=10")).await?;
        Ok(items(&v, "/data").filter_map(|a| title(a, None)).collect())
    }
}
