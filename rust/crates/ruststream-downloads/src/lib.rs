use std::collections::HashMap;
use std::hash::{DefaultHasher, Hash, Hasher};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

use reqwest::header::RANGE;
use reqwest::{Client, StatusCode};
use ruststream_core::error::RustStreamError;
use serde::{Deserialize, Serialize};
use tokio::io::AsyncWriteExt;
use tokio::sync::RwLock;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum DownloadState {
    Queued,
    Downloading,
    Paused,
    Completed,
    Failed(String),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DownloadJob {
    pub id: u64,
    pub url: String,
    pub dest_path: PathBuf,
    pub total_bytes: Option<u64>,
    pub downloaded_bytes: u64,
    pub state: DownloadState,
}

/// Manages HTTP file downloads with partial-file `Range` resume support.
// shortcut: direct HTTP/MP4 download only; HLS `.m3u8` segment muxing can be added via ffmpeg/ts-concat when needed.
pub struct DownloadManager {
    client: Client,
    next_id: AtomicU64,
    jobs: Arc<RwLock<HashMap<u64, DownloadJob>>>,
}

impl DownloadManager {
    pub fn new() -> Result<Self, RustStreamError> {
        let client = Client::builder()
            .use_rustls_tls()
            .build()
            .map_err(|e| RustStreamError::Network(e.to_string()))?;
        Ok(Self::with_client(client))
    }

    pub fn with_client(client: Client) -> Self {
        Self {
            client,
            next_id: AtomicU64::new(1),
            jobs: Arc::new(RwLock::new(HashMap::new())),
        }
    }

    pub async fn get(&self, id: u64) -> Option<DownloadJob> {
        self.jobs.read().await.get(&id).cloned()
    }

    pub async fn list(&self) -> Vec<DownloadJob> {
        self.jobs.read().await.values().cloned().collect()
    }

    pub async fn download_now(
        &self,
        url: &str,
        dest: impl AsRef<Path>,
    ) -> Result<u64, RustStreamError> {
        self.download_with_headers(url, dest, &HashMap::new()).await
    }

    pub async fn download_with_headers(
        &self,
        url: &str,
        dest: impl AsRef<Path>,
        headers: &HashMap<String, String>,
    ) -> Result<u64, RustStreamError> {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let dest_path = dest.as_ref().to_path_buf();
        if let Some(parent) = dest_path.parent() {
            tokio::fs::create_dir_all(parent)
                .await
                .map_err(|e| RustStreamError::ErrorLoading(e.to_string()))?;
        }

        {
            let mut jobs = self.jobs.write().await;
            if jobs
                .values()
                .any(|j| j.dest_path == dest_path && j.state == DownloadState::Downloading)
            {
                return Err(RustStreamError::ErrorLoading(
                    "this file is already downloading".into(),
                ));
            }
            jobs.insert(
                id,
                DownloadJob {
                    id,
                    url: url.to_string(),
                    dest_path: dest_path.clone(),
                    total_bytes: None,
                    downloaded_bytes: 0,
                    state: DownloadState::Downloading,
                },
            );
        }

        let res = self.run_download(id, url, &dest_path, headers).await;
        if let Err(ref e) = res {
            if let Some(job) = self.jobs.write().await.get_mut(&id) {
                job.state = DownloadState::Failed(e.to_string());
            }
        }
        res.map(|_| id)
    }

    async fn run_download(
        &self,
        id: u64,
        url: &str,
        dest: &Path,
        headers: &HashMap<String, String>,
    ) -> Result<(), RustStreamError> {
        let io_err = |e: std::io::Error| RustStreamError::ErrorLoading(e.to_string());
        // Bytes go to `<dest>.part` so a finished file is never mistaken for a partial one.
        // `<dest>.part.src` names the link they came from: bytes of another link must not be
        // continued. It holds a hash because links can contain access tokens.
        let part = &with_suffix(dest, ".part");
        let source_path = with_suffix(dest, ".part.src");
        let source = url_fingerprint(url);
        let existing_len = match tokio::fs::read_to_string(&source_path).await {
            Ok(saved) if saved == source => tokio::fs::metadata(part).await.map(|m| m.len()).unwrap_or(0),
            _ => {
                // Drop the old bytes before renaming their source, so a crash cannot mix them.
                tokio::fs::File::create(part).await.map_err(io_err)?;
                tokio::fs::write(&source_path, &source).await.map_err(io_err)?;
                0
            }
        };

        let send = |range: Option<String>| {
            let mut req = self.client.get(url);
            for (k, v) in headers {
                req = req.header(k.as_str(), v.as_str());
            }
            if let Some(range) = range {
                req = req.header(RANGE, range);
            }
            req.send()
        };
        let net_err = |e: reqwest::Error| RustStreamError::Network(e.without_url().to_string());
        let range = (existing_len > 0).then(|| format!("bytes={existing_len}-"));
        let mut resp = send(range).await.map_err(net_err)?;
        if resp.status() == StatusCode::RANGE_NOT_SATISFIABLE && existing_len > 0 {
            // The partial file does not fit this resource: start over.
            resp = send(None).await.map_err(net_err)?;
        }

        let status = resp.status();
        if !status.is_success() {
            let safe = url.split(['?', '#']).next().unwrap_or(url);
            return Err(RustStreamError::Network(format!("HTTP {status} for {safe}")));
        }

        let resume = status == StatusCode::PARTIAL_CONTENT && existing_len > 0;
        let total = resp.content_length().map(|len| {
            if resume {
                existing_len + len
            } else {
                len
            }
        });

        let mut file = if resume {
            tokio::fs::OpenOptions::new()
                .append(true)
                .open(part)
                .await
        } else {
            tokio::fs::File::create(part).await
        }
        .map_err(io_err)?;

        let mut downloaded = if resume { existing_len } else { 0 };
        while let Some(chunk) = resp
            .chunk()
            .await
            .map_err(net_err)?
        {
            file.write_all(&chunk)
                .await
                .map_err(io_err)?;
            downloaded += chunk.len() as u64;
            if let Some(job) = self.jobs.write().await.get_mut(&id) {
                job.total_bytes = total;
                job.downloaded_bytes = downloaded;
            }
        }
        file.flush()
            .await
            .map_err(io_err)?;
        drop(file);
        tokio::fs::rename(part, dest)
            .await
            .map_err(io_err)?;
        let _ = tokio::fs::remove_file(&source_path).await;

        if let Some(job) = self.jobs.write().await.get_mut(&id) {
            job.total_bytes = total.or(Some(downloaded));
            job.downloaded_bytes = downloaded;
            job.state = DownloadState::Completed;
        }
        Ok(())
    }
}

fn with_suffix(path: &Path, suffix: &str) -> PathBuf {
    let mut out = path.as_os_str().to_owned();
    out.push(suffix);
    PathBuf::from(out)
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
}
