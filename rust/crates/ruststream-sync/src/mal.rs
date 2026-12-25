use async_trait::async_trait;
use ruststream_core::error::RustStreamError;
use ruststream_core::models::SyncIdName;
use ruststream_http::client::HttpClient;
use ruststream_storage::WatchStatus;
use serde_json::Value;
use url::form_urlencoded;

use crate::{bearer, count, form, items, json, numeric, score, text, Account, SyncApi, SyncScore, TrackedTitle};

const API: &str = "https://api.myanimelist.net/v2";
const TOKEN_URL: &str = "https://myanimelist.net/v1/oauth2/token";

pub struct MalSync {
    http: HttpClient,
    account: Account,
    /// PKCE secret of the sign-in in progress; MAL supports only the `plain` method.
    verifier: String,
}

impl MalSync {
    pub fn new(http: HttpClient, account: Account) -> Self {
        Self { http, account, verifier: String::new() }
    }

    /// `verifier`: 43 to 128 random letters and digits.
    pub fn with_verifier(mut self, verifier: impl Into<String>) -> Self {
        self.verifier = verifier.into();
        self
    }

    /// Exchange the code the browser came back with.
    pub async fn finish_login(&self, code: &str, redirect_uri: &str, now: i64) -> Result<Account, RustStreamError> {
        let body = form(&[
            ("client_id", &self.account.client_id),
            ("grant_type", "authorization_code"),
            ("code", code),
            ("code_verifier", &self.verifier),
            ("redirect_uri", redirect_uri),
        ]);
        self.account.with_token_response(&self.http.post_form(TOKEN_URL, &body, None).await?, now)
    }

    pub async fn refresh(&self, now: i64) -> Result<Account, RustStreamError> {
        let body = form(&[
            ("client_id", &self.account.client_id),
            ("grant_type", "refresh_token"),
            ("refresh_token", &self.account.refresh_token),
        ]);
        self.account.with_token_response(&self.http.post_form(TOKEN_URL, &body, None).await?, now)
    }

    async fn get(&self, url: &str) -> Result<Value, RustStreamError> {
        json(&self.http.get_text(url, Some(&bearer(&self.account.access_token)?)).await?)
    }
}

fn entry(v: &Value) -> Option<SyncScore> {
    let status = match v.get("status")?.as_str()? {
        "watching" => WatchStatus::Watching,
        "completed" => WatchStatus::Completed,
        "on_hold" => WatchStatus::OnHold,
        "dropped" => WatchStatus::Dropped,
        _ => WatchStatus::PlanToWatch,
    };
    Some(SyncScore { status, score: score(v, "/score"), watched_episodes: count(v, "/num_episodes_watched") })
}

pub(crate) fn parse_library(v: &Value) -> Vec<TrackedTitle> {
    items(v, "/data")
        .filter_map(|e| {
            Some(TrackedTitle {
                id: text(e, "/node/id")?,
                title: text(e, "/node/title")?,
                poster_url: text(e, "/node/main_picture/medium"),
                episodes: count(e, "/node/num_episodes"),
                entry: entry(&e["list_status"]),
            })
        })
        .collect()
}

#[async_trait]
impl SyncApi for MalSync {
    fn id_name(&self) -> SyncIdName {
        SyncIdName::MyAnimeList
    }

    fn name(&self) -> &str {
        "MyAnimeList"
    }

    fn authorize_url(&self, redirect_uri: &str) -> Option<String> {
        let qs = form_urlencoded::Serializer::new(String::new())
            .append_pair("response_type", "code")
            .append_pair("client_id", &self.account.client_id)
            .append_pair("code_challenge", &self.verifier)
            .append_pair("redirect_uri", redirect_uri)
            .finish();
        Some(format!("https://myanimelist.net/v1/oauth2/authorize?{qs}"))
    }

    async fn get_status(&self, id: &str) -> Result<Option<SyncScore>, RustStreamError> {
        let v = self.get(&format!("{API}/anime/{}?fields=my_list_status", numeric(id)?)).await?;
        Ok(v.get("my_list_status").and_then(entry))
    }

    async fn update_status(&self, id: &str, new: &SyncScore) -> Result<(), RustStreamError> {
        let status = match new.status {
            WatchStatus::Watching => "watching",
            WatchStatus::Completed => "completed",
            WatchStatus::OnHold => "on_hold",
            WatchStatus::Dropped => "dropped",
            WatchStatus::PlanToWatch => "plan_to_watch",
        };
        // Plain text: every value here is a fixed word or a number.
        let mut body = format!("status={status}");
        if let Some(n) = new.watched_episodes {
            body += &format!("&num_watched_episodes={n}");
        }
        if let Some(n) = new.score {
            body += &format!("&score={}", n.round() as u32);
        }
        let mut headers = bearer(&self.account.access_token)?;
        headers.insert("Content-Type".into(), "application/x-www-form-urlencoded".into());
        let url = format!("{API}/anime/{}/my_list_status", numeric(id)?);
        self.http.request_text("PUT", &url, Some(&headers), Some(&body)).await?;
        Ok(())
    }

    async fn user_name(&self) -> Result<String, RustStreamError> {
        let v = self.get(&format!("{API}/users/@me")).await?;
        text(&v, "/name").ok_or_else(|| RustStreamError::Parse("MyAnimeList sent no user name".into()))
    }

    async fn library(&self) -> Result<Vec<TrackedTitle>, RustStreamError> {
        let mut all = Vec::new();
        for page in 0..20 {
            let offset = page * 1000;
            let v = self
                .get(&format!("{API}/users/@me/animelist?fields=list_status,num_episodes&limit=1000&offset={offset}&nsfw=true"))
                .await?;
            all.extend(parse_library(&v));
            if text(&v, "/paging/next").is_none() {
                break;
            }
        }
        Ok(all)
    }

    async fn search(&self, query: &str) -> Result<Vec<TrackedTitle>, RustStreamError> {
        let q: String = form_urlencoded::byte_serialize(query.as_bytes()).collect();
        Ok(parse_library(&self.get(&format!("{API}/anime?q={q}&limit=10&fields=num_episodes")).await?))
    }
}
