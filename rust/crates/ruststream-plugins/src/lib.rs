mod challenge;
pub mod cs3_android;
pub mod declarative;
mod site_clone;

pub use challenge::Challenges;

use std::collections::HashMap;
use std::net::{IpAddr, SocketAddr};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use async_trait::async_trait;
use base64::Engine as _;
use reqwest::header::{HeaderMap, HeaderName, HeaderValue};
use ruststream_core::api::{LinkEvent, LinkSink, MainApi, MainPageRequest, ProviderInfo};
use ruststream_core::error::RustStreamError;
use ruststream_core::models::{
    ExtractorLink, HomePageResponse, LoadResponse, SearchResponse, SubtitleFile, TvType, SiteClone,
};
use ruststream_core::registry::ApiHolder;
use ruststream_http::client::{is_cloudflare_challenge, HttpClient, HttpConfig, ProviderSession};
use scraper::{Html, Selector};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tokio::sync::Mutex;
use url::Url;
use wasmtime::{
    Caller, Config, Engine, Instance, Linker, Memory, Module, Store, StoreLimits,
    StoreLimitsBuilder, TypedFunc,
};

pub const ABI_VERSION: u32 = 2;
pub const MAX_GUEST_IO_BYTES: usize = 8 * 1024 * 1024;
pub const DEFAULT_CALL_DEADLINE: Duration = Duration::from_secs(15);
pub const DEFAULT_LOAD_LINKS_DEADLINE: Duration = Duration::from_secs(120);
pub const DEFAULT_MAX_MEMORY_BYTES: usize = 32 * 1024 * 1024;
const MAX_CHALLENGE_RUNS: u32 = 3;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase", default)]
pub struct RepoManifest {
    pub name: String,
    pub description: Option<String>,
    pub manifest_version: u32,
    pub plugin_lists: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase", default)]
pub struct PluginPermissions {
    pub allowed_domains: Vec<String>,
    pub media_domains: Vec<String>,
    pub allow_cookies: bool,
    pub allow_storage: bool,
    pub allow_challenge_solver: bool,
    pub allow_lan: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase", default)]
pub struct PluginEntry {
    pub name: String,
    pub internal_name: String,
    pub version: u32,
    pub url: String,
    pub sha256: Option<String>,
    pub description: Option<String>,
    pub authors: Vec<String>,
    pub language: Option<String>,
    pub tv_types: Vec<TvType>,
    pub icon_url: Option<String>,
    pub status: i32,
    pub permissions: PluginPermissions,
    /// Repository this entry was fetched from; set by the app, never by the manifest.
    #[serde(skip_deserializing, skip_serializing_if = "String::is_empty")]
    pub repo: String,
}

/// Compute lowercase hex SHA-256 digest of a byte slice.
pub fn sha256_hex(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    let mut out = String::with_capacity(digest.len() * 2);
    for byte in digest {
        out.push_str(&format!("{byte:02x}"));
    }
    out
}

/// Check plugin bytes against the digest from the plugin manifest.
pub fn verify_sha256(bytes: &[u8], expected_sha256: &str) -> Result<(), RustStreamError> {
    let expected = expected_sha256.trim();
    if expected.len() != 64 || !expected.chars().all(|c| c.is_ascii_hexdigit()) {
        return Err(RustStreamError::ErrorLoading(
            "invalid or missing sha256 digest in plugin manifest".into(),
        ));
    }
    let actual = sha256_hex(bytes);
    if !actual.eq_ignore_ascii_case(expected) {
        return Err(RustStreamError::ErrorLoading(format!(
            "plugin sha256 mismatch: expected {expected}, got {actual}"
        )));
    }
    Ok(())
}

/// File stem used on disk for a plugin's `internal_name`.
pub fn safe_plugin_name(internal_name: &str) -> String {
    internal_name
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || *c == '_' || *c == '-')
        .collect()
}

/// Normalize a GitHub repo URL (e.g. `https://github.com/owner/repo`) into raw `repo.json` candidate URLs.
pub fn resolve_repo_url_candidates(url: &str) -> Vec<String> {
    let trimmed = url.trim().trim_end_matches('/');
    let normalized = if trimmed.starts_with("github.com/") || trimmed.starts_with("raw.githubusercontent.com/") {
        format!("https://{trimmed}")
    } else {
        trimmed.to_string()
    };
    if let Some(rest) = normalized.strip_prefix("https://github.com/") {
        let parts: Vec<&str> = rest.split('/').collect();
        if parts.len() >= 2 && !parts[0].is_empty() && !parts[1].is_empty() {
            let owner = parts[0];
            let repo = parts[1].strip_suffix(".git").unwrap_or(parts[1]);
            if parts.len() >= 4 && (parts[2] == "blob" || parts[2] == "raw") {
                let branch = parts[3];
                let sub = parts[4..].join("/");
                if !sub.is_empty() {
                    let raw = format!("https://raw.githubusercontent.com/{owner}/{repo}/{branch}/{sub}");
                    return vec![raw];
                }
            }
            let mut candidates = Vec::new();
            if parts.len() >= 4 && parts[2] == "tree" && !parts[3].is_empty() {
                candidates.push(format!(
                    "https://raw.githubusercontent.com/{owner}/{repo}/{}/repo.json",
                    parts[3]
                ));
            }
            for branch in ["builds", "master", "main"] {
                let c = format!("https://raw.githubusercontent.com/{owner}/{repo}/{branch}/repo.json");
                if !candidates.contains(&c) {
                    candidates.push(c);
                }
            }
            return candidates;
        }
    }
    vec![normalized]
}

/// Manages extension repositories and installed `.wasm` plugins on disk.
pub struct PluginManager {
    dir: PathBuf,
    challenges: Arc<Challenges>,
}

impl PluginManager {
    pub fn new(dir: impl AsRef<Path>) -> Result<Self, RustStreamError> {
        let dir = dir.as_ref().to_path_buf();
        std::fs::create_dir_all(&dir)
            .map_err(|e| RustStreamError::ErrorLoading(format!("create plugins dir: {e}")))?;
        Ok(Self { dir, challenges: Arc::default() })
    }

    pub fn with_challenges(mut self, challenges: Arc<Challenges>) -> Self {
        self.challenges = challenges;
        self
    }

    pub async fn fetch_repo(
        &self,
        http: &HttpClient,
        url: &str,
    ) -> Result<RepoManifest, RustStreamError> {
        let body = http.get_text(url, None).await?;
        serde_json::from_str(&body).map_err(|e| RustStreamError::Parse(e.to_string()))
    }

    pub async fn fetch_repo_smart(
        &self,
        http: &HttpClient,
        url: &str,
    ) -> Result<RepoManifest, RustStreamError> {
        let candidates = resolve_repo_url_candidates(url);
        let mut set = tokio::task::JoinSet::new();
        for (idx, candidate) in candidates.iter().cloned().enumerate() {
            let http = http.clone();
            set.spawn(async move {
                let res = tokio::time::timeout(Duration::from_secs(15), async {
                    let body = http.get_text(&candidate, None).await?;
                    serde_json::from_str::<RepoManifest>(&body)
                        .map_err(|e| RustStreamError::Parse(e.to_string()))
                })
                .await
                .unwrap_or_else(|_| Err(RustStreamError::Network("repo request timed out".into())));
                (idx, candidate, res)
            });
        }
        let mut results: Vec<(usize, String, Result<RepoManifest, RustStreamError>)> = Vec::new();
        while let Some(joined) = set.join_next().await {
            if let Ok(item) = joined {
                results.push(item);
            }
        }
        results.sort_by_key(|(idx, _, _)| *idx);
        let mut last_err = RustStreamError::Parse("no repo URL candidates".into());
        for (_, candidate, res) in results {
            match res {
                Ok(mut repo) => {
                    if let Ok(base) = Url::parse(&candidate) {
                        for list_url in &mut repo.plugin_lists {
                            if Url::parse(list_url).is_err() {
                                if let Ok(joined) = base.join(list_url) {
                                    *list_url = joined.to_string();
                                }
                            }
                        }
                    }
                    return Ok(repo);
                }
                Err(e) => last_err = e,
            }
        }
        Err(last_err)
    }

    pub async fn fetch_plugin_list(
        &self,
        http: &HttpClient,
        url: &str,
    ) -> Result<Vec<PluginEntry>, RustStreamError> {
        let body = http.get_text(url, None).await?;
        let mut entries: Vec<PluginEntry> =
            serde_json::from_str(&body).map_err(|e| RustStreamError::Parse(e.to_string()))?;
        if let Ok(base) = Url::parse(url) {
            for entry in &mut entries {
                if !entry.url.is_empty() && Url::parse(&entry.url).is_err() {
                    if let Ok(joined) = base.join(&entry.url) {
                        entry.url = joined.to_string();
                    }
                }
            }
        }
        Ok(entries)
    }

    /// Install raw plugin bytes without hash verification (for local dev/testing only).
    pub fn install_bytes(&self, internal_name: &str, bytes: &[u8]) -> Result<PathBuf, RustStreamError> {
        if safe_plugin_name(internal_name).is_empty() {
            return Err(RustStreamError::ErrorLoading(format!(
                "plugin name `{internal_name}` has no usable characters (a-z, 0-9, _, -)"
            )));
        }
        let path = self.plugin_path_ext(internal_name, "wasm");
        std::fs::write(&path, bytes)
            .map_err(|e| RustStreamError::ErrorLoading(format!("write plugin: {e}")))?;
        Ok(path)
    }

    /// Verify SHA-256 digest before writing plugin bytes to disk.
    pub fn install_bytes_verified(
        &self,
        internal_name: &str,
        bytes: &[u8],
        expected_sha256: &str,
    ) -> Result<PathBuf, RustStreamError> {
        verify_sha256(bytes, expected_sha256)?;
        self.install_bytes(internal_name, bytes)
    }

    /// Verify SHA-256 and install a `.cs3` plugin on Android only.
    pub fn install_cs3_bytes_verified(
        &self,
        internal_name: &str,
        bytes: &[u8],
        expected_sha256: &str,
    ) -> Result<PathBuf, RustStreamError> {
        if !cs3_android::cs3_supported_on_platform() {
            return Err(RustStreamError::Unsupported(
                ".cs3 plugins are only supported on Android".into(),
            ));
        }
        verify_sha256(bytes, expected_sha256)?;
        let path = self.plugin_path_ext(internal_name, "cs3");
        std::fs::write(&path, bytes)
            .map_err(|e| RustStreamError::ErrorLoading(format!("write cs3 plugin: {e}")))?;
        Ok(path)
    }

    /// Persist plugin permissions beside the plugin binary so `load_all` enforces them on restart.
    pub fn save_permissions(
        &self,
        internal_name: &str,
        perms: &PluginPermissions,
    ) -> Result<PathBuf, RustStreamError> {
        let path = self.plugin_path_ext(internal_name, "permissions.json");
        let json = serde_json::to_string_pretty(perms)
            .map_err(|e| RustStreamError::ErrorLoading(format!("serialize permissions: {e}")))?;
        std::fs::write(&path, json)
            .map_err(|e| RustStreamError::ErrorLoading(format!("write permissions: {e}")))?;
        Ok(path)
    }

    pub fn load_permissions(&self, internal_name: &str) -> Option<PluginPermissions> {
        let path = self.plugin_path_ext(internal_name, "permissions.json");
        let json = std::fs::read_to_string(&path).ok()?;
        serde_json::from_str(&json).ok()
    }

    pub fn uninstall(&self, internal_name: &str) -> Result<(), RustStreamError> {
        for ext in ["wasm", "cs3", "permissions.json", "provider.json"] {
            let path = self.plugin_path_ext(internal_name, ext);
            if path.exists() {
                std::fs::remove_file(&path)
                    .map_err(|e| RustStreamError::ErrorLoading(format!("remove plugin: {e}")))?;
            }
        }
        Ok(())
    }

