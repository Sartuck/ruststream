mod hls;

use std::collections::{BTreeMap, HashMap};
use std::hash::{DefaultHasher, Hash, Hasher};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, OnceLock};

use async_trait::async_trait;
use reqwest::header::RANGE;
use reqwest::{Client, StatusCode};
use ruststream_core::error::RustStreamError;
use serde::{Deserialize, Serialize};
use tokio::io::AsyncWriteExt;
use tokio::sync::{watch, Mutex, RwLock};
use tokio::task::JoinHandle;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub enum DownloadState {
    #[default]
    Queued,
    Downloading,
    Paused,
    Completed,
    Failed(String),
}

/// The title a file belongs to, so that it can be played, tracked and grouped offline.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase", default)]
pub struct DownloadSource {
    pub provider: String,
    pub media_url: String,
    pub episode_data: String,
    pub title: String,
    pub poster_url: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase", default)]
pub struct DownloadJob {
    pub id: u64,
    pub url: String,
    pub dest_path: PathBuf,
    pub total_bytes: Option<u64>,
    pub downloaded_bytes: u64,
    pub state: DownloadState,
    pub headers: HashMap<String, String>,
    pub hls: bool,
    /// Finished and total segments of an HLS stream, whose size is not known up front.
    pub segments: Option<(usize, usize)>,
    /// Sound of an HLS stream that keeps it apart from the picture.
    pub audio_path: Option<PathBuf>,
    /// Language and URL; the files are saved beside the video.
    pub subtitles: Vec<(String, String)>,
    pub source: DownloadSource,
}

impl DownloadJob {
    /// 0.0 to 1.0
    pub fn progress(&self) -> f32 {
        match (&self.state, self.segments, self.total_bytes) {
            (DownloadState::Completed, ..) => 1.0,
            (_, Some((done, total)), _) if total > 0 => done as f32 / total as f32,
            (_, _, Some(total)) if total > 0 => self.downloaded_bytes as f32 / total as f32,
            _ => 0.0,
        }
    }

    /// The subtitle files saved beside the video: language and path.
    pub fn subtitle_files(&self) -> Vec<(String, PathBuf)> {
        self.subtitles
            .iter()
            .map(|(lang, url)| (lang.clone(), subtitle_path(&self.dest_path, lang, url)))
            .filter(|(_, path)| path.exists())
            .collect()
    }
}

/// Why a download stopped before its end.
enum Stop {
    Cancelled,
    Failed(RustStreamError),
}

impl From<RustStreamError> for Stop {
    fn from(e: RustStreamError) -> Self {
        Self::Failed(e)
    }
}

type Cancel = watch::Receiver<bool>;

/// Run a network wait that a pause may interrupt. File writes stay outside, so none is cut in half.
async fn or_cancel<T>(cancel: &mut Cancel, work: impl std::future::Future<Output = T>) -> Result<T, Stop> {
    tokio::select! {
        biased;
        _ = cancel.wait_for(|c| *c) => Err(Stop::Cancelled),
        out = work => Ok(out),
    }
}

/// Makes addresses that HTTP cannot fetch, such as magnet links, available over it.
#[async_trait]
pub trait Opener: Send + Sync {
    /// `None` when the address needs no help.
    async fn open(&self, url: &str) -> Result<Option<String>, RustStreamError>;
    /// The download stopped or finished.
    async fn close(&self, url: &str);
}

struct Inner {
    opener: OnceLock<Arc<dyn Opener>>,
    client: Client,
    next_id: AtomicU64,
    parallel: AtomicUsize,
    connections: AtomicUsize,
    jobs: RwLock<BTreeMap<u64, DownloadJob>>,
    running: Mutex<HashMap<u64, (watch::Sender<bool>, JoinHandle<()>)>>,
    changed: watch::Sender<u64>,
    store: Option<PathBuf>,
}

/// A download queue for direct files (with `Range` resume) and HLS streams.
#[derive(Clone)]
pub struct DownloadManager {
    inner: Arc<Inner>,
}

impl DownloadManager {
    pub fn new() -> Result<Self, RustStreamError> {
        Self::with_store(None)
    }

    /// Keep the list of downloads in `store` between runs. Unfinished ones come back paused.
    pub fn with_store(store: Option<PathBuf>) -> Result<Self, RustStreamError> {
        let client = Client::builder()
            .use_rustls_tls()
            .build()
            .map_err(|e| RustStreamError::Network(e.to_string()))?;
        Ok(Self::build(client, store))
    }

