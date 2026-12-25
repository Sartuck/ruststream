//! Cloudflare challenges: the user solves them once in a window, the host reuses the session.

use std::collections::HashMap;
use std::net::IpAddr;
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

use ruststream_http::client::ProviderSession;
use url::{Host, Url};

use crate::ChallengeSolver;

// The user just closed the window, or the site blocks us despite clearance: do not nag.
const ASK_AGAIN_AFTER: Duration = Duration::from_secs(60);
/// Added to `load_links_timeout()` so the user's window fits inside the caller's timeout.
pub(crate) const SOLVE_ALLOWANCE: Duration = Duration::from_secs(180);

struct Site {
    session: Option<ProviderSession>,
    asked_at: Instant,
}

/// The app's one challenge solver and the sessions it produced, shared by all providers.
#[derive(Default)]
pub struct Challenges {
    solver: OnceLock<Arc<dyn ChallengeSolver>>,
    sites: std::sync::Mutex<HashMap<String, Site>>,
    window: tokio::sync::Mutex<()>,
}

/// Host a session may be stored for and sent to. Plain http only for loopback IPs.
fn session_host(url: &str) -> Option<String> {
    let url = Url::parse(url).ok()?;
    let loopback = match url.host()? {
        Host::Ipv4(ip) => IpAddr::V4(ip).is_loopback(),
        Host::Ipv6(ip) => IpAddr::V6(ip).is_loopback(),
        Host::Domain(_) => false,
    };
    (url.scheme() == "https" || (url.scheme() == "http" && loopback))
        .then(|| url.host_str().map(str::to_ascii_lowercase))
        .flatten()
}

impl Challenges {
    pub fn with_solver(solver: Arc<dyn ChallengeSolver>) -> Self {
        let challenges = Self::default();
        challenges.set_solver(solver);
        challenges
    }

    /// The first solver set stays.
    pub fn set_solver(&self, solver: Arc<dyn ChallengeSolver>) {
        let _ = self.solver.set(solver);
    }

    pub fn session_for(&self, url: &str) -> Option<ProviderSession> {
        let host = session_host(url)?;
        self.sites.lock().unwrap().get(&host)?.session.clone()
    }

    /// Ask the user to clear the challenge on `url`, hit by a request started at `since`.
    /// True means the caller should retry.
    pub async fn clear(self: &Arc<Self>, url: &str, since: Instant) -> bool {
        let (Some(host), Some(solver)) = (session_host(url), self.solver.get().cloned()) else {
            return false;
        };
        let (this, url) = (Arc::clone(self), url.to_string());
        // Spawned so a caller's timeout does not close the window on the user or lose the session.
        tokio::spawn(async move {
            let _window = this.window.lock().await;
            let known = this
                .sites
                .lock()
                .unwrap()
                .get(&host)
                .map(|s| (s.asked_at, s.session.is_some()));
            if let Some((asked_at, solved)) = known {
                if asked_at > since {
                    return solved;
                }
                if asked_at.elapsed() < ASK_AGAIN_AFTER {
                    return false;
                }
            }
            let session = solver
                .solve(&url)
                .await
                .map_err(|e| eprintln!("challenge not solved: {e}"))
                .ok();
            let solved = session.is_some();
            let site = Site { session, asked_at: Instant::now() };
            this.sites.lock().unwrap().insert(host, site);
            solved
        })
        .await
        .unwrap_or(false)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::declarative::{DeclarativeProvider, DeclarativeSpec};
    use crate::{execute_host_http, HostHttpPolicy, WasmPlugin};
    use async_trait::async_trait;
    use ruststream_core::api::MainApi;
    use ruststream_core::error::RustStreamError;
    use ruststream_http::client::{HttpClient, HttpConfig};
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    #[derive(Default)]
    struct Solver {
        calls: AtomicUsize,
        fail: bool,
        delay: Duration,
    }

    #[async_trait]
    impl ChallengeSolver for Solver {
        async fn solve(&self, _url: &str) -> Result<ProviderSession, RustStreamError> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            tokio::time::sleep(self.delay).await;
            if self.fail {
                return Err(RustStreamError::Unsupported("closed".into()));
            }
            Ok(ProviderSession {
                user_agent: "SolverUA/1.0".into(),
                cookies: HashMap::from([("cf_clearance".into(), "ok".into())]),
            })
        }
    }

