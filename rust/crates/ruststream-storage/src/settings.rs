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