    pub fn list_installed(&self) -> Result<Vec<String>, RustStreamError> {
        let mut names = Vec::new();
        for entry in std::fs::read_dir(&self.dir)
            .map_err(|e| RustStreamError::ErrorLoading(format!("read plugins dir: {e}")))?
        {
            let path = entry
                .map_err(|e| RustStreamError::ErrorLoading(e.to_string()))?
                .path();
            if path.extension().and_then(|s| s.to_str()) == Some("wasm") {
                if let Some(stem) = path.file_stem().and_then(|s| s.to_str()) {
                    names.push(stem.to_string());
                }
            }
        }
        names.sort();
        Ok(names)
    }

    pub fn load_all(&self, holder: &ApiHolder) -> Result<Vec<Arc<dyn MainApi>>, RustStreamError> {
        self.load_files(holder, None)
    }

    /// Every installed provider, or only the named one, working on another site.
    fn load_files(
        &self,
        holder: &ApiHolder,
        only: Option<(&str, (String, String))>,
    ) -> Result<Vec<Arc<dyn MainApi>>, RustStreamError> {
        let wanted = |p: &dyn MainApi| only.as_ref().is_none_or(|(name, _)| p.info().name == *name);
        let mut out: Vec<Arc<dyn MainApi>> = Vec::new();
        for name in self.list_installed()? {
            let wasm_path = self.plugin_path_ext(&name, "wasm");
            let mut policy = match self.load_permissions(&name) {
                Some(perms) => HostHttpPolicy::from_permissions(&perms),
                None => HostHttpPolicy::default(),
            };
            policy.mirror = only.as_ref().map(|(_, mirror)| mirror.clone());
            match std::fs::read(&wasm_path)
                .map_err(|e| RustStreamError::ErrorLoading(format!("read plugin `{name}`: {e}")))
                .and_then(|bytes| {
                    let http = HttpClient::new(HttpConfig::default())?;
                    WasmPlugin::from_bytes_with_solver(&bytes, http, policy, Arc::clone(&self.challenges))
                }) {
                Ok(plugin) if !wanted(&plugin) => {}
                Ok(plugin) => out.push(Arc::new(plugin.with_holder(Arc::new(holder.clone())))),
                Err(e) => eprintln!("skipping plugin `{name}`: {e}"),
            }
        }
        for entry in std::fs::read_dir(&self.dir)
            .map_err(|e| RustStreamError::ErrorLoading(format!("read plugins dir: {e}")))?
        {
            let path = entry
                .map_err(|e| RustStreamError::ErrorLoading(e.to_string()))?
                .path();
            if path
                .file_name()
                .and_then(|s| s.to_str())
                .is_some_and(|n| n.ends_with(".provider.json"))
            {
                match std::fs::read_to_string(&path)
                    .map_err(|e| RustStreamError::ErrorLoading(e.to_string()))
                    .and_then(|json| declarative::DeclarativeProvider::from_json(&json))
                    .map(|p| match &only {
                        Some((_, (from, to))) => p.on_site(from, to),
                        None => p,
                    })
                {
                    Ok(prov) if !wanted(&prov) => {}
                    Ok(prov) => out.push(Arc::new(prov.with_challenges(Arc::clone(&self.challenges)))),
                    Err(e) => eprintln!("skipping declarative provider `{}`: {e}", path.display()),
                }
            }
        }
        Ok(out)
    }

    /// Build the copies of providers that the user asked for. One that fails is skipped.
    pub fn load_clones(&self, holder: &ApiHolder, clones: &[SiteClone]) -> Result<Vec<Arc<dyn MainApi>>, RustStreamError> {
        let mut out = Vec::new();
        if clones.is_empty() {
            return Ok(out);
        }
        let originals = self.load_files(holder, None)?;
        for clone in clones {
            let made = originals
                .iter()
                .find(|p| p.info().name == clone.provider)
                .ok_or_else(|| RustStreamError::NotFound(format!("`{}` is not installed", clone.provider)))
                .and_then(|p| Ok((site_clone::origin(&p.info().main_url)?, site_clone::origin(&clone.url)?)))
                .and_then(|mirror| self.load_files(holder, Some((&clone.provider, mirror))))
                .and_then(|mut p| p.pop().ok_or_else(|| RustStreamError::NotFound(clone.provider.clone())))
                .and_then(|p| site_clone::ClonedProvider::new(p, clone));
            match made {
                Ok(p) => out.push(Arc::new(p) as Arc<dyn MainApi>),
                Err(e) => eprintln!("skipping clone `{}`: {e}", clone.name),
            }
        }
        Ok(out)
    }

    fn plugin_path_ext(&self, internal_name: &str, ext: &str) -> PathBuf {
        self.dir.join(format!("{}.{ext}", safe_plugin_name(internal_name)))
    }
}

/// Shows the user an anti-bot/Cloudflare challenge and returns the browser session that passed it.
#[async_trait]
pub trait ChallengeSolver: Send + Sync {
    async fn solve(&self, url: &str) -> Result<ProviderSession, RustStreamError>;
}

/// Network security policy enforced on `host_http_get` and `host_http_request`.
#[derive(Debug, Clone)]
pub struct HostHttpPolicy {
    pub https_only: bool,
    pub block_private_ips: bool,
    pub allowed_domains: Option<Vec<String>>,
    pub allow_challenge_solver: bool,
    pub max_response_bytes: usize,
    pub max_redirects: usize,
    /// Send requests for the first site to the second: the plugin is a clone.
    pub mirror: Option<(String, String)>,
}

impl Default for HostHttpPolicy {
    fn default() -> Self {
        Self {
            https_only: true,
            block_private_ips: true,
            allowed_domains: None,
            allow_challenge_solver: false,
            max_response_bytes: MAX_GUEST_IO_BYTES,
            max_redirects: 5,
            mirror: None,
        }
    }
}

impl HostHttpPolicy {
    fn on_mirror(&self, url: &str) -> String {
        match &self.mirror {
            Some((from, to)) => site_clone::swap_origin(url, from, to),
            None => url.to_string(),
        }
    }

    pub fn from_permissions(perms: &PluginPermissions) -> Self {
        Self {
            block_private_ips: !perms.allow_lan,
            allowed_domains: None,
            allow_challenge_solver: perms.allow_challenge_solver,
            ..Self::default()
        }
    }

    pub fn permissive_for_tests() -> Self {
        Self {
            https_only: false,
            block_private_ips: false,
            allowed_domains: None,
            allow_challenge_solver: false,
            max_response_bytes: MAX_GUEST_IO_BYTES,
            max_redirects: 5,
            mirror: None,
        }
    }
}

pub fn is_disallowed_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => {
            let octets = v4.octets();
            let is_cgnat = octets[0] == 100 && (octets[1] & 0b1100_0000) == 64;
            v4.is_loopback()
                || v4.is_private()
                || v4.is_link_local()
                || v4.is_unspecified()
                || v4.is_broadcast()
                || v4.is_multicast()
                || v4.is_documentation()
                || is_cgnat
        }
        IpAddr::V6(v6) => {
            if let Some(mapped) = v6.to_ipv4_mapped() {
                return is_disallowed_ip(IpAddr::V4(mapped));
            }
            v6.is_loopback()
                || v6.is_unspecified()
                || v6.is_multicast()
                || v6.is_unique_local()
                || v6.is_unicast_link_local()
        }
    }
}

fn host_matches_allowlist(host: &str, allowlist: &[String]) -> bool {
    let h = host.to_ascii_lowercase();
    allowlist.iter().any(|allowed| {
        let a = allowed.trim().to_ascii_lowercase();
        !a.is_empty() && (h == a || h.ends_with(&format!(".{a}")))
    })
}

async fn validate_and_resolve_url(
    raw_url: &str,
    policy: &HostHttpPolicy,
) -> Result<(Url, String, Vec<SocketAddr>), RustStreamError> {
    let url = Url::parse(raw_url)
        .map_err(|e| RustStreamError::Network(format!("invalid url `{raw_url}`: {e}")))?;
    let scheme = url.scheme();
    if policy.https_only && scheme != "https" {
        return Err(RustStreamError::Network(format!(
            "blocked non-https scheme `{scheme}`"
        )));
    }
    if scheme != "http" && scheme != "https" {
        return Err(RustStreamError::Network(format!(
            "unsupported scheme `{scheme}`"
        )));
    }

    let host = url
        .host_str()
        .ok_or_else(|| RustStreamError::Network("url missing host".into()))?
        .to_string();

    if let Some(allowlist) = policy.allowed_domains.as_ref() {
        if !host_matches_allowlist(&host, allowlist) {
            return Err(RustStreamError::Network(format!(
                "host `{host}` not in plugin allowedDomains"
            )));
        }
    }

    let port = url
        .port_or_known_default()
        .ok_or_else(|| RustStreamError::Network("url missing port".into()))?;

    let addrs = ruststream_http::doh::resolve_with_doh_fallback(&host, port).await?;

    if addrs.is_empty() {
        return Err(RustStreamError::Network(format!(
            "dns lookup `{host}` returned no addresses"
        )));
    }

    if policy.block_private_ips {
        for addr in &addrs {
            if is_disallowed_ip(addr.ip()) {
                return Err(RustStreamError::Network(format!(
                    "blocked disallowed IP {} for host `{host}`",
                    addr.ip()
                )));
            }
        }
    }

    Ok((url, host, addrs))
}

/// Validate a media/download URL against scheme (`http`/`https`) and private/loopback IP rules.
pub async fn validate_media_url(raw_url: &str, allow_lan: bool) -> Result<Url, RustStreamError> {
    let policy = HostHttpPolicy {
        https_only: false,
        block_private_ips: !allow_lan,
        allowed_domains: None,
        allow_challenge_solver: false,
        max_response_bytes: MAX_GUEST_IO_BYTES,
        max_redirects: 5,
        mirror: None,
    };
    let (url, _, _) = validate_and_resolve_url(raw_url, &policy).await?;
    Ok(url)
}

fn url_origin(url: &Url) -> (String, String, Option<u16>) {
    (
        url.scheme().to_ascii_lowercase(),
        url.host_str().unwrap_or("").to_ascii_lowercase(),
        url.port_or_known_default(),
    )
}

