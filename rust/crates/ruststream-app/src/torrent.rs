//! Streaming torrents to the built-in player through a server only this computer can reach.
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use librqbit::api::TorrentIdOrHash;
use librqbit::{AddTorrent, AddTorrentOptions, ManagedTorrent, Session, SessionOptions};
use ruststream_core::error::RustStreamError;
use ruststream_downloads::Opener;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncSeek, AsyncSeekExt, AsyncWriteExt, SeekFrom};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{Mutex, OnceCell};

use crate::trackers::random_token;

const METADATA_TIME: Duration = Duration::from_secs(60);
const VIDEO: [&str; 8] = ["mkv", "mp4", "avi", "webm", "mov", "m4v", "ts", "wmv"];

pub fn is_torrent(url: &str) -> bool {
    let url = url.trim().to_ascii_lowercase();
    url.starts_with("magnet:") || url.split(['?', '#']).next().unwrap_or_default().ends_with(".torrent")
}

/// A torrent in use: by the player, by a download, or by both.
struct Shared {
    handle: Arc<ManagedTorrent>,
    file: usize,
    path: String,
    source: String,
    watching: bool,
    downloading: bool,
}

#[derive(Clone)]
struct Engine {
    session: Arc<Session>,
    base: String,
    shared: Arc<Mutex<Vec<Shared>>>,
}

pub struct Torrents {
    dir: PathBuf,
    engine: OnceCell<Engine>,
}

fn err(e: impl std::fmt::Display) -> RustStreamError {
    RustStreamError::ErrorLoading(format!("torrent: {e}"))
}

impl Torrents {
    /// `dir` holds the parts of the videos in use and is emptied when the first one starts.
    pub fn new(dir: PathBuf) -> Self {
        Self { dir, engine: OnceCell::new() }
    }

    async fn start(&self) -> Result<Engine, RustStreamError> {
        // Left over from a run that did not end normally.
        let _ = tokio::fs::remove_dir_all(&self.dir).await;
        tokio::fs::create_dir_all(&self.dir).await.map_err(err)?;
        let session = Session::new_with_opts(self.dir.clone(), SessionOptions::default()).await.map_err(err)?;
        let listener = TcpListener::bind("127.0.0.1:0").await.map_err(err)?;
        let base = format!("http://{}", listener.local_addr().map_err(err)?);
        let shared: Arc<Mutex<Vec<Shared>>> = Arc::default();
        let served = Arc::clone(&shared);
        tokio::spawn(async move {
            while let Ok((conn, _)) = listener.accept().await {
                let served = Arc::clone(&served);
                tokio::spawn(async move {
                    let _ = serve(conn, &served).await;
                });
            }
        });
        Ok(Engine { session, base, shared })
    }

    /// Start a torrent and return an address the player can open.
    pub async fn stream(&self, url: &str) -> Result<String, RustStreamError> {
        let e = self.engine.get_or_try_init(|| self.start()).await?;
        // One video plays at a time.
        e.release(|t| t.watching && t.source != url, |t| t.watching = false).await;
        e.share(url, |t| t.watching = true).await
    }

    /// Whether an address came from `stream`.
    pub async fn serves(&self, url: &str) -> bool {
        let Some(e) = self.engine.get() else { return false };
        e.shared.lock().await.iter().any(|t| url == format!("{}{}", e.base, t.path))
    }

    /// The player is done: stop sharing and delete the parts, unless they are being saved.
    pub async fn stop(&self) {
        if let Some(e) = self.engine.get() {
            e.release(|t| t.watching, |t| t.watching = false).await;
        }
    }
}

#[async_trait]
impl Opener for Torrents {
    async fn open(&self, url: &str) -> Result<Option<String>, RustStreamError> {
        if !is_torrent(url) {
            return Ok(None);
        }
        let e = self.engine.get_or_try_init(|| self.start()).await?;
        e.share(url, |t| t.downloading = true).await.map(Some)
    }

