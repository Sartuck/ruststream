use async_trait::async_trait;
use ruststream_core::error::RustStreamError;
use ruststream_core::models::{ExtractorLink, SubtitleFile};
use serde::{Deserialize, Serialize};
use tokio::process::{Child, Command};
use tokio::sync::{broadcast, RwLock};

pub mod libmpv;
pub use libmpv::{FrameGrabber, LibmpvBackend};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MediaTrack {
    pub id: i64,
    pub track_type: String,
    pub title: Option<String>,
    pub lang: Option<String>,
    pub codec: Option<String>,
    pub width: Option<u32>,
    pub height: Option<u32>,
    pub channels: Option<u32>,
    pub selected: bool,
    pub external: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct VideoChapter {
    pub title: String,
    pub start_ms: u64,
    pub end_ms: u64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PlaybackState {
    pub is_playing: bool,
    pub position_ms: u64,
    pub duration_ms: u64,
    pub volume: u8,
    pub speed: f32,
    pub active_url: Option<String>,
    #[serde(default)]
    pub eof_reached: bool,
    #[serde(default)]
    pub last_error: Option<String>,
    #[serde(default)]
    pub buffering: bool,
    #[serde(default)]
    pub buffered_ms: u64,
    #[serde(default)]
    pub video_width: u32,
    #[serde(default)]
    pub video_height: u32,
    #[serde(default)]
    pub tracks: Vec<MediaTrack>,
    #[serde(default)]
    pub chapters: Vec<VideoChapter>,
}

impl Default for PlaybackState {
    fn default() -> Self {
        Self {
            is_playing: false,
            position_ms: 0,
            duration_ms: 0,
            volume: 100,
            speed: 1.0,
            active_url: None,
            eof_reached: false,
            last_error: None,
            buffering: false,
            buffered_ms: 0,
            video_width: 0,
            video_height: 0,
            tracks: Vec::new(),
            chapters: Vec::new(),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ResizeMode {
    Fit,
    Fill,
    Zoom,
}

#[derive(Debug, Clone, PartialEq)]
pub enum PlayerCommand {
    Play,
    Pause,
    SeekMs(u64),
    SetSpeed(f32),
    SetVolume(u8),
    SetResize(ResizeMode),
    SetSubtitleDelayMs(i64),
    SetSubtitleFontSize(u16),
    SetSubtitleMarginY(i32),
    SetCompressor(bool),
    SetHwdec(bool),
    SetAudioTrack(Option<i64>),
    SetSubtitleTrack(Option<i64>),
    SetVideoTrack(Option<i64>),
    /// Add a track to the open video: a file path or URL. A subtitle is shown at once.
    AddTrack { audio: bool, url: String, title: String, lang: String },
    /// mpv properties the app derives from its settings, such as the subtitle style.
    SetProperties(Vec<(&'static str, String)>),
    Stop,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct LoadOptions {
    pub start_ms: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PlayerEvent {
    Loaded,
    Failed(String),
    Ended { reason_error: Option<String> },
}

#[async_trait]
pub trait PlayerBackend: Send + Sync {
    async fn load(
        &self,
        link: &ExtractorLink,
        subtitles: &[SubtitleFile],
    ) -> Result<(), RustStreamError> {
        self.load_with_options(link, subtitles, LoadOptions::default())
            .await
    }
    async fn load_with_options(
        &self,
        link: &ExtractorLink,
        subtitles: &[SubtitleFile],
        opts: LoadOptions,
    ) -> Result<(), RustStreamError>;
    async fn send(&self, cmd: PlayerCommand) -> Result<(), RustStreamError>;
    async fn state(&self) -> PlaybackState;
    fn events(&self) -> broadcast::Receiver<PlayerEvent>;
}

/// Validate an HTTP header name/value for mpv (reject CR, LF, NUL).
pub(crate) fn validate_header_kv(name: &str, value: &str) -> Result<(), RustStreamError> {
    if name.bytes().any(|b| matches!(b, b'\r' | b'\n' | 0))
        || value.bytes().any(|b| matches!(b, b'\r' | b'\n' | 0))
    {
        return Err(RustStreamError::Parse(format!(
            "invalid control character in header `{name}`"
        )));
    }
    Ok(())
}

/// Spawns `mpv` with stream headers, referer, and subtitle tracks.
/// Note: ExternalMpvBackend has no IPC event channel, so it cannot report async load failures for failover.
pub struct ExternalMpvBackend {
    mpv_bin: String,
    child: RwLock<Option<Child>>,
    state: RwLock<PlaybackState>,
    events_tx: broadcast::Sender<PlayerEvent>,
}

impl Default for ExternalMpvBackend {
    fn default() -> Self {
        let (events_tx, _) = broadcast::channel(32);
        Self {
            mpv_bin: "mpv".into(),
            child: RwLock::new(None),
            state: RwLock::new(PlaybackState::default()),
            events_tx,
        }
    }
}

impl ExternalMpvBackend {
    pub fn build_args(
        link: &ExtractorLink,
        subtitles: &[SubtitleFile],
        start_ms: Option<u64>,
    ) -> Vec<String> {
        let mut args = vec!["--force-window=yes".to_string(), "--ytdl=no".to_string()];
        let mut referer = link.referer.clone();
        let mut user_agent: Option<String> = None;
        for (k, v) in &link.headers {
            if validate_header_kv(k, v).is_err() {
                continue;
            }
            if k.eq_ignore_ascii_case("user-agent") {
                user_agent = Some(v.clone());
            } else if k.eq_ignore_ascii_case("referer") {
                if referer.is_empty() {
                    referer = v.clone();
                }
            } else {
                args.push(format!("--http-header-fields-append={k}: {v}"));
            }
        }
        if let Some(ua) = user_agent {
            args.push(format!("--user-agent={ua}"));
        }
        if !referer.is_empty() {
            args.push(format!("--referrer={referer}"));
        }
        for sub in subtitles {
            args.push(format!("--sub-file={}", sub.url));
        }
        if let Some(ms) = start_ms {
            args.push(format!("--start={}", ms / 1000));
        }
        args.push(link.url.clone());
        args
    }
}

#[async_trait]
impl PlayerBackend for ExternalMpvBackend {
    async fn load_with_options(
        &self,
        link: &ExtractorLink,
        subtitles: &[SubtitleFile],
        opts: LoadOptions,
    ) -> Result<(), RustStreamError> {
        let mut guard = self.child.write().await;
        if let Some(mut old) = guard.take() {
            let _ = old.kill().await;
        }
        let start = (opts.start_ms > 0).then_some(opts.start_ms);
        let args = Self::build_args(link, subtitles, start);
        let child = Command::new(&self.mpv_bin)
            .args(&args)
            .spawn()
            .map_err(|e| RustStreamError::ErrorLoading(format!("spawn mpv: {e}")))?;
        *guard = Some(child);

        let mut st = self.state.write().await;
        st.is_playing = true;
        st.position_ms = opts.start_ms;
        st.active_url = Some(link.url.clone());
        let _ = self.events_tx.send(PlayerEvent::Loaded);
        Ok(())
    }

    async fn send(&self, cmd: PlayerCommand) -> Result<(), RustStreamError> {
        let mut st = self.state.write().await;
        match cmd {
            PlayerCommand::Play => st.is_playing = true,
            PlayerCommand::Pause => st.is_playing = false,
            PlayerCommand::SeekMs(ms) => st.position_ms = ms,
            PlayerCommand::SetSpeed(s) => st.speed = s,
            PlayerCommand::SetVolume(v) => st.volume = v.min(150),
            PlayerCommand::SetResize(_)
            | PlayerCommand::SetSubtitleDelayMs(_)
            | PlayerCommand::SetSubtitleFontSize(_)
            | PlayerCommand::SetSubtitleMarginY(_)
            | PlayerCommand::SetCompressor(_)
            | PlayerCommand::SetHwdec(_)
            | PlayerCommand::SetAudioTrack(_)
            | PlayerCommand::SetSubtitleTrack(_)
            | PlayerCommand::SetVideoTrack(_)
            | PlayerCommand::AddTrack { .. }
            | PlayerCommand::SetProperties(_) => {}
            PlayerCommand::Stop => {
                st.is_playing = false;
                st.active_url = None;
                // `load` locks child, then state; release state first so the two cannot deadlock.
                drop(st);
                if let Some(mut old) = self.child.write().await.take() {
                    let _ = old.kill().await;
                }
            }
        }
        Ok(())
    }

    async fn state(&self) -> PlaybackState {
        self.state.read().await.clone()
    }

    fn events(&self) -> broadcast::Receiver<PlayerEvent> {
        self.events_tx.subscribe()
    }
}

/// Deterministic in-memory `PlayerBackend` for tests and headless verification.
pub struct InMemoryPlayer {
    state: RwLock<PlaybackState>,
    events_tx: broadcast::Sender<PlayerEvent>,
}

impl Default for InMemoryPlayer {
    fn default() -> Self {
        let (events_tx, _) = broadcast::channel(32);
        Self {
            state: RwLock::new(PlaybackState::default()),
            events_tx,
        }
    }
}

#[async_trait]
impl PlayerBackend for InMemoryPlayer {
    async fn load_with_options(
        &self,
        link: &ExtractorLink,
        _subtitles: &[SubtitleFile],
        opts: LoadOptions,
    ) -> Result<(), RustStreamError> {
        let mut st = self.state.write().await;
        st.is_playing = true;
        st.position_ms = opts.start_ms;
        st.active_url = Some(link.url.clone());
        let _ = self.events_tx.send(PlayerEvent::Loaded);
        Ok(())
    }

    async fn send(&self, cmd: PlayerCommand) -> Result<(), RustStreamError> {
        let mut st = self.state.write().await;
        match cmd {
            PlayerCommand::Play => st.is_playing = true,
            PlayerCommand::Pause => st.is_playing = false,
            PlayerCommand::SeekMs(ms) => st.position_ms = ms,
            PlayerCommand::SetSpeed(s) => st.speed = s,
            PlayerCommand::SetVolume(v) => st.volume = v.min(150),
            PlayerCommand::SetResize(_)
            | PlayerCommand::SetSubtitleDelayMs(_)
            | PlayerCommand::SetSubtitleFontSize(_)
            | PlayerCommand::SetSubtitleMarginY(_)
            | PlayerCommand::SetCompressor(_)
            | PlayerCommand::SetHwdec(_)
            | PlayerCommand::SetAudioTrack(_)
            | PlayerCommand::SetSubtitleTrack(_)
            | PlayerCommand::SetVideoTrack(_)
            | PlayerCommand::AddTrack { .. }
            | PlayerCommand::SetProperties(_) => {}
            PlayerCommand::Stop => {
                st.is_playing = false;
                st.active_url = None;
            }
        }
        Ok(())
    }

    async fn state(&self) -> PlaybackState {
        self.state.read().await.clone()
    }

    fn events(&self) -> broadcast::Receiver<PlayerEvent> {
        self.events_tx.subscribe()
    }
}

/// Fail-closed `PlayerBackend` when no native player (e.g. libmpv) is available.
pub struct UnavailablePlayer {
    events_tx: broadcast::Sender<PlayerEvent>,
}

impl Default for UnavailablePlayer {
    fn default() -> Self {
        let (events_tx, _) = broadcast::channel(8);
        Self { events_tx }
    }
}

#[async_trait]
impl PlayerBackend for UnavailablePlayer {
    async fn load_with_options(
        &self,
        _link: &ExtractorLink,
        _subtitles: &[SubtitleFile],
        _opts: LoadOptions,
    ) -> Result<(), RustStreamError> {
        Err(RustStreamError::ErrorLoading(
            "libmpv is not installed or could not be loaded".into(),
        ))
    }

    async fn send(&self, _cmd: PlayerCommand) -> Result<(), RustStreamError> {
        Err(RustStreamError::ErrorLoading(
            "libmpv is not installed or could not be loaded".into(),
        ))
    }

    async fn state(&self) -> PlaybackState {
        PlaybackState::default()
    }

    fn events(&self) -> broadcast::Receiver<PlayerEvent> {
        self.events_tx.subscribe()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ruststream_core::models::{ExtractorLink, SubtitleFile};

    #[test]
    fn mpv_args_include_referer_headers_and_subtitles() {
        let mut link = ExtractorLink::new("VidSrc", "1080p", "https://cdn.test/v.m3u8", true);
        link.referer = "https://embed.test/".into();
        link.headers.insert("User-Agent".into(), "CustomUA".into());
        let subs = vec![SubtitleFile {
            lang: "en".into(),
            url: "https://cdn.test/en.vtt".into(),
            headers: Default::default(),
        }];

        let args = ExternalMpvBackend::build_args(&link, &subs, Some(15_000));
        assert!(args.contains(&"--referrer=https://embed.test/".to_string()));
        assert!(args.contains(&"--user-agent=CustomUA".to_string()));
        assert!(args.contains(&"--ytdl=no".to_string()));
        assert!(args.contains(&"--sub-file=https://cdn.test/en.vtt".to_string()));
        assert!(args.contains(&"--start=15".to_string()));
        assert_eq!(args.last().unwrap(), "https://cdn.test/v.m3u8");
    }

    #[test]
    fn mpv_args_preserve_comma_in_header_values() {
        let mut link = ExtractorLink::new("Src", "1080p", "https://cdn.test/v.mp4", false);
        link.headers.insert(
            "User-Agent".into(),
            "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko)".into(),
        );
        link.headers.insert("Accept".into(), "text/html,application/xhtml+xml".into());
        let args = ExternalMpvBackend::build_args(&link, &[], None);
        assert!(args.contains(&"--http-header-fields-append=Accept: text/html,application/xhtml+xml".to_string()));
        assert!(args.iter().any(|a| a.starts_with("--user-agent=Mozilla/5.0") && a.contains("(KHTML, like Gecko)")));
    }

    #[tokio::test]
    async fn mock_player_backend_tracks_state_transitions() {
        let player = InMemoryPlayer::default();
        let link = ExtractorLink::new("Mock", "720p", "https://cdn.test/a.mp4", false);
        player.load(&link, &[]).await.unwrap();
        assert!(player.state().await.is_playing);

        player.send(PlayerCommand::SeekMs(30_000)).await.unwrap();
        player.send(PlayerCommand::Pause).await.unwrap();
        let st = player.state().await;
        assert_eq!(st.position_ms, 30_000);
        assert!(!st.is_playing);
    }
}
