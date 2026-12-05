//! Constants extracted from `PLAYER_SPEC.md` (CloudStream player UI).
#![allow(dead_code)]

// Colors (#RRGGBB or #RRGGBBAA in Slint order)
pub const COLOR_WHITE: &str = "#ffffff";
pub const COLOR_BLACK_OVERLAY: &str = "#00000066";
pub const COLOR_VIDEO_RIPPLE: &str = "#ffffff80";
pub const COLOR_VIDEO_BUTTON_RIPPLE: &str = "#ffffff32";
pub const COLOR_VIDEO_PROGRESS: &str = "#b5b5b566";
pub const COLOR_PRIMARY: &str = "#3d50fa";
pub const COLOR_PRIMARY_ORANGE: &str = "#ce8500";
pub const COLOR_SKIP_OP_TRANSPARENT: &str = "#1212124d";
pub const COLOR_PRIMARY_BLACK_BG: &str = "#111111";
pub const COLOR_META_LINE: &str = "#ffffffb3";
pub const COLOR_META_OVERVIEW: &str = "#ffffffe6";
pub const COLOR_SCRIM_START: &str = "#000000e6";
pub const COLOR_SCRIM_CENTER: &str = "#00000099";
pub const COLOR_SCRIM_END: &str = "#00000000";
pub const COLOR_BUFFERED: &str = "#ffffff40";

// Top bar (§5)
pub const TOP_BACK_HOLDER_SIZE: f32 = 70.0;
pub const TOP_BACK_MARGIN: f32 = 5.0;
pub const TOP_BACK_ICON_PADDING: f32 = 20.0;
pub const TOP_TITLE_LR_MARGIN: f32 = 80.0;
pub const TOP_TITLE_TOP_PADDING: f32 = 20.0;
pub const TOP_BAR_SLIDE_Y: f32 = -50.0;

// Center controls (§6)
pub const CENTER_MENU_HEIGHT: f32 = 100.0;
pub const CENTER_SKIP_HOLDER_SIZE: f32 = 70.0;
pub const CENTER_SKIP_ICON_PADDING: f32 = 10.0;
pub const CENTER_SKIP_RIPPLE_SIZE: f32 = 35.0;
pub const CENTER_SKIP_LABEL_FONT_SIZE: f32 = 19.0;
pub const CENTER_PLAY_HOLDER_SIZE: f32 = 100.0;
pub const CENTER_PLAY_ICON_SIZE: f32 = 70.0;
pub const CENTER_BUFFERING_SIZE: f32 = 40.0;
pub const DEFAULT_SEEK_AMOUNT_SECS: i32 = 10;

// Bottom bar (§7)
pub const BOTTOM_BAR_MARGIN_BOTTOM: f32 = 10.0;
pub const BOTTOM_BAR_SLIDE_Y: f32 = 50.0;
pub const PROGRESS_ROW_HEIGHT: f32 = 30.0;
pub const TIME_TEXT_MARGIN: f32 = 20.0;
pub const TIME_TEXT_FONT_SIZE: f32 = 14.0;
pub const TIME_BAR_HEIGHT: f32 = 2.0;
pub const SCRUBBER_SIZE: f32 = 24.0;
pub const SCRUBBER_DRAG_SIZE: f32 = 26.0;
pub const VIDEO_BUTTON_CORNER_RADIUS: f32 = 3.0;
pub const VIDEO_BUTTON_HEIGHT: f32 = 45.0;
pub const VIDEO_BUTTON_COMPACT_HEIGHT: f32 = 40.0;
pub const VIDEO_BUTTON_ICON_SIZE: f32 = 24.0;
pub const LOCK_BUTTON_ICON_SIZE: f32 = 30.0;

// Timings & Metadata Scrim (§8)
pub const AUTO_HIDE_DELAY_MS: u64 = 3000;
pub const CONTROLS_FADE_MS: u64 = 100;
pub const TOP_BOTTOM_SLIDE_MS: u64 = 200;
pub const SUBTITLE_SHIFT_MS: u64 = 200;
pub const PAUSED_SCRIM_DELAY_MS: u64 = 8000;
pub const SCRIM_FADE_IN_MS: u64 = 500;
pub const SCRIM_FADE_OUT_MS: u64 = 300;
pub const EPISODE_PANEL_ANIM_MS: u64 = 300;
pub const SCRIM_WIDTH: f32 = 640.0;
pub const SCRIM_TOP_MARGIN: f32 = -10.0;
pub const SCRIM_PADDING_START: f32 = 64.0;
pub const SCRIM_PADDING_END: f32 = 32.0;
pub const SCRIM_PADDING_BOTTOM: f32 = 32.0;
pub const SCRIM_TITLE_FONT_SIZE: f32 = 30.0;
pub const SCRIM_META_FONT_SIZE: f32 = 14.0;
pub const SCRIM_OVERVIEW_FONT_SIZE: f32 = 16.0;

