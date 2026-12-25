//! Signing in to list trackers and keeping them up to date.
use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use ruststream_core::error::RustStreamError;
use ruststream_core::models::SyncIdName;
use ruststream_http::client::HttpClient;
use ruststream_storage::{Storage, WatchStatus};
use ruststream_sync::{
    Account, AniListSync, KitsuSync, MalSync, SimklPin, SimklSync, SyncApi, SyncScore, TrackedTitle,
};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

use crate::unix_now;

/// Where MyAnimeList sends the browser after sign-in; the user registers this address with it.
pub const MAL_REDIRECT: &str = "http://127.0.0.1:47821/";
/// AniList shows the token on this page for the user to copy.
pub const ANILIST_REDIRECT: &str = "https://anilist.co/api/v2/oauth/pin";
const SIGN_IN_TIME: Duration = Duration::from_secs(300);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Tracker {
    AniList,
    MyAnimeList,
    Kitsu,
    Simkl,
}

impl Tracker {
    pub const ALL: [Self; 4] = [Self::AniList, Self::MyAnimeList, Self::Kitsu, Self::Simkl];

    pub fn label(self) -> &'static str {
        match self {
            Self::AniList => "AniList",
            Self::MyAnimeList => "MyAnimeList",
            Self::Kitsu => "Kitsu",
            Self::Simkl => "Simkl",
        }
    }

    pub fn from_label(label: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|t| t.label() == label)
    }

    fn id_name(self) -> SyncIdName {
        match self {
            Self::AniList => SyncIdName::AniList,
            Self::MyAnimeList => SyncIdName::MyAnimeList,
            Self::Kitsu => SyncIdName::Kitsu,
            Self::Simkl => SyncIdName::Simkl,
        }
    }
}

#[derive(Clone)]
pub struct Trackers {
    http: HttpClient,
    storage: Arc<Storage>,
}

impl Trackers {
    pub(crate) fn new(http: HttpClient, storage: Arc<Storage>) -> Self {
        Self { http, storage }
    }

    pub fn account(&self, tracker: Tracker) -> Option<Account> {
        let raw = self.storage.get_credential(tracker.label()).ok()??;
        serde_json::from_str(&raw).ok().filter(|a: &Account| !a.access_token.is_empty())
    }

    fn save(&self, tracker: Tracker, account: &Account) -> Result<(), RustStreamError> {
        let raw = serde_json::to_string(account).map_err(|e| RustStreamError::Parse(e.to_string()))?;
        self.storage.set_credential(tracker.label(), &raw)
    }

    pub fn sign_out(&self, tracker: Tracker) -> Result<(), RustStreamError> {
        self.save(tracker, &Account::default())
    }

    fn client(&self, tracker: Tracker, account: Account) -> Box<dyn SyncApi> {
        let http = self.http.clone();
        match tracker {
            Tracker::AniList => Box::new(AniListSync::new(http, account)),
            Tracker::MyAnimeList => Box::new(MalSync::new(http, account)),
            Tracker::Kitsu => Box::new(KitsuSync::new(http, account)),
            Tracker::Simkl => Box::new(SimklSync::new(http, account)),
        }
    }

    /// A client for a signed-in account, with its token renewed when it is about to expire.
    async fn signed_in(&self, tracker: Tracker) -> Result<Box<dyn SyncApi>, RustStreamError> {
        let mut account = self
            .account(tracker)
            .ok_or_else(|| RustStreamError::Unsupported(format!("not signed in to {}", tracker.label())))?;
        let now = unix_now();
        if account.expires_at != 0 && account.expires_at < now + 300 {
            let renewed = match tracker {
                Tracker::MyAnimeList => MalSync::new(self.http.clone(), account.clone()).refresh(now).await?,
                Tracker::Kitsu => KitsuSync::new(self.http.clone(), account.clone()).refresh(now).await?,
                _ => {
                    return Err(RustStreamError::Unsupported(format!(
                        "the {} sign-in has expired, sign in again",
                        tracker.label()
                    )))
                }
            };
            self.save(tracker, &renewed)?;
            account = renewed;
        }
        Ok(self.client(tracker, account))
    }

    async fn finish(&self, tracker: Tracker, mut account: Account) -> Result<String, RustStreamError> {
        // Asking for the name proves that the token works before it is stored.
        account.user_name = self.client(tracker, account.clone()).user_name().await?;
        self.save(tracker, &account)?;
        Ok(account.user_name)
    }

    pub fn anilist_url(&self, client_id: &str) -> Option<String> {
        let account = Account { client_id: client_id.trim().into(), ..Default::default() };
        AniListSync::new(self.http.clone(), account).authorize_url(ANILIST_REDIRECT)
    }

