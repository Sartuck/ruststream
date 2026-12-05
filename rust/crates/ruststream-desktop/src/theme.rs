use ruststream_storage::{AccentColor, BaseTheme};
use slint::Color;

#[derive(Debug, Clone, Copy)]
pub struct Rgb(pub u8, pub u8, pub u8);

impl Rgb {
    pub fn to_slint(self) -> Color {
        Color::from_rgb_u8(self.0, self.1, self.2)
    }

    pub fn to_slint_alpha(self, a: u8) -> Color {
        Color::from_argb_u8(a, self.0, self.1, self.2)
    }
}

#[derive(Debug, Clone, Copy)]
pub struct ThemePalette {
    pub bg: Rgb,
    pub surface: Rgb,
    pub nav_bg: Rgb,
    pub elevated: Rgb,
    pub text: Rgb,
    pub muted: Rgb,
    pub icon: Rgb,
    pub border: (Rgb, u8),
    pub primary: Rgb,
    pub primary_dark: Rgb,
    pub on_primary: Rgb,
    pub ongoing: Rgb,
}

pub fn accent_rgb(accent: AccentColor) -> (Rgb, Rgb, Rgb) {
    // (primary, primary_dark, on_primary)
    match accent {
        AccentColor::Blue => (Rgb(0x3d, 0x50, 0xfa), Rgb(0x27, 0x36, 0xb8), Rgb(0xff, 0xff, 0xff)),
        AccentColor::Yellow => (Rgb(0xf5, 0xc5, 0x18), Rgb(0xc4, 0x9a, 0x00), Rgb(0x11, 0x11, 0x11)),
        AccentColor::Pink => (Rgb(0xc2, 0x18, 0x5b), Rgb(0x8c, 0x00, 0x32), Rgb(0xff, 0xff, 0xff)),
        AccentColor::Orange => (Rgb(0xe6, 0x51, 0x00), Rgb(0xac, 0x19, 0x00), Rgb(0x11, 0x11, 0x11)),
        AccentColor::Green => (Rgb(0x15, 0x73, 0x3e), Rgb(0x0b, 0x4d, 0x28), Rgb(0xff, 0xff, 0xff)),
        AccentColor::Purple => (Rgb(0x65, 0x1f, 0xff), Rgb(0x46, 0x15, 0xb2), Rgb(0xff, 0xff, 0xff)),
        AccentColor::Red => (Rgb(0xd3, 0x2f, 0x2f), Rgb(0x9a, 0x00, 0x07), Rgb(0xff, 0xff, 0xff)),
        AccentColor::Teal => (Rgb(0x00, 0x79, 0x6b), Rgb(0x00, 0x4c, 0x40), Rgb(0xff, 0xff, 0xff)),
    }
}

