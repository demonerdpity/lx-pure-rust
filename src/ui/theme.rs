use gpui::{Hsla, rgb, rgba};
use gpui_component::Theme;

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
    pub accent_fg: Hsla,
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
            background: rgb(0x090B10).into(),
            sidebar: rgb(0x0E1118).into(),
            surface: rgb(0x131722).into(),
            surface_elevated: rgb(0x1A202E).into(),
            surface_hover: rgba(0xFFFFFF0E).into(),
            player_bar: rgba(0x111520F5).into(),
            hairline: rgba(0xFFFFFF11).into(),
            hairline_strong: rgba(0xFFFFFF1F).into(),
            text_primary: rgb(0xF8FAFC).into(),
            text_secondary: rgb(0x94A3B8).into(),
            text_tertiary: rgb(0x64748B).into(),
            accent: rgb(0x38BDF8).into(),
            accent_fg: rgb(0x04141F).into(),
            accent_soft: rgba(0x38BDF820).into(),
            accent_border: rgba(0x38BDF848).into(),
            success: rgb(0x34D399).into(),
            warning: rgb(0xFBBF24).into(),
            danger: rgb(0xFB7185).into(),
        }
    }

    pub fn light() -> Self {
        Self {
            is_dark: false,
            background: rgb(0xF6F7FA).into(),
            sidebar: rgb(0xFFFFFF).into(),
            surface: rgb(0xFFFFFF).into(),
            surface_elevated: rgb(0xEEF2F7).into(),
            surface_hover: rgba(0x0F172A0B).into(),
            player_bar: rgba(0xFFFFFFF7).into(),
            hairline: rgba(0x0F172A10).into(),
            hairline_strong: rgba(0x0F172A20).into(),
            text_primary: rgb(0x0F172A).into(),
            text_secondary: rgb(0x475569).into(),
            text_tertiary: rgb(0x8A98AC).into(),
            accent: rgb(0x0284C7).into(),
            accent_fg: rgb(0xFFFFFF).into(),
            accent_soft: rgba(0x0284C714).into(),
            accent_border: rgba(0x0284C73B).into(),
            success: rgb(0x059669).into(),
            warning: rgb(0xD97706).into(),
            danger: rgb(0xE11D48).into(),
        }
    }
}