async fn execute_host_http(
    policy: &HostHttpPolicy,
    challenges: &Challenges,
    method: &str,
    url: &str,
    headers: Option<&HashMap<String, String>>,
    body: Option<&str>,
    form: Option<&HashMap<String, String>>,
) -> Result<String, RustStreamError> {
    let mut current_url = policy.on_mirror(url);
    let mut current_method = method.to_ascii_uppercase();
    let mut current_body = body.map(str::to_string);
    let mut current_form = form.cloned();
    let mut current_headers = headers.cloned().unwrap_or_default();

    for _hop in 0..=policy.max_redirects {
        let (parsed_url, host, addrs) = validate_and_resolve_url(&current_url, policy).await?;
        let origin = url_origin(&parsed_url);

        let mut builder = reqwest::Client::builder()
            .no_proxy()
            .user_agent(ruststream_http::client::DEFAULT_USER_AGENT)
            .redirect(reqwest::redirect::Policy::none())
            .timeout(Duration::from_secs(20));
        if host.trim_matches(['[', ']']).parse::<IpAddr>().is_err() {
            builder = builder.resolve_to_addrs(&host, &addrs);
        }
        let client = builder
            .build()
            .map_err(|e| RustStreamError::Network(e.to_string()))?;

        let req_method = reqwest::Method::from_bytes(current_method.as_bytes())
            .map_err(|e| RustStreamError::Network(e.to_string()))?;

        let mut builder = client.request(req_method, parsed_url.clone());
        // Added per hop and never stored, so a session cannot follow a redirect to another host.
        let mut hop_headers = current_headers.clone();
        if let Some(session) = challenges.session_for(&current_url) {
            session.apply_to_headers(&mut hop_headers);
        }
        if !hop_headers.is_empty() {
            let mut map = HeaderMap::new();
            for (k, v) in &hop_headers {
                if let (Ok(name), Ok(val)) = (
                    HeaderName::from_bytes(k.as_bytes()),
                    HeaderValue::from_str(v),
                ) {
                    map.insert(name, val);
                }
            }
            builder = builder.headers(map);
        }
        if let Some(ref f) = current_form {
            builder = builder.form(f);
        } else if let Some(ref b) = current_body {
            builder = builder.body(b.clone());
        }

        let mut resp = builder
            .send()
            .await
            .map_err(|e| RustStreamError::Network(e.to_string()))?;

        if is_cloudflare_challenge(resp.headers()) {
            return Err(RustStreamError::CloudflareChallenge(parsed_url.into()));
        }

        if resp.status().is_redirection() {
            let Some(loc) = resp.headers().get(reqwest::header::LOCATION) else {
                return Err(RustStreamError::Network("redirect missing Location header".into()));
            };
            let loc_str = loc
                .to_str()
                .map_err(|e| RustStreamError::Network(e.to_string()))?;
            let next_url = parsed_url
                .join(loc_str)
                .map_err(|e| RustStreamError::Network(e.to_string()))?;
            if url_origin(&next_url) != origin {
                current_headers.retain(|k, _| {
                    !matches!(
                        k.to_ascii_lowercase().as_str(),
                        "cookie" | "authorization" | "proxy-authorization"
                    )
                });
            }
            if matches!(resp.status().as_u16(), 301 | 302 | 303) {
                current_method = "GET".to_string();
                current_body = None;
                current_form = None;
            }
            current_url = next_url.to_string();
            continue;
        }

        if !resp.status().is_success() {
            let safe = parsed_url.as_str().split(['?', '#']).next().unwrap_or("");
            return Err(RustStreamError::Network(format!(
                "HTTP {} for {safe}",
                resp.status()
            )));
        }

        if let Some(len) = resp.content_length() {
            if len as usize > policy.max_response_bytes {
                return Err(RustStreamError::Network(format!(
                    "response Content-Length {len} exceeds cap {}",
                    policy.max_response_bytes
                )));
            }
        }

        let mut buf = Vec::new();
        while let Some(chunk) = resp
            .chunk()
            .await
            .map_err(|e| RustStreamError::Network(e.to_string()))?
        {
            if buf.len().saturating_add(chunk.len()) > policy.max_response_bytes {
                return Err(RustStreamError::Network(format!(
                    "response body exceeds cap {}",
                    policy.max_response_bytes
                )));
            }
            buf.extend_from_slice(&chunk);
        }

        // Pages with a few bad or legacy-encoded bytes are still usable.
        return Ok(String::from_utf8_lossy(&buf).into_owned());
    }

    Err(RustStreamError::Network("too many redirects".into()))
}

struct HostData {
    policy: HostHttpPolicy,
    limits: StoreLimits,
    challenges: Arc<Challenges>,
    link_sink: Option<LinkSink>,
    holder: Option<Arc<ApiHolder>>,
    extractor_depth: u8,
    /// URL a Cloudflare challenge stopped during the current run.
    blocked: Option<String>,
}

impl HostData {
    async fn http(
        &mut self,
        method: &str,
        url: &str,
        headers: Option<&HashMap<String, String>>,
        body: Option<&str>,
        form: Option<&HashMap<String, String>>,
    ) -> Result<String, RustStreamError> {
        let res = execute_host_http(&self.policy, &self.challenges, method, url, headers, body, form).await;
        if let Err(RustStreamError::CloudflareChallenge(url)) = &res {
            self.blocked = Some(url.clone());
        }
        res
    }
}

/// Advances the engine epoch so running guests yield and deadlines can fire. Stops when dropped,
/// including when the call it belongs to is cancelled.
struct EpochTicker(Arc<std::sync::atomic::AtomicBool>);

impl EpochTicker {
    fn start(engine: &Engine) -> Self {
        let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let (stop_bg, engine) = (Arc::clone(&stop), engine.clone());
        std::thread::spawn(move || {
            while !stop_bg.load(std::sync::atomic::Ordering::Relaxed) {
                std::thread::sleep(Duration::from_millis(20));
                engine.increment_epoch();
            }
        });
        Self(stop)
    }
}

impl Drop for EpochTicker {
    fn drop(&mut self) {
        self.0.store(true, std::sync::atomic::Ordering::Relaxed);
    }
}

