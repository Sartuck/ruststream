mod anilist;
mod kitsu;
mod mal;
mod simkl;

use std::collections::HashMap;
use std::sync::Arc;

use async_trait::async_trait;
use ruststream_core::error::RustStreamError;
use ruststream_core::models::{SyncIdName, TvType};
use ruststream_storage::{Bookmark, Storage, WatchStatus};
use serde::{Deserialize, Serialize};
use serde_json::Value;

pub use anilist::{parse_anilist_entry, AniListSync};
pub use kitsu::KitsuSync;
pub use mal::MalSync;
pub use simkl::{SimklPin, SimklSync};

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SyncScore {
    pub status: WatchStatus,
    /// 0 to 10
    pub score: Option<f32>,
    pub watched_episodes: Option<u32>,
}

/// A title as a tracker knows it, with the user's entry when it is on their list.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TrackedTitle {
    pub id: String,
    pub title: String,
    pub poster_url: Option<String>,
    pub episodes: Option<u32>,
    pub entry: Option<SyncScore>,
}

/// A signed-in tracker account, stored as JSON in the credentials table.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase", default)]
pub struct Account {
    /// The app registration the user made with the tracker; Kitsu needs none.
    pub client_id: String,
    pub access_token: String,
    pub refresh_token: String,
    /// Unix seconds; 0 = does not expire.
    pub expires_at: i64,
    pub user_name: String,
}

impl Account {
    /// Read an OAuth token response, keeping what it does not repeat.
    pub(crate) fn with_token_response(&self, raw: &str, now: i64) -> Result<Self, RustStreamError> {
        let v = json(raw)?;
        let access_token = text(&v, "/access_token")
            .ok_or_else(|| RustStreamError::Parse("the tracker sent no access token".into()))?;
        Ok(Self {
            access_token,
            refresh_token: text(&v, "/refresh_token").unwrap_or_else(|| self.refresh_token.clone()),
            expires_at: v["expires_in"].as_i64().map_or(0, |secs| now + secs),
            ..self.clone()
        })
    }
}

#[async_trait]
pub trait SyncApi: Send + Sync {
    fn id_name(&self) -> SyncIdName;
    fn name(&self) -> &str;
    fn authorize_url(&self, redirect_uri: &str) -> Option<String>;
    async fn get_status(&self, id: &str) -> Result<Option<SyncScore>, RustStreamError>;
    async fn update_status(&self, id: &str, status: &SyncScore) -> Result<(), RustStreamError>;

    async fn user_name(&self) -> Result<String, RustStreamError> {
        Ok(self.name().to_string())
    }
    /// Everything on the user's list.
    async fn library(&self) -> Result<Vec<TrackedTitle>, RustStreamError> {
        Ok(Vec::new())
    }
    async fn search(&self, _query: &str) -> Result<Vec<TrackedTitle>, RustStreamError> {
        Ok(Vec::new())
    }
}

fn json(raw: &str) -> Result<Value, RustStreamError> {
    serde_json::from_str(raw).map_err(|e| RustStreamError::Parse(e.to_string()))
}

/// The string at a JSON pointer; numbers are accepted because trackers disagree on the type of ids.
fn text(v: &Value, pointer: &str) -> Option<String> {
    match v.pointer(pointer)? {
        Value::String(s) if !s.is_empty() => Some(s.clone()),
        Value::Number(n) => Some(n.to_string()),
        _ => None,
    }
}

/// A count at a JSON pointer; trackers send 0 for "unknown".
fn count(v: &Value, pointer: &str) -> Option<u32> {
    v.pointer(pointer)?.as_u64().filter(|&n| n > 0).map(|n| n as u32)
}

fn score(v: &Value, pointer: &str) -> Option<f32> {
    v.pointer(pointer)?.as_f64().filter(|&n| n > 0.0).map(|n| n as f32)
}

fn items<'a>(v: &'a Value, pointer: &str) -> impl Iterator<Item = &'a Value> {
    v.pointer(pointer).and_then(Value::as_array).into_iter().flatten()
}

fn bearer(token: &str) -> Result<HashMap<String, String>, RustStreamError> {
    if token.is_empty() {
        return Err(RustStreamError::Unsupported("not signed in to this tracker".into()));
    }
    Ok(HashMap::from([("Authorization".into(), format!("Bearer {token}"))]))
}

/// Ids go into request URLs, and providers supply them.
fn numeric(id: &str) -> Result<u64, RustStreamError> {
    id.parse().map_err(|_| RustStreamError::Parse(format!("invalid tracker id `{id}`")))
}

fn form(pairs: &[(&str, &str)]) -> HashMap<String, String> {
    pairs.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect()
}

// --- LocalList ---

pub struct LocalListSync {
    storage: Arc<Storage>,
}

impl LocalListSync {
    pub fn new(storage: Arc<Storage>) -> Self {
        Self { storage }
    }
}

#[async_trait]
impl SyncApi for LocalListSync {
    fn id_name(&self) -> SyncIdName {
        SyncIdName::Simkl
    }

    fn name(&self) -> &str {
        "LocalList"
    }

    fn authorize_url(&self, _redirect_uri: &str) -> Option<String> {
        None
    }

    async fn get_status(&self, id: &str) -> Result<Option<SyncScore>, RustStreamError> {
        let found = self
            .storage
            .list_bookmarks(None)?
            .into_iter()
            .find(|b| b.url == id);
        Ok(found.map(|b| SyncScore {
            status: b.watch_status,
            score: None,
            watched_episodes: None,
        }))
    }

