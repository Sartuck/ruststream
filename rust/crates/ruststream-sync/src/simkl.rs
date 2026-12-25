use std::collections::HashMap;

use async_trait::async_trait;
use ruststream_core::error::RustStreamError;
use ruststream_core::models::SyncIdName;
use ruststream_http::client::HttpClient;
use ruststream_storage::WatchStatus;
use serde_json::{json as object, Value};
use url::form_urlencoded;

use crate::{bearer, count, items, json, numeric, score, text, Account, SyncApi, SyncScore, TrackedTitle};

const API: &str = "https://api.simkl.com";

/// Ids here are `kind:number`, because Simkl numbers shows and films apart and its requests need the kind.
pub struct SimklSync {
    http: HttpClient,
    account: Account,
}

/// The code to enter on Simkl's site to sign in.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SimklPin {
    pub code: String,
    pub url: String,
}

impl SimklSync {
    pub fn new(http: HttpClient, account: Account) -> Self {
        Self { http, account }
    }

    fn client_id(&self) -> String {
        form_urlencoded::byte_serialize(self.account.client_id.as_bytes()).collect()
    }

    pub async fn start_login(&self) -> Result<SimklPin, RustStreamError> {
        let v = json(&self.http.get_text(&format!("{API}/oauth/pin?client_id={}", self.client_id()), None).await?)?;
        text(&v, "/user_code")
            .zip(text(&v, "/verification_url"))
            .map(|(code, url)| SimklPin { code, url })
            .ok_or_else(|| RustStreamError::Parse("Simkl did not accept the client ID".into()))
    }

    /// `None` until the user has entered the code.
    pub async fn poll_login(&self, code: &str) -> Result<Option<Account>, RustStreamError> {
        let url = format!("{API}/oauth/pin/{code}?client_id={}", self.client_id());
        let v = json(&self.http.get_text(&url, None).await?)?;
        Ok(text(&v, "/access_token").map(|access_token| Account { access_token, ..self.account.clone() }))
    }

    fn headers(&self) -> Result<HashMap<String, String>, RustStreamError> {
        let mut headers = bearer(&self.account.access_token)?;
        headers.insert("simkl-api-key".into(), self.account.client_id.clone());
        Ok(headers)
    }

    async fn post(&self, path: &str, body: &Value) -> Result<(), RustStreamError> {
        self.http.post_json(&format!("{API}{path}"), body, Some(&self.headers()?)).await?;
        Ok(())
    }
}

fn split_id(id: &str) -> Result<(&str, u64), RustStreamError> {
    match id.split_once(':') {
        Some(("movies", n)) => Ok(("movies", numeric(n)?)),
        Some((_, n)) => Ok(("shows", numeric(n)?)),
        None => Ok(("shows", numeric(id)?)),
    }
}

fn poster(v: &Value) -> Option<String> {
    text(v, "/poster").map(|p| format!("https://simkl.in/posters/{p}_m.webp"))
}

pub(crate) fn parse_library(v: &Value) -> Vec<TrackedTitle> {
    let mut out = Vec::new();
    for (list, kind) in [("/shows", "shows"), ("/anime", "shows"), ("/movies", "movies")] {
        for e in items(v, list) {
            let media = e.get("show").or(e.get("movie")).unwrap_or(&Value::Null);
            let (Some(id), Some(title)) = (text(media, "/ids/simkl"), text(media, "/title")) else { continue };
            let status = match e["status"].as_str() {
                Some("watching") => WatchStatus::Watching,
                Some("completed") => WatchStatus::Completed,
                Some("hold") => WatchStatus::OnHold,
                Some("dropped") => WatchStatus::Dropped,
                _ => WatchStatus::PlanToWatch,
            };
            out.push(TrackedTitle {
                id: format!("{kind}:{id}"),
                title,
                poster_url: poster(media),
                episodes: count(e, "/total_episodes_count"),
                entry: Some(SyncScore {
                    status,
                    score: score(e, "/user_rating"),
                    watched_episodes: count(e, "/watched_episodes_count"),
                }),
            });
        }
    }
    out
}

#[async_trait]
impl SyncApi for SimklSync {
    fn id_name(&self) -> SyncIdName {
        SyncIdName::Simkl
    }

    fn name(&self) -> &str {
        "Simkl"
    }

    fn authorize_url(&self, _redirect_uri: &str) -> Option<String> {
        None
    }

    async fn get_status(&self, id: &str) -> Result<Option<SyncScore>, RustStreamError> {
        let (kind, n) = split_id(id)?;
        let id = format!("{kind}:{n}");
        Ok(self.library().await?.into_iter().find(|t| t.id == id).and_then(|t| t.entry))
    }

    async fn update_status(&self, id: &str, new: &SyncScore) -> Result<(), RustStreamError> {
        let (kind, id) = split_id(id)?;
        let to = match new.status {
            WatchStatus::Watching => "watching",
            WatchStatus::Completed => "completed",
            WatchStatus::OnHold => "hold",
            WatchStatus::Dropped => "dropped",
            WatchStatus::PlanToWatch => "plantowatch",
        };
        let ids = object!({ "simkl": id });
        self.post("/sync/add-to-list", &object!({ kind: [{ "to": to, "ids": ids }] })).await?;
        if let (Some(watched), "shows") = (new.watched_episodes, kind) {
            let episodes: Vec<Value> = (1..=watched).map(|n| object!({ "number": n })).collect();
            self.post("/sync/history", &object!({ "shows": [{ "ids": ids, "episodes": episodes }] })).await?;
        }
        if let Some(n) = new.score {
            let rating = (n.round() as u32).clamp(1, 10);
            self.post("/sync/ratings", &object!({ kind: [{ "rating": rating, "ids": ids }] })).await?;
        }
        Ok(())
    }

    async fn user_name(&self) -> Result<String, RustStreamError> {
        let raw = self.http.post_json(&format!("{API}/users/settings"), &object!({}), Some(&self.headers()?)).await?;
        text(&json(&raw)?, "/user/name").ok_or_else(|| RustStreamError::Parse("Simkl sent no user name".into()))
    }

    async fn library(&self) -> Result<Vec<TrackedTitle>, RustStreamError> {
        let raw = self.http.get_text(&format!("{API}/sync/all-items/"), Some(&self.headers()?)).await?;
        Ok(parse_library(&json(&raw)?))
    }

    async fn search(&self, query: &str) -> Result<Vec<TrackedTitle>, RustStreamError> {
        let q: String = form_urlencoded::byte_serialize(query.as_bytes()).collect();
        let mut out = Vec::new();
        for (path, kind) in [("tv", "shows"), ("anime", "shows"), ("movie", "movies")] {
            let raw = self
                .http
                .get_text(&format!("{API}/search/{path}?q={q}&limit=5&client_id={}", self.client_id()), None)
                .await?;
            out.extend(items(&json(&raw)?, "").filter_map(|m| {
                Some(TrackedTitle {
                    id: format!("{kind}:{}", text(m, "/ids/simkl_id")?),
                    title: text(m, "/title")?,
                    poster_url: poster(m),
                    episodes: count(m, "/ep_count"),
                    entry: None,
                })
            }));
        }
        Ok(out)
    }
}