    /// Answers every connection with `respond(lowercased request)`.
    async fn serve(respond: impl Fn(&str) -> String + Send + 'static) -> std::net::SocketAddr {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            while let Ok((mut sock, _)) = listener.accept().await {
                let mut buf = [0u8; 2048];
                let n = sock.read(&mut buf).await.unwrap_or(0);
                let resp = respond(&String::from_utf8_lossy(&buf[..n]).to_ascii_lowercase());
                let _ = sock.write_all(resp.as_bytes()).await;
            }
        });
        addr
    }

    fn ok(body: &str) -> String {
        format!(
            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        )
    }

    fn gated(req: &str, body: &str) -> String {
        if req.contains("cf_clearance=ok") && req.contains("user-agent: solverua/1.0") {
            ok(body)
        } else {
            "HTTP/1.1 403 Forbidden\r\ncf-mitigated: challenge\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".into()
        }
    }

    const HITS: &str = r#"[{"name":"Cleared","url":"https://h.test/1","apiName":"Cf","type":"Movie"}]"#;

    async fn wasm_plugin(solver: Arc<Solver>) -> WasmPlugin {
        let addr = serve(|req| gated(req, HITS)).await;
        let url = format!("http://{addr}/search?q=secret");
        let info = r#"{"name":"Cf","mainUrl":"https://h.test","lang":"en","supportedTypes":["Movie"],"hasMainPage":false}"#;
        let wat_src = format!(
            r#"(module
                (import "env" "host_http_get" (func $get (param i32 i32) (result i64)))
                (memory (export "memory") 1)
                (data (i32.const 1024) "{info_escaped}")
                (data (i32.const 2048) "{url}")
                (func (export "alloc") (param i32) (result i32) (i32.const 4096))
                (func (export "rs_info") (result i64)
                    (i64.or (i64.shl (i64.const 1024) (i64.const 32)) (i64.const {info_len})))
                (func (export "rs_search") (param i32 i32) (result i64)
                    (call $get (i32.const 2048) (i32.const {url_len})))
                (func (export "rs_load_links_stream") (param i32 i32) (result i32)
                    (i64.ne (call $get (i32.const 2048) (i32.const {url_len})) (i64.const 0)))
            )"#,
            info_escaped = info.replace('"', "\\\""),
            info_len = info.len(),
            url_len = url.len(),
        );
        WasmPlugin::from_bytes_async_with_solver(
            &wat::parse_str(&wat_src).unwrap(),
            HttpClient::new(HttpConfig::default()).unwrap(),
            HostHttpPolicy::permissive_for_tests(),
            Arc::new(Challenges::with_solver(solver)),
        )
        .await
        .unwrap()
    }

    #[tokio::test]
    async fn wasm_search_is_retried_after_the_user_clears_the_challenge() {
        let solver = Arc::new(Solver::default());
        let plugin = wasm_plugin(solver.clone()).await;
        assert_eq!(plugin.search("x", 1).await.unwrap()[0].name, "Cleared");
        assert_eq!(plugin.search("x", 1).await.unwrap()[0].name, "Cleared");
        assert_eq!(solver.calls.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn wasm_stream_is_retried_after_the_user_clears_the_challenge() {
        let solver = Arc::new(Solver::default());
        let plugin = wasm_plugin(solver.clone()).await;
        let (sink, _rx) = tokio::sync::mpsc::channel(8);
        plugin.load_links_stream("x", sink).await.unwrap();
        assert_eq!(solver.calls.load(Ordering::SeqCst), 1);
        assert!(plugin.load_links_timeout().unwrap() >= crate::DEFAULT_LOAD_LINKS_DEADLINE + SOLVE_ALLOWANCE);
    }

    #[tokio::test]
    async fn failed_solve_is_reported_and_not_asked_again_at_once() {
        let solver = Arc::new(Solver { fail: true, ..Default::default() });
        let plugin = wasm_plugin(solver.clone()).await;
        for _ in 0..2 {
            let err = plugin.search("x", 1).await.unwrap_err();
            assert!(matches!(err, RustStreamError::CloudflareChallenge(_)), "{err}");
            assert!(!err.to_string().contains("secret"), "{err}");
        }
        assert_eq!(solver.calls.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn solving_may_take_longer_than_the_call_deadline() {
        let solver = Arc::new(Solver { delay: Duration::from_millis(600), ..Default::default() });
        let plugin = wasm_plugin(solver).await.with_deadline(Duration::from_millis(300));
        assert_eq!(plugin.search("x", 1).await.unwrap()[0].name, "Cleared");
    }

    #[tokio::test]
    async fn session_does_not_follow_a_redirect_to_another_host() {
        let seen = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
        let log = seen.clone();
        let addr = serve(move |req| {
            log.lock().unwrap().push(req.to_string());
            if req.starts_with("get /start") {
                let host = req.split("host: 127.0.0.1:").nth(1).unwrap();
                let port = host.split('\r').next().unwrap();
                format!("HTTP/1.1 302 Found\r\nLocation: http://localhost:{port}/next\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
            } else {
                ok("done")
            }
        })
        .await;
        let challenges = Arc::new(Challenges::with_solver(Arc::new(Solver::default())));
        let url = format!("http://{addr}/start");
        assert!(challenges.clear(&url, Instant::now()).await);
        let policy = HostHttpPolicy::permissive_for_tests();
        let body = execute_host_http(&policy, &challenges, "GET", &url, None, None, None).await;
        assert_eq!(body.unwrap(), "done");
        let seen = seen.lock().unwrap();
        assert!(seen[0].contains("cf_clearance=ok"));
        assert!(!seen[1].contains("cf_clearance"));
    }

    #[test]
    fn sessions_are_never_kept_for_plain_http_hosts() {
        assert_eq!(session_host("https://Example.test/a").as_deref(), Some("example.test"));
        assert!(session_host("http://example.test/").is_none());
        assert!(session_host("http://localhost/").is_none());
        assert!(session_host("http://[::1]:8/").is_some());
    }

    #[tokio::test]
    async fn declarative_search_is_retried_after_the_user_clears_the_challenge() {
        let addr = serve(|req| gated(req, r#"<div class="card"><a href="/d/1">Cleared</a></div>"#)).await;
        let spec = DeclarativeSpec::from_json(&format!(
            r#"{{"schemaVersion":1,"name":"Cf","mainUrl":"http://{addr}","lang":"en","search":{{
                "urlTemplate":"{{mainUrl}}/s?q={{query}}","itemSelector":".card","nameSelector":"a","urlSelector":"a"}}}}"#
        ))
        .unwrap();
        let solver = Arc::new(Solver::default());
        let http = HttpClient::new(HttpConfig { use_system_proxy: false, ..Default::default() }).unwrap();
        let prov = DeclarativeProvider::from_spec(spec, http)
            .unwrap()
            .with_challenges(Arc::new(Challenges::with_solver(solver.clone())));
        assert_eq!(prov.search("x", 1).await.unwrap()[0].name, "Cleared");
        assert_eq!(prov.search("x", 1).await.unwrap()[0].name, "Cleared");
        assert_eq!(solver.calls.load(Ordering::SeqCst), 1);
    }
}