    async fn update_status(&self, id: &str, status: &SyncScore) -> Result<(), RustStreamError> {
        let existing = self
            .storage
            .list_bookmarks(None)?
            .into_iter()
            .find(|b| b.url == id);
        let bm = match existing {
            Some(mut b) => {
                b.watch_status = status.status;
                b
            }
            None => Bookmark {
                url: id.to_string(),
                api_name: "LocalList".into(),
                name: id.to_string(),
                tv_type: TvType::Others,
                poster_url: None,
                watch_status: status.status,
                updated_at: 0,
            },
        };
        self.storage.upsert_bookmark(&bm)
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use super::*;
    use ruststream_http::client::{HttpClient, HttpConfig};
    use ruststream_storage::{Storage, WatchStatus};

    #[test]
    fn anilist_parses_graphql_media_list_entry() {
        let raw = r#"{"data":{"Media":{"mediaListEntry":{"status":"CURRENT","score":8.5,"progress":12}}}}"#;
        let parsed = parse_anilist_entry(raw).unwrap().unwrap();
        assert_eq!(parsed.status, WatchStatus::Watching);
        assert_eq!(parsed.score, Some(8.5));
        assert_eq!(parsed.watched_episodes, Some(12));
    }

    #[test]
    fn mal_builds_oauth_authorize_url() {
        let http = HttpClient::new(HttpConfig::default()).unwrap();
        let mal = MalSync::new(http, Account { client_id: "client-123".into(), ..Default::default() });
        let url = mal.authorize_url("ruststream://auth/mal").unwrap();
        assert!(url.starts_with("https://myanimelist.net/v1/oauth2/authorize?"));
        assert!(url.contains("client_id=client-123"));
        assert!(url.contains("redirect_uri=ruststream%3A%2F%2Fauth%2Fmal"));
    }

    #[test]
    fn token_responses_keep_the_old_refresh_token_when_none_is_sent() {
        let old = Account { refresh_token: "r1".into(), client_id: "c".into(), ..Default::default() };
        let new = old.with_token_response(r#"{"access_token":"a2","expires_in":60}"#, 1000).unwrap();
        assert_eq!((new.access_token.as_str(), new.refresh_token.as_str(), new.expires_at), ("a2", "r1", 1060));
        assert!(old.with_token_response(r#"{"error":"no"}"#, 0).is_err());
    }

    #[test]
    fn reads_each_trackers_library() {
        let a = anilist::parse_library(&json(r#"{"data":{"MediaListCollection":{"lists":[{"entries":[{"status":"PAUSED","score":7,"progress":3,"media":{"id":5,"episodes":12,"title":{"userPreferred":"A"},"coverImage":{"large":"p"}}}]}]}}}"#).unwrap());
        assert_eq!((a[0].id.as_str(), a[0].title.as_str(), a[0].episodes), ("5", "A", Some(12)));
        assert_eq!(a[0].entry.as_ref().unwrap().status, WatchStatus::OnHold);

        let m = mal::parse_library(&json(r#"{"data":[{"node":{"id":1,"title":"M","num_episodes":0,"main_picture":{"medium":"p"}},"list_status":{"status":"plan_to_watch","score":0,"num_episodes_watched":0}}]}"#).unwrap());
        assert_eq!((m[0].episodes, m[0].entry.as_ref().unwrap().score), (None, None));

        let k = kitsu::parse_library(&json(r#"{"data":[{"id":"9","attributes":{"status":"current","progress":2,"ratingTwenty":15},"relationships":{"anime":{"data":{"type":"anime","id":"12"}}}}],"included":[{"type":"anime","id":"12","attributes":{"canonicalTitle":"K","episodeCount":4,"posterImage":{"small":"p"}}}]}"#).unwrap());
        assert_eq!((k[0].id.as_str(), k[0].title.as_str()), ("12", "K"));
        assert_eq!(k[0].entry.as_ref().unwrap().score, Some(7.5));

        let s = simkl::parse_library(&json(r#"{"shows":[{"status":"hold","watched_episodes_count":1,"total_episodes_count":8,"show":{"title":"S","poster":"1/2","ids":{"simkl":3}}}],"movies":[{"status":"completed","user_rating":9,"movie":{"title":"F","ids":{"simkl":4}}}]}"#).unwrap());
        assert_eq!(s.iter().map(|t| t.id.as_str()).collect::<Vec<_>>(), ["shows:3", "movies:4"]);
        assert_eq!(s[1].entry.as_ref().unwrap().status, WatchStatus::Completed);
    }

    #[tokio::test]
    async fn local_list_sync_reads_and_writes_storage() {
        let store = Arc::new(Storage::open_in_memory().unwrap());
        let local = LocalListSync::new(store.clone());

        local
            .update_status(
                "https://mock.test/anime/1",
                &SyncScore {
                    status: WatchStatus::Completed,
                    score: Some(9.0),
                    watched_episodes: Some(24),
                },
            )
            .await
            .unwrap();

        let got = local.get_status("https://mock.test/anime/1").await.unwrap().unwrap();
        assert_eq!(got.status, WatchStatus::Completed);
        assert_eq!(store.list_bookmarks(Some(WatchStatus::Completed)).unwrap().len(), 1);
    }
}