    pub fn with_client(client: Client) -> Self {
        Self::build(client, None)
    }

    fn build(client: Client, store: Option<PathBuf>) -> Self {
        let saved: Vec<DownloadJob> = store
            .as_ref()
            .and_then(|p| std::fs::read(p).ok())
            .and_then(|raw| serde_json::from_slice(&raw).ok())
            .unwrap_or_default();
        let jobs: BTreeMap<u64, DownloadJob> = saved
            .into_iter()
            .map(|mut j| {
                if matches!(j.state, DownloadState::Queued | DownloadState::Downloading) {
                    j.state = DownloadState::Paused;
                }
                (j.id, j)
            })
            .collect();
        Self {
            inner: Arc::new(Inner {
                opener: OnceLock::new(),
                client,
                next_id: AtomicU64::new(jobs.keys().last().map_or(1, |id| id + 1)),
                parallel: AtomicUsize::new(2),
                connections: AtomicUsize::new(3),
                jobs: RwLock::new(jobs),
                running: Mutex::new(HashMap::new()),
                changed: watch::channel(0).0,
                store,
            }),
        }
    }

    /// Set before the first download; later calls change nothing.
    pub fn set_opener(&self, opener: Arc<dyn Opener>) {
        let _ = self.inner.opener.set(opener);
    }

    /// How many files download at once, and how many HLS segments each fetches at once.
    pub async fn set_limits(&self, parallel: usize, connections: usize) {
        self.inner.parallel.store(parallel.max(1), Ordering::Relaxed);
        self.inner.connections.store(connections.max(1), Ordering::Relaxed);
        self.pump().await;
    }

    pub async fn get(&self, id: u64) -> Option<DownloadJob> {
        self.inner.jobs.read().await.get(&id).cloned()
    }

    /// Oldest first.
    pub async fn list(&self) -> Vec<DownloadJob> {
        self.inner.jobs.read().await.values().cloned().collect()
    }

    pub async fn download_now(&self, url: &str, dest: impl AsRef<Path>) -> Result<u64, RustStreamError> {
        let id = self
            .enqueue(DownloadJob { url: url.into(), dest_path: dest.as_ref().into(), ..Default::default() })
            .await?;
        self.wait(id).await?;
        Ok(id)
    }

    /// Wait until a download finishes, fails or is paused.
    pub async fn wait(&self, id: u64) -> Result<(), RustStreamError> {
        let mut changed = self.inner.changed.subscribe();
        loop {
            match self.get(id).await.map(|j| j.state) {
                Some(DownloadState::Failed(e)) => return Err(RustStreamError::ErrorLoading(e)),
                Some(DownloadState::Queued | DownloadState::Downloading) => {}
                _ => return Ok(()),
            }
            if changed.changed().await.is_err() {
                return Ok(());
            }
        }
    }

    /// Add a download. It starts at once, or when an earlier one makes room. `id` and `state` are set here.
    pub async fn enqueue(&self, mut job: DownloadJob) -> Result<u64, RustStreamError> {
        let id = self.inner.next_id.fetch_add(1, Ordering::Relaxed);
        {
            let mut jobs = self.inner.jobs.write().await;
            let same_file = |j: &DownloadJob| j.dest_path == job.dest_path;
            if jobs
                .values()
                .any(|j| same_file(j) && matches!(j.state, DownloadState::Queued | DownloadState::Downloading))
            {
                return Err(RustStreamError::ErrorLoading("this file is already downloading".into()));
            }
            // A new attempt at a file takes the place of the old one.
            jobs.retain(|_, j| !same_file(j));
            job.id = id;
            job.state = DownloadState::Queued;
            jobs.insert(id, job);
        }
        self.save().await;
        self.pump().await;
        Ok(id)
    }

    pub async fn pause(&self, id: u64) {
        self.stop(id).await;
        if let Some(job) = self.inner.jobs.write().await.get_mut(&id) {
            if matches!(job.state, DownloadState::Queued | DownloadState::Downloading) {
                job.state = DownloadState::Paused;
            }
        }
        self.save().await;
        self.pump().await;
    }

