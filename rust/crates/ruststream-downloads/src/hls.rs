//! Saves an HLS stream as one file by joining its segments.

use std::collections::{HashMap, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;

use aes::cipher::{block_padding::Pkcs7, BlockDecryptMut, KeyIvInit};
use reqwest::Url;
use ruststream_core::error::RustStreamError;
use tokio::io::AsyncWriteExt;

use crate::{audio_path, io_err, or_cancel, url_fingerprint, with_suffix, Cancel, DownloadJob, DownloadManager, Stop};

#[derive(Debug, Clone, PartialEq, Eq)]
struct Key {
    url: String,
    iv: Option<[u8; 16]>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Segment {
    url: String,
    range: Option<(u64, u64)>,
    key: Option<Key>,
    sequence: u64,
}

#[derive(Debug, PartialEq, Eq)]
enum Playlist {
    /// The best variant, and its sound when that is a stream of its own.
    Master { video: String, audio: Option<String> },
    Media { init: Option<Segment>, segments: Vec<Segment> },
}

fn parse_err(msg: impl Into<String>) -> RustStreamError {
    RustStreamError::Parse(msg.into())
}

/// `KEY=value,KEY="a,b"`: commas inside quotes do not separate.
fn attributes(line: &str) -> HashMap<&str, &str> {
    let mut out = HashMap::new();
    let mut rest = line;
    while let Some((name, after)) = rest.split_once('=') {
        let (value, next) = match after.strip_prefix('"') {
            Some(quoted) => {
                let (value, next) = quoted.split_once('"').unwrap_or((quoted, ""));
                (value, next.strip_prefix(',').unwrap_or(next))
            }
            None => after.split_once(',').unwrap_or((after, "")),
        };
        out.insert(name.trim(), value);
        rest = next;
    }
    out
}

fn parse_iv(raw: &str) -> Option<[u8; 16]> {
    let hex = raw.strip_prefix("0x").or(raw.strip_prefix("0X"))?;
    u128::from_str_radix(hex, 16).ok().map(u128::to_be_bytes)
}

/// `length[@offset]`; without an offset it follows the previous range.
fn parse_range(raw: &str, previous_end: u64) -> Option<(u64, u64)> {
    let (len, start) = match raw.split_once('@') {
        Some((len, start)) => (len, start.trim().parse().ok()?),
        None => (raw, previous_end),
    };
    len.trim().parse().ok().filter(|&len| len > 0).map(|len| (start, len))
}

fn parse(text: &str, base: &Url) -> Result<Playlist, RustStreamError> {
    let join = |raw: &str| base.join(raw).map(String::from).map_err(|e| parse_err(format!("bad playlist URL: {e}")));
    if !text.trim_start_matches('\u{feff}').trim_start().starts_with("#EXTM3U") {
        return Err(parse_err("not an HLS playlist"));
    }
    let lines = || text.lines().map(str::trim).filter(|l| !l.is_empty());

    let mut best: Option<((u64, u64), &str, Option<&str>)> = None;
    let mut variant = None;
    for line in lines() {
        if let Some(raw) = line.strip_prefix("#EXT-X-STREAM-INF:") {
            let a = attributes(raw);
            let number = |s: Option<&str>| s.and_then(|s| s.parse::<u64>().ok()).unwrap_or(0);
            let height = number(a.get("RESOLUTION").and_then(|r| r.split_once('x')).map(|(_, h)| h));
            variant = Some(((height, number(a.get("BANDWIDTH").copied())), a.get("AUDIO").copied()));
        } else if !line.starts_with('#') {
            if let Some((rank, audio)) = variant.take() {
                if best.is_none_or(|(b, ..)| rank > b) {
                    best = Some((rank, line, audio));
                }
            }
        }
    }
    if let Some((_, url, group)) = best {
        let mut audio = None;
        for a in lines().filter_map(|l| l.strip_prefix("#EXT-X-MEDIA:")).map(attributes) {
            if a.get("TYPE") == Some(&"AUDIO") && group.is_some() && a.get("GROUP-ID").copied() == group {
                if let Some(uri) = a.get("URI") {
                    if audio.is_none() || a.get("DEFAULT") == Some(&"YES") {
                        audio = Some(join(uri)?);
                    }
                }
            }
        }
        return Ok(Playlist::Master { video: join(url)?, audio });
    }

    let (mut init, mut segments) = (None, Vec::new());
    let (mut key, mut range, mut previous_end, mut sequence, mut ended) = (None, None, 0, 0, false);
    for line in lines() {
        if let Some(raw) = line.strip_prefix("#EXT-X-MEDIA-SEQUENCE:") {
            sequence = raw.parse().map_err(|_| parse_err("bad media sequence"))?;
        } else if let Some(raw) = line.strip_prefix("#EXT-X-KEY:") {
            let a = attributes(raw);
            key = match a.get("METHOD").copied() {
                None | Some("NONE") => None,
                Some("AES-128") => Some(Key {
                    url: join(a.get("URI").ok_or_else(|| parse_err("key without a URL"))?)?,
                    iv: a.get("IV").and_then(|iv| parse_iv(iv)),
                }),
                Some(_) => return Err(RustStreamError::Unsupported("this stream is protected and cannot be saved".into())),
            };
        } else if let Some(raw) = line.strip_prefix("#EXT-X-MAP:") {
            let a = attributes(raw);
            if init.is_some() {
                return Err(RustStreamError::Unsupported("streams that change format cannot be saved".into()));
            }
            init = Some(Segment {
                url: join(a.get("URI").ok_or_else(|| parse_err("map without a URL"))?)?,
                range: a.get("BYTERANGE").and_then(|r| parse_range(r, 0)),
                key: key.clone(),
                sequence,
            });
        } else if let Some(raw) = line.strip_prefix("#EXT-X-BYTERANGE:") {
            range = Some(parse_range(raw, previous_end).ok_or_else(|| parse_err("bad byte range"))?);
        } else if line == "#EXT-X-ENDLIST" {
            ended = true;
        } else if !line.starts_with('#') {
            previous_end = range.map_or(0, |(start, len)| start + len);
            segments.push(Segment { url: join(line)?, range: range.take(), key: key.clone(), sequence });
            sequence += 1;
        }
    }
    if !ended {
        return Err(RustStreamError::Unsupported("live streams cannot be downloaded".into()));
    }
    if segments.is_empty() {
        return Err(parse_err("the playlist is empty"));
    }
    Ok(Playlist::Media { init, segments })
}

fn decrypt(data: &[u8], key: &[u8], iv: [u8; 16]) -> Result<Vec<u8>, RustStreamError> {
    let key: [u8; 16] = key.try_into().map_err(|_| parse_err("bad key length"))?;
    cbc::Decryptor::<aes::Aes128>::new(&key.into(), &iv.into())
        .decrypt_padded_vec_mut::<Pkcs7>(data)
        .map_err(|_| parse_err("a segment could not be decrypted"))
}

impl DownloadManager {
    pub(crate) async fn run_hls(&self, job: &DownloadJob, cancel: &mut Cancel) -> Result<(), Stop> {
        let (mut video, mut audio) = (job.url.clone(), None);
        let mut playlist = self.playlist(&video, job, cancel).await?;
        if let Playlist::Master { video: best, audio: sound } = playlist {
            (video, audio) = (best, sound);
            playlist = self.playlist(&video, job, cancel).await?;
        }
        let fragmented = matches!(playlist, Playlist::Media { init: Some(_), .. });
        self.save_track(job, &video, playlist, &job.dest_path, cancel).await?;
        let mut audio_file = None;
        if let Some(url) = audio {
            let path = audio_path(&job.dest_path);
            let playlist = self.playlist(&url, job, cancel).await?;
            self.save_track(job, &url, playlist, &path, cancel).await?;
            audio_file = Some(path);
        }
        // Joined MPEG-TS segments are a .ts file, whatever name was asked for.
        let dest = if fragmented { job.dest_path.clone() } else { job.dest_path.with_extension("ts") };
        tokio::fs::rename(&job.dest_path, &dest).await.map_err(io_err)?;
        let size = tokio::fs::metadata(&dest).await.map_err(io_err)?.len();
        self.update(job.id, |j| {
            j.dest_path = dest;
            j.audio_path = audio_file;
            j.downloaded_bytes = size;
            j.total_bytes = Some(size);
        })
        .await;
        Ok(())
    }

    async fn playlist(&self, url: &str, job: &DownloadJob, cancel: &mut Cancel) -> Result<Playlist, Stop> {
        let base = Url::parse(url).map_err(|e| parse_err(e.to_string()))?;
        let raw = or_cancel(cancel, self.fetch(url, &job.headers, None)).await??;
        Ok(parse(&String::from_utf8_lossy(&raw), &base)?)
    }

    /// `<dest>.part.src` holds the stream's fingerprint, then how many segments and bytes are done.
    async fn save_track(
        &self,
        job: &DownloadJob,
        url: &str,
        playlist: Playlist,
        dest: &Path,
        cancel: &mut Cancel,
    ) -> Result<(), Stop> {
        let Playlist::Media { init, segments } = playlist else {
            return Err(parse_err("a variant is itself a master playlist").into());
        };
        let list: Vec<Segment> = init.into_iter().chain(segments).collect();
        let part = with_suffix(dest, ".part");
        let state_path = with_suffix(dest, ".part.src");
        let print = url_fingerprint(url);
        let (mut done, mut bytes) = saved_state(&state_path, &print).filter(|_| part.exists()).unwrap_or((0, 0));
        if done == 0 && dest.exists() && job.segments.is_some() {
            return Ok(()); // the picture was finished before a pause during the sound
        }
        let mut file = tokio::fs::OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(false)
            .open(&part)
            .await
            .map_err(io_err)?;
        // Bytes after the last recorded segment belong to one that was cut short.
        file.set_len(bytes).await.map_err(io_err)?;
        tokio::io::AsyncSeekExt::seek(&mut file, std::io::SeekFrom::Start(bytes)).await.map_err(io_err)?;

        let total = list.len();
        let mut keys: HashMap<String, Vec<u8>> = HashMap::new();
        let mut ahead = VecDeque::new();
        let mut next = done.min(total);
        let result = loop {
            while next < total && ahead.len() < self.inner.connections.load(Ordering::Relaxed) {
                let (mgr, seg, headers) = (self.clone(), list[next].clone(), job.headers.clone());
                ahead.push_back(tokio::spawn(async move { mgr.fetch(&seg.url, &headers, seg.range).await }));
                next += 1;
            }
            let Some(mut fetching) = ahead.pop_front() else { break Ok(()) };
            let data = match or_cancel(cancel, &mut fetching).await {
                Ok(Ok(Ok(data))) => data,
                Ok(Ok(Err(e))) => break Err(e.into()),
                Ok(Err(e)) => break Err(Stop::Failed(RustStreamError::ErrorLoading(e.to_string()))),
                Err(stop) => {
                    fetching.abort();
                    break Err(stop);
                }
            };
            let seg = &list[done];
            let data = match &seg.key {
                None => data,
                Some(key) => {
                    if !keys.contains_key(&key.url) {
                        match or_cancel(cancel, self.fetch(&key.url, &job.headers, None)).await {
                            Ok(Ok(raw)) => keys.insert(key.url.clone(), raw),
                            Ok(Err(e)) => break Err(e.into()),
                            Err(stop) => break Err(stop),
                        };
                    }
                    let iv = key.iv.unwrap_or_else(|| u128::from(seg.sequence).to_be_bytes());
                    match decrypt(&data, &keys[&key.url], iv) {
                        Ok(plain) => plain,
                        Err(e) => break Err(e.into()),
                    }
                }
            };
            file.write_all(&data).await.map_err(io_err)?;
            file.flush().await.map_err(io_err)?;
            done += 1;
            bytes += data.len() as u64;
            tokio::fs::write(&state_path, format!("{print} {done} {bytes}")).await.map_err(io_err)?;
            self.update(job.id, |j| {
                j.segments = Some((done, total));
                j.downloaded_bytes = bytes;
            })
            .await;
        };
        for task in ahead {
            task.abort();
        }
        result?;
        drop(file);
        tokio::fs::rename(&part, dest).await.map_err(io_err)?;
        let _ = tokio::fs::remove_file(&state_path).await;
        Ok(())
    }
}

fn saved_state(path: &PathBuf, print: &str) -> Option<(usize, u64)> {
    let raw = std::fs::read_to_string(path).ok()?;
    let mut words = raw.split_whitespace();
    (words.next()? == print).then_some(())?;
    Some((words.next()?.parse().ok()?, words.next()?.parse().ok()?))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_byte_ranges_maps_and_ivs() {
        let base = Url::parse("https://x.test/a/list.m3u8?t=1").unwrap();
        let text = "#EXTM3U\n#EXT-X-MAP:URI=\"i.mp4\",BYTERANGE=\"10@0\"\n#EXT-X-KEY:METHOD=AES-128,URI=\"k?a=1,2\",IV=0x01\n#EXT-X-BYTERANGE:5@10\nv.mp4\n#EXT-X-BYTERANGE:6\nv.mp4\n#EXT-X-ENDLIST";
        let Playlist::Media { init, segments } = parse(text, &base).unwrap() else { panic!() };
        assert_eq!(init.unwrap().range, Some((0, 10)));
        assert_eq!(segments[1].range, Some((15, 6)));
        let key = segments[0].key.as_ref().unwrap();
        assert_eq!(key.url, "https://x.test/a/k?a=1,2");
        assert_eq!(key.iv.unwrap()[15], 1);
    }

    #[test]
    fn refuses_live_protected_and_non_playlists() {
        let base = Url::parse("https://x.test/").unwrap();
        assert!(parse("#EXTM3U\n#EXTINF:1,\na.ts", &base).is_err());
        assert!(parse("#EXTM3U\n#EXT-X-KEY:METHOD=SAMPLE-AES,URI=\"k\"\na.ts\n#EXT-X-ENDLIST", &base).is_err());
        assert!(parse("<html>", &base).is_err());
    }
}
