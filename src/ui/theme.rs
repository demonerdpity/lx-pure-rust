use gpui::{Hsla, rgb, rgba};

/// Curated Apple-Music-inspired Obsidian Dark / Crisp Snow Light palette,
/// matching and refining the original `LxPurePalette` design tokens.
#[allow(dead_code)]
#[derive(Clone, Copy, Debug)]
pub struct LxPalette {
    pub is_dark: bool,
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
    pub accent_soft: Hsla,
    pub accent_border: Hsla,
    pub success: Hsla,
    pub warning: Hsla,
    pub danger: Hsla,
}

impl LxPalette {
    pub fn dark() -> Self {
        Self {
            is_dark: true,
            background: rgb(0x0B0C10).into(),
            sidebar: rgb(0x10121A).into(),
            surface: rgb(0x151822).into(),
            surface_elevated: rgb(0x1B1F2C).into(),
            surface_hover: rgba(0xFFFFFF0D).into(),
            player_bar: rgba(0x141722F2).into(),
            hairline: rgba(0xFFFFFF12).into(),
            hairline_strong: rgba(0xFFFFFF1F).into(),
            text_primary: rgb(0xF8FAFC).into(),
            text_secondary: rgb(0x94A3B8).into(),
            text_tertiary: rgb(0x64748B).into(),
            accent: rgb(0x38BDF8).into(),
            accent_soft: rgba(0x38BDF824).into(),
            accent_border: rgba(0x38BDF84D).into(),
            success: rgb(0x34D399).into(),
            warning: rgb(0xFBBF24).into(),
            danger: rgb(0xFB7185).into(),
        }
    }

    pub fn light() -> Self {
        Self {
            is_dark: false,
            background: rgb(0xF5F7FB).into(),
            sidebar: rgb(0xFFFFFF).into(),
            surface: rgb(0xFFFFFF).into(),
            surface_elevated: rgb(0xEDF1F7).into(),
            surface_hover: rgba(0x0F172A0A).into(),
            player_bar: rgba(0xFFFFFFF5).into(),
            hairline: rgba(0x0F172A12).into(),
            hairline_strong: rgba(0x0F172A22).into(),
            text_primary: rgb(0x0F172A).into(),
            text_secondary: rgb(0x475569).into(),
            text_tertiary: rgb(0x94A3B8).into(),
            accent: rgb(0x0284C7).into(),
            accent_soft: rgba(0x0284C71A).into(),
            accent_border: rgba(0x0284C740).into(),
            success: rgb(0x10B981).into(),
            warning: rgb(0xD97706).into(),
            danger: rgb(0xE11D48).into(),
        }
    }
}