    /// Continue a paused download, or retry a failed one.
    pub async fn resume(&self, id: u64) {
        if let Some(job) = self.inner.jobs.write().await.get_mut(&id) {
            if matches!(job.state, DownloadState::Paused | DownloadState::Failed(_)) {
                job.state = DownloadState::Queued;
            }
        }
        self.save().await;
        self.pump().await;
    }

    /// Stop a download and delete its files.
    pub async fn remove(&self, id: u64) -> Result<(), RustStreamError> {
        self.stop(id).await;
        let Some(job) = self.inner.jobs.write().await.remove(&id) else {
            return Ok(());
        };
        let mut files = vec![job.dest_path.clone()];
        files.extend(job.audio_path.clone());
        files.extend(job.subtitle_files().into_iter().map(|(_, p)| p));
        for base in [job.dest_path.clone(), audio_path(&job.dest_path)] {
            files.extend([with_suffix(&base, ".part"), with_suffix(&base, ".part.src")]);
        }
        let mut failed = None;
        for file in files {
            match tokio::fs::remove_file(&file).await {
                Err(e) if e.kind() != std::io::ErrorKind::NotFound => failed = Some(e),
                _ => {}
            }
        }
        self.save().await;
        self.pump().await;
        failed.map_or(Ok(()), |e| Err(RustStreamError::ErrorLoading(format!("could not delete the file: {e}"))))
    }

    /// Ask a running download to stop, and wait until it has.
    async fn stop(&self, id: u64) {
        let running = self.inner.running.lock().await.remove(&id);
        if let Some((cancel, task)) = running {
            let _ = cancel.send(true);
            let _ = task.await;
        }
    }

    /// Start queued downloads while there is room.
    // Boxed: a finished download calls this again, and an async fn cannot contain itself.
    fn pump(&self) -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send + '_>> {
        Box::pin(async move {
            let mut running = self.inner.running.lock().await;
            let mut jobs = self.inner.jobs.write().await;
            let active = jobs.values().filter(|j| j.state == DownloadState::Downloading).count();
            let room = self.inner.parallel.load(Ordering::Relaxed).saturating_sub(active);
            for job in jobs.values_mut().filter(|j| j.state == DownloadState::Queued).take(room) {
                job.state = DownloadState::Downloading;
                let (cancel_tx, cancel) = watch::channel(false);
                let (mgr, job) = (self.clone(), job.clone());
                let id = job.id;
                let task = tokio::spawn(async move { mgr.run(job, cancel).await });
                running.insert(id, (cancel_tx, task));
            }
        })
    }

    async fn run(&self, job: DownloadJob, mut cancel: Cancel) {
        let id = job.id;
        let res = match job.dest_path.parent().map(std::fs::create_dir_all) {
            Some(Err(e)) => Err(Stop::Failed(io_err(e))),
            _ if job.hls => self.run_hls(&job, &mut cancel).await,
            _ => self.run_opened(&job, &mut cancel).await,
        };
        if matches!(res, Err(Stop::Cancelled)) {
            return; // whoever cancelled sets the state
        }
        if res.is_ok() {
            self.save_subtitles(id).await;
        }
        self.update(id, |j| {
            j.state = match res {
                Err(Stop::Failed(e)) => DownloadState::Failed(e.to_string()),
                _ => DownloadState::Completed,
            }
        })
        .await;
        self.save().await;
        self.inner.running.lock().await.remove(&id);
        self.pump().await;
    }

    async fn update(&self, id: u64, change: impl FnOnce(&mut DownloadJob)) {
        if let Some(job) = self.inner.jobs.write().await.get_mut(&id) {
            change(job);
        }
        self.inner.changed.send_modify(|n| *n += 1);
    }

    async fn save(&self) {
        self.inner.changed.send_modify(|n| *n += 1);
        let Some(path) = &self.inner.store else { return };
        // Written while the list is locked, so an older list never lands on top of a newer one.
        let jobs = self.inner.jobs.write().await;
        let list: Vec<&DownloadJob> = jobs.values().collect();
        let tmp = with_suffix(path, ".tmp");
        let saved = serde_json::to_vec(&list)
            .map_err(std::io::Error::other)
            .and_then(|raw| std::fs::write(&tmp, raw))
            .and_then(|()| std::fs::rename(&tmp, path));
        if let Err(e) = saved {
            eprintln!("could not save the download list: {e}");
        }
    }