    pub async fn sign_in_anilist(&self, client_id: &str, token: &str) -> Result<String, RustStreamError> {
        let account = Account {
            client_id: client_id.trim().into(),
            access_token: token.trim().into(),
            ..Default::default()
        };
        self.finish(Tracker::AniList, account).await
    }

    pub async fn sign_in_kitsu(&self, email: &str, password: &str) -> Result<String, RustStreamError> {
        let account = KitsuSync::login(&self.http, email.trim(), password, unix_now()).await?;
        self.finish(Tracker::Kitsu, account).await
    }

    /// Listen for the browser's return first, then have `open` show the sign-in page.
    pub async fn sign_in_mal(&self, client_id: &str, open: impl FnOnce(&str)) -> Result<String, RustStreamError> {
        let account = Account { client_id: client_id.trim().into(), ..Default::default() };
        let state = random_token()?;
        let client = MalSync::new(self.http.clone(), account).with_verifier(random_token()?);
        let url = client
            .authorize_url(MAL_REDIRECT)
            .ok_or_else(|| RustStreamError::Unsupported("enter the client ID first".into()))?;
        let listener = TcpListener::bind("127.0.0.1:47821")
            .await
            .map_err(|e| RustStreamError::Network(format!("could not wait for the browser: {e}")))?;
        open(&format!("{url}&state={state}"));
        let code = tokio::time::timeout(SIGN_IN_TIME, wait_for_code(listener, &state))
            .await
            .map_err(|_| RustStreamError::ErrorLoading("sign-in was not finished in time".into()))??;
        let account = client.finish_login(&code, MAL_REDIRECT, unix_now()).await?;
        self.finish(Tracker::MyAnimeList, account).await
    }

    /// `show` receives the code that the user confirms on Simkl's site.
    pub async fn sign_in_simkl(&self, client_id: &str, show: impl FnOnce(&SimklPin)) -> Result<String, RustStreamError> {
        let account = Account { client_id: client_id.trim().into(), ..Default::default() };
        let client = SimklSync::new(self.http.clone(), account);
        let pin = client.start_login().await?;
        show(&pin);
        let deadline = tokio::time::Instant::now() + SIGN_IN_TIME;
        while tokio::time::Instant::now() < deadline {
            tokio::time::sleep(Duration::from_secs(5)).await;
            if let Some(account) = client.poll_login(&pin.code).await? {
                return self.finish(Tracker::Simkl, account).await;
            }
        }
        Err(RustStreamError::ErrorLoading("sign-in was not finished in time".into()))
    }

    pub async fn library(&self, tracker: Tracker) -> Result<Vec<TrackedTitle>, RustStreamError> {
        self.signed_in(tracker).await?.library().await
    }

    pub async fn search(&self, tracker: Tracker, query: &str) -> Result<Vec<TrackedTitle>, RustStreamError> {
        self.signed_in(tracker).await?.search(query).await
    }

    fn link_key(tracker: Tracker, media_url: &str) -> String {
        format!("track:{}:{media_url}", tracker.label())
    }

    /// Remember which entry of a tracker a title belongs to, for providers that do not say.
    pub fn link(&self, tracker: Tracker, media_url: &str, id: &str) -> Result<(), RustStreamError> {
        self.storage.set_setting(&Self::link_key(tracker, media_url), id)
    }

    pub async fn find_id(
        &self,
        tracker: Tracker,
        media_url: &str,
        ids: &HashMap<SyncIdName, String>,
    ) -> Result<Option<String>, RustStreamError> {
        if let Some(id) = self.storage.get_setting(&Self::link_key(tracker, media_url))?.filter(|s| !s.is_empty()) {
            return Ok(Some(id));
        }
        if let Some(id) = ids.get(&tracker.id_name()) {
            return Ok(Some(id.clone()));
        }
        match tracker {
            Tracker::MyAnimeList => self.mal_id(ids).await,
            Tracker::AniList => match ids.get(&SyncIdName::MyAnimeList) {
                Some(mal) => AniListSync::id_from_mal(&self.http, mal).await,
                None => Ok(None),
            },
            Tracker::Kitsu => match self.mal_id(ids).await? {
                Some(mal) => KitsuSync::id_from_mal(&self.http, &mal).await,
                None => Ok(None),
            },
            Tracker::Simkl => Ok(None),
        }
    }

    pub(crate) async fn mal_id(&self, ids: &HashMap<SyncIdName, String>) -> Result<Option<String>, RustStreamError> {
        match (ids.get(&SyncIdName::MyAnimeList), ids.get(&SyncIdName::AniList)) {
            (Some(mal), _) => Ok(Some(mal.clone())),
            (None, Some(anilist)) => AniListSync::mal_from_id(&self.http, anilist).await,
            _ => Ok(None),
        }
    }

    pub async fn status(&self, tracker: Tracker, id: &str) -> Result<Option<SyncScore>, RustStreamError> {
        self.signed_in(tracker).await?.get_status(id).await
    }