struct WasmState {
    store: Store<HostData>,
    instance: Instance,
    memory: Memory,
    alloc: TypedFunc<i32, i32>,
    dealloc: Option<TypedFunc<(i32, i32), ()>>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct HtmlSelectRequest {
    html: String,
    selector: String,
    #[serde(default)]
    attr: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct HmacRequest {
    key: String,
    data: String,
}

fn hmac_sha256_hex(key: &[u8], data: &[u8]) -> String {
    const BLOCK: usize = 64;
    let mut k_block = [0u8; BLOCK];
    if key.len() > BLOCK {
        let h = Sha256::digest(key);
        k_block[..h.len()].copy_from_slice(&h);
    } else {
        k_block[..key.len()].copy_from_slice(key);
    }
    let mut ipad = [0x36u8; BLOCK];
    let mut opad = [0x5cu8; BLOCK];
    for i in 0..BLOCK {
        ipad[i] ^= k_block[i];
        opad[i] ^= k_block[i];
    }
    let mut inner = Sha256::new();
    inner.update(ipad);
    inner.update(data);
    let inner_hash = inner.finalize();

    let mut outer = Sha256::new();
    outer.update(opad);
    outer.update(inner_hash);
    let out = outer.finalize();
    let mut hex = String::with_capacity(64);
    for b in out {
        hex.push_str(&format!("{b:02x}"));
    }
    hex
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct JsonPathRequest {
    json: String,
    path: String,
}

fn eval_json_path<'a>(root: &'a serde_json::Value, path: &str) -> Option<&'a serde_json::Value> {
    let mut cur = root;
    for seg in path.split('.').filter(|s| !s.is_empty()) {
        if let Ok(idx) = seg.parse::<usize>() {
            cur = cur.get(idx)?;
        } else {
            cur = cur.get(seg)?;
        }
    }
    Some(cur)
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct HostHttpRequest {
    #[serde(default = "default_http_method")]
    method: String,
    url: String,
    #[serde(default)]
    headers: Option<HashMap<String, String>>,
    #[serde(default)]
    body: Option<String>,
    #[serde(default)]
    form: Option<HashMap<String, String>>,
}

fn default_http_method() -> String {
    "GET".to_string()
}

fn read_guest_str(caller: &mut Caller<'_, HostData>, ptr: i32, len: i32) -> Option<String> {
    let ptr = usize::try_from(ptr).ok()?;
    let len = usize::try_from(len).ok()?;
    if len > MAX_GUEST_IO_BYTES {
        return None;
    }
    let mem = caller.get_export("memory").and_then(|e| e.into_memory())?;
    let data_size = mem.data_size(&*caller);
    let end = ptr.checked_add(len)?;
    if end > data_size {
        return None;
    }
    let mut buf = vec![0u8; len];
    mem.read(&*caller, ptr, &mut buf).ok()?;
    String::from_utf8(buf).ok()
}

async fn write_guest_str(caller: &mut Caller<'_, HostData>, text: &str) -> i64 {
    let out_bytes = text.as_bytes();
    if out_bytes.len() > MAX_GUEST_IO_BYTES {
        eprintln!("write_guest_str: len exceeds cap");
        return 0;
    }
    let Ok(out_len_i32) = i32::try_from(out_bytes.len()) else {
        eprintln!("write_guest_str: len i32 overflow");
        return 0;
    };
    let Some(mem) = caller.get_export("memory").and_then(|e| e.into_memory()) else {
        eprintln!("write_guest_str: missing memory export");
        return 0;
    };
    let Some(alloc) = caller
        .get_export("alloc")
        .and_then(|e| e.into_func())
        .and_then(|f| f.typed::<i32, i32>(&*caller).ok())
    else {
        eprintln!("write_guest_str: missing alloc export");
        return 0;
    };
    let Ok(out_ptr_i32) = alloc.call_async(&mut *caller, out_len_i32).await else {
        return 0;
    };
    let Ok(out_ptr) = usize::try_from(out_ptr_i32) else {
        return 0;
    };
    if mem.write(&mut *caller, out_ptr, out_bytes).is_err() {
        return 0;
    }
    (((out_ptr as u64) << 32) | (out_bytes.len() as u64)) as i64
}

/// Sandboxed WebAssembly plugin implementing `MainApi` with ABI v1 and v2 streaming support.
pub struct WasmPlugin {
    info: ProviderInfo,
    engine: Engine,
    module: Module,
    policy: HostHttpPolicy,
    challenges: Arc<Challenges>,
    holder: Option<Arc<ApiHolder>>,
    deadline: Duration,
    load_links_deadline: Duration,
    inner: Arc<Mutex<WasmState>>,
}

impl WasmPlugin {
    pub fn from_bytes(bytes: &[u8]) -> Result<Self, RustStreamError> {
        let http = HttpClient::new(HttpConfig::default())?;
        Self::from_bytes_with_policy(bytes, http, HostHttpPolicy::default())
    }

    pub fn from_bytes_with_http(bytes: &[u8], http: HttpClient) -> Result<Self, RustStreamError> {
        Self::from_bytes_with_policy(bytes, http, HostHttpPolicy::default())
    }

    pub fn from_bytes_with_policy(
        bytes: &[u8],
        http: HttpClient,
        policy: HostHttpPolicy,
    ) -> Result<Self, RustStreamError> {
        Self::from_bytes_with_solver(bytes, http, policy, Arc::default())
    }

    pub fn from_bytes_with_solver(
        bytes: &[u8],
        http: HttpClient,
        policy: HostHttpPolicy,
        challenges: Arc<Challenges>,
    ) -> Result<Self, RustStreamError> {
        if tokio::runtime::Handle::try_current().is_ok() {
            let bytes = bytes.to_vec();
            std::thread::spawn(move || {
                tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .map_err(|e| RustStreamError::ErrorLoading(e.to_string()))?
                    .block_on(Self::from_bytes_async_with_solver(&bytes, http, policy, challenges))
            })
            .join()
            .map_err(|_| RustStreamError::ErrorLoading("wasm init thread panicked".into()))?
        } else {
            tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .map_err(|e| RustStreamError::ErrorLoading(e.to_string()))?
                .block_on(Self::from_bytes_async_with_solver(bytes, http, policy, challenges))
        }
    }

    pub async fn from_bytes_async(
        bytes: &[u8],
        http: HttpClient,
        policy: HostHttpPolicy,
    ) -> Result<Self, RustStreamError> {
        Self::from_bytes_async_with_solver(bytes, http, policy, Arc::default()).await
    }

    pub async fn from_bytes_async_with_solver(
        bytes: &[u8],
        _http: HttpClient,
        policy: HostHttpPolicy,
        challenges: Arc<Challenges>,
    ) -> Result<Self, RustStreamError> {
        let mut config = Config::new();
        config.epoch_interruption(true);
        let engine = Engine::new(&config)
            .map_err(|e| RustStreamError::ErrorLoading(format!("wasm engine: {e}")))?;
        let module = Module::new(&engine, bytes)
            .map_err(|e| RustStreamError::ErrorLoading(format!("compile wasm: {e}")))?;
        let _ticker = EpochTicker::start(&engine);
        let (info, state) = tokio::time::timeout(
            DEFAULT_CALL_DEADLINE,
            Self::build_initial_state(&engine, &module, policy.clone(), Arc::clone(&challenges)),
        )
        .await
        .map_err(|_| RustStreamError::ErrorLoading("plugin start-up deadline exceeded".into()))??;
        Ok(Self {
            info,
            engine,
            module,
            policy,
            challenges,
            holder: None,
            deadline: DEFAULT_CALL_DEADLINE,
            load_links_deadline: DEFAULT_LOAD_LINKS_DEADLINE,
            inner: Arc::new(Mutex::new(state)),
        })
    }

    fn build_linker(engine: &Engine) -> Result<Linker<HostData>, RustStreamError> {
        let mut linker = Linker::new(engine);
        linker
            .func_wrap_async(
                "env",
                "host_http_get",
                |mut caller: Caller<'_, HostData>, (ptr, len): (i32, i32)| {
                    Box::new(async move {
                        let Some(url) = read_guest_str(&mut caller, ptr, len) else {
                            eprintln!("host_http_get: read_guest_str failed");
                            return 0;
                        };
                        let body = match caller.data_mut().http("GET", &url, None, None, None).await {
                            Ok(b) => b,
                            Err(e) => {
                                eprintln!("host_http_get error: {e}");
                                return 0;
                            }
                        };
                        write_guest_str(&mut caller, &body).await
                    })
                },
            )
            .map_err(|e| RustStreamError::ErrorLoading(format!("linker wrap: {e}")))?;
        linker
            .func_wrap_async(
                "env",
                "host_http_request",
                |mut caller: Caller<'_, HostData>, (ptr, len): (i32, i32)| {
                    Box::new(async move {
                        let Some(req_json) = read_guest_str(&mut caller, ptr, len) else {
                            return 0;
                        };
                        let Ok(req) = serde_json::from_str::<HostHttpRequest>(&req_json) else {
                            return 0;
                        };
                        let body = match caller.data_mut().http(
                            &req.method,
                            &req.url,
                            req.headers.as_ref(),
                            req.body.as_deref(),
                            req.form.as_ref(),
                        )
                        .await
                        {
                            Ok(b) => b,
                            Err(e) => {
                                eprintln!("host_http_request error: {e}");
                                return 0;
                            }
                        };
                        write_guest_str(&mut caller, &body).await
                    })
                },
            )
            .map_err(|e| RustStreamError::ErrorLoading(format!("linker wrap: {e}")))?;

        linker
            .func_wrap_async(
                "env",
                "host_html_select",
                |mut caller: Caller<'_, HostData>, (ptr, len): (i32, i32)| {
                    Box::new(async move {
                        let Some(req_json) = read_guest_str(&mut caller, ptr, len) else {
                            return 0;
                        };
                        let Ok(req) = serde_json::from_str::<HtmlSelectRequest>(&req_json) else {
                            return 0;
                        };
                        let json = {
                            let Ok(sel) = Selector::parse(&req.selector) else {
                                return 0;
                            };
                            let doc = Html::parse_document(&req.html);
                            let out: Vec<String> = doc
                                .select(&sel)
                                .filter_map(|el| match req.attr.as_deref() {
                                    Some(a) => el.value().attr(a).map(str::to_string),
                                    None => Some(el.text().collect::<Vec<_>>().join("").trim().to_string()),
                                })
                                .collect();
                            let Ok(json) = serde_json::to_string(&out) else {
                                return 0;
                            };
                            json
                        };
                        write_guest_str(&mut caller, &json).await
                    })
                },
            )
            .map_err(|e| RustStreamError::ErrorLoading(format!("linker wrap: {e}")))?;
        linker
            .func_wrap_async(
                "env",
                "host_json_path",
                |mut caller: Caller<'_, HostData>, (ptr, len): (i32, i32)| {
                    Box::new(async move {
                        let Some(req_json) = read_guest_str(&mut caller, ptr, len) else {
                            return 0;
                        };
                        let Ok(req) = serde_json::from_str::<JsonPathRequest>(&req_json) else {
                            return 0;
                        };
                        let Ok(val) = serde_json::from_str::<serde_json::Value>(&req.json) else {
                            return 0;
                        };
                        let out = eval_json_path(&val, &req.path)
                            .cloned()
                            .unwrap_or(serde_json::Value::Null);
                        let Ok(json) = serde_json::to_string(&out) else {
                            return 0;
                        };
                        write_guest_str(&mut caller, &json).await
                    })
                },
            )
            .map_err(|e| RustStreamError::ErrorLoading(format!("linker wrap: {e}")))?;
        linker
            .func_wrap_async(
                "env",
                "host_base64_encode",
                |mut caller: Caller<'_, HostData>, (ptr, len): (i32, i32)| {
                    Box::new(async move {
                        let Some(input) = read_guest_str(&mut caller, ptr, len) else {
                            return 0;
                        };
                        let encoded = base64::engine::general_purpose::STANDARD.encode(input.as_bytes());
                        write_guest_str(&mut caller, &encoded).await
                    })
                },
            )
            .map_err(|e| RustStreamError::ErrorLoading(format!("linker wrap: {e}")))?;
        linker
            .func_wrap_async(
                "env",
                "host_base64_decode",
                |mut caller: Caller<'_, HostData>, (ptr, len): (i32, i32)| {
                    Box::new(async move {
                        let Some(input) = read_guest_str(&mut caller, ptr, len) else {
                            return 0;
                        };
                        let Ok(bytes) = base64::engine::general_purpose::STANDARD.decode(input.trim()) else {
                            return 0;
                        };
                        let Ok(text) = String::from_utf8(bytes) else {
                            return 0;
                        };
                        write_guest_str(&mut caller, &text).await
                    })
                },
            )
            .map_err(|e| RustStreamError::ErrorLoading(format!("linker wrap: {e}")))?;
        linker
            .func_wrap_async(
                "env",
                "host_hmac_sha256",
                |mut caller: Caller<'_, HostData>, (ptr, len): (i32, i32)| {
                    Box::new(async move {
                        let Some(req_json) = read_guest_str(&mut caller, ptr, len) else {
                            return 0;
                        };
                        let Ok(req) = serde_json::from_str::<HmacRequest>(&req_json) else {
                            return 0;
                        };
                        let sig = hmac_sha256_hex(req.key.as_bytes(), req.data.as_bytes());
                        write_guest_str(&mut caller, &sig).await
                    })
                },
            )
            .map_err(|e| RustStreamError::ErrorLoading(format!("linker wrap: {e}")))?;
        linker
            .func_wrap(
                "env",
                "host_log",
                |mut caller: Caller<'_, HostData>, ptr: i32, len: i32| {
                    if let Some(msg) = read_guest_str(&mut caller, ptr, len) {
                        eprintln!("[plugin] {msg}");
                    }
                },
            )
            .map_err(|e| RustStreamError::ErrorLoading(format!("linker wrap: {e}")))?;
        linker
            .func_wrap_async(
                "env",
                "host_solve_challenge",
                |mut caller: Caller<'_, HostData>, (ptr, len): (i32, i32)| {
                    Box::new(async move {
                        if !caller.data().policy.allow_challenge_solver {
                            return 0;
                        }
                        let Some(url) = read_guest_str(&mut caller, ptr, len) else {
                            return 0;
                        };
                        let policy = caller.data().policy.clone();
                        let url = policy.on_mirror(&url);
                        if validate_and_resolve_url(&url, &policy).await.is_err() {
                            return 0;
                        }
                        // A person needs longer than the call deadline: ask after the call, then run it again.
                        let Some(session) = caller.data().challenges.session_for(&url) else {
                            caller.data_mut().blocked = Some(url);
                            return 0;
                        };
                        let Ok(json) = serde_json::to_string(&session) else {
                            return 0;
                        };
                        write_guest_str(&mut caller, &json).await
                    })
                },
            )
            .map_err(|e| RustStreamError::ErrorLoading(format!("linker wrap: {e}")))?;

        linker
            .func_wrap_async(
                "env",
                "host_emit_link",
                |mut caller: Caller<'_, HostData>, (ptr, len): (i32, i32)| {
                    Box::new(async move {
                        let Some(json) = read_guest_str(&mut caller, ptr, len) else {
                            return 0i32;
                        };
                        let Ok(link) = serde_json::from_str::<ExtractorLink>(&json) else {
                            return 0i32;
                        };
                        if link.url.trim().is_empty() {
                            return 0i32;
                        }
                        if let Some(sink) = caller.data().link_sink.clone() {
                            if sink.send(LinkEvent::Link(link)).await.is_ok() {
                                return 1i32;
                            }
                        }
                        0i32
                    })
                },
            )
            .map_err(|e| RustStreamError::ErrorLoading(format!("linker wrap: {e}")))?;
        linker
            .func_wrap_async(
                "env",
                "host_emit_subtitle",
                |mut caller: Caller<'_, HostData>, (ptr, len): (i32, i32)| {
                    Box::new(async move {
                        let Some(json) = read_guest_str(&mut caller, ptr, len) else {
                            return 0i32;
                        };
                        let Ok(sub) = serde_json::from_str::<SubtitleFile>(&json) else {
                            return 0i32;
                        };
                        if sub.url.trim().is_empty() {
                            return 0i32;
                        }
                        if let Some(sink) = caller.data().link_sink.clone() {
                            if sink.send(LinkEvent::Subtitle(sub)).await.is_ok() {
                                return 1i32;
                            }
                        }
                        0i32
                    })
                },
            )
            .map_err(|e| RustStreamError::ErrorLoading(format!("linker wrap: {e}")))?;
        linker
            .func_wrap_async(
                "env",
                "host_load_extractor",
                |mut caller: Caller<'_, HostData>,
                 (url_ptr, url_len, ref_ptr, ref_len): (i32, i32, i32, i32)| {
                    Box::new(async move {
                        if caller.data().extractor_depth >= 3 {
                            return 0i64;
                        }
                        let Some(url) = read_guest_str(&mut caller, url_ptr, url_len) else {
                            return 0i64;
                        };
                        let referer = if ref_len > 0 {
                            read_guest_str(&mut caller, ref_ptr, ref_len)
                        } else {
                            None
                        };
                        let Some(holder) = caller.data().holder.clone() else {
                            return 0i64;
                        };
                        let Some(ext) = holder.find_extractor_for_url(&url).await else {
                            return 0i64;
                        };
                        caller.data_mut().extractor_depth += 1;
                        let res = ext.get_url(&url, referer.as_deref()).await;
                        caller.data_mut().extractor_depth -= 1;
                        let Ok((links, subs)) = res else {
                            return 0i64;
                        };
                        if let Some(sink) = caller.data().link_sink.clone() {
                            for sub in &subs {
                                let _ = sink.send(LinkEvent::Subtitle(sub.clone())).await;
                            }
                        }
                        let Ok(json) = serde_json::to_string(&(links, subs)) else {
                            return 0i64;
                        };
                        write_guest_str(&mut caller, &json).await
                    })
                },
            )
            .map_err(|e| RustStreamError::ErrorLoading(format!("linker wrap: {e}")))?;

        Ok(linker)
    }

    fn new_store(
        engine: &Engine,
        policy: HostHttpPolicy,
        challenges: Arc<Challenges>,
        link_sink: Option<LinkSink>,
        holder: Option<Arc<ApiHolder>>,
    ) -> Store<HostData> {
        let limits = StoreLimitsBuilder::new()
            .memory_size(DEFAULT_MAX_MEMORY_BYTES)
            .table_elements(10_000)
            .instances(10)
            .tables(10)
            .memories(1)
            .build();
        let mut store = Store::new(
            engine,
            HostData {
                policy,
                limits,
                challenges,
                link_sink,
                holder,
                extractor_depth: 0,
                blocked: None,
            },
        );
        store.limiter(|data| &mut data.limits);
        store.set_epoch_deadline(1);
        store.epoch_deadline_async_yield_and_update(1);
        store
    }

    async fn build_initial_state(
        engine: &Engine,
        module: &Module,
        policy: HostHttpPolicy,
        challenges: Arc<Challenges>,
    ) -> Result<(ProviderInfo, WasmState), RustStreamError> {
        let mut store = Self::new_store(engine, policy, challenges, None, None);
        let linker = Self::build_linker(engine)?;
        let instance = linker
            .instantiate_async(&mut store, module)
            .await
            .map_err(|e| RustStreamError::ErrorLoading(format!("instantiate wasm: {e}")))?;
        let memory = instance
            .get_memory(&mut store, "memory")
            .ok_or_else(|| RustStreamError::ErrorLoading("wasm missing `memory` export".into()))?;
        let alloc = instance
            .get_typed_func::<i32, i32>(&mut store, "alloc")
            .map_err(|e| RustStreamError::ErrorLoading(format!("wasm missing `alloc`: {e}")))?;
        let dealloc = instance
            .get_typed_func::<(i32, i32), ()>(&mut store, "dealloc")
            .ok();

        if let Ok(ver_fn) = instance.get_typed_func::<(), i32>(&mut store, "rs_abi_version") {
            let ver = ver_fn
                .call_async(&mut store, ())
                .await
                .map_err(|e| RustStreamError::ErrorLoading(format!("rs_abi_version trap: {e}")))?;
            if ver != 1 && ver != 2 {
                return Err(RustStreamError::ErrorLoading(format!(
                    "unsupported plugin ABI version {ver}, expected 1 or 2"
                )));
            }
        }

        let mut state = WasmState {
            store,
            instance,
            memory,
            alloc,
            dealloc,
        };
        let info_fn = state
            .instance
            .get_typed_func::<(), i64>(&mut state.store, "rs_info")
            .map_err(|e| RustStreamError::ErrorLoading(format!("wasm missing `rs_info`: {e}")))?;
        let packed = info_fn
            .call_async(&mut state.store, ())
            .await
            .map_err(|e| RustStreamError::ErrorLoading(format!("rs_info trap: {e}")))?;
        let info_json = read_packed(&state.memory, &state.store, packed)?;
        maybe_dealloc(&mut state, packed).await;
        let info: ProviderInfo =
            serde_json::from_str(&info_json).map_err(|e| RustStreamError::Parse(e.to_string()))?;
        Ok((info, state))
    }

    pub fn with_deadline(mut self, deadline: Duration) -> Self {
        self.deadline = deadline;
        self
    }

    pub fn with_holder(mut self, holder: Arc<ApiHolder>) -> Self {
        self.holder = Some(holder);
        self
    }

    pub fn with_load_links_deadline(mut self, deadline: Duration) -> Self {
        self.load_links_deadline = deadline.clamp(Duration::from_secs(5), Duration::from_secs(480));
        self
    }

    /// Run a guest call; if a challenge stopped it, let the user clear it and run it again.
    async fn run_cleared<T, F, Fut>(&self, run: F) -> Result<T, RustStreamError>
    where
        F: Fn() -> Fut,
        Fut: std::future::Future<Output = (Result<T, RustStreamError>, Option<String>)>,
    {
        let mut runs = 1;
        loop {
            let start = Instant::now();
            let (result, blocked) = run().await;
            let Some(url) = blocked else {
                return result;
            };
            if runs < MAX_CHALLENGE_RUNS && self.challenges.clear(&url, start).await {
                runs += 1;
                continue;
            }
            return result.map_err(|_| RustStreamError::CloudflareChallenge(url));
        }
    }

    async fn run_load_links_stream(
        &self,
        data: &str,
        sink: LinkSink,
    ) -> Result<(), RustStreamError> {
        self.run_cleared(|| async {
            let mut blocked = None;
            let result = self.load_links_once(data, sink.clone(), &mut blocked).await;
            (result, blocked)
        })
        .await
    }

    async fn load_links_once(
        &self,
        data: &str,
        sink: LinkSink,
        blocked: &mut Option<String>,
    ) -> Result<(), RustStreamError> {
        let payload = serde_json::to_vec(&data).map_err(|e| RustStreamError::Parse(e.to_string()))?;
        let mut store = Self::new_store(
            &self.engine,
            self.policy.clone(),
            Arc::clone(&self.challenges),
            Some(sink.clone()),
            self.holder.clone(),
        );
        let linker = Self::build_linker(&self.engine)?;
        let _ticker = EpochTicker::start(&self.engine);
        let call = async {
            let instance = linker
                .instantiate_async(&mut store, &self.module)
                .await
                .map_err(|e| RustStreamError::ErrorLoading(format!("instantiate wasm: {e}")))?;
            let memory = instance
                .get_memory(&mut store, "memory")
                .ok_or_else(|| RustStreamError::ErrorLoading("wasm missing `memory` export".into()))?;
            let alloc = instance
                .get_typed_func::<i32, i32>(&mut store, "alloc")
                .map_err(|e| RustStreamError::ErrorLoading(format!("wasm missing `alloc`: {e}")))?;
            let args = write_request(&mut store, &memory, &alloc, &payload).await?;

            if let Ok(stream_fn) =
                instance.get_typed_func::<(i32, i32), i32>(&mut store, "rs_load_links_stream")
            {
                let rc = stream_fn
                    .call_async(&mut store, args)
                    .await
                    .map_err(|e| RustStreamError::ErrorLoading(format!("rs_load_links_stream trap: {e}")))?;
                if rc == 0 {
                    return Err(RustStreamError::ErrorLoading("rs_load_links_stream returned failure".into()));
                }
                return Ok(None);
            }

            let packed = instance
                .get_typed_func::<(i32, i32), i64>(&mut store, "rs_load_links")
                .map_err(|e| RustStreamError::Unsupported(format!("wasm export `rs_load_links`: {e}")))?
                .call_async(&mut store, args)
                .await
                .map_err(|e| RustStreamError::ErrorLoading(format!("rs_load_links trap: {e}")))?;
            // The store is dropped after this call, so nothing needs a guest `dealloc`.
            read_packed(&memory, &store, packed).map(Some)
        };
        let out = tokio::time::timeout(self.load_links_deadline, call).await;
        // The timed-out future borrowed the store; it is gone by now.
        *blocked = store.data_mut().blocked.take();
        let Some(out) = out
            .map_err(|_| RustStreamError::ErrorLoading("rs_load_links deadline exceeded".into()))??
        else {
            return Ok(());
        };
        if out.trim().is_empty() {
            return Err(RustStreamError::ErrorLoading(format!(
                "plugin `{}` returned empty response",
                self.info.name
            )));
        }
        let links: Vec<ExtractorLink> =
            serde_json::from_str(&out).map_err(|e| RustStreamError::Parse(e.to_string()))?;
        for link in links {
            if sink.send(LinkEvent::Link(link)).await.is_err() {
                break;
            }
        }
        Ok(())
    }

    async fn call_json<Req: Serialize, Res: for<'de> Deserialize<'de>>(
        &self,
        export: &str,
        req: &Req,
    ) -> Result<Res, RustStreamError> {
        let payload =
            serde_json::to_vec(req).map_err(|e| RustStreamError::Parse(e.to_string()))?;
        self.run_cleared(|| async {
            let mut blocked = None;
            let result = self.call_once(export, &payload, &mut blocked).await;
            (result, blocked)
        })
        .await
    }

    async fn call_once<Res: for<'de> Deserialize<'de>>(
        &self,
        export: &str,
        payload: &[u8],
        blocked: &mut Option<String>,
    ) -> Result<Res, RustStreamError> {
        let mut guard = self.inner.lock().await;
        let WasmState {
            store,
            instance,
            memory,
            alloc,
            dealloc,
        } = &mut *guard;

        let func = instance
            .get_typed_func::<(i32, i32), i64>(&mut *store, export)
            .map_err(|e| RustStreamError::Unsupported(format!("wasm export `{export}`: {e}")))?;

        store.set_epoch_deadline(1);
        store.data_mut().blocked = None;
        let _ticker = EpochTicker::start(&self.engine);
        let call = async {
            let args = write_request(store, memory, alloc, payload).await?;
            let packed = func
                .call_async(&mut *store, args)
                .await
                .map_err(|e| RustStreamError::ErrorLoading(format!("{export} trap: {e}")))?;
            if let Some(dealloc_fn) = dealloc {
                let _ = dealloc_fn.call_async(&mut *store, args).await;
            }
            let out = read_packed(memory, store, packed)?;
            if let Some(dealloc_fn) = dealloc {
                let (out_ptr, out_len) = unpack_ptr_len(packed);
                if let (Ok(op), Ok(ol)) = (i32::try_from(out_ptr), i32::try_from(out_len)) {
                    let _ = dealloc_fn.call_async(&mut *store, (op, ol)).await;
                }
            }
            Ok::<_, RustStreamError>(out)
        };
        let out = tokio::time::timeout(self.deadline, call).await;
        *blocked = store.data_mut().blocked.take();
        let out = out.map_err(|_| {
            RustStreamError::ErrorLoading(format!("{export} deadline exceeded (trap/timeout)"))
        })??;
        if out.trim().is_empty() {
            return Err(RustStreamError::ErrorLoading(format!(
                "plugin `{}` returned empty response",
                self.info.name
            )));
        }
        serde_json::from_str(&out).map_err(|e| RustStreamError::Parse(e.to_string()))
    }
}