    /// A missing subtitle is no reason to fail a finished video.
    async fn save_subtitles(&self, id: u64) {
        let Some(job) = self.get(id).await else { return };
        for (lang, url) in &job.subtitles {
            let path = subtitle_path(&job.dest_path, lang, url);
            let saved = async {
                let body = self.fetch(url, &job.headers, None).await?;
                tokio::fs::write(&path, body).await.map_err(io_err)
            };
            if let Err(e) = saved.await {
                eprintln!("subtitle `{lang}` not saved: {e}");
            }
        }
    }

    fn request(&self, url: &str, headers: &HashMap<String, String>, range: Option<String>) -> reqwest::RequestBuilder {
        let mut req = self.inner.client.get(url);
        for (k, v) in headers {
            req = req.header(k.as_str(), v.as_str());
        }
        match range {
            Some(range) => req.header(RANGE, range),
            None => req,
        }
    }

    /// A whole small file: a playlist, key, segment or subtitle. Three attempts.
    async fn fetch(
        &self,
        url: &str,
        headers: &HashMap<String, String>,
        range: Option<(u64, u64)>,
    ) -> Result<Vec<u8>, RustStreamError> {
        let mut attempt = 0;
        loop {
            let res = async {
                let range = range.map(|(start, len)| format!("bytes={start}-{}", start + len - 1));
                let resp = self.request(url, headers, range).send().await.map_err(net_err)?;
                if !resp.status().is_success() {
                    return Err(status_err(resp.status(), url));
                }
                resp.bytes().await.map(|b| b.to_vec()).map_err(net_err)
            };
            match tokio::time::timeout(std::time::Duration::from_secs(60), res).await {
                Ok(Ok(body)) => return Ok(body),
                Ok(Err(e)) if attempt == 2 => return Err(e),
                Err(_) if attempt == 2 => return Err(RustStreamError::Network("timed out".into())),
                _ => attempt += 1,
            }
            tokio::time::sleep(std::time::Duration::from_secs(attempt)).await;
        }
    }

    async fn run_opened(&self, job: &DownloadJob, cancel: &mut Cancel) -> Result<(), Stop> {
        let Some(opener) = self.inner.opener.get() else {
            return self.run_file(job, &job.url, cancel).await;
        };
        let res = match or_cancel(cancel, opener.open(&job.url)).await {
            Ok(Ok(address)) => self.run_file(job, address.as_deref().unwrap_or(&job.url), cancel).await,
            Ok(Err(e)) => Err(e.into()),
            Err(stop) => Err(stop),
        };
        opener.close(&job.url).await;
        res
    }

    /// `url` is where the bytes come from; `job.url` is what identifies them.
    async fn run_file(&self, job: &DownloadJob, url: &str, cancel: &mut Cancel) -> Result<(), Stop> {
        let (id, dest) = (job.id, job.dest_path.as_path());
        // Bytes go to `<dest>.part` so a finished file is never mistaken for a partial one.
        // `<dest>.part.src` names the link they came from: bytes of another link must not be
        // continued. It holds a hash because links can contain access tokens.
        let part = &with_suffix(dest, ".part");
        let source_path = with_suffix(dest, ".part.src");
        let source = url_fingerprint(&job.url);
        let existing_len = match tokio::fs::read_to_string(&source_path).await {
            Ok(saved) if saved == source => tokio::fs::metadata(part).await.map(|m| m.len()).unwrap_or(0),
            _ => {
                // Drop the old bytes before renaming their source, so a crash cannot mix them.
                tokio::fs::File::create(part).await.map_err(io_err)?;
                tokio::fs::write(&source_path, &source).await.map_err(io_err)?;
                0
            }
        };

        let send = |range| self.request(url, &job.headers, range).send();
        let range = (existing_len > 0).then(|| format!("bytes={existing_len}-"));
        let mut resp = or_cancel(cancel, send(range)).await?.map_err(net_err)?;
        if resp.status() == StatusCode::RANGE_NOT_SATISFIABLE && existing_len > 0 {
            // The partial file does not fit this resource: start over.
            resp = or_cancel(cancel, send(None)).await?.map_err(net_err)?;
        }

        let status = resp.status();
        if !status.is_success() {
            return Err(status_err(status, url).into());
        }

        let resume = status == StatusCode::PARTIAL_CONTENT && existing_len > 0;
        let mut downloaded = if resume { existing_len } else { 0 };
        let total = resp.content_length().map(|len| downloaded + len);
        let mut file = if resume {
            tokio::fs::OpenOptions::new().append(true).open(part).await
        } else {
            tokio::fs::File::create(part).await
        }
        .map_err(io_err)?;

        loop {
            let chunk = match or_cancel(cancel, resp.chunk()).await {
                Ok(chunk) => chunk.map_err(net_err)?,
                Err(stop) => {
                    file.flush().await.map_err(io_err)?;
                    return Err(stop);
                }
            };
            let Some(chunk) = chunk else { break };
            file.write_all(&chunk).await.map_err(io_err)?;
            downloaded += chunk.len() as u64;
            self.update(id, |j| {
                j.total_bytes = total;
                j.downloaded_bytes = downloaded;
            })
            .await;
        }
        file.flush().await.map_err(io_err)?;
        drop(file);
        tokio::fs::rename(part, dest).await.map_err(io_err)?;
        let _ = tokio::fs::remove_file(&source_path).await;
        self.update(id, |j| {
            j.total_bytes = total.or(Some(downloaded));
            j.downloaded_bytes = downloaded;
        })
        .await;
        Ok(())
    }
}

