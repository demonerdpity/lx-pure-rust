use gpui::{Hsla, Rgba, rgb, rgba};
use gpui_component::Theme;

use crate::core::models::AmbientColors;

/// Keep `gpui_component` widgets (Slider, Input, Tooltip, ...) visually aligned
/// with the app's own `LxPalette`.
pub fn sync_gpui_theme(p: LxPalette, cx: &mut gpui::App) {
    Theme::update(cx, |theme| {
        let colors = &mut theme.colors;
        colors.background = p.background;
        colors.foreground = p.text_primary;
        colors.primary = p.accent;
        colors.primary_foreground = p.accent_fg;
        colors.primary_hover = p.accent;
        colors.primary_active = p.accent;
        colors.accent = p.accent_soft;
        colors.accent_foreground = p.accent;
        colors.secondary = p.surface_elevated;
        colors.secondary_foreground = p.text_primary;
        colors.secondary_hover = p.surface_hover;
        colors.muted = p.surface;
        colors.muted_foreground = p.text_secondary;
        colors.border = p.hairline_strong;
        colors.input = p.hairline_strong;
        colors.ring = p.accent;
        colors.popover = p.surface_elevated;
        colors.popover_foreground = p.text_primary;
        colors.slider_bar = p.accent;
        colors.slider_thumb = rgb(0xFFFFFF).into();
        colors.scrollbar = p.background;
        colors.scrollbar_thumb = p.hairline_strong;
        colors.scrollbar_thumb_hover = p.text_tertiary;
        colors.sidebar = p.sidebar;
        colors.sidebar_border = p.hairline;
        colors.danger = p.danger;
        colors.success = p.success;
        colors.warning = p.warning;
        colors.selection = p.accent_soft;
        colors.caret = p.accent;
    });
}

/// Curated accent presets: dynamic cover-derived accent plus five fixed themes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AccentPreset {
    Dynamic,
    SkySnow,
    AppleRose,
    SpotifyEmerald,
    AuroraViolet,
    WarmAmber,
}

impl AccentPreset {
    pub fn from_key(key: &str) -> Self {
        match key.trim().to_ascii_lowercase().as_str() {
            "sky" => Self::SkySnow,
            "rose" => Self::AppleRose,
            "emerald" => Self::SpotifyEmerald,
            "violet" => Self::AuroraViolet,
            "amber" => Self::WarmAmber,
            _ => Self::Dynamic,
        }
    }

    pub fn key(self) -> &'static str {
        match self {
            Self::Dynamic => "dynamic",
            Self::SkySnow => "sky",
            Self::AppleRose => "rose",
            Self::SpotifyEmerald => "emerald",
            Self::AuroraViolet => "violet",
            Self::WarmAmber => "amber",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Dynamic => "封面自适应",
            Self::SkySnow => "天际蓝",
            Self::AppleRose => "苹果绯红",
            Self::SpotifyEmerald => "翡翠流光",
            Self::AuroraViolet => "极光紫韵",
            Self::WarmAmber => "暖珀流金",
        }
    }

    pub fn all() -> &'static [Self] {
        &[
            Self::Dynamic,
            Self::SkySnow,
            Self::AppleRose,
            Self::SpotifyEmerald,
            Self::AuroraViolet,
            Self::WarmAmber,
        ]
    }

    pub fn swatch_rgb(self) -> u32 {
        match self {
            Self::Dynamic => 0x38BDF8,
            Self::SkySnow => 0x38BDF8,
            Self::AppleRose => 0xFB3B58,
            Self::SpotifyEmerald => 0x22C55E,
            Self::AuroraViolet => 0xA855F7,
            Self::WarmAmber => 0xF59E0B,
        }
    }
}

fn relative_luminance(color: Hsla) -> f32 {
    let rgba = Rgba::from(color);
    let linear = |c: f32| {
        if c <= 0.04045 {
            c / 12.92
        } else {
            ((c + 0.055) / 1.055).powf(2.4)
        }
    };
    0.2126 * linear(rgba.r) + 0.7152 * linear(rgba.g) + 0.0722 * linear(rgba.b)
}

/// Obsidian Dark / Alabaster Light design tokens with dynamic cover-derived accent
/// and ambient wash color derived from the current album artwork.
#[allow(dead_code)]
#[derive(Clone, Copy, Debug)]
pub struct LxPalette {
    pub is_dark: bool,
    pub canvas_bg: Hsla,
    pub background: Hsla,
    pub sidebar: Hsla,
    pub surface: Hsla,
    pub surface_elevated: Hsla,
    pub surface_hover: Hsla,
    pub player_bar: Hsla,
    pub hairline: Hsla,
    pub hairline_strong: Hsla,
    pub text_primary: Hsla,
    pub text_secondary: Hsla,
    pub text_tertiary: Hsla,
    pub accent: Hsla,
    pub accent_fg: Hsla,
    pub accent_soft: Hsla,
    pub accent_border: Hsla,
    pub ambient_wash: Hsla,
    pub ambient_glow: Hsla,
    pub success: Hsla,
    pub warning: Hsla,
    pub danger: Hsla,
}