/// Copy a request into guest memory; returns the `(ptr, len)` arguments for the export call.
async fn write_request(
    store: &mut Store<HostData>,
    memory: &Memory,
    alloc: &TypedFunc<i32, i32>,
    payload: &[u8],
) -> Result<(i32, i32), RustStreamError> {
    let len = i32::try_from(payload.len())
        .map_err(|_| RustStreamError::ErrorLoading("request payload exceeds i32::MAX".into()))?;
    let ptr = alloc
        .call_async(&mut *store, len)
        .await
        .map_err(|e| RustStreamError::ErrorLoading(format!("alloc trap: {e}")))?;
    let ptr_usize = usize::try_from(ptr)
        .map_err(|_| RustStreamError::ErrorLoading(format!("negative alloc ptr {ptr}")))?;
    memory
        .write(&mut *store, ptr_usize, payload)
        .map_err(|e| RustStreamError::ErrorLoading(format!("wasm write: {e}")))?;
    Ok((ptr, len))
}

fn unpack_ptr_len(packed: i64) -> (usize, usize) {
    let ptr = ((packed as u64) >> 32) as usize;
    let len = ((packed as u64) & 0xFFFF_FFFF) as usize;
    (ptr, len)
}

async fn maybe_dealloc(state: &mut WasmState, packed: i64) {
    if let Some(ref dealloc_fn) = state.dealloc {
        let (ptr, len) = unpack_ptr_len(packed);
        if let (Ok(p), Ok(l)) = (i32::try_from(ptr), i32::try_from(len)) {
            let _ = dealloc_fn.call_async(&mut state.store, (p, l)).await;
        }
    }
}