    async fn close(&self, url: &str) {
        if let Some(e) = self.engine.get() {
            e.release(|t| t.source == url, |t| t.downloading = false).await;
        }
    }
}

impl Engine {
    async fn share(&self, url: &str, mark: impl Fn(&mut Shared)) -> Result<String, RustStreamError> {
        let address = |t: &Shared| format!("{}{}", self.base, t.path);
        if let Some(t) = self.shared.lock().await.iter_mut().find(|t| t.source == url) {
            mark(t);
            return Ok(address(t));
        }
        let options = AddTorrentOptions { overwrite: true, ..Default::default() };
        let added = tokio::time::timeout(METADATA_TIME, self.session.add_torrent(AddTorrent::from_url(url), Some(options)))
            .await
            .map_err(|_| err("nobody is sharing this right now"))?
            .map_err(err)?;
        let handle = added.into_handle().ok_or_else(|| err("could not be added"))?;
        handle.wait_until_initialized().await.map_err(err)?;
        let files: Vec<(String, u64)> = handle
            .with_metadata(|m| {
                m.file_infos.iter().map(|f| (f.relative_filename.to_string_lossy().into_owned(), f.len)).collect()
            })
            .map_err(err)?;
        let Some(file) = main_video(&files) else {
            let _ = self.session.delete(TorrentIdOrHash::Id(handle.id()), true).await;
            return Err(err("it holds no video"));
        };
        self.session.update_only_files(&handle, &[file].into_iter().collect()).await.map_err(err)?;
        let path = format!("/{}", random_token()?);
        let mut shared = self.shared.lock().await;
        // Opened a second time while this one was still starting.
        if let Some(t) = shared.iter_mut().find(|t| t.source == url) {
            mark(t);
            return Ok(address(t));
        }
        let mut t = Shared { handle, file, path, source: url.into(), watching: false, downloading: false };
        mark(&mut t);
        let address = address(&t);
        shared.push(t);
        Ok(address)
    }

    /// Take a mark off the chosen torrents, and delete those that nothing uses any more.
    async fn release(&self, chosen: impl Fn(&Shared) -> bool, unmark: impl Fn(&mut Shared)) {
        let unused = {
            let mut shared = self.shared.lock().await;
            shared.iter_mut().filter(|t| chosen(t)).for_each(&unmark);
            let (used, unused): (Vec<_>, Vec<_>) = shared.drain(..).partition(|t| t.watching || t.downloading);
            *shared = used;
            unused
        };
        for t in unused {
            if let Err(e) = self.session.delete(TorrentIdOrHash::Id(t.handle.id()), true).await {
                eprintln!("torrent not removed: {e}");
            }
        }
    }
}

fn main_video(files: &[(String, u64)]) -> Option<usize> {
    let is_video = |name: &str| {
        let ext = name.rsplit('.').next().unwrap_or_default().to_ascii_lowercase();
        VIDEO.contains(&ext.as_str())
    };
    files.iter().enumerate().filter(|(_, (name, _))| is_video(name)).max_by_key(|(_, (_, len))| *len).map(|(i, _)| i)
}