    pub async fn update(&self, tracker: Tracker, id: &str, score: &SyncScore) -> Result<(), RustStreamError> {
        self.signed_in(tracker).await?.update_status(id, score).await
    }

    /// Tell every signed-in tracker that an episode was watched. Progress never goes backwards.
    pub async fn watched(&self, media_url: &str, ids: &HashMap<SyncIdName, String>, episode: u32, total: Option<u32>) {
        for tracker in Tracker::ALL.into_iter().filter(|t| self.account(*t).is_some()) {
            let res = async {
                let Some(id) = self.find_id(tracker, media_url, ids).await? else { return Ok(()) };
                let current = self.status(tracker, &id).await?;
                match next_progress(current, episode, total) {
                    Some(next) => self.update(tracker, &id, &next).await,
                    None => Ok(()),
                }
            };
            if let Err(e) = res.await {
                eprintln!("{} was not updated: {e}", tracker.label());
            }
        }
    }
}

fn next_progress(current: Option<SyncScore>, episode: u32, total: Option<u32>) -> Option<SyncScore> {
    let seen = current.as_ref().and_then(|c| c.watched_episodes).unwrap_or(0);
    let finished = current.as_ref().is_some_and(|c| c.status == WatchStatus::Completed);
    if finished || episode <= seen {
        return None;
    }
    let status = if total == Some(episode) { WatchStatus::Completed } else { WatchStatus::Watching };
    Some(SyncScore { status, score: current.and_then(|c| c.score), watched_episodes: Some(episode) })
}

pub(crate) fn random_token() -> Result<String, RustStreamError> {
    let mut bytes = [0u8; 32];
    getrandom::getrandom(&mut bytes).map_err(|e| RustStreamError::ErrorLoading(e.to_string()))?;
    Ok(bytes.iter().map(|b| format!("{b:02x}")).collect())
}

/// Serve the redirect until it brings the code for this sign-in.
async fn wait_for_code(listener: TcpListener, state: &str) -> Result<String, RustStreamError> {
    let net = |e: std::io::Error| RustStreamError::Network(e.to_string());
    loop {
        let (mut conn, _) = listener.accept().await.map_err(net)?;
        let mut buf = vec![0u8; 8192];
        let read = tokio::time::timeout(Duration::from_secs(5), conn.read(&mut buf)).await;
        let Ok(Ok(n)) = read else { continue };
        let request = String::from_utf8_lossy(&buf[..n]).into_owned();
        let answer = parse_redirect(&request, state);
        let text = match &answer {
            Some(Ok(_)) => "Signed in. You can close this page and return to RustStream.",
            Some(Err(_)) => "Sign-in was refused. You can close this page.",
            None => "This is not the sign-in RustStream is waiting for.",
        };
        let page = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: text/plain; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{text}",
            text.len()
        );
        let _ = conn.write_all(page.as_bytes()).await;
        if let Some(answer) = answer {
            return answer;
        }
    }
}

/// `None` for any request that does not carry this sign-in's `state`.
fn parse_redirect(request: &str, state: &str) -> Option<Result<String, RustStreamError>> {
    let query = request.strip_prefix("GET /?")?.split_whitespace().next()?;
    let params: HashMap<String, String> = url::form_urlencoded::parse(query.as_bytes()).into_owned().collect();
    if params.get("state").map(String::as_str) != Some(state) {
        return None;
    }
    Some(params.get("code").cloned().ok_or_else(|| {
        RustStreamError::ErrorLoading(params.get("error").cloned().unwrap_or_else(|| "sign-in was refused".into()))
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn redirect_needs_the_right_state() {
        let get = |q: &str| parse_redirect(&format!("GET /?{q} HTTP/1.1\r\nHost: x\r\n"), "s1");
        assert_eq!(get("code=a%2Bb&state=s1").unwrap().unwrap(), "a+b");
        assert!(get("code=a&state=other").is_none());
        assert!(get("code=a").is_none());
        assert!(get("error=access_denied&state=s1").unwrap().is_err());
        assert!(parse_redirect("GET /favicon.ico HTTP/1.1", "s1").is_none());
    }

    #[test]
    fn progress_only_moves_forward() {
        let at = |n, status| Some(SyncScore { status, score: Some(8.0), watched_episodes: Some(n) });
        assert!(next_progress(at(5, WatchStatus::Watching), 5, None).is_none());
        assert!(next_progress(at(3, WatchStatus::Completed), 4, None).is_none());
        let next = next_progress(at(11, WatchStatus::Watching), 12, Some(12)).unwrap();
        assert_eq!((next.status, next.score), (WatchStatus::Completed, Some(8.0)));
        assert_eq!(next_progress(None, 1, Some(12)).unwrap().status, WatchStatus::Watching);
    }
}