impl LxPalette {
    pub fn dark() -> Self {
        Self::resolve(true, AccentPreset::SkySnow, None)
    }

    #[allow(dead_code)]
    pub fn light() -> Self {
        Self::resolve(false, AccentPreset::SkySnow, None)
    }

    pub fn resolve(is_dark: bool, preset: AccentPreset, ambient: Option<AmbientColors>) -> Self {
        let mut palette = if is_dark {
            Self {
                is_dark: true,
                canvas_bg: rgb(0x050608).into(),
                background: rgb(0x0D0F14).into(),
                sidebar: rgb(0x0D0F14).into(),
                surface: rgb(0x151822).into(),
                surface_elevated: rgb(0x1E2230).into(),
                surface_hover: rgba(0xFFFFFF0F).into(),
                player_bar: rgba(0x12151EF7).into(),
                hairline: rgba(0xFFFFFF0D).into(),
                hairline_strong: rgba(0xFFFFFF1A).into(),
                text_primary: rgb(0xF8FAFC).into(),
                text_secondary: rgb(0x94A3B8).into(),
                text_tertiary: rgb(0x64748B).into(),
                accent: rgb(0x38BDF8).into(),
                accent_fg: rgb(0x060A10).into(),
                accent_soft: rgba(0x38BDF829).into(),
                accent_border: rgba(0x38BDF857).into(),
                ambient_wash: rgba(0x38BDF82E).into(),
                ambient_glow: rgba(0x38BDF84D).into(),
                success: rgb(0x34D399).into(),
                warning: rgb(0xFBBF24).into(),
                danger: rgb(0xFB7185).into(),
            }
        } else {
            Self {
                is_dark: false,
                canvas_bg: rgb(0xE9EEF5).into(),
                background: rgb(0xFAFBFE).into(),
                sidebar: rgb(0xFAFBFE).into(),
                surface: rgb(0xFFFFFF).into(),
                surface_elevated: rgb(0xF1F4FA).into(),
                surface_hover: rgba(0x0F172A0B).into(),
                player_bar: rgba(0xFFFFFFFA).into(),
                hairline: rgba(0x0F172A0E).into(),
                hairline_strong: rgba(0x0F172A1C).into(),
                text_primary: rgb(0x0F172A).into(),
                text_secondary: rgb(0x475569).into(),
                text_tertiary: rgb(0x8A98AC).into(),
                accent: rgb(0x0284C7).into(),
                accent_fg: rgb(0xFFFFFF).into(),
                accent_soft: rgba(0x0284C71C).into(),
                accent_border: rgba(0x0284C747).into(),
                ambient_wash: rgba(0x0284C717).into(),
                ambient_glow: rgba(0x0284C738).into(),
                success: rgb(0x059669).into(),
                warning: rgb(0xD97706).into(),
                danger: rgb(0xE11D48).into(),
            }
        };

        let accent: Hsla = match preset {
            AccentPreset::Dynamic => match ambient {
                Some(amb) => {
                    let base = Hsla::from(rgb(amb.accent_rgb));
                    let (l_min, l_max) = if is_dark { (0.58, 0.72) } else { (0.38, 0.48) };
                    Hsla {
                        h: base.h,
                        s: base.s.clamp(0.55, 0.88),
                        l: base.l.clamp(l_min, l_max),
                        a: 1.0,
                    }
                }
                None => rgb(if is_dark { 0x38BDF8 } else { 0x0284C7 }).into(),
            },
            AccentPreset::SkySnow => rgb(if is_dark { 0x38BDF8 } else { 0x0284C7 }).into(),
            AccentPreset::AppleRose => rgb(if is_dark { 0xFB3B58 } else { 0xE11D48 }).into(),
            AccentPreset::SpotifyEmerald => rgb(if is_dark { 0x22C55E } else { 0x059669 }).into(),
            AccentPreset::AuroraViolet => rgb(if is_dark { 0xA855F7 } else { 0x7C3AED }).into(),
            AccentPreset::WarmAmber => rgb(if is_dark { 0xF59E0B } else { 0xD97706 }).into(),
        };

        let accent_fg: Hsla = if is_dark && relative_luminance(accent) > 0.30 {
            rgb(0x060A10).into()
        } else {
            rgb(0xFFFFFF).into()
        };

        let wash_base = ambient
            .map(|a| Hsla::from(rgb(a.primary_rgb)))
            .unwrap_or(accent);
        let wash = Hsla {
            h: wash_base.h,
            s: (wash_base.s * 0.85).clamp(0.18, 0.62),
            l: if is_dark {
                wash_base.l.clamp(0.36, 0.56)
            } else {
                wash_base.l.clamp(0.58, 0.82)
            },
            a: 1.0,
        };

        palette.accent = accent;
        palette.accent_fg = accent_fg;
        palette.accent_soft = accent.opacity(if is_dark { 0.16 } else { 0.11 });
        palette.accent_border = accent.opacity(if is_dark { 0.34 } else { 0.28 });
        palette.ambient_wash = wash.opacity(if is_dark { 0.18 } else { 0.09 });
        palette.ambient_glow = accent.opacity(if is_dark { 0.30 } else { 0.22 });
        palette
    }
}