fn io_err(e: std::io::Error) -> RustStreamError {
    RustStreamError::ErrorLoading(e.to_string())
}

fn net_err(e: reqwest::Error) -> RustStreamError {
    RustStreamError::Network(e.without_url().to_string())
}

fn status_err(status: StatusCode, url: &str) -> RustStreamError {
    let safe = url.split(['?', '#']).next().unwrap_or(url);
    RustStreamError::Network(format!("HTTP {status} for {safe}"))
}

fn with_suffix(path: &Path, suffix: &str) -> PathBuf {
    let mut out = path.as_os_str().to_owned();
    out.push(suffix);
    PathBuf::from(out)
}

fn audio_path(dest: &Path) -> PathBuf {
    dest.with_extension("audio.mp4")
}

fn subtitle_path(dest: &Path, lang: &str, url: &str) -> PathBuf {
    let lang: String = lang.chars().map(|c| if c.is_alphanumeric() { c } else { '_' }).collect();
    let path = url.split(['?', '#']).next().unwrap_or(url).to_ascii_lowercase();
    let ext = ["vtt", "ass", "ssa", "srt"].into_iter().find(|e| path.ends_with(e)).unwrap_or("srt");
    dest.with_extension(format!("{lang}.{ext}"))
}

fn url_fingerprint(url: &str) -> String {
    let mut hasher = DefaultHasher::new();
    url.hash(&mut hasher);
    format!("{:016x}", hasher.finish())
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    #[tokio::test]
    async fn download_manager_streams_file_and_tracks_completed_state() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            if let Ok((mut sock, _)) = listener.accept().await {
                let mut buf = [0u8; 512];
                let _ = sock.read(&mut buf).await;
                let body = b"hello-ruststream-video";
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                );
                let _ = sock.write_all(resp.as_bytes()).await;
                let _ = sock.write_all(body).await;
            }
        });

        let dest = std::env::temp_dir().join(format!("rs_dl_test_{}.bin", std::process::id()));
        let _ = std::fs::remove_file(&dest);

        let client = Client::builder().no_proxy().build().unwrap();
        let mgr = DownloadManager::with_client(client);
        let id = mgr
            .download_now(&format!("http://{addr}/video.mp4"), &dest)
            .await
            .unwrap();

        let job = mgr.get(id).await.unwrap();
        assert_eq!(job.state, DownloadState::Completed);
        assert_eq!(std::fs::read(&dest).unwrap(), b"hello-ruststream-video");
        let _ = std::fs::remove_file(&dest);
    }

    #[tokio::test]
    async fn an_opener_supplies_the_address_and_is_told_when_the_download_ends() {
        struct Local(String, Mutex<Vec<String>>);
        #[async_trait]
        impl Opener for Local {
            async fn open(&self, url: &str) -> Result<Option<String>, RustStreamError> {
                Ok(url.starts_with("magnet:").then(|| self.0.clone()))
            }
            async fn close(&self, url: &str) {
                self.1.lock().await.push(url.into());
            }
        }
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let local = Arc::new(Local(format!("http://{}/x", listener.local_addr().unwrap()), Mutex::default()));
        tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            let _ = sock.read(&mut [0u8; 512]).await;
            let _ = sock.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok").await;
        });
        let dest = std::env::temp_dir().join(format!("rs_dl_opener_{}.bin", std::process::id()));
        let mgr = DownloadManager::with_client(Client::builder().no_proxy().build().unwrap());
        mgr.set_opener(local.clone());
        mgr.download_now("magnet:?xt=1", &dest).await.unwrap();
        assert_eq!(std::fs::read(&dest).unwrap(), b"ok");
        assert_eq!(*local.1.lock().await, ["magnet:?xt=1"]);
        let _ = std::fs::remove_file(&dest);
    }

    #[tokio::test]
    async fn finished_file_is_replaced_and_partial_file_is_resumed() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            const BODY: &[u8] = b"0123456789";
            while let Ok((mut sock, _)) = listener.accept().await {
                let mut buf = [0u8; 1024];
                let n = sock.read(&mut buf).await.unwrap_or(0);
                let req = String::from_utf8_lossy(&buf[..n]).to_ascii_lowercase();
                let start = req
                    .split("range: bytes=")
                    .nth(1)
                    .and_then(|r| r.split('-').next())
                    .and_then(|r| r.parse::<usize>().ok());
                let (status, body) = match start {
                    Some(s) if s >= BODY.len() => ("416 Range Not Satisfiable", &BODY[..0]),
                    Some(s) => ("206 Partial Content", &BODY[s..]),
                    None => ("200 OK", BODY),
                };
                let head = format!(
                    "HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                );
                let _ = sock.write_all(head.as_bytes()).await;
                let _ = sock.write_all(body).await;
            }
        });

        let dir = std::env::temp_dir().join(format!("rs_dl_resume_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let dest = dir.join("v.mp4");
        let part = dir.join("v.mp4.part");
        let source = dir.join("v.mp4.part.src");
        let mgr = DownloadManager::with_client(Client::builder().no_proxy().build().unwrap());
        let url = format!("http://{addr}/v.mp4");

        // A different, already finished file must not be appended to.
        std::fs::write(&dest, b"old").unwrap();
        mgr.download_now(&url, &dest).await.unwrap();
        assert_eq!(std::fs::read(&dest).unwrap(), b"0123456789");

        std::fs::write(&part, b"0123").unwrap();
        std::fs::write(&source, url_fingerprint(&url)).unwrap();
        mgr.download_now(&url, &dest).await.unwrap();
        assert_eq!(std::fs::read(&dest).unwrap(), b"0123456789");

        // Partial file already complete (crash before rename): server answers 416.
        std::fs::write(&part, b"0123456789").unwrap();
        std::fs::write(&source, url_fingerprint(&url)).unwrap();
        mgr.download_now(&url, &dest).await.unwrap();
        assert_eq!(std::fs::read(&dest).unwrap(), b"0123456789");
        assert!(!part.exists() && !source.exists());

        // Partial file from another mirror: start over instead of joining two videos.
        std::fs::write(&part, b"XXXX").unwrap();
        std::fs::write(&source, url_fingerprint("https://other.test/v.mp4")).unwrap();
        mgr.download_now(&url, &dest).await.unwrap();
        assert_eq!(std::fs::read(&dest).unwrap(), b"0123456789");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Serves each path from a map; every other path is a 404.
    async fn serve(files: Vec<(&'static str, Vec<u8>)>, delay_ms: u64) -> String {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            while let Ok((mut sock, _)) = listener.accept().await {
                let files = files.clone();
                tokio::spawn(async move {
                    let mut buf = [0u8; 1024];
                    let n = sock.read(&mut buf).await.unwrap_or(0);
                    let req = String::from_utf8_lossy(&buf[..n]).into_owned();
                    let path = req.split_whitespace().nth(1).unwrap_or("/").to_string();
                    let found = files.iter().find(|(p, _)| *p == path);
                    let (status, body) = found.map_or(("404 Not Found", Vec::new()), |(_, b)| ("200 OK", b.clone()));
                    tokio::time::sleep(std::time::Duration::from_millis(delay_ms)).await;
                    let head = format!("HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", body.len());
                    let _ = sock.write_all(head.as_bytes()).await;
                    let _ = sock.write_all(&body).await;
                });
            }
        });
        format!("http://{addr}")
    }

    fn test_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("rs_dl_{name}_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn manager(store: Option<PathBuf>) -> DownloadManager {
        DownloadManager::build(Client::builder().no_proxy().build().unwrap(), store)
    }

    #[tokio::test]
    async fn hls_picks_the_best_variant_decrypts_and_keeps_segment_order() {
        use aes::cipher::{block_padding::Pkcs7, BlockEncryptMut, KeyIvInit};
        let key = *b"0123456789abcdef";
        let mut iv = [0u8; 16];
        iv[15] = 7; // the media sequence number, as no IV is given
        let secret = cbc::Encryptor::<aes::Aes128>::new(&key.into(), &iv.into()).encrypt_padded_vec_mut::<Pkcs7>(b"AAA");
        let base = serve(
            vec![
                ("/m.m3u8", b"#EXTM3U\n#EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID=\"a\",NAME=\"x\",URI=\"aud.m3u8\"\n#EXT-X-STREAM-INF:BANDWIDTH=1,RESOLUTION=640x360\nlow.m3u8\n#EXT-X-STREAM-INF:BANDWIDTH=9,RESOLUTION=1920x1080,CODECS=\"a,b\",AUDIO=\"a\"\nv/hi.m3u8\n".to_vec()),
                ("/v/hi.m3u8", b"#EXTM3U\n#EXT-X-MEDIA-SEQUENCE:7\n#EXT-X-KEY:METHOD=AES-128,URI=\"k\"\n#EXTINF:1,\ns1.ts\n#EXT-X-KEY:METHOD=NONE\n#EXTINF:1,\ns2.ts\n#EXTINF:1,\n/s3.ts\n#EXT-X-ENDLIST\n".to_vec()),
                ("/aud.m3u8", b"#EXTM3U\n#EXTINF:1,\na1.ts\n#EXT-X-ENDLIST\n".to_vec()),
                ("/v/k", key.to_vec()),
                ("/v/s1.ts", secret),
                ("/v/s2.ts", b"BB".to_vec()),
                ("/s3.ts", b"C".to_vec()),
                ("/a1.ts", b"sound".to_vec()),
                ("/en.vtt", b"WEBVTT".to_vec()),
            ],
            0,
        )
        .await;
        let dir = test_dir("hls");
        let mgr = manager(None);
        let id = mgr
            .enqueue(DownloadJob {
                url: format!("{base}/m.m3u8"),
                dest_path: dir.join("ep.mp4"),
                hls: true,
                subtitles: vec![("English".into(), format!("{base}/en.vtt")), ("X".into(), format!("{base}/none.srt"))],
                ..Default::default()
            })
            .await
            .unwrap();
        mgr.wait(id).await.unwrap();
        let job = mgr.get(id).await.unwrap();
        assert_eq!(job.dest_path, dir.join("ep.ts"));
        assert_eq!(std::fs::read(&job.dest_path).unwrap(), b"AAABBC");
        assert_eq!(std::fs::read(job.audio_path.as_ref().unwrap()).unwrap(), b"sound");
        assert_eq!(job.subtitle_files().len(), 1);
        mgr.remove(id).await.unwrap();
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 0);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn queue_waits_for_room_and_pause_survives_a_restart() {
        let base = serve(vec![("/a", b"aaa".to_vec()), ("/b", b"bbb".to_vec())], 300).await;
        let dir = test_dir("queue");
        let store = dir.join("downloads.json");
        let mgr = manager(Some(store.clone()));
        mgr.set_limits(1, 1).await;
        let add = |name: &str| DownloadJob { url: format!("{base}/{name}"), dest_path: dir.join(name), ..Default::default() };
        let a = mgr.enqueue(add("a")).await.unwrap();
        let b = mgr.enqueue(add("b")).await.unwrap();
        assert!(mgr.enqueue(add("b")).await.is_err());
        assert_eq!(mgr.get(b).await.unwrap().state, DownloadState::Queued);
        mgr.pause(a).await;
        assert_eq!(mgr.get(a).await.unwrap().state, DownloadState::Paused);
        mgr.wait(b).await.unwrap();
        assert_eq!(std::fs::read(dir.join("b")).unwrap(), b"bbb");

        let mgr = manager(Some(store));
        assert_eq!(mgr.get(a).await.unwrap().state, DownloadState::Paused);
        assert_eq!(mgr.get(b).await.unwrap().state, DownloadState::Completed);
        mgr.resume(a).await;
        mgr.wait(a).await.unwrap();
        assert_eq!(std::fs::read(dir.join("a")).unwrap(), b"aaa");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