// Gestures & side indicators (§9)
pub const DOUBLE_TAP_MAX_HOLD_MS: u64 = 200;
pub const DOUBLE_TAP_MIN_GAP_MS: u64 = 200;
pub const DOUBLE_TAP_CENTER_ZONE_PCT: f32 = 0.15;
pub const HOLD_SPEED_UP_DELAY_MS: u64 = 500;
pub const HOLD_SPEED_UP_RATE: f32 = 2.0;
pub const MIN_SWIPE_DISTANCE_PCT: f32 = 0.02;
pub const SWIPE_MULTIPLIER: f32 = 2.0;
pub const MIN_SEEK_SWIPE_MS: u64 = 7000;
pub const PINCH_ZOOM_MIN: f32 = 0.95;
pub const PINCH_ZOOM_MAX: f32 = 4.0;
pub const LEVEL_BAR_WIDTH: f32 = 5.0;
pub const LEVEL_BAR_HEIGHT: f32 = 150.0;
pub const LEVEL_BAR_EDGE_OFFSET: f32 = 40.0;
pub const LEVEL_ICON_ABOVE_BOTTOM: f32 = 220.0;
pub const SEEK_TEXT_FONT_SIZE: f32 = 30.0;
pub const SPEED_UP_BTN_SIZE: f32 = 45.0;
pub const SPEED_UP_TOP_OFFSET: f32 = 30.0;

// Subtitles (§10)
pub const SUBTITLE_DEFAULT_ELEVATION: i32 = 20;

// Overlays (§12)
pub const SKIP_BTN_WIDTH: f32 = 150.0;
pub const SKIP_BTN_HEIGHT: f32 = 40.0;
pub const SKIP_BTN_MARGIN_END: f32 = 100.0;
pub const SKIP_BTN_MARGIN_TOP: f32 = 60.0;
pub const SKIP_BTN_CORNER_RADIUS: f32 = 4.0;
pub const SKIP_OP_SEEK_MS: i64 = 85_000;
pub const SKIP_OP_SWITCH_PCT: f32 = 0.50;
pub const NEXT_EP_PRELOAD_PCT: f32 = 0.80;
pub const EPISODE_PANEL_WIDTH: f32 = 350.0;
pub const EPISODE_TAB_PADDING: f32 = 15.0;
pub const SPEED_MIN: f32 = 0.1;
pub const SPEED_MAX: f32 = 2.0;
pub const SPEED_STEP: f32 = 0.1;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn spec_colors_match_player_spec() {
        assert_eq!(COLOR_WHITE, "#ffffff");
        assert_eq!(COLOR_BLACK_OVERLAY, "#00000066");
        assert_eq!(COLOR_VIDEO_RIPPLE, "#ffffff80");
        assert_eq!(COLOR_VIDEO_BUTTON_RIPPLE, "#ffffff32");
        assert_eq!(COLOR_VIDEO_PROGRESS, "#b5b5b566");
        assert_eq!(COLOR_PRIMARY, "#3d50fa");
        assert_eq!(COLOR_PRIMARY_ORANGE, "#ce8500");
        assert_eq!(COLOR_SKIP_OP_TRANSPARENT, "#1212124d");
        assert_eq!(COLOR_PRIMARY_BLACK_BG, "#111111");
        assert_eq!(COLOR_META_LINE, "#ffffffb3");
        assert_eq!(COLOR_META_OVERVIEW, "#ffffffe6");
        assert_eq!(COLOR_SCRIM_START, "#000000e6");
        assert_eq!(COLOR_SCRIM_CENTER, "#00000099");
        assert_eq!(COLOR_SCRIM_END, "#00000000");
    }

    #[test]
    fn spec_geometry_and_timings_match_player_spec() {
        assert_eq!(TOP_BACK_HOLDER_SIZE, 70.0);
        assert_eq!(TOP_BACK_MARGIN, 5.0);
        assert_eq!(TOP_BACK_ICON_PADDING, 20.0);
        assert_eq!(CENTER_MENU_HEIGHT, 100.0);
        assert_eq!(CENTER_PLAY_HOLDER_SIZE, 100.0);
        assert_eq!(CENTER_PLAY_ICON_SIZE, 70.0);
        assert_eq!(CENTER_SKIP_HOLDER_SIZE, 70.0);
        assert_eq!(CENTER_SKIP_RIPPLE_SIZE, 35.0);
        assert_eq!(DEFAULT_SEEK_AMOUNT_SECS, 10);
        assert_eq!(SCRUBBER_SIZE, 24.0);
        assert_eq!(SCRUBBER_DRAG_SIZE, 26.0);
        assert_eq!(AUTO_HIDE_DELAY_MS, 3000);
        assert_eq!(CONTROLS_FADE_MS, 100);
        assert_eq!(TOP_BOTTOM_SLIDE_MS, 200);
        assert_eq!(PAUSED_SCRIM_DELAY_MS, 8000);
        assert_eq!(SCRIM_FADE_IN_MS, 500);
        assert_eq!(SCRIM_FADE_OUT_MS, 300);
        assert_eq!(EPISODE_PANEL_ANIM_MS, 300);
        assert_eq!(SCRIM_WIDTH, 640.0);
        assert_eq!(HOLD_SPEED_UP_DELAY_MS, 500);
        assert_eq!(HOLD_SPEED_UP_RATE, 2.0);
        assert_eq!(LEVEL_BAR_WIDTH, 5.0);
        assert_eq!(LEVEL_BAR_HEIGHT, 150.0);
        assert_eq!(SKIP_BTN_WIDTH, 150.0);
        assert_eq!(SKIP_BTN_HEIGHT, 40.0);
        assert_eq!(SKIP_OP_SEEK_MS, 85_000);
        assert_eq!(EPISODE_PANEL_WIDTH, 350.0);
    }
}