pub fn palette_for(base: BaseTheme, accent: AccentColor, system_is_dark: bool) -> ThemePalette {
    let resolved = match base {
        BaseTheme::System => {
            if system_is_dark {
                BaseTheme::Dark
            } else {
                BaseTheme::Light
            }
        }
        other => other,
    };
    let (primary, primary_dark, on_primary) = accent_rgb(accent);
    match resolved {
        BaseTheme::Dark | BaseTheme::System => ThemePalette {
            bg: Rgb(0x11, 0x11, 0x11),
            surface: Rgb(0x16, 0x16, 0x16),
            nav_bg: Rgb(0x1c, 0x1c, 0x20),
            elevated: Rgb(0x2b, 0x2c, 0x30),
            text: Rgb(0xe9, 0xea, 0xee),
            muted: Rgb(0x9b, 0xa0, 0xa4),
            icon: Rgb(0x9b, 0xa0, 0xa6),
            border: (Rgb(0xff, 0xff, 0xff), 0x14),
            primary,
            primary_dark,
            on_primary,
            ongoing: Rgb(0xf5, 0x3b, 0x66),
        },
        BaseTheme::Gray => ThemePalette {
            bg: Rgb(0x1e, 0x20, 0x24),
            surface: Rgb(0x26, 0x28, 0x2e),
            nav_bg: Rgb(0x22, 0x24, 0x2a),
            elevated: Rgb(0x34, 0x37, 0x40),
            text: Rgb(0xf0, 0xf2, 0xf5),
            muted: Rgb(0xa8, 0xae, 0xb8),
            icon: Rgb(0xa8, 0xae, 0xb8),
            border: (Rgb(0xff, 0xff, 0xff), 0x1a),
            primary,
            primary_dark,
            on_primary,
            ongoing: Rgb(0xf5, 0x3b, 0x66),
        },
        BaseTheme::Amoled => ThemePalette {
            bg: Rgb(0x00, 0x00, 0x00),
            surface: Rgb(0x0a, 0x0a, 0x0c),
            nav_bg: Rgb(0x06, 0x06, 0x08),
            elevated: Rgb(0x1a, 0x1b, 0x20),
            text: Rgb(0xf2, 0xf3, 0xf7),
            muted: Rgb(0x9a, 0x9f, 0xa6),
            icon: Rgb(0x9a, 0x9f, 0xa6),
            border: (Rgb(0xff, 0xff, 0xff), 0x18),
            primary,
            primary_dark,
            on_primary,
            ongoing: Rgb(0xf5, 0x3b, 0x66),
        },
        BaseTheme::Light => ThemePalette {
            bg: Rgb(0xf5, 0xf6, 0xfa),
            surface: Rgb(0xff, 0xff, 0xff),
            nav_bg: Rgb(0xeb, 0xed, 0xf4),
            elevated: Rgb(0xdf, 0xe2, 0xec),
            text: Rgb(0x14, 0x16, 0x1c),
            muted: Rgb(0x52, 0x58, 0x66),
            icon: Rgb(0x47, 0x4d, 0x59),
            border: (Rgb(0x00, 0x00, 0x00), 0x18),
            primary,
            primary_dark,
            on_primary,
            ongoing: Rgb(0xd8, 0x1b, 0x50),
        },
        BaseTheme::Dracula => ThemePalette {
            bg: Rgb(0x28, 0x2a, 0x36),
            surface: Rgb(0x31, 0x34, 0x42),
            nav_bg: Rgb(0x21, 0x22, 0x2c),
            elevated: Rgb(0x44, 0x47, 0x5a),
            text: Rgb(0xf8, 0xf8, 0xf2),
            muted: Rgb(0xb0, 0xb8, 0xd1),
            icon: Rgb(0xb0, 0xb8, 0xd1),
            border: (Rgb(0xff, 0xff, 0xff), 0x1a),
            primary,
            primary_dark,
            on_primary,
            ongoing: Rgb(0xff, 0x55, 0x55),
        },
        BaseTheme::LavenderDreams => ThemePalette {
            bg: Rgb(0x17, 0x13, 0x24),
            surface: Rgb(0x20, 0x1a, 0x33),
            nav_bg: Rgb(0x1c, 0x16, 0x2c),
            elevated: Rgb(0x2e, 0x26, 0x47),
            text: Rgb(0xf3, 0xee, 0xff),
            muted: Rgb(0xb7, 0xab, 0xd6),
            icon: Rgb(0xb7, 0xab, 0xd6),
            border: (Rgb(0xe0, 0xd4, 0xff), 0x1a),
            primary,
            primary_dark,
            on_primary,
            ongoing: Rgb(0xf5, 0x3b, 0x66),
        },
        BaseTheme::SilentBlue => ThemePalette {
            bg: Rgb(0x0d, 0x15, 0x22),
            surface: Rgb(0x13, 0x1e, 0x30),
            nav_bg: Rgb(0x10, 0x1a, 0x29),
            elevated: Rgb(0x1e, 0x2e, 0x47),
            text: Rgb(0xe8, 0xf0, 0xfc),
            muted: Rgb(0x9b, 0xb0, 0xcc),
            icon: Rgb(0x9b, 0xb0, 0xcc),
            border: (Rgb(0xff, 0xff, 0xff), 0x18),
            primary,
            primary_dark,
            on_primary,
            ongoing: Rgb(0xf5, 0x3b, 0x66),
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn linear(c: u8) -> f64 {
        let s = c as f64 / 255.0;
        if s <= 0.03928 {
            s / 12.92
        } else {
            ((s + 0.055) / 1.055).powf(2.4)
        }
    }

    fn luminance(rgb: Rgb) -> f64 {
        0.2126 * linear(rgb.0) + 0.7152 * linear(rgb.1) + 0.0722 * linear(rgb.2)
    }

    fn contrast_ratio(a: Rgb, b: Rgb) -> f64 {
        let l1 = luminance(a);
        let l2 = luminance(b);
        let (hi, lo) = if l1 > l2 { (l1, l2) } else { (l2, l1) };
        (hi + 0.05) / (lo + 0.05)
    }

    #[test]
    fn all_themes_and_accents_meet_wcag_aa_contrast() {
        for base in BaseTheme::ALL {
            for accent in AccentColor::ALL {
                for sys_dark in [true, false] {
                    let p = palette_for(base, accent, sys_dark);
                    assert!(
                        contrast_ratio(p.text, p.bg) >= 4.5,
                        "text/bg contrast failed for {:?}/{:?}",
                        base,
                        accent
                    );
                    assert!(
                        contrast_ratio(p.text, p.surface) >= 4.5,
                        "text/surface contrast failed for {:?}/{:?}",
                        base,
                        accent
                    );
                    assert!(
                        contrast_ratio(p.on_primary, p.primary) >= 4.5,
                        "on_primary/primary contrast failed for {:?}/{:?}",
                        base,
                        accent
                    );
                }
            }
        }
    }
}