async fn serve(mut conn: TcpStream, shared: &Mutex<Vec<Shared>>) -> Result<(), RustStreamError> {
    let mut head = Vec::new();
    let mut buf = [0u8; 2048];
    while !head.windows(4).any(|w| w == b"\r\n\r\n") {
        let n = conn.read(&mut buf).await.map_err(err)?;
        if n == 0 || head.len() > 16 * 1024 {
            return Ok(());
        }
        head.extend_from_slice(&buf[..n]);
    }
    let head = String::from_utf8_lossy(&head).into_owned();
    let found = {
        let shared = shared.lock().await;
        let asked = head.split_whitespace().nth(1).unwrap_or_default();
        shared.iter().find(|p| p.path == asked).map(|p| (Arc::clone(&p.handle), p.file))
    };
    let Some((handle, file)) = found else {
        return conn.write_all(b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").await.map_err(err);
    };
    let stream = handle.stream(file).await.map_err(err)?;
    let len = stream.len();
    respond(conn, &head, stream, len).await
}

/// Answer a request for all of `body` or for one range of it.
async fn respond(
    mut conn: TcpStream,
    head: &str,
    mut body: impl AsyncRead + AsyncSeek + Unpin,
    len: u64,
) -> Result<(), RustStreamError> {
    let range = parse_range(head, len);
    let (start, end) = match range {
        None => (0, len),
        Some(Some(r)) => r,
        Some(None) => {
            let refuse = format!("HTTP/1.1 416 Range Not Satisfiable\r\nContent-Range: bytes */{len}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
            return conn.write_all(refuse.as_bytes()).await.map_err(err);
        }
    };
    let status = match range {
        None => "200 OK".to_string(),
        Some(_) => format!("206 Partial Content\r\nContent-Range: bytes {start}-{}/{len}", end - 1),
    };
    let answer = format!(
        "HTTP/1.1 {status}\r\nContent-Type: application/octet-stream\r\nAccept-Ranges: bytes\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        end - start
    );
    conn.write_all(answer.as_bytes()).await.map_err(err)?;
    if head.starts_with("HEAD ") {
        return Ok(());
    }
    body.seek(SeekFrom::Start(start)).await.map_err(err)?;
    tokio::io::copy(&mut body.take(end - start), &mut conn).await.map_err(err)?;
    Ok(())
}

/// `None` without a range, `Some(None)` for one outside the file, else start and exclusive end.
fn parse_range(head: &str, len: u64) -> Option<Option<(u64, u64)>> {
    let value = head.lines().find_map(|l| {
        let (name, value) = l.split_once(':')?;
        name.eq_ignore_ascii_case("range").then(|| value.trim())
    })?;
    let (from, to) = value.strip_prefix("bytes=")?.split_once('-')?;
    let range = match (from.parse::<u64>(), to.parse::<u64>()) {
        (Ok(a), Ok(b)) => (a, b.saturating_add(1).min(len)),
        (Ok(a), Err(_)) => (a, len),
        (Err(_), Ok(last)) => (len.saturating_sub(last), len),
        _ => return Some(None),
    };
    Some((range.0 < range.1).then_some(range))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finds_torrents_and_their_main_video() {
        assert!(is_torrent("magnet:?xt=urn:btih:abc"));
        assert!(is_torrent("https://x.test/a.torrent?k=1"));
        assert!(!is_torrent("https://x.test/a.mp4?from=.torrent"));
        let f = |n: &str, l| (n.to_string(), l);
        assert_eq!(main_video(&[f("sample.mkv", 5), f("Movie.MKV", 900), f("extras.zip", 9999)]), Some(1));
        assert_eq!(main_video(&[f("a.txt", 5)]), None);
    }

    #[test]
    fn reads_ranges() {
        let head = |r: &str| format!("GET /x HTTP/1.1\r\nRange: bytes={r}\r\n\r\n");
        assert_eq!(parse_range(&head("0-"), 10), Some(Some((0, 10))));
        assert_eq!(parse_range(&head("2-4"), 10), Some(Some((2, 5))));
        assert_eq!(parse_range(&head("-3"), 10), Some(Some((7, 10))));
        assert_eq!(parse_range(&head("10-"), 10), Some(None));
        assert_eq!(parse_range("GET /x HTTP/1.1\r\n\r\n", 10), None);
    }

    #[tokio::test]
    async fn serves_the_asked_part() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let mut client = TcpStream::connect(listener.local_addr().unwrap()).await.unwrap();
        let (conn, _) = listener.accept().await.unwrap();
        let body = std::io::Cursor::new(b"0123456789".to_vec());
        respond(conn, "GET /x HTTP/1.1\r\nRange: bytes=2-4\r\n\r\n", body, 10).await.unwrap();
        let mut got = String::new();
        client.read_to_string(&mut got).await.unwrap();
        assert!(got.starts_with("HTTP/1.1 206") && got.contains("bytes 2-4/10") && got.ends_with("\r\n\r\n234"), "{got}");
    }
}