fn read_packed(
    memory: &Memory,
    store: &Store<HostData>,
    packed: i64,
) -> Result<String, RustStreamError> {
    let (ptr, len) = unpack_ptr_len(packed);
    if len > MAX_GUEST_IO_BYTES {
        return Err(RustStreamError::ErrorLoading(format!(
            "wasm response length {len} exceeds cap {MAX_GUEST_IO_BYTES}"
        )));
    }
    let data_size = memory.data_size(store);
    let end = ptr.checked_add(len).ok_or_else(|| {
        RustStreamError::ErrorLoading("wasm pointer overflow".into())
    })?;
    if end > data_size {
        return Err(RustStreamError::ErrorLoading(format!(
            "wasm read out of bounds: {ptr}..{end} > {data_size}"
        )));
    }
    let mut buf = vec![0u8; len];
    memory
        .read(store, ptr, &mut buf)
        .map_err(|e| RustStreamError::ErrorLoading(format!("wasm read: {e}")))?;
    String::from_utf8(buf).map_err(|e| RustStreamError::Parse(e.to_string()))
}

#[derive(Serialize)]
struct PageSearchReq<'a> {
    query: &'a str,
    page: u32,
}

#[derive(Serialize)]
struct MainPageReq<'a> {
    page: u32,
    request: &'a MainPageRequest,
}

#[async_trait]
impl MainApi for WasmPlugin {
    fn info(&self) -> ProviderInfo {
        self.info.clone()
    }

    async fn get_main_page(
        &self,
        page: u32,
        request: &MainPageRequest,
    ) -> Result<HomePageResponse, RustStreamError> {
        self.call_json("rs_get_main_page", &MainPageReq { page, request })
            .await
    }

    async fn search(&self, query: &str, page: u32) -> Result<Vec<SearchResponse>, RustStreamError> {
        self.call_json("rs_search", &PageSearchReq { query, page })
            .await
    }

    async fn load(&self, url: &str) -> Result<LoadResponse, RustStreamError> {
        self.call_json("rs_load", &url).await
    }

    async fn load_links(&self, data: &str) -> Result<Vec<ExtractorLink>, RustStreamError> {
        self.call_json("rs_load_links", &data).await
    }

    async fn load_links_stream(
        &self,
        data: &str,
        sink: LinkSink,
    ) -> Result<(), RustStreamError> {
        self.run_load_links_stream(data, sink).await
    }

    fn load_links_timeout(&self) -> Option<Duration> {
        Some(self.load_links_deadline + challenge::SOLVE_ALLOWANCE)
    }

