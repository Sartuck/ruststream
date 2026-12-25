use std::collections::HashMap;

use ruststream_core::models::SiteClone;
use serde::{Deserialize, Serialize};

pub const CURRENT_SETTINGS_VERSION: u32 = 1;
pub const SETTINGS_STORAGE_KEY: &str = "app_settings";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub enum BaseTheme {
    #[default]
    Dark,
    Gray,
    Amoled,
    Light,
    System,
    Dracula,
    LavenderDreams,
    SilentBlue,
}

impl BaseTheme {
    pub const ALL: [Self; 8] = [
        Self::Dark,
        Self::Gray,
        Self::Amoled,
        Self::Light,
        Self::System,
        Self::Dracula,
        Self::LavenderDreams,
        Self::SilentBlue,
    ];

    pub fn label(self) -> &'static str {
        match self {
            Self::Dark => "Dark",
            Self::Gray => "Gray",
            Self::Amoled => "AMOLED",
            Self::Light => "Light",
            Self::System => "System",
            Self::Dracula => "Dracula",
            Self::LavenderDreams => "Lavender",
            Self::SilentBlue => "Silent Blue",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub enum AccentColor {
    #[default]
    Blue,
    Yellow,
    Pink,
    Orange,
    Green,
    Purple,
    Red,
    Teal,
}

impl AccentColor {
    pub const ALL: [Self; 8] = [
        Self::Blue,
        Self::Yellow,
        Self::Pink,
        Self::Orange,
        Self::Green,
        Self::Purple,
        Self::Red,
        Self::Teal,
    ];

    pub fn label(self) -> &'static str {
        match self {
            Self::Blue => "Blue",
            Self::Yellow => "Yellow",
            Self::Pink => "Pink",
            Self::Orange => "Orange",
            Self::Green => "Green",
            Self::Purple => "Purple",
            Self::Red => "Red",
            Self::Teal => "Teal",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub enum AppLayout {
    #[default]
    Auto,
    Desktop,
    Tv,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub enum PlayerResize {
    #[default]
    Fit,
    Fill,
    Zoom,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(default, rename_all = "camelCase")]
pub struct Profile {
    pub name: String,
    /// SHA-256 of the PIN; empty = no PIN. A deterrent on a shared computer, not encryption.
    pub pin_hash: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct SubtitleStyle {
    pub font: String,
    /// `#RRGGBB`
    pub color: String,
    pub outline_color: String,
    pub outline: f32,
    pub shadow: f32,
    /// Percent
    pub background_opacity: u8,
    pub bold: bool,
    pub italic: bool,
    pub elevation: u16,
    /// Drop `[door slams]` and the like.
    pub remove_captions: bool,
}

impl Default for SubtitleStyle {
    fn default() -> Self {
        Self {
            font: "sans-serif".into(),
            color: "#FFFFFF".into(),
            outline_color: "#000000".into(),
            outline: 2.5,
            shadow: 0.0,
            background_opacity: 0,
            bold: false,
            italic: false,
            elevation: 20,
            remove_captions: false,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct Settings {
    pub schema_version: u32,
    pub theme: BaseTheme,
    pub accent: AccentColor,
    pub layout: AppLayout,
    pub language: String,
    pub doh_provider: String,
    pub download_dir: Option<String>,
    pub parallel_downloads: u8,
    pub nsfw_enabled: bool,
    pub autoplay_next: bool,
    pub hwdec: bool,
    pub playback_speed: f32,
    pub resize_mode: PlayerResize,
    pub prefer_sub_lang: String,
    pub prefer_audio_lang: String,
    pub setup_completed: bool,
    pub active_profile: String,
    pub sub_font_size: u16,
    pub confirm_exit: bool,
    pub double_tap_seek_secs: u16,
    pub swipe_gestures_enabled: bool,
    pub double_tap_seek_enabled: bool,
    pub profiles: Vec<Profile>,
    pub choose_profile_at_start: bool,
    pub sub_style: SubtitleStyle,
    /// 0 = best available
    pub preferred_quality: u32,
    /// Source name to priority; higher plays first, a negative one is never picked on its own.
    pub source_priority: HashMap<String, i32>,
    pub site_clones: Vec<SiteClone>,
    /// Path of the player to use instead of the built-in one; empty = built-in.
    pub external_player: String,
    pub cache_mb: u32,
    pub cache_secs: u32,
    pub disk_cache: bool,
    /// Look up opening and ending times online (AniSkip, TheIntroDB).
    pub skip_times: bool,
    pub auto_skip: bool,
    pub double_tap_pause: bool,
    pub seek_preview: bool,
    pub show_player_title: bool,
    pub show_player_info: bool,
    pub show_player_labels: bool,
    /// Empty = all
    pub provider_langs: Vec<String>,
    /// `TvType` names; empty = all
    pub media_types: Vec<String>,
    /// Search results to leave out, such as `Cam`.
    pub hidden_qualities: Vec<String>,
    pub show_sub: bool,
    pub show_dub: bool,
    pub group_search: bool,
    /// Sends what is typed to IMDb, so it is off until asked for.
    pub search_suggestions: bool,
    pub save_search_history: bool,
    pub poster_width: u16,
    pub poster_titles: bool,
    pub poster_badges: bool,
    pub show_cast: bool,
    pub show_trailers: bool,
    pub show_fillers: bool,
    pub random_button: bool,
    /// 0 = never
    pub backup_every_hours: u32,
    pub backup_dir: Option<String>,
    pub auto_update_plugins: bool,
    pub auto_download_plugins: bool,
    pub check_updates: bool,
    pub prerelease_updates: bool,
    /// Fetch repositories on GitHub through jsDelivr.
    pub github_proxy: bool,
    /// Peers see the user's IP address, so it is off until asked for.
    pub torrents_enabled: bool,
    /// Send watched episodes to the signed-in trackers.
    pub track_progress: bool,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            schema_version: CURRENT_SETTINGS_VERSION,
            theme: BaseTheme::Dark,
            accent: AccentColor::Blue,
            layout: AppLayout::Auto,
            language: "en".into(),
            doh_provider: "cloudflare".into(),
            download_dir: None,
            parallel_downloads: 2,
            nsfw_enabled: false,
            autoplay_next: true,
            hwdec: true,
            playback_speed: 1.0,
            resize_mode: PlayerResize::Fit,
            prefer_sub_lang: "en".into(),
            prefer_audio_lang: "en".into(),
            setup_completed: false,
            active_profile: "Default".into(),
            sub_font_size: 42,
            confirm_exit: false,
            double_tap_seek_secs: 10,
            swipe_gestures_enabled: true,
            double_tap_seek_enabled: true,
            profiles: ["Default", "Kids", "Guest"]
                .map(|n| Profile { name: n.into(), ..Default::default() })
                .to_vec(),
            choose_profile_at_start: false,
            sub_style: SubtitleStyle::default(),
            preferred_quality: 0,
            source_priority: HashMap::new(),
            site_clones: Vec::new(),
            external_player: String::new(),
            cache_mb: 150,
            cache_secs: 60,
            disk_cache: false,
            skip_times: true,
            auto_skip: false,
            double_tap_pause: true,
            seek_preview: true,
            show_player_title: true,
            show_player_info: true,
            show_player_labels: true,
            provider_langs: Vec::new(),
            media_types: Vec::new(),
            hidden_qualities: Vec::new(),
            show_sub: true,
            show_dub: true,
            group_search: true,
            search_suggestions: false,
            save_search_history: true,
            poster_width: 150,
            poster_titles: true,
            poster_badges: true,
            show_cast: true,
            show_trailers: true,
            show_fillers: false,
            random_button: false,
            backup_every_hours: 0,
            backup_dir: None,
            auto_update_plugins: false,
            auto_download_plugins: false,
            check_updates: true,
            prerelease_updates: false,
            github_proxy: false,
            torrents_enabled: false,
            track_progress: true,
        }
    }
}

impl Settings {
    /// Parse JSON settings, migrating older schema versions or falling back to defaults on corrupt input.
    pub fn from_json_migrated(raw: &str) -> Self {
        let Ok(mut parsed) = serde_json::from_str::<Self>(raw) else {
            return Self::default();
        };
        if parsed.schema_version < CURRENT_SETTINGS_VERSION {
            parsed.schema_version = CURRENT_SETTINGS_VERSION;
        }
        parsed.parallel_downloads = parsed.parallel_downloads.clamp(1, 8);
        parsed.playback_speed = parsed.playback_speed.clamp(0.1, 2.0);
        parsed.cache_mb = parsed.cache_mb.clamp(16, 4096);
        parsed.poster_width = parsed.poster_width.clamp(100, 260);
        if !parsed.profiles.iter().any(|p| p.name == parsed.active_profile) {
            parsed.profiles.push(Profile { name: parsed.active_profile.clone(), ..Default::default() });
        }
        parsed
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Storage;

    #[test]
    fn settings_round_trip_and_migration() {
        let mut s = Settings::default();
        s.theme = BaseTheme::Amoled;
        s.accent = AccentColor::Pink;
        s.nsfw_enabled = true;
        s.playback_speed = 1.5;

        let json = serde_json::to_string(&s).unwrap();
        let loaded = Settings::from_json_migrated(&json);
        assert_eq!(loaded, s);

        let v0 = r#"{"schemaVersion":0,"theme":"light","playbackSpeed":5.0,"parallelDownloads":0}"#;
        let migrated = Settings::from_json_migrated(v0);
        assert_eq!(migrated.schema_version, CURRENT_SETTINGS_VERSION);
        assert_eq!(migrated.theme, BaseTheme::Light);
        assert_eq!(migrated.playback_speed, 2.0);
        assert_eq!(migrated.parallel_downloads, 1);
    }

    #[test]
    fn corrupt_settings_falls_back_to_default() {
        assert_eq!(Settings::from_json_migrated("{not valid json"), Settings::default());

        let storage = Storage::open_in_memory().unwrap();
        storage.set_setting(SETTINGS_STORAGE_KEY, "corrupt").unwrap();
        assert_eq!(storage.load_settings(), Settings::default());

        let mut custom = Settings::default();
        custom.theme = BaseTheme::Gray;
        storage.save_settings(&custom).unwrap();
        assert_eq!(storage.load_settings(), custom);
    }
}
