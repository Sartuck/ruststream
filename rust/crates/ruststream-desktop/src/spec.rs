//! Constants extracted from `PLAYER_SPEC.md` (CloudStream player UI).

// Timings & Metadata Scrim (§8)
pub const AUTO_HIDE_DELAY_MS: u64 = 3000;
pub const PAUSED_SCRIM_DELAY_MS: u64 = 8000;

// Gestures (§9)
pub const HOLD_SPEED_UP_DELAY_MS: u64 = 500;
pub const HOLD_SPEED_UP_RATE: f32 = 2.0;

// Subtitles (§10)
pub const SUBTITLE_DEFAULT_ELEVATION: i32 = 20;
pub const SUBTITLE_CONTROLS_ELEVATION: i32 = 70; // clears the control bar

// Overlays (§12)
pub const SKIP_OP_SEEK_MS: i64 = 85_000;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn spec_timings_match_player_spec() {
        assert_eq!(AUTO_HIDE_DELAY_MS, 3000);
        assert_eq!(PAUSED_SCRIM_DELAY_MS, 8000);
        assert_eq!(HOLD_SPEED_UP_DELAY_MS, 500);
        assert_eq!(HOLD_SPEED_UP_RATE, 2.0);
        assert_eq!(SUBTITLE_DEFAULT_ELEVATION, 20);
        assert_eq!(SKIP_OP_SEEK_MS, 85_000);
    }
}