    fn allow_lan(&self) -> bool {
        !self.policy.block_private_ips
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ruststream_core::api::MainApi;
    use ruststream_core::models::TvType;

    #[test]
    fn parses_cloudstream_repo_and_plugin_list_json() {
        let repo_json = r#"{
            "name": "English Providers",
            "description": "Main repo",
            "manifestVersion": 1,
            "pluginLists": ["https://example.com/plugins.json"]
        }"#;
        let repo: RepoManifest = serde_json::from_str(repo_json).unwrap();
        assert_eq!(repo.name, "English Providers");
        assert_eq!(repo.plugin_lists.len(), 1);

        let plugins_json = r#"[{
            "name": "SampleProvider",
            "internalName": "SampleProvider",
            "version": 3,
            "url": "https://example.com/sample.wasm",
            "sha256": "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef",
            "language": "en",
            "tvTypes": ["Movie", "TvSeries"],
            "status": 1,
            "permissions": {
                "allowedDomains": ["example.com"],
                "allowCookies": true,
                "allowStorage": false
            }
        }]"#;
        let entries: Vec<PluginEntry> = serde_json::from_str(plugins_json).unwrap();
        assert_eq!(entries[0].internal_name, "SampleProvider");
        assert_eq!(entries[0].tv_types, vec![TvType::Movie, TvType::TvSeries]);
        assert!(entries[0].permissions.allow_cookies);
        assert_eq!(entries[0].permissions.allowed_domains, vec!["example.com"]);
    }

    #[test]
    fn install_bytes_verified_rejects_mismatch_and_accepts_match() {
        let dir = std::env::temp_dir().join(format!("ruststream_sha_test_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let mgr = PluginManager::new(&dir).unwrap();
        let bytes = b"hello wasm";
        let good = sha256_hex(bytes);

        assert!(mgr.install_bytes_verified("Bad", bytes, "").is_err());
        assert!(mgr
            .install_bytes_verified("Bad", bytes, &"0".repeat(64))
            .is_err());
        assert!(mgr.list_installed().unwrap().is_empty());

        mgr.install_bytes_verified("Good", bytes, &good).unwrap();
        assert_eq!(mgr.list_installed().unwrap(), vec!["Good".to_string()]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn wasm_plugin_executes_info_and_search_guest_exports() {
        let info_json = r#"{"name":"WasmMock","mainUrl":"https://wasm.test","lang":"en","supportedTypes":["Movie"],"hasMainPage":false}"#;
        let search_json = r#"[{"name":"Wasm Hit","url":"https://wasm.test/1","apiName":"WasmMock","type":"Movie"}]"#;

        let wat_src = format!(
            r#"(module
                (memory (export "memory") 1)
                (data (i32.const 1024) "{info_escaped}")
                (data (i32.const 2048) "{search_escaped}")
                (global $bump (mut i32) (i32.const 4096))
                (func (export "rs_abi_version") (result i32) (i32.const 1))
                (func (export "alloc") (param $len i32) (result i32)
                    (local $ptr i32)
                    (local.set $ptr (global.get $bump))
                    (global.set $bump (i32.add (global.get $bump) (local.get $len)))
                    (local.get $ptr))
                (func (export "dealloc") (param i32 i32))
                (func (export "rs_info") (result i64)
                    (i64.or
                        (i64.shl (i64.const 1024) (i64.const 32))
                        (i64.const {info_len})))
                (func (export "rs_search") (param i32 i32) (result i64)
                    (i64.or
                        (i64.shl (i64.const 2048) (i64.const 32))
                        (i64.const {search_len})))
            )"#,
            info_escaped = info_json.replace('"', "\\\""),
            info_len = info_json.len(),
            search_escaped = search_json.replace('"', "\\\""),
            search_len = search_json.len(),
        );

        let wasm_bytes = wat::parse_str(&wat_src).unwrap();
        let plugin = WasmPlugin::from_bytes(&wasm_bytes).unwrap();
        assert_eq!(plugin.info().name, "WasmMock");

        let hits = plugin.search("matrix", 1).await.unwrap();
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].name, "Wasm Hit");
    }

    #[test]
    fn plugin_manager_installs_lists_and_uninstalls_local_wasm() {
        let dir = std::env::temp_dir().join(format!("ruststream_plug_test_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let mgr = PluginManager::new(&dir).unwrap();

        let wasm = wat::parse_str(r#"(module (memory (export "memory") 1) (data (i32.const 0) "{\"name\":\"Local\",\"mainUrl\":\"https://l.test\",\"lang\":\"en\",\"supportedTypes\":[],\"hasMainPage\":false}") (func (export "alloc") (param i32) (result i32) (i32.const 1024)) (func (export "rs_info") (result i64) (i64.const 95)))"#).unwrap();
        mgr.install_bytes("Local", &wasm).unwrap();
        assert_eq!(mgr.list_installed().unwrap(), vec!["Local".to_string()]);
        assert_eq!(mgr.load_all(&ApiHolder::new()).unwrap().len(), 1);

        mgr.uninstall("Local").unwrap();
        assert!(mgr.list_installed().unwrap().is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn wasm_plugin_can_call_host_http_get_on_current_thread_runtime() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            if let Ok((mut sock, _)) = listener.accept().await {
                let mut buf = [0u8; 512];
                let _ = sock.read(&mut buf).await;
                let body = r#"[{"name":"FromHTTP","url":"https://h.test/1","apiName":"NetWasm","type":"Movie"}]"#;
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                );
                let _ = sock.write_all(resp.as_bytes()).await;
            }
        });

        let url = format!("http://{addr}/search.json");
        let info_json = r#"{"name":"NetWasm","mainUrl":"https://h.test","lang":"en","supportedTypes":["Movie"],"hasMainPage":false}"#;
        let wat_src = format!(
            r#"(module
                (import "env" "host_http_get" (func $http_get (param i32 i32) (result i64)))
                (memory (export "memory") 1)
                (data (i32.const 1024) "{info_escaped}")
                (data (i32.const 2048) "{url_escaped}")
                (global $bump (mut i32) (i32.const 4096))
                (func (export "alloc") (param $len i32) (result i32)
                    (local $ptr i32)
                    (local.set $ptr (global.get $bump))
                    (global.set $bump (i32.add (global.get $bump) (local.get $len)))
                    (local.get $ptr))
                (func (export "rs_info") (result i64)
                    (i64.or (i64.shl (i64.const 1024) (i64.const 32)) (i64.const {info_len})))
                (func (export "rs_search") (param i32 i32) (result i64)
                    (call $http_get (i32.const 2048) (i32.const {url_len})))
            )"#,
            info_escaped = info_json.replace('"', "\\\""),
            info_len = info_json.len(),
            url_escaped = url,
            url_len = url.len(),
        );

        let wasm = wat::parse_str(&wat_src).unwrap();
        let http = HttpClient::new(HttpConfig::default()).unwrap();
        let plugin =
            WasmPlugin::from_bytes_with_policy(&wasm, http, HostHttpPolicy::permissive_for_tests())
                .unwrap();
        let hits = plugin.search("anything", 1).await.unwrap();
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].name, "FromHTTP");
    }

    #[tokio::test]
    async fn wasm_plugin_can_call_host_http_request() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let captured = std::sync::Arc::new(std::sync::Mutex::new(String::new()));
        let captured_srv = captured.clone();
        tokio::spawn(async move {
            if let Ok((mut sock, _)) = listener.accept().await {
                let mut buf = [0u8; 1024];
                let n = sock.read(&mut buf).await.unwrap_or(0);
                *captured_srv.lock().unwrap() = String::from_utf8_lossy(&buf[..n]).to_string();
                let body = r#"[{"name":"FromPOST","url":"https://h.test/2","apiName":"NetWasm","type":"Movie"}]"#;
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                );
                let _ = sock.write_all(resp.as_bytes()).await;
            }
        });

        let req_json = format!(
            r#"{{"method":"POST","url":"http://{addr}/api","headers":{{"X-Test":"ok"}},"body":"hello=1"}}"#
        );
        let info_json = r#"{"name":"NetWasm","mainUrl":"https://h.test","lang":"en","supportedTypes":["Movie"],"hasMainPage":false}"#;
        let wat_src = format!(
            r#"(module
                (import "env" "host_http_request" (func $http_req (param i32 i32) (result i64)))
                (memory (export "memory") 1)
                (data (i32.const 1024) "{info_escaped}")
                (data (i32.const 2048) "{req_escaped}")
                (global $bump (mut i32) (i32.const 4096))
                (func (export "alloc") (param $len i32) (result i32)
                    (local $ptr i32)
                    (local.set $ptr (global.get $bump))
                    (global.set $bump (i32.add (global.get $bump) (local.get $len)))
                    (local.get $ptr))
                (func (export "rs_info") (result i64)
                    (i64.or (i64.shl (i64.const 1024) (i64.const 32)) (i64.const {info_len})))
                (func (export "rs_search") (param i32 i32) (result i64)
                    (call $http_req (i32.const 2048) (i32.const {req_len})))
            )"#,
            info_escaped = info_json.replace('"', "\\\""),
            info_len = info_json.len(),
            req_escaped = req_json.replace('"', "\\\""),
            req_len = req_json.len(),
        );

        let wasm = wat::parse_str(&wat_src).unwrap();
        let http = HttpClient::new(HttpConfig::default()).unwrap();
        let plugin =
            WasmPlugin::from_bytes_with_policy(&wasm, http, HostHttpPolicy::permissive_for_tests())
                .unwrap();
        let hits = plugin.search("anything", 1).await.unwrap();
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].name, "FromPOST");
        let raw_req = captured.lock().unwrap().clone();
        assert!(raw_req.starts_with("POST /api "));
        assert!(raw_req.to_ascii_lowercase().contains("x-test: ok"));
        assert!(raw_req.ends_with("hello=1"));
    }

    #[tokio::test]
    async fn hostile_guest_huge_len_and_oob_ptr_are_rejected() {
        let info_json = r#"{"name":"Hostile","mainUrl":"https://h.test","lang":"en","supportedTypes":["Movie"],"hasMainPage":false}"#;
        let wat_src = format!(
            r#"(module
                (memory (export "memory") 1)
                (data (i32.const 1024) "{info_escaped}")
                (func (export "alloc") (param i32) (result i32) (i32.const 2048))
                (func (export "rs_info") (result i64)
                    (i64.or (i64.shl (i64.const 1024) (i64.const 32)) (i64.const {info_len})))
                (func (export "rs_search") (param i32 i32) (result i64)
                    ;; huge len = 0x7FFF_FFFF
                    (i64.or (i64.shl (i64.const 1024) (i64.const 32)) (i64.const 2147483647)))
                (func (export "rs_load") (param i32 i32) (result i64)
                    ;; OOB ptr = 999999, len = 10
                    (i64.or (i64.shl (i64.const 999999) (i64.const 32)) (i64.const 10)))
            )"#,
            info_escaped = info_json.replace('"', "\\\""),
            info_len = info_json.len(),
        );
        let wasm = wat::parse_str(&wat_src).unwrap();
        let plugin = WasmPlugin::from_bytes(&wasm).unwrap();
        assert!(plugin.search("x", 1).await.is_err());
        assert!(plugin.load("x").await.is_err());
    }

    #[tokio::test]
    async fn hostile_guest_infinite_loop_traps_on_fuel() {
        let info_json = r#"{"name":"Looper","mainUrl":"https://h.test","lang":"en","supportedTypes":["Movie"],"hasMainPage":false}"#;
        let wat_src = format!(
            r#"(module
                (memory (export "memory") 1)
                (data (i32.const 1024) "{info_escaped}")
                (func (export "alloc") (param i32) (result i32) (i32.const 2048))
                (func (export "rs_info") (result i64)
                    (i64.or (i64.shl (i64.const 1024) (i64.const 32)) (i64.const {info_len})))
                (func (export "rs_search") (param i32 i32) (result i64)
                    (loop $inf (br $inf))
                    (i64.const 0))
            )"#,
            info_escaped = info_json.replace('"', "\\\""),
            info_len = info_json.len(),
        );
        let wasm = wat::parse_str(&wat_src).unwrap();
        let plugin = WasmPlugin::from_bytes(&wasm)
            .unwrap()
            .with_deadline(Duration::from_millis(150));
        let err = plugin.search("x", 1).await.unwrap_err();
        assert!(err.to_string().contains("deadline") || err.to_string().contains("trap"));
    }

    #[tokio::test]
    async fn hostile_guest_memory_grow_bomb_is_stopped_by_store_limits() {
        let info_json = r#"{"name":"MemBomb","mainUrl":"https://h.test","lang":"en","supportedTypes":["Movie"],"hasMainPage":false}"#;
        let wat_src = format!(
            r#"(module
                (memory (export "memory") 1)
                (data (i32.const 1024) "{info_escaped}")
                (func (export "alloc") (param i32) (result i32) (i32.const 2048))
                (func (export "rs_info") (result i64)
                    (i64.or (i64.shl (i64.const 1024) (i64.const 32)) (i64.const {info_len})))
                (func (export "rs_search") (param i32 i32) (result i64)
                    ;; try to grow by 4096 pages = 256 MiB (> 32 MiB StoreLimits)
                    (drop (memory.grow (i32.const 4096)))
                    (i64.const 0))
            )"#,
            info_escaped = info_json.replace('"', "\\\""),
            info_len = info_json.len(),
        );
        let wasm = wat::parse_str(&wat_src).unwrap();
        let plugin = WasmPlugin::from_bytes(&wasm).unwrap();
        assert!(plugin.search("x", 1).await.is_err());
    }

    #[tokio::test]
    async fn default_http_policy_blocks_localhost_private_metadata_and_http() {
        let policy = HostHttpPolicy::default();
        assert!(validate_and_resolve_url("http://example.com", &policy).await.is_err());
        assert!(validate_and_resolve_url("https://127.0.0.1/admin", &policy).await.is_err());
        assert!(validate_and_resolve_url("https://169.254.169.254/latest/meta-data", &policy).await.is_err());
        assert!(validate_and_resolve_url("https://10.0.0.1/secret", &policy).await.is_err());
        assert!(validate_and_resolve_url("https://192.168.1.1/router", &policy).await.is_err());

        let mut http_allowed_no_private = HostHttpPolicy::default();
        http_allowed_no_private.https_only = false;
        assert!(validate_and_resolve_url("http://127.0.0.1:8080/", &http_allowed_no_private).await.is_err());
    }

    #[tokio::test]
    async fn hostile_redirect_to_localhost_is_blocked() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            if let Ok((mut sock, _)) = listener.accept().await {
                let mut buf = [0u8; 512];
                let _ = sock.read(&mut buf).await;
                let resp = "HTTP/1.1 302 Found\r\nLocation: http://127.0.0.1:1/secret\r\nContent-Length: 0\r\n\r\n";
                let _ = sock.write_all(resp.as_bytes()).await;
            }
        });

        let mut policy = HostHttpPolicy::permissive_for_tests();
        policy.https_only = true; // will block http:// redirect target
        let err = execute_host_http(&policy, &Challenges::default(), "GET", &format!("http://{addr}/start"), None, None, None)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("blocked"));
    }

    #[test]
    fn resolves_github_repo_url_to_raw_repo_json_candidates() {
        let urls = resolve_repo_url_candidates("https://github.com/phisher98/cloudstream-extensions-phisher");
        assert!(urls.contains(&"https://raw.githubusercontent.com/phisher98/cloudstream-extensions-phisher/master/repo.json".to_string()));
        assert!(urls.contains(&"https://raw.githubusercontent.com/phisher98/cloudstream-extensions-phisher/builds/repo.json".to_string()));

        let urls_git = resolve_repo_url_candidates("https://github.com/owner/repo.git/tree/main");
        assert!(urls_git.contains(&"https://raw.githubusercontent.com/owner/repo/main/repo.json".to_string()));

        let direct = resolve_repo_url_candidates("https://example.com/repo.json");
        assert_eq!(direct, vec!["https://example.com/repo.json".to_string()]);

        let no_scheme = resolve_repo_url_candidates("github.com/owner/repo");
        assert!(no_scheme.contains(&"https://raw.githubusercontent.com/owner/repo/main/repo.json".to_string()));

        let blob = resolve_repo_url_candidates("https://github.com/owner/repo/blob/dev/custom/repo.json");
        assert_eq!(
            blob,
            vec!["https://raw.githubusercontent.com/owner/repo/dev/custom/repo.json".to_string()]
        );

        let tree_custom = resolve_repo_url_candidates("https://github.com/owner/repo/tree/dev");
        assert_eq!(
            tree_custom[0],
            "https://raw.githubusercontent.com/owner/repo/dev/repo.json".to_string()
        );
    }

    #[test]
    fn parses_real_world_cloudstream_tv_types() {
        let plugins_json = r#"[{
            "name": "Anichi",
            "internalName": "Anichi",
            "version": 31,
            "url": "https://example.com/Anichi.cs3",
            "language": "en",
            "tvTypes": ["AnimeMovie", "Anime", "OVA", "NSFW", "Music", "All", "Movie,Anime,Cartoon"],
            "status": 1
        }]"#;
        let entries: Vec<PluginEntry> = serde_json::from_str(plugins_json).unwrap();
        assert_eq!(entries.len(), 1);
        assert_eq!(
            entries[0].tv_types,
            vec![
                TvType::AnimeMovie,
                TvType::Anime,
                TvType::Ova,
                TvType::Nsfw,
                TvType::Audio,
                TvType::Others,
                TvType::Others,
            ]
        );
    }

    #[tokio::test]
    async fn wasm_provider_executes_full_main_api() {
        let info_json = r#"{"name":"TestWasm","mainUrl":"https://test.app","lang":"en","supportedTypes":["Movie"],"hasMainPage":true}"#;
        let home_json = r#"{"items":[{"name":"Featured","list":[{"name":"Bunny","url":"https://test.app/1","apiName":"TestWasm","type":"Movie"}],"isHorizontalImages":false}],"hasNext":false}"#;
        let search_json = r#"[{"name":"Bunny","url":"https://test.app/1","apiName":"TestWasm","type":"Movie"}]"#;
        let load_json = r#"{"name":"Bunny","url":"https://test.app/1","apiName":"TestWasm","type":"Movie","episodes":[{"data":"https://test.app/v.mp4","name":"Full","season":1,"episode":1}]}"#;
        let links_json = r#"[{"source":"TestWasm","name":"1080p","url":"https://test.app/v.mp4","referer":"","quality":1080,"isM3u8":false,"headers":{}}]"#;
        let wat_src = format!(
            r#"(module
                (memory (export "memory") 1)
                (data (i32.const 1024) "{info}")
                (data (i32.const 2048) "{home}")
                (data (i32.const 3072) "{search}")
                (data (i32.const 4096) "{load}")
                (data (i32.const 5120) "{links}")
                (func (export "alloc") (param i32) (result i32) (i32.const 8192))
                (func (export "rs_abi_version") (result i32) (i32.const 1))
                (func (export "rs_info") (result i64)
                    (i64.or (i64.shl (i64.const 1024) (i64.const 32)) (i64.const {info_len})))
                (func (export "rs_get_main_page") (param i32 i32) (result i64)
                    (i64.or (i64.shl (i64.const 2048) (i64.const 32)) (i64.const {home_len})))
                (func (export "rs_search") (param i32 i32) (result i64)
                    (i64.or (i64.shl (i64.const 3072) (i64.const 32)) (i64.const {search_len})))
                (func (export "rs_load") (param i32 i32) (result i64)
                    (i64.or (i64.shl (i64.const 4096) (i64.const 32)) (i64.const {load_len})))
                (func (export "rs_load_links") (param i32 i32) (result i64)
                    (i64.or (i64.shl (i64.const 5120) (i64.const 32)) (i64.const {links_len})))
            )"#,
            info = info_json.replace('"', "\\\""),
            info_len = info_json.len(),
            home = home_json.replace('"', "\\\""),
            home_len = home_json.len(),
            search = search_json.replace('"', "\\\""),
            search_len = search_json.len(),
            load = load_json.replace('"', "\\\""),
            load_len = load_json.len(),
            links = links_json.replace('"', "\\\""),
            links_len = links_json.len(),
        );
        let wasm = wat::parse_str(&wat_src).unwrap();
        let plugin = WasmPlugin::from_bytes(&wasm).unwrap();
        assert_eq!(plugin.info().name, "TestWasm");

        let home = plugin.get_main_page(1, &MainPageRequest::default()).await.unwrap();
        assert_eq!(home.items[0].list.len(), 1);

        let hits = plugin.search("bunny", 1).await.unwrap();
        assert_eq!(hits.len(), 1);

        let detail = plugin.load(&hits[0].url).await.unwrap();
        assert_eq!(detail.episodes.len(), 1);

        let links = plugin.load_links(&detail.episodes[0].data).await.unwrap();
        assert_eq!(links.len(), 1);
        assert!(links[0].url.ends_with(".mp4"));
    }

    #[tokio::test]
    async fn host_solve_challenge_requires_permission_and_returns_session() {
        struct MockSolver;
        #[async_trait]
        impl ChallengeSolver for MockSolver {
            async fn solve(&self, _url: &str) -> Result<ProviderSession, RustStreamError> {
                let mut cookies = HashMap::new();
                cookies.insert("cf_clearance".into(), "ok123".into());
                Ok(ProviderSession {
                    user_agent: "RustStreamTestUA/1.0".into(),
                    cookies,
                })
            }
        }

        let info_json = r#"{"name":"ChallengeTest","mainUrl":"https://cf.test","lang":"en","supportedTypes":["Movie"],"hasMainPage":false}"#;
        let target_url = "https://1.1.1.1/challenge";
        let wat_src = format!(
            r#"(module
                (import "env" "host_solve_challenge" (func $solve (param i32 i32) (result i64)))
                (memory (export "memory") 1)
                (data (i32.const 1024) "{info_escaped}")
                (data (i32.const 2048) "{url_escaped}")
                (global $bump (mut i32) (i32.const 4096))
                (func (export "alloc") (param $len i32) (result i32)
                    (local $ptr i32)
                    (local.set $ptr (global.get $bump))
                    (global.set $bump (i32.add (global.get $bump) (local.get $len)))
                    (local.get $ptr))
                (func (export "rs_info") (result i64)
                    (i64.or (i64.shl (i64.const 1024) (i64.const 32)) (i64.const {info_len})))
                (func (export "rs_search") (param i32 i32) (result i64)
                    (call $solve (i32.const 2048) (i32.const {url_len})))
            )"#,
            info_escaped = info_json.replace('"', "\\\""),
            info_len = info_json.len(),
            url_escaped = target_url,
            url_len = target_url.len(),
        );
        let wasm = wat::parse_str(&wat_src).unwrap();
        let http = HttpClient::new(HttpConfig::default()).unwrap();

        let denied = WasmPlugin::from_bytes_with_solver(
            &wasm,
            http.clone(),
            HostHttpPolicy::default(),
            Arc::new(Challenges::with_solver(Arc::new(MockSolver))),
        )
        .unwrap();
        assert!(denied.search("x", 1).await.is_err());

        let mut allowed_policy = HostHttpPolicy::default();
        allowed_policy.allow_challenge_solver = true;
        allowed_policy.allowed_domains = Some(vec!["1.1.1.1".into()]);
        let allowed = WasmPlugin::from_bytes_with_solver(
            &wasm,
            http,
            allowed_policy,
            Arc::new(Challenges::with_solver(Arc::new(MockSolver))),
        )
        .unwrap();
        let raw_err = allowed.search("x", 1).await.unwrap_err().to_string();
        assert!(raw_err.contains("expected value") || raw_err.contains("invalid type"));
    }

    #[tokio::test]
    async fn empty_allowlist_permits_https_and_permissions_persist_across_load_all() {
        let empty_policy = HostHttpPolicy::from_permissions(&PluginPermissions::default());
        assert!(empty_policy.allowed_domains.is_none());

        let dir = std::env::temp_dir().join(format!("ruststream_perm_persist_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let mgr = PluginManager::new(&dir).unwrap();
        let info_json = r#"{"name":"PermTest","mainUrl":"https://allowed.example","lang":"en","supportedTypes":["Movie"],"hasMainPage":false}"#;
        let wat_src = format!(
            r#"(module (memory (export "memory") 1) (data (i32.const 1024) "{info}")
                (func (export "alloc") (param i32) (result i32) (i32.const 2048))
                (func (export "rs_abi_version") (result i32) (i32.const 1))
                (func (export "rs_info") (result i64) (i64.or (i64.shl (i64.const 1024) (i64.const 32)) (i64.const {len}))))"#,
            info = info_json.replace('"', "\\\""),
            len = info_json.len(),
        );
        let wasm = wat::parse_str(&wat_src).unwrap();
        let digest = sha256_hex(&wasm);
        mgr.install_bytes_verified("PermTest", &wasm, &digest).unwrap();
        mgr.save_permissions(
            "PermTest",
            &PluginPermissions {
                allowed_domains: vec!["allowed.example".into()],
                ..Default::default()
            },
        )
        .unwrap();
        let loaded = mgr.load_all(&ApiHolder::new()).unwrap();
        assert_eq!(loaded.len(), 1);
        let restored = mgr.load_permissions("PermTest").unwrap();
        assert_eq!(restored.allowed_domains, vec!["allowed.example"]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn host_http_rejects_non_2xx_and_strips_auth_on_cross_origin_redirect() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        let target = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let target_addr = target.local_addr().unwrap();
        let (tx, rx) = tokio::sync::oneshot::channel::<String>();
        tokio::spawn(async move {
            if let Ok((mut sock, _)) = target.accept().await {
                let mut buf = [0u8; 2048];
                let n = sock.read(&mut buf).await.unwrap_or(0);
                let _ = tx.send(String::from_utf8_lossy(&buf[..n]).to_string());
                let _ = sock
                    .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok")
                    .await;
            }
        });

        let origin = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let origin_addr = origin.local_addr().unwrap();
        tokio::spawn(async move {
            for i in 0..2 {
                if let Ok((mut sock, _)) = origin.accept().await {
                    let mut buf = [0u8; 1024];
                    let _ = sock.read(&mut buf).await;
                    let resp = if i == 0 {
                        "HTTP/1.1 403 Forbidden\r\nContent-Length: 4\r\n\r\nnope".to_string()
                    } else {
                        format!(
                            "HTTP/1.1 302 Found\r\nLocation: http://{target_addr}/final\r\nContent-Length: 0\r\n\r\n"
                        )
                    };
                    let _ = sock.write_all(resp.as_bytes()).await;
                }
            }
        });

        let policy = HostHttpPolicy::permissive_for_tests();
        let err = execute_host_http(&policy, &Challenges::default(), "GET", &format!("http://{origin_addr}/403"), None, None, None)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("403"));

        let mut hdrs = HashMap::new();
        hdrs.insert("Authorization".into(), "Bearer secret".into());
        hdrs.insert("Cookie".into(), "sid=123".into());
        let body = execute_host_http(
            &policy,
            &Challenges::default(),
            "GET",
            &format!("http://{origin_addr}/redir"),
            Some(&hdrs),
            None,
            None,
        )
        .await
        .unwrap();
        assert_eq!(body, "ok");
        let received = rx.await.unwrap().to_ascii_lowercase();
        assert!(!received.contains("authorization:"));
        assert!(!received.contains("cookie:"));
        assert!(received.contains("user-agent: ruststream/"));
    }

    #[tokio::test]
    async fn validate_media_url_blocks_file_loopback_and_private_ips() {
        for bad in [
            "file:///etc/passwd",
            "http://127.0.0.1/video.mp4",
            "http://10.0.0.1/video.mp4",
            "http://192.168.1.10/video.mp4",
            "http://[::1]/video.mp4",
        ] {
            assert!(validate_media_url(bad, false).await.is_err(), "{bad} should be blocked");
        }
    }

    #[tokio::test]
    async fn abi_v2_streams_links_and_subtitles_and_preserves_partial_on_failure() {
        let info_json = r#"{"name":"StreamV2","mainUrl":"https://v2.test","lang":"en","supportedTypes":["Movie"],"hasMainPage":false}"#;
        let link_json = r#"{"source":"V2","name":"1080p","url":"https://cdn.test/v.mp4","referer":"","quality":1080,"isM3u8":false,"headers":{}}"#;
        let sub_json = r#"{"lang":"English","url":"https://cdn.test/en.vtt","headers":{}}"#;
        let wat_src = format!(
            r#"(module
                (import "env" "host_emit_link" (func $emit_link (param i32 i32) (result i32)))
                (import "env" "host_emit_subtitle" (func $emit_sub (param i32 i32) (result i32)))
                (memory (export "memory") 1)
                (data (i32.const 1024) "{info}")
                (data (i32.const 2048) "{link}")
                (data (i32.const 3072) "{sub}")
                (func (export "alloc") (param i32) (result i32) (i32.const 8192))
                (func (export "rs_abi_version") (result i32) (i32.const 2))
                (func (export "rs_info") (result i64)
                    (i64.or (i64.shl (i64.const 1024) (i64.const 32)) (i64.const {info_len})))
                (func (export "rs_load_links_stream") (param i32 i32) (result i32)
                    (drop (call $emit_link (i32.const 2048) (i32.const {link_len})))
                    (drop (call $emit_sub (i32.const 3072) (i32.const {sub_len})))
                    (i32.const 0))
            )"#,
            info = info_json.replace('"', "\\\""),
            info_len = info_json.len(),
            link = link_json.replace('"', "\\\""),
            link_len = link_json.len(),
            sub = sub_json.replace('"', "\\\""),
            sub_len = sub_json.len(),
        );
        let wasm = wat::parse_str(&wat_src).unwrap();
        let plugin = WasmPlugin::from_bytes(&wasm).unwrap();
        let (tx, mut rx) = tokio::sync::mpsc::channel(16);
        let res = plugin.load_links_stream("ep1", tx).await;
        assert!(res.is_err());

        let ev1 = rx.recv().await.unwrap();
        let ev2 = rx.recv().await.unwrap();
        assert!(matches!(ev1, LinkEvent::Link(ref l) if l.url == "https://cdn.test/v.mp4"));
        assert!(matches!(ev2, LinkEvent::Subtitle(ref s) if s.lang == "English"));
    }

    fn guest_with_search(imports: &str, body: &str) -> Vec<u8> {
        let info = r#"{"name":"Guest","mainUrl":"https://h.test","lang":"en","supportedTypes":["Movie"],"hasMainPage":false}"#;
        wat::parse_str(format!(
            r#"(module {imports}
                (memory (export "memory") 1)
                (data (i32.const 1024) "{}")
                (data (i32.const 3000) "https://1.1.1.1:81/")
                (func (export "alloc") (param i32) (result i32) (i32.const 2048))
                (func (export "rs_info") (result i64)
                    (i64.or (i64.shl (i64.const 1024) (i64.const 32)) (i64.const {})))
                (func (export "rs_search") (param i32 i32) (result i64) {body}))"#,
            info.replace('"', "\\\""),
            info.len(),
        ))
        .unwrap()
    }

    #[tokio::test]
    async fn guest_panic_is_an_error_not_a_crash() {
        let plugin = WasmPlugin::from_bytes(&guest_with_search("", "unreachable")).unwrap();
        assert!(plugin.search("x", 1).await.is_err());
    }

    #[tokio::test]
    async fn deadline_during_host_http_is_an_error_not_a_crash() {
        let wasm = guest_with_search(
            r#"(import "env" "host_http_get" (func $get (param i32 i32) (result i64)))"#,
            "(call $get (i32.const 3000) (i32.const 19))",
        );
        let plugin = WasmPlugin::from_bytes(&wasm)
            .unwrap()
            .with_deadline(Duration::from_millis(150));
        assert!(plugin.search("x", 1).await.is_err());
    }

    #[tokio::test]
    async fn guest_that_loops_at_startup_is_rejected() {
        let wasm = wat::parse_str(
            r#"(module (memory (export "memory") 1)
                (func (export "alloc") (param i32) (result i32) (i32.const 0))
                (func (export "rs_info") (result i64) (loop $l (br $l)) (i64.const 0)))"#,
        )
        .unwrap();
        let http = HttpClient::new(HttpConfig::default()).unwrap();
        // Shorter than the built-in deadline: proves the guest yields and can be cancelled.
        let load = WasmPlugin::from_bytes_async(&wasm, http, HostHttpPolicy::default());
        assert!(tokio::time::timeout(Duration::from_millis(200), load).await.is_err());
    }

    #[test]
    fn plugin_name_without_usable_characters_is_rejected() {
        let dir = std::env::temp_dir().join(format!("ruststream_name_test_{}", std::process::id()));
        let mgr = PluginManager::new(&dir).unwrap();
        assert!(mgr.install_bytes("\u{30a2}\u{30cb}\u{30e1}", b"x").is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
