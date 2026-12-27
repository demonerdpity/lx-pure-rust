use gpui::{
    Animation, AnimationExt, AnyElement, Bounds, BoxShadow, ClickEvent, Context, Div, FontWeight,
    Hsla, InteractiveElement, IntoElement, MouseButton, ObjectFit, ParentElement, PathBuilder,
    Pixels, Rgba, SharedString, StatefulInteractiveElement, Styled, StyledImage, Window,
    WindowControlArea, canvas, div, fill, img, linear_color_stop, linear_gradient, point,
    prelude::FluentBuilder as _, px, relative, rgb, rgba, size, uniform_list,
};
use gpui_component::{Icon, h_flex, slider::Slider, tooltip::Tooltip, v_flex};
use gpui_kit_assets::IconName;
use std::cell::Cell;
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::Arc;
use std::time::{Duration, Instant};

use crate::core::lyrics::{extract_lyric_credits, split_artists};
use crate::core::models::{AudioQuality, LyricLine, LyricWord, MusicSource, PlayMode, Track};
use crate::ui::shell::{FullPlayerTab, LxPureApp, SleepTimer};

pub fn play_mode_icon(mode: PlayMode) -> IconName {
    match mode {
        PlayMode::ListLoop => IconName::Repeat,
        PlayMode::SingleLoop => IconName::Repeat1,
        PlayMode::Shuffle => IconName::Shuffle,
    }
}

/// Renders rounded album artwork cleanly on Windows GPUI (rounding applied directly on `img`).
pub fn render_cover_art(cover_path: Option<&str>, size_px: f32, radius_px: f32) -> AnyElement {
    if let Some(path) = cover_path {
        let pb = PathBuf::from(path);
        if pb.is_file() {
            return div()
                .size(px(size_px))
                .rounded(px(radius_px))
                .overflow_hidden()
                .flex_shrink_0()
                .border_1()
                .border_color(rgba(0xFFFFFF22))
                .child(
                    img(pb)
                        .size(px(size_px))
                        .rounded(px(radius_px))
                        .object_fit(ObjectFit::Cover),
                )
                .into_any_element();
        }
    }
    div()
        .size(px(size_px))
        .rounded(px(radius_px))
        .flex_shrink_0()
        .bg(linear_gradient(
            135.,
            linear_color_stop(rgba(0x38BDF844), 0.),
            linear_color_stop(rgba(0x6366F152), 1.),
        ))
        .border_1()
        .border_color(rgba(0xFFFFFF1F))
        .flex()
        .items_center()
        .justify_center()
        .child(
            Icon::new(IconName::Music2)
                .size(px((size_px * 0.36).clamp(16., 64.)))
                .text_color(rgba(0xE0F2FECC)),
        )
        .into_any_element()
}

/// Frameless native Windows Min / Max / Close controls for dark overlay screens.
pub fn render_overlay_window_controls(window: &Window) -> impl IntoElement {
    let is_max = window.is_maximized();
    h_flex()
        .items_center()
        .flex_shrink_0()
        .h_full()
        .child(
            div()
                .id("overlay-win-min")
                .w(px(40.))
                .h_full()
                .window_control_area(WindowControlArea::Min)
                .cursor_pointer()
                .hover(|s| s.bg(rgba(0xFFFFFF1C)))
                .flex()
                .items_center()
                .justify_center()
                .child(Icon::new(IconName::Minus).size(px(13.)).text_color(rgba(0xFFFFFFCC))),
        )
        .child(
            div()
                .id("overlay-win-max")
                .w(px(40.))
                .h_full()
                .window_control_area(WindowControlArea::Max)
                .cursor_pointer()
                .hover(|s| s.bg(rgba(0xFFFFFF1C)))
                .flex()
                .items_center()
                .justify_center()
                .child(
                    Icon::new(if is_max { IconName::Copy } else { IconName::Square })
                        .size(px(11.5))
                        .text_color(rgba(0xFFFFFFCC)),
                ),
        )
        .child(
            div()
                .id("overlay-win-close")
                .w(px(42.))
                .h_full()
                .window_control_area(WindowControlArea::Close)
                .cursor_pointer()
                .hover(|s| s.bg(rgb(0xE11D48)))
                .flex()
                .items_center()
                .justify_center()
                .child(Icon::new(IconName::X).size(px(13.5)).text_color(rgba(0xFFFFFFE6))),
        )
}

fn ambient_rgba(rgb24: u32, alpha: u8) -> Rgba {
    rgba(((rgb24 & 0x00FF_FFFF) << 8) | u32::from(alpha))
}

/// Soft contact shadow + album-accent ambient glow following playback state.
fn cover_ambient_shadow(accent_rgb: u32, is_playing: bool) -> Vec<BoxShadow> {
    vec![
        BoxShadow::new(px(0.), px(18.), rgba(0x00000080).into())
            .blur_radius(px(36.))
            .spread_radius(px(-4.)),
        BoxShadow::new(
            px(0.),
            px(12.),
            ambient_rgba(accent_rgb, if is_playing { 0x42 } else { 0x22 }).into(),
        )
        .blur_radius(px(46.))
        .spread_radius(px(2.)),
    ]
}

/// True while the full-screen chrome should auto-dim (no overlay currently open).
fn idle_chrome_dimmed(app: &LxPureApp) -> bool {
    app.full_idle_dimmed
        && !app.quality_sheet_open
        && !app.sleep_timer_open
        && !app.queue_drawer_open
}

/// Shift an RGB24 color's hue by `delta` (0..1) for a flowing complementary accent.
fn shift_hue_rgb(rgb24: u32, delta: f32) -> Rgba {
    let base: Hsla = ambient_rgba(rgb24, 0xFF).into();
    let shifted = Hsla {
        h: (base.h + delta).rem_euclid(1.0),
        ..base
    };
    shifted.into()
}

/// Multi-layer soft translucent halo blob (no heavy blur shaders) simulating a radial aurora orb.
fn aurora_orb_layers(orb_size: f32, color: Rgba) -> Div {
    let mid_size = (orb_size * 0.72).round();
    let core_size = (orb_size * 0.46).round();
    div()
        .size(px(orb_size))
        .rounded(px(9999.))
        .flex()
        .items_center()
        .justify_center()
        .bg(linear_gradient(
            135.,
            linear_color_stop(color.opacity(0.42), 0.),
            linear_color_stop(color.opacity(0.0), 1.),
        ))
        .child(
            div()
                .size(px(mid_size))
                .rounded(px(9999.))
                .flex()
                .items_center()
                .justify_center()
                .bg(linear_gradient(
                    135.,
                    linear_color_stop(color.opacity(0.48), 0.),
                    linear_color_stop(color.opacity(0.04), 1.),
                ))
                .child(
                    div()
                        .size(px(core_size))
                        .rounded(px(9999.))
                        .bg(linear_gradient(
                            135.,
                            linear_color_stop(color.opacity(0.62), 0.),
                            linear_color_stop(color.opacity(0.08), 1.),
                        )),
                ),
        )
}

/// Slow orbiting multi-color aurora orb; freezes elegantly while paused.
fn render_aurora_orb(
    id: &'static str,
    orb_size: f32,
    seconds: u64,
    vp_w: f32,
    vp_h: f32,
    base_x: f32,
    base_y: f32,
    amp_x: f32,
    amp_y: f32,
    phase: f32,
    color: Rgba,
    is_playing: bool,
) -> AnyElement {
    let base_left = base_x * vp_w - orb_size / 2.0;
    let base_top = base_y * vp_h - orb_size / 2.0;
    let base = aurora_orb_layers(orb_size, color)
        .absolute()
        .left(px(base_left))
        .top(px(base_top))
        .opacity(0.45);
    if !is_playing {
        return base.into_any_element();
    }
    base.with_animation(
        id,
        Animation::new(Duration::from_secs(seconds))
            .repeat()
            .with_max_fps(20.),
        move |el, progress| {
            let t = progress * std::f32::consts::TAU;
            let dx = (t + phase).sin() * amp_x + (t * 2.0 + phase).cos() * amp_x * 0.20;
            let dy =
                (t * 0.85 + phase * 1.3).cos() * amp_y + (t * 1.7 + phase).sin() * amp_y * 0.18;
            let opacity = 0.45 + (t * 0.8 + phase).sin() * 0.17;
            el.left(px(base_left + dx))
                .top(px(base_top + dy))
                .opacity(opacity.clamp(0.28, 0.62))
        },
    )
    .into_any_element()
}

/// Slow breathing diagonal sheen for the fluid ambience (GPU linear gradient only).
fn fluid_sheen_layer(
    id: &'static str,
    seconds: u64,
    base_angle: f32,
    start: Rgba,
    end: Rgba,
    end_stop: f32,
    inverted: bool,
    is_playing: bool,
) -> AnyElement {
    if !is_playing {
        return div()
            .absolute()
            .inset_0()
            .bg(linear_gradient(
                base_angle,
                linear_color_stop(start, 0.),
                linear_color_stop(end, end_stop),
            ))
            .into_any_element();
    }
    div()
        .absolute()
        .inset_0()
        .bg(linear_gradient(
            base_angle,
            linear_color_stop(start, 0.),
            linear_color_stop(end, end_stop),
        ))
        .with_animation(
            id,
            Animation::new(Duration::from_secs(seconds))
                .repeat()
                .with_max_fps(18.),
            move |el, progress| {
                let mut wave = (progress * std::f32::consts::TAU).sin();
                if inverted {
                    wave = -wave;
                }
                el.opacity(0.775 + wave * 0.225).bg(linear_gradient(
                    base_angle + wave * 25.,
                    linear_color_stop(start, 0.),
                    linear_color_stop(end, end_stop),
                ))
            },
        )
        .into_any_element()
}

fn glass_card() -> Div {
    v_flex()
        .w_full()
        .p(px(18.))
        .rounded(px(20.))
        .bg(rgba(0xFFFFFF0D))
        .border_1()
        .border_color(rgba(0xFFFFFF1C))
        .gap(px(12.))
}

fn section_header(icon: IconName, title: &'static str) -> Div {
    h_flex()
        .items_center()
        .gap(px(8.))
        .child(Icon::new(icon).size(px(14.)).text_color(rgba(0xFFFFFF99)))
        .child(
            div()
                .text_size(px(12.5))
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(rgba(0xFFFFFFD9))
                .child(title),
        )
}

fn mode_pill_button(
    id: &'static str,
    icon: IconName,
    label: &'static str,
    tab: FullPlayerTab,
    active_tab: FullPlayerTab,
    cx: &mut Context<LxPureApp>,
) -> impl IntoElement {
    let active = tab == active_tab;
    let icon_color = if active {
        rgb(0xFFFFFF)
    } else {
        rgba(0xFFFFFF9E)
    };
    div()
        .id(id)
        .cursor_pointer()
        .px(px(16.))
        .py(px(6.))
        .rounded(px(99.))
        .text_size(px(12.5))
        .font_weight(if active {
            FontWeight::SEMIBOLD
        } else {
            FontWeight::MEDIUM
        })
        .text_color(if active {
            rgb(0xFFFFFF)
        } else {
            rgba(0xFFFFFF9E)
        })
        .when(active, |el| el.bg(rgba(0xFFFFFF2A)))
        .when(!active, |el| {
            el.hover(|s| s.bg(rgba(0xFFFFFF16)).text_color(rgb(0xFFFFFF)))
        })
        .active(|s| s.opacity(0.82))
        .on_click(cx.listener(move |this, _, _, cx| {
            this.set_full_player_tab(tab, cx);
        }))
        .child(
            h_flex()
                .items_center()
                .gap(px(5.))
                .child(Icon::new(icon).size(px(13.5)).text_color(icon_color))
                .child(label),
        )
}

fn utility_icon_button(
    id: &'static str,
    icon: IconName,
    label: &'static str,
    color: Rgba,
    highlighted: bool,
    on_click: impl Fn(&mut LxPureApp, &ClickEvent, &mut Window, &mut Context<LxPureApp>) + 'static,
    cx: &mut Context<LxPureApp>,
) -> impl IntoElement {
    h_flex()
        .id(id)
        .cursor_pointer()
        .px(px(10.))
        .py(px(6.))
        .rounded(px(99.))
        .bg(if highlighted {
            rgba(0xFFFFFF20)
        } else {
            rgba(0xFFFFFF0A)
        })
        .border_1()
        .border_color(if highlighted {
            rgba(0xFFFFFF36)
        } else {
            rgba(0xFFFFFF14)
        })
        .hover(|s| s.bg(rgba(0xFFFFFF22)).border_color(rgba(0xFFFFFF34)))
        .active(|s| s.opacity(0.82))
        .tooltip(move |window, cx| Tooltip::new(label).build(window, cx))
        .items_center()
        .gap(px(5.))
        .on_click(cx.listener(on_click))
        .child(Icon::new(icon).size(px(14.)).text_color(color))
        .child(
            div()
                .text_size(px(11.5))
                .font_weight(if highlighted {
                    FontWeight::SEMIBOLD
                } else {
                    FontWeight::MEDIUM
                })
                .text_color(color)
                .child(label),
        )
}

fn lyric_mini_btn(
    id: &'static str,
    label: String,
    active: bool,
    on_click: impl Fn(&mut LxPureApp, &ClickEvent, &mut Window, &mut Context<LxPureApp>) + 'static,
    cx: &mut Context<LxPureApp>,
) -> impl IntoElement {
    div()
        .id(id)
        .flex_shrink_0()
        .cursor_pointer()
        .px(px(9.))
        .py(px(4.))
        .rounded(px(99.))
        .bg(if active {
            rgba(0xFFFFFF24)
        } else {
            rgba(0xFFFFFF0D)
        })
        .border_1()
        .border_color(if active {
            rgba(0xFFFFFF38)
        } else {
            rgba(0xFFFFFF16)
        })
        .hover(|s| s.bg(rgba(0xFFFFFF22)).text_color(rgb(0xFFFFFF)))
        .active(|s| s.opacity(0.82))
        .tooltip({
            let tooltip_label = label.clone();
            move |window, cx| {
                Tooltip::new(SharedString::from(tooltip_label.clone())).build(window, cx)
            }
        })
        .text_size(px(11.))
        .font_weight(if active {
            FontWeight::SEMIBOLD
        } else {
            FontWeight::MEDIUM
        })
        .text_color(if active {
            rgb(0xFFFFFF)
        } else {
            rgba(0xFFFFFFA8)
        })
        .on_click(cx.listener(on_click))
        .child(label)
}

/// Word-by-word karaoke sweep matching original `FullPlayerScreen.kt` (0.30 -> 1.0 alpha).
fn lyric_word_color(eff_pos_ms: u64, word: &LyricWord) -> Rgba {
    if eff_pos_ms < word.start_ms {
        return rgba(0xFFFFFF4C);
    }
    if word.duration_ms == 0 {
        return rgb(0xFFFFFF);
    }
    let progress =
        ((eff_pos_ms - word.start_ms) as f32 / word.duration_ms as f32).clamp(0.0, 1.0);
    let alpha = 0x4C + ((0xFFu32 - 0x4C) as f32 * progress) as u32;
    rgba(0xFFFF_FF00 | alpha)
}

/// Frameless top bar where ONLY empty spacer divs carry `WindowControlArea::Drag`,
/// guaranteeing 100% instant click response on every single button on Windows.
fn render_top_bar(
    app: &LxPureApp,
    window: &Window,
    compact: bool,
    cx: &mut Context<LxPureApp>,
) -> impl IntoElement {
    let snap = app.snapshot();
    let track = snap.current_track.as_ref();
    let active_tab = app.full_player_tab;
    let sleep_badge = app.sleep_timer_badge_text();
    let sleep_active = sleep_badge.is_some();
    let pref_q = app.library.preferred_quality;

    let source_pill_text = match track {
        Some(t) => {
            let provider = app
                .active_provider_name
                .as_deref()
                .filter(|s| !s.trim().is_empty())
                .unwrap_or_else(|| t.source.display_name());
            if t.source == MusicSource::Local {
                let badge = t
                    .format_badge
                    .as_deref()
                    .filter(|b| !b.trim().is_empty())
                    .unwrap_or("本地");
                format!("{provider} · {badge}")
            } else {
                let q = t
                    .format_badge
                    .as_deref()
                    .filter(|b| !b.trim().is_empty())
                    .unwrap_or_else(|| pref_q.downloaded_label());
                format!("{provider} · {q}")
            }
        }
        None => "音质与音源".to_string(),
    };
    let karaoke_track = track.cloned();

    h_flex()
        .w_full()
        .h(px(54.))
        .flex_shrink_0()
        .when(idle_chrome_dimmed(app), |el| {
            el.opacity(0.14).hover(|s| s.opacity(1.0))
        })
        .items_center()
        .pl(px(18.))
        .pr(px(0.))
        // Left: Collapse button (OUTSIDE Drag!)
        .child(
            div()
                .id("full-player-collapse")
                .flex_shrink_0()
                .cursor_pointer()
                .px(px(11.))
                .py(px(6.))
                .rounded(px(99.))
                .bg(rgba(0xFFFFFF12))
                .border_1()
                .border_color(rgba(0xFFFFFF20))
                .hover(|s| s.bg(rgba(0xFFFFFF26)).border_color(rgba(0xFFFFFF38)))
                .active(|s| s.opacity(0.82))
                .tooltip(|window, cx| Tooltip::new("收起全屏播放").build(window, cx))
                .flex()
                .items_center()
                .gap(px(5.))
                .text_size(px(12.))
                .font_weight(FontWeight::MEDIUM)
                .text_color(rgba(0xFFFFFFE6))
                .on_click(cx.listener(|this, _, _, cx| {
                    this.set_full_player(false, cx);
                }))
                .child(
                    Icon::new(IconName::ChevronDown)
                        .size(px(15.))
                        .text_color(rgb(0xFFFFFF)),
                )
                .when(!compact, |el| el.child("收起")),
        )
        // Left drag spacer
        .child(
            div()
                .flex_1()
                .h_full()
                .window_control_area(WindowControlArea::Drag),
        )
        // Center: Original LX Pure Desktop 3-mode switcher (`双栏` | `封面` | `专辑/作者`)
        .child(
            h_flex()
                .flex_shrink_0()
                .items_center()
                .gap(px(2.))
                .p(px(3.))
                .rounded(px(99.))
                .bg(rgba(0xFFFFFF12))
                .border_1()
                .border_color(rgba(0xFFFFFF1E))
                .child(mode_pill_button(
                    "full-tab-split",
                    IconName::ScrollText,
                    "双栏",
                    FullPlayerTab::Split,
                    active_tab,
                    cx,
                ))
                .child(mode_pill_button(
                    "full-tab-vinyl",
                    IconName::Disc3,
                    "黑胶",
                    FullPlayerTab::Vinyl,
                    active_tab,
                    cx,
                ))
                .child(mode_pill_button(
                    "full-tab-cover",
                    IconName::Image,
                    "封面",
                    FullPlayerTab::Cover,
                    active_tab,
                    cx,
                ))
                .child(mode_pill_button(
                    "full-tab-info",
                    IconName::User,
                    "专辑/作者",
                    FullPlayerTab::AlbumArtist,
                    active_tab,
                    cx,
                )),
        )
        // Right drag spacer
        .child(
            div()
                .flex_1()
                .h_full()
                .window_control_area(WindowControlArea::Drag),
        )
        // Right controls: Source/Quality pill + Karaoke pill + Sleep Timer + Win32 controls (OUTSIDE Drag!)
        .child(
            h_flex()
                .flex_shrink_0()
                .h_full()
                .items_center()
                .gap(px(8.))
                .child(
                    div()
                        .id("full-top-quality-pill")
                        .cursor_pointer()
                        .px(px(11.))
                        .py(px(5.5))
                        .rounded(px(99.))
                        .bg(rgba(0xFFFFFF16))
                        .border_1()
                        .border_color(rgba(0xFFFFFF24))
                        .hover(|s| s.bg(rgba(0xFFFFFF28)).border_color(rgba(0xFFFFFF3C)))
                        .active(|s| s.opacity(0.82))
                        .tooltip(|window, cx| {
                            Tooltip::new("切换音质与音源").build(window, cx)
                        })
                        .flex()
                        .items_center()
                        .gap(px(5.))
                        .text_size(px(11.5))
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(rgba(0xFFFFFFEB))
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.quality_sheet_open = !this.quality_sheet_open;
                            this.sleep_timer_open = false;
                            cx.notify();
                        }))
                        .child(source_pill_text)
                        .child(
                            Icon::new(IconName::ChevronDown)
                                .size(px(11.5))
                                .text_color(rgba(0xFFFFFFAA)),
                        ),
                )
                .child(
                    div()
                        .id("full-top-karaoke")
                        .cursor_pointer()
                        .px(px(11.))
                        .py(px(5.5))
                        .rounded(px(99.))
                        .bg(rgba(0xFFFFFF18))
                        .border_1()
                        .border_color(rgba(0xFFFFFF26))
                        .hover(|s| s.bg(rgba(0xFFFFFF2A)).border_color(rgba(0xFFFFFF40)))
                        .active(|s| s.opacity(0.82))
                        .tooltip(|window, cx| Tooltip::new("进入 K 歌模式").build(window, cx))
                        .flex()
                        .items_center()
                        .gap(px(4.))
                        .text_size(px(11.5))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(rgb(0xFFFFFF))
                        .on_click(cx.listener(move |this, _, _, cx| match karaoke_track.clone() {
                            Some(t) => this.open_karaoke_for_track(t, cx),
                            None => this.show_toast("请先播放一首歌曲", cx),
                        }))
                        .child(Icon::new(IconName::MicVocal).size(px(13.)).text_color(rgb(0xFFFFFF)))
                        .child("K歌"),
                )
                .child(
                    div()
                        .id("full-top-visualizer-toggle")
                        .cursor_pointer()
                        .px(px(9.))
                        .py(px(6.))
                        .rounded(px(99.))
                        .bg(if app.full_visualizer_enabled {
                            rgba(0x38BDF82E)
                        } else {
                            rgba(0xFFFFFF14)
                        })
                        .border_1()
                        .border_color(if app.full_visualizer_enabled {
                            rgba(0x38BDF866)
                        } else {
                            rgba(0xFFFFFF20)
                        })
                        .hover(|s| s.bg(rgba(0xFFFFFF26)))
                        .active(|s| s.opacity(0.82))
                        .tooltip(|window, cx| {
                            Tooltip::new("开关底部律动频谱").build(window, cx)
                        })
                        .flex()
                        .items_center()
                        .justify_center()
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.full_visualizer_enabled = !this.full_visualizer_enabled;
                            cx.notify();
                        }))
                        .child(
                            Icon::new(IconName::AudioWaveform)
                                .size(px(14.))
                                .text_color(if app.full_visualizer_enabled {
                                    rgb(0x7DD3FC)
                                } else {
                                    rgba(0xFFFFFF99)
                                }),
                        ),
                )
                .child(
                    div()
                        .id("full-top-sleep")
                        .cursor_pointer()
                        .px(px(9.))
                        .py(px(6.))
                        .rounded(px(99.))
                        .bg(if sleep_active {
                            rgba(0x38BDF82E)
                        } else {
                            rgba(0xFFFFFF14)
                        })
                        .border_1()
                        .border_color(if sleep_active {
                            rgba(0x38BDF866)
                        } else {
                            rgba(0xFFFFFF20)
                        })
                        .hover(|s| s.bg(rgba(0xFFFFFF26)))
                        .active(|s| s.opacity(0.82))
                        .tooltip(|window, cx| Tooltip::new("睡眠定时").build(window, cx))
                        .flex()
                        .items_center()
                        .gap(px(4.))
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.sleep_timer_open = !this.sleep_timer_open;
                            this.quality_sheet_open = false;
                            cx.notify();
                        }))
                        .child(
                            Icon::new(IconName::Moon)
                                .size(px(14.))
                                .text_color(if sleep_active {
                                    rgb(0x7DD3FC)
                                } else {
                                    rgba(0xFFFFFFCC)
                                }),
                        )
                        .when_some(sleep_badge, |el, badge| {
                            el.child(
                                div()
                                    .text_size(px(11.))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(rgb(0xBAE6FD))
                                    .child(badge),
                            )
                        }),
                )
                .child(render_overlay_window_controls(window)),
        )
}

/// Shared progress bar + timestamps (with sleep countdown in center if active).
fn render_progress_section(app: &LxPureApp) -> impl IntoElement {
    let snap = app.snapshot();
    let sleep_badge = app.sleep_timer_badge_text();
    v_flex()
        .w_full()
        .gap(px(5.))
        .child(Slider::new(app.seek_slider()))
        .child(
            h_flex()
                .w_full()
                .items_center()
                .justify_between()
                .text_size(px(11.5))
                .text_color(rgba(0xFFFFFFA6))
                .child(Track::format_duration(snap.position_ms))
                .when_some(sleep_badge, |el, badge| {
                    el.child(
                        div()
                            .text_size(px(11.))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(rgb(0x7DD3FC))
                            .child(format!("定时 {badge}")),
                    )
                })
                .child(Track::format_duration(snap.duration_ms)),
        )
}

/// Symmetrical 5-button Core Transport Row matching original `FullPlayerScreen.kt`.
fn render_core_transport(app: &LxPureApp, cx: &mut Context<LxPureApp>) -> impl IntoElement {
    let snap = app.snapshot();
    let is_playing = snap.is_playing;
    let queue_open = app.queue_drawer_open;

    h_flex()
        .w_full()
        .items_center()
        .justify_between()
        .px(px(6.))
        .child(
            div()
                .id("full-mode")
                .cursor_pointer()
                .size(px(40.))
                .rounded(px(99.))
                .hover(|s| s.bg(rgba(0xFFFFFF18)))
                .flex()
                .items_center()
                .justify_center()
                .on_click(cx.listener(|this, _, _, cx| {
                    this.cycle_play_mode(cx);
                }))
                .child(
                    Icon::new(play_mode_icon(app.play_mode()))
                        .size(px(18.5))
                        .text_color(rgba(0xFFFFFFCC)),
                ),
        )
        .child(
            div()
                .id("full-prev")
                .cursor_pointer()
                .size(px(46.))
                .rounded(px(99.))
                .hover(|s| s.bg(rgba(0xFFFFFF1A)))
                .flex()
                .items_center()
                .justify_center()
                .on_click(cx.listener(|this, _, window, cx| {
                    this.play_prev(window, cx);
                }))
                .child(
                    Icon::new(IconName::SkipBack)
                        .size(px(23.))
                        .text_color(rgb(0xFFFFFF)),
                ),
        )
        .child(
            div()
                .id("full-play-pause")
                .cursor_pointer()
                .size(px(60.))
                .rounded(px(99.))
                .bg(rgb(0xFFFFFF))
                .shadow_lg()
                .hover(|s| s.bg(rgba(0xFFFFFFE6)))
                .flex()
                .items_center()
                .justify_center()
                .on_click(cx.listener(|this, _, _, cx| {
                    this.toggle_play_pause(cx);
                }))
                .child(
                    Icon::new(if is_playing {
                        IconName::Pause
                    } else {
                        IconName::Play
                    })
                    .size(px(26.))
                    .text_color(rgb(0x0A0B0F)),
                ),
        )
        .child(
            div()
                .id("full-next")
                .cursor_pointer()
                .size(px(46.))
                .rounded(px(99.))
                .hover(|s| s.bg(rgba(0xFFFFFF1A)))
                .flex()
                .items_center()
                .justify_center()
                .on_click(cx.listener(|this, _, window, cx| {
                    this.play_next(window, cx);
                }))
                .child(
                    Icon::new(IconName::SkipForward)
                        .size(px(23.))
                        .text_color(rgb(0xFFFFFF)),
                ),
        )
        .child(
            div()
                .id("full-queue-btn")
                .cursor_pointer()
                .size(px(40.))
                .rounded(px(99.))
                .when(queue_open, |el| el.bg(rgba(0xFFFFFF24)))
                .hover(|s| s.bg(rgba(0xFFFFFF18)))
                .flex()
                .items_center()
                .justify_center()
                .on_click(cx.listener(|this, _, _, cx| {
                    this.toggle_queue_drawer(cx);
                }))
                .child(
                    Icon::new(IconName::ListMusic)
                        .size(px(19.))
                        .text_color(if queue_open {
                            rgb(0x7DD3FC)
                        } else {
                            rgba(0xFFFFFFCC)
                        }),
                ),
        )
}

/// Clear, self-explanatory utility pills + slim volume row matching original desktop.
fn render_utility_and_volume(app: &LxPureApp, cx: &mut Context<LxPureApp>) -> impl IntoElement {
    let snap = app.snapshot();
    let track = snap.current_track.as_ref();
    let downloaded = track.and_then(|t| app.downloaded_quality(&t.id));
    let desktop_lyrics_on = app.library.desktop_lyrics_enabled;
    let show_trans = app.show_translation_lyrics();
    let has_trans = app.current_lyrics().has_translation;
    let volume = app.volume();
    let playlist_track = track.cloned();
    let download_track = track.cloned();

    v_flex()
        .w_full()
        .gap(px(10.))
        .child(
            h_flex()
                .w_full()
                .items_center()
                .justify_between()
                .gap(px(6.))
                .child(utility_icon_button(
                    "full-act-desktop-lyrics",
                    IconName::AudioLines,
                    if desktop_lyrics_on { "桌词 开" } else { "桌词" },
                    if desktop_lyrics_on {
                        rgb(0x7DD3FC)
                    } else {
                        rgba(0xFFFFFFCC)
                    },
                    desktop_lyrics_on,
                    |this, _, _, cx| this.toggle_desktop_lyrics(cx),
                    cx,
                ))
                .when(has_trans, |el| {
                    el.child(utility_icon_button(
                        "full-act-trans",
                        IconName::Languages,
                        "译",
                        if show_trans {
                            rgb(0xFFFFFF)
                        } else {
                            rgba(0xFFFFFF99)
                        },
                        show_trans,
                        |this, _, _, cx| this.toggle_translation_lyrics(cx),
                        cx,
                    ))
                })
                .child(utility_icon_button(
                    "full-act-playlist",
                    IconName::ListPlus,
                    "歌单",
                    rgba(0xFFFFFFCC),
                    false,
                    move |this, _, _, cx| match playlist_track.clone() {
                        Some(t) => this.open_playlist_picker(vec![t], cx),
                        None => this.show_toast("请先播放一首歌曲", cx),
                    },
                    cx,
                ))
                .child(utility_icon_button(
                    "full-act-download",
                    if downloaded.is_some() {
                        IconName::CircleCheck
                    } else {
                        IconName::Download
                    },
                    if downloaded.is_some() {
                        "已下载"
                    } else {
                        "下载"
                    },
                    if downloaded.is_some() {
                        rgb(0x6EE7B7)
                    } else {
                        rgba(0xFFFFFFCC)
                    },
                    downloaded.is_some(),
                    move |this, _, _, cx| {
                        if let Some(q) = downloaded {
                            this.show_toast(
                                format!("该曲目已离线下载（{}）", q.downloaded_label()),
                                cx,
                            );
                        } else if let Some(t) = download_track.clone() {
                            let pref = this.library.preferred_quality;
                            this.enqueue_batch_downloads(vec![t], pref, cx);
                        } else {
                            this.show_toast("请先播放一首歌曲", cx);
                        }
                    },
                    cx,
                )),
        )
        .child(
            h_flex()
                .w_full()
                .items_center()
                .gap(px(8.))
                .child(
                    div()
                        .id("full-mute")
                        .cursor_pointer()
                        .size(px(28.))
                        .rounded(px(99.))
                        .hover(|s| s.bg(rgba(0xFFFFFF18)))
                        .flex()
                        .items_center()
                        .justify_center()
                        .on_click(cx.listener(|this, _, window, cx| {
                            this.toggle_mute(window, cx);
                        }))
                        .child(
                            Icon::new(if volume <= 0.001 {
                                IconName::VolumeX
                            } else {
                                IconName::Volume2
                            })
                            .size(px(15.5))
                            .text_color(rgba(0xFFFFFFB8)),
                        ),
                )
                .child(div().flex_1().min_w_0().child(Slider::new(app.volume_slider())))
                .child(
                    div()
                        .w(px(36.))
                        .text_right()
                        .text_size(px(11.))
                        .text_color(rgba(0xFFFFFF88))
                        .child(format!("{}%", (volume * 100.0).round() as i32)),
                ),
        )
}

/// Left column of Split mode (`max_w = 430px`): large glowing artwork + metadata + full transport.
fn render_split_left(
    app: &LxPureApp,
    cover: Option<&str>,
    compact: bool,
    vp_h: f32,
    cx: &mut Context<LxPureApp>,
) -> impl IntoElement {
    let snap = app.snapshot();
    let track = snap.current_track.as_ref();
    let is_playing = snap.is_playing;
    let ambient = app.ambient_colors();
    let is_fav = track.is_some_and(|t| app.is_favorite(&t.id));
    let title_text = track
        .map(|t| t.title.clone())
        .unwrap_or_else(|| "轻雪音乐 · 暂未播放".to_string());

    let col_w = if compact { 320. } else { 420. };
    let desired_cover: f32 = if compact { 250. } else { 352. };
    let cover_sz = desired_cover.min((vp_h - 380.).clamp(180., desired_cover));
    let inner_cover_sz = if is_playing {
        cover_sz
    } else {
        (cover_sz * 0.93).round()
    };

    v_flex()
        .w(px(col_w))
        .flex_shrink_0()
        .h_full()
        .min_h_0()
        .justify_center()
        .gap(px(if compact { 12. } else { 16. }))
        // Glowing rounded album cover (click toggles Cover Focus mode, matching original desktop!)
        .child(
            h_flex().w_full().justify_center().child(
                div()
                    .size(px(cover_sz))
                    .flex()
                    .items_center()
                    .justify_center()
                    .child(
                        div()
                            .id("full-split-cover")
                            .cursor_pointer()
                            .rounded(px(22.))
                            .border_1()
                            .border_color(rgba(0xFFFFFF22))
                            .shadow(cover_ambient_shadow(ambient.accent_rgb, is_playing))
                            .active(|s| s.opacity(0.9))
                            .tooltip(|window, cx| {
                                Tooltip::new("点击切换封面专注模式").build(window, cx)
                            })
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.set_full_player_tab(FullPlayerTab::Cover, cx);
                            }))
                            .child(render_cover_art(cover, inner_cover_sz, 22.)),
                    ),
            ),
        )
        // Title + Artist/Album + Favorite Heart on the right (exact original layout!)
        .child(
            h_flex()
                .w_full()
                .min_w_0()
                .items_center()
                .justify_between()
                .gap(px(10.))
                .child(
                    v_flex()
                        .flex_1()
                        .min_w_0()
                        .gap(px(4.))
                        .child(
                            div()
                                .w_full()
                                .overflow_hidden()
                                .whitespace_nowrap()
                                .truncate()
                                .text_size(px(22.))
                                .font_weight(FontWeight::BOLD)
                                .text_color(rgb(0xFFFFFF))
                                .child(title_text),
                        )
                        .child(
                            h_flex()
                                .w_full()
                                .min_w_0()
                                .items_center()
                                .gap(px(5.))
                                .when_some(track, |el, t| {
                                    let artist_click = t.artist.clone();
                                    el.child(
                                        h_flex()
                                            .id("full-artist-btn")
                                            .cursor_pointer()
                                            .min_w_0()
                                            .overflow_hidden()
                                            .ml(px(-5.))
                                            .px(px(5.))
                                            .py(px(2.))
                                            .rounded(px(7.))
                                            .hover(|s| s.bg(rgba(0xFFFFFF18)))
                                            .items_center()
                                            .gap(px(2.))
                                            .on_click(cx.listener(move |this, _, window, cx| {
                                                this.click_artist_label(&artist_click, window, cx);
                                            }))
                                            .child(
                                                div()
                                                    .min_w_0()
                                                    .overflow_hidden()
                                                    .whitespace_nowrap()
                                                    .truncate()
                                                    .text_size(px(14.))
                                                    .font_weight(FontWeight::MEDIUM)
                                                    .text_color(rgba(0xFFFFFFD9))
                                                    .child(if t.artist.trim().is_empty() {
                                                        "未知歌手".to_string()
                                                    } else {
                                                        t.artist.clone()
                                                    }),
                                            )
                                            .child(
                                                Icon::new(IconName::ChevronRight)
                                                    .size(px(13.))
                                                    .text_color(rgba(0xFFFFFF88)),
                                            ),
                                    )
                                    .when(!t.album.trim().is_empty(), |el| {
                                        el.child(
                                            div()
                                                .min_w_0()
                                                .overflow_hidden()
                                                .whitespace_nowrap()
                                                .truncate()
                                                .text_size(px(13.5))
                                                .text_color(rgba(0xFFFFFF78))
                                                .child(format!("· {}", t.album)),
                                        )
                                    })
                                })
                                .when(track.is_none(), |el| {
                                    el.child(
                                        div()
                                            .text_size(px(13.))
                                            .text_color(rgba(0xFFFFFF78))
                                            .child("请从本地音乐或歌单选择曲目"),
                                    )
                                }),
                        ),
                )
                .child(
                    div()
                        .id("full-fav-heart")
                        .flex_shrink_0()
                        .cursor_pointer()
                        .size(px(40.))
                        .rounded(px(99.))
                        .hover(|s| s.bg(rgba(0xFFFFFF18)))
                        .flex()
                        .items_center()
                        .justify_center()
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.toggle_current_favorite(cx);
                        }))
                        .child(
                            Icon::new(IconName::Heart)
                                .size(px(22.))
                                .text_color(if is_fav {
                                    rgb(0xFB7185)
                                } else {
                                    rgba(0xFFFFFFC4)
                                }),
                        ),
                ),
        )
        .child(render_progress_section(app))
        .child(render_core_transport(app, cx))
        .child(render_utility_and_volume(app, cx))
}

/// Apple Music / original LX Pure Desktop borderless immersive lyrics stage (`max_w = 680px`).
fn render_lyrics_stage(
    app: &LxPureApp,
    primary_bg: Rgba,
    secondary_bg: Rgba,
    cx: &mut Context<LxPureApp>,
) -> AnyElement {
    let lyrics = app.current_lyrics();
    if lyrics.lines.is_empty() {
        return v_flex()
            .flex_1()
            .min_w_0()
            .max_w(px(680.))
            .h_full()
            .min_h_0()
            .items_center()
            .justify_center()
            .gap(px(12.))
            .child(
                div()
                    .size(px(72.))
                    .rounded(px(99.))
                    .bg(rgba(0xFFFFFF10))
                    .border_1()
                    .border_color(rgba(0xFFFFFF1E))
                    .flex()
                    .items_center()
                    .justify_center()
                    .child(
                        Icon::new(IconName::AudioLines)
                            .size(px(30.))
                            .text_color(rgba(0xFFFFFF66)),
                    ),
            )
            .child(
                div()
                    .text_size(px(18.))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(rgba(0xFFFFFFCC))
                    .child("纯音乐 / 暂无歌词"),
            )
            .child(
                div()
                    .text_size(px(12.5))
                    .text_color(rgba(0xFFFFFF70))
                    .child("支持在线自动匹配，或放置同目录同名 .lrc 文件"),
            )
            .into_any_element();
    }

    let eff_pos = app.effective_lyric_position_ms();
    let active_idx = lyrics.active_index_at(eff_pos);
    let is_playing = app.snapshot().is_playing;
    let font_scale = app.lyric_font_scale();
    let align_center = app.lyric_align_center();
    let show_translation = app.show_translation_lyrics();
    let has_translation = lyrics.has_translation;
    let manual_paused = app.is_lyric_manual_paused();
    let offset_ms = app.current_lyric_offset_ms();

    let prelude = active_idx.is_none() && !lyrics.lines.is_empty();
    let long_interlude = active_idx.is_some_and(|i| {
        let Some(cur) = lyrics.lines.get(i) else {
            return false;
        };
        let Some(next) = lyrics.lines.get(i + 1) else {
            return false;
        };
        let into = eff_pos.saturating_sub(cur.time_ms);
        let until_next = next.time_ms.saturating_sub(eff_pos);
        let gap = next.time_ms.saturating_sub(cur.time_ms);
        into > 3500 && until_next >= 2000 && gap >= 8000
    });
    let show_interlude_dots = is_playing && (prelude || long_interlude);

    // Generous, expressive Apple Music / original LX Pure Desktop typography!
    let active_size = match font_scale {
        0 => 26.,
        1 => 30.,
        _ => 35.,
    };
    let inactive_size = match font_scale {
        0 => 20.,
        1 => 22.,
        _ => 25.,
    };
    let row_h = match (show_translation && has_translation, font_scale) {
        (true, 2) => 136.,
        (true, 1) => 116.,
        (true, _) => 102.,
        (false, 2) => 110.,
        (false, 1) => 94.,
        (false, _) => 82.,
    };

    let lines_arc: Arc<Vec<LyricLine>> = Arc::new(lyrics.lines.clone());
    let line_count = lines_arc.len();
    let lines_for_list = Arc::clone(&lines_arc);

    let lyrics_list = uniform_list(
        "full-lyrics-uniform",
        line_count,
        cx.processor(move |_this, range: std::ops::Range<usize>, _window, cx| {
            let end = range.end.min(lines_for_list.len());
            let start = range.start.min(end);
            let mut out = Vec::with_capacity(end - start);
            for idx in start..end {
                let line = &lines_for_list[idx];
                let is_active = active_idx == Some(idx);
                let dist = active_idx.map_or(idx, |a| a.abs_diff(idx));
                let row_text_color = if is_active {
                    rgb(0xFFFFFF)
                } else if manual_paused {
                    rgba(0xFFFFFFB8)
                } else if dist == 1 {
                    rgba(0xFFFFFF78)
                } else if dist == 2 {
                    rgba(0xFFFFFF46)
                } else {
                    rgba(0xFFFFFF26)
                };
                let group_name = SharedString::from(format!("lyric-row-{idx}"));
                let row_id = SharedString::from(format!("full-lyric-line-{idx}"));
                let time_ms = line.time_ms;

                let main_line: AnyElement = if is_active && !line.words.is_empty() {
                    let mut words_row = h_flex()
                        .w_full()
                        .flex_wrap()
                        .items_baseline()
                        .when(align_center, |el| el.justify_center());
                    for word in &line.words {
                        let color = lyric_word_color(eff_pos, word);
                        words_row = words_row.child(
                            div()
                                .text_size(px(active_size))
                                .line_height(relative(1.26))
                                .font_weight(FontWeight::BOLD)
                                .text_color(color)
                                .child(word.text.clone()),
                        );
                    }
                    words_row.into_any_element()
                } else {
                    div()
                        .w_full()
                        .when(align_center, |el| el.text_center())
                        .text_size(px(if is_active { active_size } else { inactive_size }))
                        .line_height(relative(1.26))
                        .font_weight(if is_active {
                            FontWeight::BOLD
                        } else if dist == 1 {
                            FontWeight::MEDIUM
                        } else {
                            FontWeight::NORMAL
                        })
                        .text_color(row_text_color)
                        .when(!is_active, |el| {
                            el.group_hover(group_name.clone(), |s| {
                                s.text_color(rgba(0xFFFFFFD9))
                            })
                        })
                        .child(line.text.clone())
                        .into_any_element()
                };

                let translation_el: Option<AnyElement> = if show_translation {
                    line.translation.as_ref().map(|tr| {
                        div()
                            .w_full()
                            .when(align_center, |el| el.text_center())
                            .text_size(px(if is_active { 16. } else { 14. }))
                            .line_height(relative(1.32))
                            .font_weight(if is_active {
                                FontWeight::MEDIUM
                            } else {
                                FontWeight::NORMAL
                            })
                            .text_color(if is_active {
                                rgba(0xFFFFFFCC)
                            } else {
                                rgba(0xFFFFFF58)
                            })
                            .when(!is_active, |el| {
                                el.group_hover(group_name.clone(), |s| {
                                    s.text_color(rgba(0xFFFFFFA6))
                                })
                            })
                            .child(tr.clone())
                            .into_any_element()
                    })
                } else {
                    None
                };

                // Clean borderless Apple-Music-style row (NO stretched grey box!)
                out.push(
                    h_flex()
                        .id(row_id)
                        .group(group_name.clone())
                        .w_full()
                        .h(px(row_h))
                        .flex_shrink_0()
                        .items_center()
                        .gap(px(10.))
                        .px(px(14.))
                        .rounded(px(14.))
                        .overflow_hidden()
                        .cursor_pointer()
                        .hover(|s| s.bg(rgba(0xFFFFFF10)))
                        .on_click(cx.listener(move |this, _, window, cx| {
                            this.seek_to_ms(time_ms, window, cx);
                            this.return_to_active_lyric(cx);
                        }))
                        .child(
                            v_flex()
                                .flex_1()
                                .min_w_0()
                                .gap(px(4.))
                                .child(main_line)
                                .when_some(translation_el, |el, t| el.child(t)),
                        )
                        .child(
                            div()
                                .w(px(38.))
                                .flex_shrink_0()
                                .text_right()
                                .text_size(px(10.5))
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(rgba(0xFFFFFF99))
                                .opacity(0.)
                                .group_hover(group_name.clone(), |s| s.opacity(1.))
                                .child(Track::format_duration(line.time_ms)),
                        ),
                );
            }
            out
        }),
    )
    .track_scroll(&app.lyric_scroll)
    .size_full();

    let font_label = match font_scale {
        0 => "小",
        1 => "中",
        _ => "大",
    };
    let offset_label = format!("{:+.1}s", offset_ms as f64 / 1000.0);

    // Subtle top/bottom fade masks so scrolling lines dissolve organically instead of hard-clipping
    let top_fade_solid = Rgba { a: 0.72, ..primary_bg };
    let top_fade_clear = Rgba { a: 0.0, ..primary_bg };
    let bottom_fade_solid = Rgba { a: 0.78, ..secondary_bg };
    let bottom_fade_clear = Rgba { a: 0.0, ..secondary_bg };

    v_flex()
        .flex_1()
        .min_w_0()
        .max_w(px(680.))
        .h_full()
        .min_h_0()
        .gap(px(10.))
        .child(
            div()
                .relative()
                .w_full()
                .flex_1()
                .min_h_0()
                .overflow_hidden()
                // Only user scroll wheel triggers manual browse pause (GPUI 0.3 on_scroll = wheel event)
                .on_scroll(cx.listener(|this, _, _, cx| {
                    this.on_lyric_manual_scroll(cx);
                }))
                .child(lyrics_list)
                // Soft top edge fade
                .child(
                    div()
                        .absolute()
                        .top_0()
                        .left_0()
                        .right_0()
                        .h(px(42.))
                        .bg(linear_gradient(
                            180.,
                            linear_color_stop(top_fade_solid, 0.),
                            linear_color_stop(top_fade_clear, 1.),
                        )),
                )
                // Soft bottom edge fade
                .child(
                    div()
                        .absolute()
                        .bottom_0()
                        .left_0()
                        .right_0()
                        .h(px(46.))
                        .bg(linear_gradient(
                            180.,
                            linear_color_stop(bottom_fade_clear, 0.),
                            linear_color_stop(bottom_fade_solid, 1.),
                        )),
                )
                // Apple Music style 3-dot breathing indicator during prelude / long interlude
                .when(show_interlude_dots, |el| {
                    let mut dots = h_flex()
                        .absolute()
                        .top(px(14.))
                        .left_0()
                        .right_0()
                        .justify_center()
                        .items_center()
                        .gap(px(7.));
                    for dot in 0..3u32 {
                        let phase = dot as f32 * std::f32::consts::TAU / 3.;
                        dots = dots.child(
                            div()
                                .size(px(7.))
                                .rounded(px(99.))
                                .bg(rgb(0xFFFFFF))
                                .opacity(0.28)
                                .with_animation(
                                    SharedString::from(format!(
                                        "full-lyric-interlude-dot-{dot}"
                                    )),
                                    Animation::new(Duration::from_millis(1400))
                                        .repeat()
                                        .with_max_fps(20.),
                                    move |el, progress| {
                                        let wave = ((progress * std::f32::consts::TAU)
                                            + phase)
                                            .sin()
                                            * 0.5
                                            + 0.5;
                                        el.opacity(0.28 + wave * (0.95 - 0.28))
                                    },
                                ),
                        );
                    }
                    el.child(dots)
                })
                .when(manual_paused, |el| {
                    el.child(
                        div()
                            .id("full-lyric-return-active")
                            .absolute()
                            .right(px(12.))
                            .bottom(px(14.))
                            .cursor_pointer()
                            .px(px(12.))
                            .py(px(6.))
                            .rounded(px(99.))
                            .bg(rgba(0x0B0E18E0))
                            .border_1()
                            .border_color(rgba(0xFFFFFF38))
                            .shadow_md()
                            .hover(|s| s.bg(rgba(0x1E2538F2)).border_color(rgba(0xFFFFFF55)))
                            .flex()
                            .items_center()
                            .gap(px(5.))
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.return_to_active_lyric(cx);
                            }))
                            .child(
                                Icon::new(IconName::LocateFixed)
                                    .size(px(12.5))
                                    .text_color(rgb(0xFFFFFF)),
                            )
                            .child(
                                div()
                                    .text_size(px(11.5))
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(rgb(0xFFFFFF))
                                    .child("回到当前句"),
                            ),
                    )
                }),
        )
        // Compact, floating lyrics mini-controls (neatly aligned to 680px column)
        .child(
            h_flex()
                .w_full()
                .flex_shrink_0()
                .items_center()
                .justify_between()
                .gap(px(8.))
                .px(px(4.))
                .when(idle_chrome_dimmed(app), |el| {
                    el.opacity(0.18).hover(|s| s.opacity(1.0))
                })
                .child(
                    h_flex()
                        .items_center()
                        .gap(px(6.))
                        .child(lyric_mini_btn(
                            "full-lyric-font",
                            format!("字号 {font_label}"),
                            false,
                            |this, _, _, cx| this.cycle_lyric_font_scale(cx),
                            cx,
                        ))
                        .child(lyric_mini_btn(
                            "full-lyric-align",
                            if align_center {
                                "居中".to_string()
                            } else {
                                "左对齐".to_string()
                            },
                            align_center,
                            |this, _, _, cx| this.toggle_lyric_align(cx),
                            cx,
                        ))
                        .when(has_translation, |el| {
                            el.child(lyric_mini_btn(
                                "full-lyric-trans",
                                "译".to_string(),
                                show_translation,
                                |this, _, _, cx| this.toggle_translation_lyrics(cx),
                                cx,
                            ))
                        }),
                )
                .child(
                    h_flex()
                        .items_center()
                        .gap(px(6.))
                        .child(
                            h_flex()
                                .items_center()
                                .gap(px(2.))
                                .px(px(4.))
                                .py(px(2.))
                                .rounded(px(99.))
                                .bg(rgba(0xFFFFFF0D))
                                .border_1()
                                .border_color(rgba(0xFFFFFF18))
                                .child(
                                    div()
                                        .id("full-lyric-offset-minus")
                                        .cursor_pointer()
                                        .px(px(7.))
                                        .py(px(3.))
                                        .rounded(px(99.))
                                        .text_size(px(11.))
                                        .text_color(rgba(0xFFFFFFAA))
                                        .hover(|s| s.bg(rgba(0xFFFFFF1C)).text_color(rgb(0xFFFFFF)))
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            this.adjust_lyric_offset_ms(-500, cx);
                                        }))
                                        .child("-0.5s"),
                                )
                                .child(
                                    div()
                                        .id("full-lyric-offset-reset")
                                        .cursor_pointer()
                                        .px(px(6.))
                                        .py(px(3.))
                                        .rounded(px(99.))
                                        .text_size(px(11.))
                                        .font_weight(FontWeight::SEMIBOLD)
                                        .text_color(if offset_ms == 0 {
                                            rgba(0xFFFFFFCC)
                                        } else {
                                            rgb(0x7DD3FC)
                                        })
                                        .hover(|s| s.bg(rgba(0xFFFFFF1C)))
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            this.reset_lyric_offset(cx);
                                        }))
                                        .child(offset_label),
                                )
                                .child(
                                    div()
                                        .id("full-lyric-offset-plus")
                                        .cursor_pointer()
                                        .px(px(7.))
                                        .py(px(3.))
                                        .rounded(px(99.))
                                        .text_size(px(11.))
                                        .text_color(rgba(0xFFFFFFAA))
                                        .hover(|s| s.bg(rgba(0xFFFFFF1C)).text_color(rgb(0xFFFFFF)))
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            this.adjust_lyric_offset_ms(500, cx);
                                        }))
                                        .child("+0.5s"),
                                ),
                        )
                        .child(lyric_mini_btn(
                            "full-lyric-copy",
                            "复制歌词".to_string(),
                            false,
                            |this, _, _, cx| this.copy_current_lyrics(cx),
                            cx,
                        )),
                ),
        )
        .into_any_element()
}

/// Pure Cover Focus mode matching original LX Pure Desktop `WidePlayerMode.COVER`.
fn render_cover_focus_view(
    app: &LxPureApp,
    cover: Option<&str>,
    vp_h: f32,
    cx: &mut Context<LxPureApp>,
) -> AnyElement {
    let snap = app.snapshot();
    let track = snap.current_track.as_ref();
    let is_playing = snap.is_playing;
    let ambient = app.ambient_colors();
    let is_fav = track.is_some_and(|t| app.is_favorite(&t.id));
    let lyrics = app.current_lyrics();
    let eff_pos = app.effective_lyric_position_ms();
    let current_line = lyrics
        .active_index_at(eff_pos)
        .and_then(|i| lyrics.lines.get(i))
        .map(|l| l.text.clone())
        .unwrap_or_else(|| "点击封面切换双栏歌词".to_string());

    let art_sz = (vp_h - 390.).clamp(190., 360.);
    let inner_art_sz = if is_playing {
        art_sz
    } else {
        (art_sz * 0.93).round()
    };
    let title_text = track
        .map(|t| t.title.clone())
        .unwrap_or_else(|| "轻雪音乐 · 暂未播放".to_string());

    v_flex()
        .flex_1()
        .w_full()
        .h_full()
        .min_h_0()
        .items_center()
        .justify_center()
        .gap(px(18.))
        .px(px(28.))
        .pb(px(24.))
        .child(
            div()
                .size(px(art_sz))
                .flex()
                .items_center()
                .justify_center()
                .child(
                    div()
                        .id("full-cover-focus-art")
                        .cursor_pointer()
                        .rounded(px(24.))
                        .border_1()
                        .border_color(rgba(0xFFFFFF22))
                        .shadow(cover_ambient_shadow(ambient.accent_rgb, is_playing))
                        .active(|s| s.opacity(0.9))
                        .tooltip(|window, cx| {
                            Tooltip::new("点击返回双栏歌词").build(window, cx)
                        })
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.set_full_player_tab(FullPlayerTab::Split, cx);
                        }))
                        .child(render_cover_art(cover, inner_art_sz, 24.)),
                ),
        )
        .child(
            div()
                .id("full-cover-teaser")
                .cursor_pointer()
                .max_w(px(620.))
                .px(px(12.))
                .py(px(4.))
                .rounded(px(99.))
                .hover(|s| s.bg(rgba(0xFFFFFF12)))
                .overflow_hidden()
                .whitespace_nowrap()
                .truncate()
                .text_center()
                .text_size(px(14.5))
                .font_weight(FontWeight::MEDIUM)
                .text_color(rgba(0xFFFFFFCC))
                .on_click(cx.listener(|this, _, _, cx| {
                    this.set_full_player_tab(FullPlayerTab::Split, cx);
                }))
                .child(current_line),
        )
        .child(
            v_flex()
                .w_full()
                .max_w(px(540.))
                .items_center()
                .gap(px(12.))
                .child(
                    h_flex()
                        .w_full()
                        .items_center()
                        .justify_between()
                        .gap(px(10.))
                        .child(
                            v_flex()
                                .flex_1()
                                .min_w_0()
                                .gap(px(3.))
                                .child(
                                    div()
                                        .w_full()
                                        .overflow_hidden()
                                        .whitespace_nowrap()
                                        .truncate()
                                        .text_size(px(21.))
                                        .font_weight(FontWeight::BOLD)
                                        .text_color(rgb(0xFFFFFF))
                                        .child(title_text),
                                )
                                .when_some(track, |el, t| {
                                    let artist_click = t.artist.clone();
                                    el.child(
                                        div()
                                            .id("full-cover-artist")
                                            .cursor_pointer()
                                            .overflow_hidden()
                                            .whitespace_nowrap()
                                            .truncate()
                                            .text_size(px(13.5))
                                            .text_color(rgba(0xFFFFFFB8))
                                            .hover(|s| s.text_color(rgb(0xFFFFFF)))
                                            .on_click(cx.listener(move |this, _, window, cx| {
                                                this.click_artist_label(&artist_click, window, cx);
                                            }))
                                            .child(if t.album.trim().is_empty() {
                                                t.artist.clone()
                                            } else {
                                                format!("{} · {}", t.artist, t.album)
                                            }),
                                    )
                                }),
                        )
                        .child(
                            div()
                                .id("full-cover-fav")
                                .cursor_pointer()
                                .size(px(38.))
                                .rounded(px(99.))
                                .hover(|s| s.bg(rgba(0xFFFFFF18)))
                                .flex()
                                .items_center()
                                .justify_center()
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.toggle_current_favorite(cx);
                                }))
                                .child(
                                    Icon::new(IconName::Heart)
                                        .size(px(21.))
                                        .text_color(if is_fav {
                                            rgb(0xFB7185)
                                        } else {
                                            rgba(0xFFFFFFC4)
                                        }),
                                ),
                        ),
                )
                .child(render_progress_section(app))
                .child(render_core_transport(app, cx))
                .child(render_utility_and_volume(app, cx)),
        )
        .into_any_element()
}

fn info_row(label: &'static str, value: String, value_color: Rgba) -> impl IntoElement {
    h_flex()
        .w_full()
        .items_center()
        .justify_between()
        .gap(px(14.))
        .child(
            div()
                .flex_shrink_0()
                .text_size(px(12.5))
                .text_color(rgba(0xFFFFFF80))
                .child(label),
        )
        .child(
            div()
                .flex_1()
                .min_w_0()
                .text_right()
                .overflow_hidden()
                .whitespace_nowrap()
                .truncate()
                .text_size(px(13.))
                .font_weight(FontWeight::MEDIUM)
                .text_color(value_color)
                .child(value),
        )
}

/// Centered Album / Artist / Credits view matching original LX Pure Desktop `WidePlayerMode.ALBUM_ARTIST`.
fn render_album_artist_view(app: &LxPureApp, cx: &mut Context<LxPureApp>) -> AnyElement {
    let Some(track) = app.snapshot().current_track.as_ref() else {
        return v_flex()
            .flex_1()
            .w_full()
            .h_full()
            .items_center()
            .justify_center()
            .gap(px(10.))
            .child(
                div()
                    .text_size(px(16.))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(rgba(0xFFFFFFAA))
                    .child("暂无播放曲目"),
            )
            .into_any_element();
    };

    let lyrics = app.current_lyrics();
    let artists = split_artists(&track.artist);
    let credits = extract_lyric_credits(&lyrics.lines);
    let downloaded = app.downloaded_quality(&track.id);
    let pref_q = app.library.preferred_quality;
    let cover = app.resolved_cover_for(track);
    let album_name = if track.album.trim().is_empty() {
        "未知专辑".to_string()
    } else {
        track.album.clone()
    };
    let provider_name = app
        .active_provider_name
        .as_deref()
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| track.source.display_name());
    let quality_value = match track.format_badge.as_deref() {
        Some(badge) if !badge.trim().is_empty() => format!("{badge} · 偏好 {}", pref_q.downloaded_label()),
        _ => format!("偏好 {}", pref_q.label()),
    };
    let is_local = track.source == MusicSource::Local || track.local_path.is_some();
    let (offline_text, offline_color) = match downloaded {
        Some(q) => (format!("已离线下载 · {}", q.downloaded_label()), rgb(0x6EE7B7)),
        None if is_local => ("本地文件".to_string(), rgb(0x7DD3FC)),
        None => ("在线流媒体".to_string(), rgba(0xFFFFFFD9)),
    };

    // Album hero card
    let album_card = glass_card().child(
        h_flex()
            .w_full()
            .items_center()
            .gap(px(18.))
            .child(render_cover_art(cover.as_deref(), 96., 16.))
            .child(
                v_flex()
                    .flex_1()
                    .min_w_0()
                    .gap(px(5.))
                    .child(
                        div()
                            .text_size(px(11.5))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(rgb(0x7DD3FC))
                            .child("专辑"),
                    )
                    .child(
                        div()
                            .w_full()
                            .overflow_hidden()
                            .whitespace_nowrap()
                            .truncate()
                            .text_size(px(20.))
                            .font_weight(FontWeight::BOLD)
                            .text_color(rgb(0xFFFFFF))
                            .child(album_name.clone()),
                    )
                    .child(
                        div()
                            .w_full()
                            .overflow_hidden()
                            .whitespace_nowrap()
                            .truncate()
                            .text_size(px(13.))
                            .text_color(rgba(0xFFFFFF99))
                            .child(format!("{} · {}", track.title, provider_name)),
                    ),
            ),
    );

    // Artists card
    let mut artists_card = glass_card().child(section_header(IconName::User, "参与歌手"));
    if artists.is_empty() {
        artists_card = artists_card.child(
            div()
                .text_size(px(13.))
                .text_color(rgba(0xFFFFFF80))
                .child("未知歌手"),
        );
    } else {
        for (i, artist) in artists.iter().enumerate() {
            let name = artist.clone();
            let click_name = artist.clone();
            let initial_el: AnyElement = match name.chars().next() {
                Some(c) => c.to_uppercase().to_string().into_any_element(),
                None => Icon::new(IconName::Music2)
                    .size(px(15.))
                    .text_color(rgb(0xFFFFFF))
                    .into_any_element(),
            };
            artists_card = artists_card.child(
                h_flex()
                    .id(SharedString::from(format!("full-info-artist-{i}")))
                    .w_full()
                    .cursor_pointer()
                    .items_center()
                    .justify_between()
                    .gap(px(10.))
                    .px(px(12.))
                    .py(px(10.))
                    .rounded(px(13.))
                    .bg(rgba(0xFFFFFF0C))
                    .border_1()
                    .border_color(rgba(0xFFFFFF18))
                    .hover(|s| s.bg(rgba(0xFFFFFF1C)).border_color(rgba(0xFFFFFF34)))
                    .on_click(cx.listener(move |this, _, window, cx| {
                        this.search_for_artist(click_name.clone(), window, cx);
                    }))
                    .child(
                        h_flex()
                            .flex_1()
                            .min_w_0()
                            .items_center()
                            .gap(px(10.))
                            .child(
                                div()
                                    .size(px(34.))
                                    .flex_shrink_0()
                                    .rounded(px(99.))
                                    .bg(rgba(0xFFFFFF1A))
                                    .flex()
                                    .items_center()
                                    .justify_center()
                                    .text_size(px(13.5))
                                    .font_weight(FontWeight::BOLD)
                                    .text_color(rgb(0xFFFFFF))
                                    .child(initial_el),
                            )
                            .child(
                                v_flex()
                                    .flex_1()
                                    .min_w_0()
                                    .gap(px(1.))
                                    .child(
                                        div()
                                            .w_full()
                                            .overflow_hidden()
                                            .whitespace_nowrap()
                                            .truncate()
                                            .text_size(px(13.5))
                                            .font_weight(FontWeight::SEMIBOLD)
                                            .text_color(rgb(0xFFFFFF))
                                            .child(name),
                                    )
                                    .child(
                                        div()
                                            .text_size(px(11.))
                                            .text_color(rgba(0xFFFFFF78))
                                            .child("点击搜索该歌手全部作品"),
                                    ),
                            ),
                    )
                    .child(
                        Icon::new(IconName::Search)
                            .size(px(14.))
                            .text_color(rgba(0xFFFFFF99)),
                    ),
            );
        }
    }

    // Details + Credits card
    let mut details_card = glass_card()
        .child(section_header(IconName::Sparkles, "音频与制作信息"))
        .child(info_row("音源平台", provider_name.to_string(), rgba(0xFFFFFFEB)))
        .child(info_row("当前音质", quality_value, rgb(0x7DD3FC)))
        .child(info_row(
            "曲目时长",
            Track::format_duration(track.duration_ms),
            rgba(0xFFFFFFEB),
        ))
        .child(info_row("缓存状态", offline_text, offline_color));

    if !credits.is_empty() {
        details_card = details_card.child(div().w_full().h(px(1.)).bg(rgba(0xFFFFFF16)));
        for (role, person) in credits.iter().take(10) {
            details_card = details_card.child(
                h_flex()
                    .w_full()
                    .items_center()
                    .justify_between()
                    .gap(px(12.))
                    .child(
                        div()
                            .flex_shrink_0()
                            .text_size(px(12.))
                            .text_color(rgba(0xFFFFFF78))
                            .child(role.clone()),
                    )
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .text_right()
                            .overflow_hidden()
                            .whitespace_nowrap()
                            .truncate()
                            .text_size(px(12.5))
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(rgba(0xFFFFFFEB))
                            .child(person.clone()),
                    ),
            );
        }
    }

    v_flex()
        .flex_1()
        .w_full()
        .h_full()
        .min_h_0()
        .items_center()
        .px(px(28.))
        .pb(px(22.))
        .gap(px(14.))
        .child(
            div()
                .id("full-album-artist-scroll")
                .flex_1()
                .min_h_0()
                .w_full()
                .max_w(px(880.))
                .overflow_y_scroll()
                .pr(px(4.))
                .child(
                    v_flex()
                        .w_full()
                        .py(px(10.))
                        .gap(px(14.))
                        .child(album_card)
                        .child(
                            h_flex()
                                .w_full()
                                .items_start()
                                .gap(px(14.))
                                .child(div().flex_1().min_w_0().child(artists_card))
                                .child(div().flex_1().min_w_0().child(details_card)),
                        ),
                ),
        )
        .child(
            v_flex()
                .w_full()
                .max_w(px(600.))
                .flex_shrink_0()
                .gap(px(8.))
                .child(render_progress_section(app))
                .child(render_core_transport(app, cx))
                .child(render_utility_and_volume(app, cx)),
        )
        .into_any_element()
}

/// Quality + Source Switcher sheet matching original `FullPlayerScreen.kt:1036-1205`.
fn render_quality_overlay(app: &LxPureApp, cx: &mut Context<LxPureApp>) -> AnyElement {
    let active_q = app.library.preferred_quality;
    let is_local = app
        .snapshot()
        .current_track
        .as_ref()
        .is_some_and(|t| t.source == MusicSource::Local);
    let enabled_sources: Vec<(String, String)> = app
        .sources
        .iter()
        .filter(|s| s.enabled)
        .map(|s| (s.id.clone(), s.name.clone()))
        .collect();
    let active_provider = app.active_provider_name.as_deref();

    let mut options = v_flex().w_full().gap(px(6.));
    for &q in AudioQuality::all() {
        let active = q == active_q;
        let desc = match q {
            AudioQuality::Flac24 => "24bit / 48kHz+ · 母带级最高音质",
            AudioQuality::Flac => "无损压缩 · CD 级原声",
            AudioQuality::Q320k => "高品质 · 体积与音质均衡",
            AudioQuality::Q128k => "标准音质 · 最省流量",
        };
        options = options.child(
            h_flex()
                .id(SharedString::from(format!("full-quality-opt-{}", q.lx_type())))
                .w_full()
                .cursor_pointer()
                .items_center()
                .justify_between()
                .gap(px(10.))
                .px(px(13.))
                .py(px(9.))
                .rounded(px(13.))
                .border_1()
                .border_color(if active { rgba(0x38BDF866) } else { rgba(0xFFFFFF14) })
                .bg(if active { rgba(0x38BDF826) } else { rgba(0xFFFFFF08) })
                .when(!active, |el| {
                    el.hover(|s| s.bg(rgba(0xFFFFFF16)).border_color(rgba(0xFFFFFF2B)))
                })
                .active(|s| s.opacity(0.85))
                .on_click(cx.listener(move |this, _, window, cx| {
                    this.switch_current_track_quality(q, window, cx);
                }))
                .child(
                    v_flex()
                        .flex_1()
                        .min_w_0()
                        .gap(px(1.))
                        .child(
                            div()
                                .text_size(px(13.))
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(if active { rgb(0x7DD3FC) } else { rgb(0xFFFFFF) })
                                .child(q.label()),
                        )
                        .child(
                            div()
                                .text_size(px(11.))
                                .text_color(rgba(0xFFFFFF70))
                                .child(desc),
                        ),
                )
                .when(active, |el| {
                    el.child(Icon::new(IconName::Check).size(px(16.)).text_color(rgb(0x7DD3FC)))
                }),
        );
    }

    let mut source_section = v_flex().w_full().gap(px(6.));
    if !is_local {
        source_section = source_section
            .child(div().w_full().h(px(1.)).bg(rgba(0xFFFFFF16)).my(px(2.)))
            .child(
                div()
                    .text_size(px(12.5))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(rgba(0xFFFFFFCC))
                    .child("切换音源"),
            )
            .child(
                h_flex()
                    .id("full-quality-retry")
                    .w_full()
                    .cursor_pointer()
                    .items_center()
                    .justify_between()
                    .gap(px(10.))
                    .px(px(13.))
                    .py(px(10.))
                    .rounded(px(13.))
                    .bg(rgba(0xFFFFFF12))
                    .border_1()
                    .border_color(rgba(0xFFFFFF22))
                    .hover(|s| s.bg(rgba(0xFFFFFF20)).border_color(rgba(0xFFFFFF38)))
                    .active(|s| s.opacity(0.85))
                    .on_click(cx.listener(|this, _, window, cx| {
                        this.retry_current_track_alternate_source(window, cx);
                    }))
                    .child(
                        h_flex()
                            .items_center()
                            .gap(px(8.))
                            .child(
                                Icon::new(IconName::RefreshCw)
                                    .size(px(14.))
                                    .text_color(rgb(0x7DD3FC)),
                            )
                            .child(
                                div()
                                    .text_size(px(12.5))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(rgb(0xFFFFFF))
                                    .child("自动换源重试（切换备选平台/音源）"),
                            ),
                    )
                    .child(
                        Icon::new(IconName::ChevronRight)
                            .size(px(14.))
                            .text_color(rgba(0xFFFFFF78)),
                    ),
            );
        for (src_id, src_name) in enabled_sources {
            let is_active = active_provider == Some(src_name.as_str());
            let id_click = src_id.clone();
            source_section = source_section.child(
                h_flex()
                    .id(SharedString::from(format!("full-src-pick-{src_id}")))
                    .w_full()
                    .cursor_pointer()
                    .items_center()
                    .justify_between()
                    .px(px(13.))
                    .py(px(9.))
                    .rounded(px(12.))
                    .bg(if is_active { rgba(0x38BDF824) } else { rgba(0xFFFFFF08) })
                    .border_1()
                    .border_color(if is_active { rgba(0x38BDF855) } else { rgba(0xFFFFFF12) })
                    .hover(|s| s.bg(rgba(0xFFFFFF18)))
                    .active(|s| s.opacity(0.85))
                    .on_click(cx.listener(move |this, _, window, cx| {
                        this.switch_current_track_source(id_click.clone(), window, cx);
                    }))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .overflow_hidden()
                            .whitespace_nowrap()
                            .truncate()
                            .text_size(px(12.5))
                            .font_weight(if is_active { FontWeight::SEMIBOLD } else { FontWeight::NORMAL })
                            .text_color(if is_active { rgb(0x7DD3FC) } else { rgba(0xFFFFFFE0) })
                            .child(src_name),
                    )
                    .when(is_active, |el| {
                        el.child(Icon::new(IconName::Check).size(px(15.)).text_color(rgb(0x7DD3FC)))
                    }),
            );
        }
    }

    let card = v_flex()
        .id("full-quality-sheet")
        .w(px(430.))
        .max_h(px(560.))
        .p(px(20.))
        .rounded(px(20.))
        .bg(rgba(0x0E121CF5))
        .border_1()
        .border_color(rgba(0xFFFFFF26))
        .shadow_2xl()
        .gap(px(12.))
        .on_mouse_down(MouseButton::Left, |_, _, cx| {
            cx.stop_propagation();
        })
        .child(
            h_flex()
                .w_full()
                .items_center()
                .justify_between()
                .child(
                    div()
                        .text_size(px(16.))
                        .font_weight(FontWeight::BOLD)
                        .text_color(rgb(0xFFFFFF))
                        .child("音质与音源"),
                )
                .child(
                    div()
                        .id("full-quality-sheet-close")
                        .cursor_pointer()
                        .size(px(28.))
                        .rounded(px(99.))
                        .hover(|s| s.bg(rgba(0xFFFFFF1C)))
                        .flex()
                        .items_center()
                        .justify_center()
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.quality_sheet_open = false;
                            cx.notify();
                        }))
                        .child(Icon::new(IconName::X).size(px(14.)).text_color(rgba(0xFFFFFFCC))),
                ),
        )
        .child(
            div()
                .id("full-quality-scroll")
                .flex_1()
                .min_h_0()
                .overflow_y_scroll()
                .child(v_flex().w_full().gap(px(8.)).child(options).child(source_section)),
        );

    div()
        .id("full-quality-backdrop")
        .absolute()
        .inset_0()
        .bg(rgba(0x00000048))
        .flex()
        .items_start()
        .justify_end()
        .pt(px(58.))
        .pr(px(24.))
        .on_mouse_down(
            MouseButton::Left,
            cx.listener(|this, _, _, cx| {
                this.quality_sheet_open = false;
                cx.notify();
            }),
        )
        .child(card)
        .into_any_element()
}

fn sleep_row(
    id: SharedString,
    icon: IconName,
    label: String,
    active: bool,
    on_click: impl Fn(&mut LxPureApp, &ClickEvent, &mut Window, &mut Context<LxPureApp>) + 'static,
    cx: &mut Context<LxPureApp>,
) -> impl IntoElement {
    h_flex()
        .id(id)
        .w_full()
        .cursor_pointer()
        .items_center()
        .justify_between()
        .px(px(13.))
        .py(px(10.))
        .rounded(px(12.))
        .border_1()
        .border_color(if active { rgba(0x38BDF866) } else { rgba(0xFFFFFF14) })
        .bg(if active { rgba(0x38BDF826) } else { rgba(0xFFFFFF08) })
        .when(!active, |el| el.hover(|s| s.bg(rgba(0xFFFFFF16))))
        .active(|s| s.opacity(0.85))
        .on_click(cx.listener(on_click))
        .child(
            h_flex()
                .items_center()
                .gap(px(10.))
                .child(
                    Icon::new(icon).size(px(15.)).text_color(if active {
                        rgb(0x7DD3FC)
                    } else {
                        rgba(0xFFFFFFAA)
                    }),
                )
                .child(
                    div()
                        .text_size(px(13.))
                        .font_weight(if active { FontWeight::SEMIBOLD } else { FontWeight::MEDIUM })
                        .text_color(if active { rgb(0x7DD3FC) } else { rgb(0xFFFFFF) })
                        .child(label),
                ),
        )
        .when(active, |el| {
            el.child(Icon::new(IconName::Check).size(px(15.)).text_color(rgb(0x7DD3FC)))
        })
}

fn render_sleep_timer_overlay(app: &LxPureApp, cx: &mut Context<LxPureApp>) -> AnyElement {
    let timer = app.sleep_timer;
    let selected_minutes = match timer {
        SleepTimer::Deadline(deadline) => {
            let rem = deadline.saturating_duration_since(Instant::now()).as_secs();
            [15u64, 30, 45, 60].into_iter().find(|&m| rem <= m * 60)
        }
        _ => None,
    };
    let badge = app.sleep_timer_badge_text();

    let mut options = v_flex().w_full().gap(px(6.));
    options = options.child(sleep_row(
        SharedString::from("full-sleep-off"),
        IconName::TimerOff,
        "关闭定时".to_string(),
        matches!(timer, SleepTimer::Off),
        |this, _, _, cx| this.set_sleep_timer_minutes(None, cx),
        cx,
    ));
    options = options.child(sleep_row(
        SharedString::from("full-sleep-after"),
        IconName::ListEnd,
        "播完当前曲目后暂停".to_string(),
        matches!(timer, SleepTimer::AfterCurrentTrack),
        |this, _, _, cx| this.set_sleep_timer_after_track(cx),
        cx,
    ));
    for m in [15u64, 30, 45, 60] {
        options = options.child(sleep_row(
            SharedString::from(format!("full-sleep-{m}")),
            IconName::Timer,
            format!("{m} 分钟后暂停"),
            selected_minutes == Some(m),
            move |this, _, _, cx| this.set_sleep_timer_minutes(Some(m), cx),
            cx,
        ));
    }

    let card = v_flex()
        .id("full-sleep-sheet")
        .w(px(370.))
        .p(px(20.))
        .rounded(px(20.))
        .bg(rgba(0x0E121CF5))
        .border_1()
        .border_color(rgba(0xFFFFFF26))
        .shadow_2xl()
        .gap(px(12.))
        .on_mouse_down(MouseButton::Left, |_, _, cx| {
            cx.stop_propagation();
        })
        .child(
            h_flex()
                .w_full()
                .items_center()
                .justify_between()
                .child(
                    h_flex()
                        .items_center()
                        .gap(px(8.))
                        .child(Icon::new(IconName::Moon).size(px(16.)).text_color(rgb(0x7DD3FC)))
                        .child(
                            div()
                                .text_size(px(16.))
                                .font_weight(FontWeight::BOLD)
                                .text_color(rgb(0xFFFFFF))
                                .child("睡眠定时"),
                        )
                        .when_some(badge, |el, b| {
                            el.child(
                                div()
                                    .px(px(8.))
                                    .py(px(2.))
                                    .rounded(px(99.))
                                    .bg(rgba(0x38BDF82E))
                                    .text_size(px(11.))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(rgb(0xBAE6FD))
                                    .child(b),
                            )
                        }),
                )
                .child(
                    div()
                        .id("full-sleep-sheet-close")
                        .cursor_pointer()
                        .size(px(28.))
                        .rounded(px(99.))
                        .hover(|s| s.bg(rgba(0xFFFFFF1C)))
                        .flex()
                        .items_center()
                        .justify_center()
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.sleep_timer_open = false;
                            cx.notify();
                        }))
                        .child(Icon::new(IconName::X).size(px(14.)).text_color(rgba(0xFFFFFFCC))),
                ),
        )
        .child(options);

    div()
        .id("full-sleep-backdrop")
        .absolute()
        .inset_0()
        .bg(rgba(0x00000048))
        .flex()
        .items_start()
        .justify_end()
        .pt(px(58.))
        .pr(px(24.))
        .on_mouse_down(
            MouseButton::Left,
            cx.listener(|this, _, _, cx| {
                this.sleep_timer_open = false;
                cx.notify();
            }),
        )
        .child(card)
        .into_any_element()
}

/// Turntable deck: frosted base ring, grooved record with rotating canvas sheen + center
/// pulse halo, and a canvas-drawn metallic tonearm that drops on playback and parks when paused.
fn render_vinyl_deck(
    app: &LxPureApp,
    cover: Option<&str>,
    disc_sz: f32,
    cx: &mut Context<LxPureApp>,
) -> impl IntoElement {
    let snap = app.snapshot();
    let is_playing = snap.is_playing;
    let ambient = app.ambient_colors();
    let deck_sz = disc_sz + 56.0;
    let label_sz = (disc_sz * 0.56).round();
    let halo_sz = (label_sz + 26.0).round();

    // Rotating specular sheen angle shared between animation and canvas paint.
    let spin_angle = Rc::new(Cell::new(0.0_f32));
    let paint_angle = Rc::clone(&spin_angle);
    let sheen_canvas = canvas(
        move |_bounds, _window, _cx| (),
        move |bounds: Bounds<Pixels>, _, window, _cx| {
            let w = f32::from(bounds.size.width);
            let h = f32::from(bounds.size.height);
            let center_x = f32::from(bounds.origin.x) + w / 2.0;
            let center_y = f32::from(bounds.origin.y) + h / 2.0;
            let radius = (w.min(h) / 2.0 - 4.0).max(1.0);
            let angle = paint_angle.get();

            let push_wedge = |window: &mut Window, half: f32, r_frac: f32, color: Rgba| {
                let mut pts = Vec::new();
                pts.push(point(px(center_x), px(center_y)));
                for j in 0..=14 {
                    let a = angle - half + 2.0 * half * j as f32 / 14.0;
                    let r = radius * r_frac;
                    pts.push(point(
                        px(center_x + r * a.cos()),
                        px(center_y + r * a.sin()),
                    ));
                }
                let mut builder = PathBuilder::fill();
                builder.add_polygon(&pts, true);
                if let Ok(path) = builder.build() {
                    window.paint_path(path, color);
                }
            };
            push_wedge(window, 0.52, 0.96, rgba(0xFFFFFF0C));
            push_wedge(window, 0.18, 0.92, rgba(0xFFFFFF14));

            // Thin sweeping specular arc following the rotation.
            let arc_r = radius * 0.85;
            let start_angle = angle - 1.15;
            let mut arc = PathBuilder::stroke(px(1.5));
            arc.move_to(point(
                px(center_x + arc_r * start_angle.cos()),
                px(center_y + arc_r * start_angle.sin()),
            ));
            for j in 1..=26 {
                let a = start_angle + 2.3 * j as f32 / 26.0;
                arc.line_to(point(
                    px(center_x + arc_r * a.cos()),
                    px(center_y + arc_r * a.sin()),
                ));
            }
            if let Ok(path) = arc.build() {
                window.paint_path(path, rgba(0xFFFFFF14));
            }
        },
    )
    .absolute()
    .inset_0();

    let sheen_el: AnyElement = if is_playing {
        sheen_canvas
            .with_animation(
                "full-vinyl-spin-sheen",
                Animation::new(Duration::from_secs(18))
                    .repeat()
                    .with_max_fps(24.),
                move |el, progress| {
                    spin_angle.set(progress * std::f32::consts::TAU);
                    el
                },
            )
            .into_any_element()
    } else {
        sheen_canvas.into_any_element()
    };

    // Metallic tonearm drop/lift progress (0 = parked outside, 1 = needle on record).
    let arm_t = Rc::new(Cell::new(if is_playing { 1.0_f32 } else { 0.0 }));
    let paint_arm = Rc::clone(&arm_t);
    let tonearm_canvas = canvas(
        move |_bounds, _window, _cx| (),
        move |bounds: Bounds<Pixels>, _, window, _cx| {
            let w = f32::from(bounds.size.width);
            let h = f32::from(bounds.size.height);
            let s = w.min(h);
            let x0 = f32::from(bounds.origin.x);
            let y0 = f32::from(bounds.origin.y);
            let t = paint_arm.get().clamp(0.0, 1.0);

            let disc_r = ((s - 56.0) / 2.0).max(1.0);
            let center_x = x0 + s / 2.0;
            let center_y = y0 + s / 2.0;
            let pivot = (x0 + s * 0.83, y0 + s * 0.14);
            let parked = (center_x + disc_r + 12.0, center_y - disc_r * 0.42);
            let needle_angle = -0.62_f32;
            let needle_r = disc_r * 0.80;
            let on_record = (
                center_x + needle_r * needle_angle.cos(),
                center_y + needle_r * needle_angle.sin(),
            );
            let needle = (
                parked.0 + (on_record.0 - parked.0) * t,
                parked.1 + (on_record.1 - parked.1) * t,
            );
            let dir_x = needle.0 - pivot.0;
            let dir_y = needle.1 - pivot.1;
            let len = (dir_x * dir_x + dir_y * dir_y).sqrt().max(1.0);
            let ux = dir_x / len;
            let uy = dir_y / len;
            let arm_start = (pivot.0 + ux * s * 0.045, pivot.1 + uy * s * 0.045);
            let arm_end = (needle.0 - ux * s * 0.035, needle.1 - uy * s * 0.035);
            let ctrl = (
                (arm_start.0 + arm_end.0) / 2.0 + uy * 6.0,
                (arm_start.1 + arm_end.1) / 2.0 - ux * 6.0,
            );

            let draw_curve = |window: &mut Window, width: f32, color: Rgba, ox: f32, oy: f32| {
                let mut builder = PathBuilder::stroke(px(width));
                builder.move_to(point(px(arm_start.0 + ox), px(arm_start.1 + oy)));
                builder.curve_to(
                    point(px(arm_end.0 + ox), px(arm_end.1 + oy)),
                    point(px(ctrl.0 + ox), px(ctrl.1 + oy)),
                );
                if let Ok(path) = builder.build() {
                    window.paint_path(path, color);
                }
            };
            draw_curve(window, 6.0, rgba(0x00000055), 1.5, 2.5);
            draw_curve(window, 4.0, rgba(0xCBD5E1E6), 0.0, 0.0);
            draw_curve(window, 1.3, rgba(0xFFFFFFB0), -0.6, -0.6);

            // Headshell / cartridge aligned with the arm tip.
            let draw_head = |window: &mut Window, width: f32, color: Rgba, ox: f32, oy: f32| {
                let mut builder = PathBuilder::stroke(px(width));
                builder.move_to(point(px(arm_end.0 + ox), px(arm_end.1 + oy)));
                builder.line_to(point(px(needle.0 + ox), px(needle.1 + oy)));
                if let Ok(path) = builder.build() {
                    window.paint_path(path, color);
                }
            };
            draw_head(window, 9.0, rgba(0x00000044), 1.2, 2.0);
            draw_head(window, 7.0, rgba(0x94A3B8F2), 0.0, 0.0);
            draw_head(window, 2.2, rgba(0xE2E8F0FF), 0.0, 0.0);

            let paint_dot = |window: &mut Window, x: f32, y: f32, r: f32, color: Rgba| {
                window.paint_quad(
                    fill(
                        Bounds::new(
                            point(px(x - r), px(y - r)),
                            size(px(r * 2.0), px(r * 2.0)),
                        ),
                        color,
                    )
                    .corner_radii(px(r)),
                );
            };
            // Metal pivot bearing base + highlight dot.
            paint_dot(window, pivot.0, pivot.1, s * 0.052, rgba(0x00000066));
            paint_dot(window, pivot.0, pivot.1, s * 0.046, rgba(0x94A3B8E6));
            paint_dot(window, pivot.0, pivot.1, s * 0.034, rgba(0xE2E8F0F2));
            paint_dot(window, pivot.0, pivot.1, s * 0.014, rgba(0x334155E6));
            paint_dot(
                window,
                pivot.0 - s * 0.008,
                pivot.1 - s * 0.010,
                s * 0.006,
                rgba(0xFFFFFF99),
            );
            // Cartridge stylus tip.
            paint_dot(
                window,
                needle.0,
                needle.1,
                s * 0.010,
                ambient_rgba(ambient.accent_rgb, 0xF0),
            );
        },
    )
    .absolute()
    .inset_0();

    let tonearm_el: AnyElement = if is_playing {
        tonearm_canvas
            .with_animation(
                "full-vinyl-tonearm-drop",
                Animation::new(Duration::from_millis(650))
                    .with_easing(|t| 1.0 - (1.0 - t) * (1.0 - t)),
                move |el, progress| {
                    arm_t.set(progress);
                    el
                },
            )
            .into_any_element()
    } else {
        tonearm_canvas.into_any_element()
    };

    // Center micro-pulse halo behind the label.
    let halo = div()
        .absolute()
        .left(px((disc_sz - halo_sz) / 2.0))
        .top(px((disc_sz - halo_sz) / 2.0))
        .size(px(halo_sz))
        .rounded(px(9999.))
        .border_1()
        .border_color(ambient_rgba(ambient.accent_rgb, 0x99))
        .opacity(0.16);
    let halo_el: AnyElement = if is_playing {
        halo.with_animation(
            "full-vinyl-center-pulse",
            Animation::new(Duration::from_millis(2800))
                .repeat()
                .with_max_fps(20.),
            |el, progress| {
                let wave = (progress * std::f32::consts::TAU).sin() * 0.5 + 0.5;
                el.opacity(0.08 + wave * 0.32)
            },
        )
        .into_any_element()
    } else {
        halo.into_any_element()
    };

    let mut disc = div()
        .relative()
        .size(px(disc_sz))
        .flex_shrink_0()
        .rounded(px(9999.))
        .bg(rgb(0x0A0B0F))
        .border_1()
        .border_color(rgba(0xFFFFFF14))
        .overflow_hidden()
        .flex()
        .items_center()
        .justify_center();
    for frac in [0.94_f32, 0.86, 0.78, 0.71, 0.64] {
        let ring = disc_sz * frac;
        let off = (disc_sz - ring) / 2.0;
        disc = disc.child(
            div()
                .absolute()
                .left(px(off))
                .top(px(off))
                .size(px(ring))
                .rounded(px(9999.))
                .border_1()
                .border_color(rgba(0xFFFFFF0D)),
        );
    }
    disc = disc.child(halo_el).child(
        div()
            .relative()
            .size(px(label_sz))
            .rounded(px(9999.))
            .overflow_hidden()
            .border_1()
            .border_color(rgba(0xFFFFFF2E))
            .child(render_cover_art(cover, label_sz, label_sz / 2.0))
            .child(
                div()
                    .absolute()
                    .inset_0()
                    .rounded(px(9999.))
                    .border_1()
                    .border_color(rgba(0x00000055)),
            )
            .child(
                div()
                    .absolute()
                    .left(px((label_sz - 18.0) / 2.0))
                    .top(px((label_sz - 18.0) / 2.0))
                    .size(px(18.))
                    .rounded(px(9999.))
                    .bg(rgb(0x0A0B0F))
                    .border_1()
                    .border_color(rgba(0xFFFFFF4D))
                    .shadow_md()
                    .child(
                        div()
                            .absolute()
                            .inset(px(4.))
                            .rounded(px(9999.))
                            .bg(linear_gradient(
                                135.,
                                linear_color_stop(rgba(0xFFFFFF70), 0.),
                                linear_color_stop(rgba(0xFFFFFF14), 1.),
                            )),
                    ),
            ),
    );
    disc = disc.child(sheen_el);

    div()
        .id("full-vinyl-deck")
        .relative()
        .size(px(deck_sz))
        .flex_shrink_0()
        .rounded(px(9999.))
        .bg(linear_gradient(
            145.,
            linear_color_stop(rgba(0xFFFFFF14), 0.),
            linear_color_stop(rgba(0xFFFFFF06), 1.),
        ))
        .border_1()
        .border_color(rgba(0xFFFFFF20))
        .shadow(cover_ambient_shadow(ambient.accent_rgb, is_playing))
        .cursor_pointer()
        .active(|s| s.opacity(0.94))
        .tooltip(|window, cx| Tooltip::new("点击黑胶播放 / 暂停").build(window, cx))
        .on_click(cx.listener(|this, _, _, cx| {
            this.toggle_play_pause(cx);
        }))
        .flex()
        .items_center()
        .justify_center()
        .child(disc)
        .child(tonearm_el)
}

/// Immersive golden-ratio vinyl stage (`max_w = 1160px`): ritual turntable on the left,
/// classic metadata + live two-line lyrics + full transport on the right.
fn render_vinyl_view(
    app: &LxPureApp,
    cover: Option<&str>,
    compact: bool,
    vp_h: f32,
    cx: &mut Context<LxPureApp>,
) -> AnyElement {
    let snap = app.snapshot();
    let track = snap.current_track.as_ref();
    let is_fav = track.is_some_and(|t| app.is_favorite(&t.id));
    let title_text = track
        .map(|t| t.title.clone())
        .unwrap_or_else(|| "轻雪音乐 · 暂未播放".to_string());
    let disc_sz = (vp_h - 420.0).clamp(300.0, 356.0);

    let lyrics = app.current_lyrics();
    let eff_pos = app.effective_lyric_position_ms();
    let active_idx = lyrics.active_index_at(eff_pos);
    let current_text = active_idx
        .and_then(|i| lyrics.lines.get(i))
        .map(|l| l.text.clone())
        .or_else(|| lyrics.lines.first().map(|l| l.text.clone()))
        .unwrap_or_else(|| "纯音乐 / 暂无歌词".to_string());
    let next_text = active_idx
        .and_then(|i| lyrics.lines.get(i + 1))
        .map(|l| l.text.clone())
        .or_else(|| {
            if active_idx.is_none() {
                lyrics.lines.get(1).map(|l| l.text.clone())
            } else {
                None
            }
        });

    let lyric_card = v_flex()
        .id("full-vinyl-lyric-card")
        .w_full()
        .cursor_pointer()
        .gap(px(7.))
        .px(px(18.))
        .py(px(15.))
        .rounded(px(18.))
        .bg(rgba(0xFFFFFF0D))
        .border_1()
        .border_color(rgba(0xFFFFFF1C))
        .hover(|s| s.bg(rgba(0xFFFFFF16)).border_color(rgba(0xFFFFFF32)))
        .active(|s| s.opacity(0.86))
        .tooltip(|window, cx| Tooltip::new("点击进入双栏完整歌词舞台").build(window, cx))
        .on_click(cx.listener(|this, _, _, cx| {
            this.set_full_player_tab(FullPlayerTab::Split, cx);
        }))
        .child(
            h_flex()
                .items_center()
                .gap(px(6.))
                .child(
                    Icon::new(IconName::AudioLines)
                        .size(px(12.5))
                        .text_color(rgba(0xFFFFFF88)),
                )
                .child(
                    div()
                        .text_size(px(11.))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(rgba(0xFFFFFF88))
                        .child("实时歌词"),
                ),
        )
        .child(
            div()
                .w_full()
                .overflow_hidden()
                .whitespace_nowrap()
                .truncate()
                .text_size(px(18.))
                .font_weight(FontWeight::BOLD)
                .text_color(rgb(0xFFFFFF))
                .child(current_text),
        )
        .when_some(next_text, |el, next| {
            el.child(
                div()
                    .w_full()
                    .overflow_hidden()
                    .whitespace_nowrap()
                    .truncate()
                    .text_size(px(14.))
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(rgba(0xFFFFFF78))
                    .child(next),
            )
        });

    let info_header = h_flex()
        .w_full()
        .min_w_0()
        .items_center()
        .justify_between()
        .gap(px(10.))
        .child(
            v_flex()
                .flex_1()
                .min_w_0()
                .gap(px(4.))
                .child(
                    div()
                        .w_full()
                        .overflow_hidden()
                        .whitespace_nowrap()
                        .truncate()
                        .text_size(px(26.))
                        .font_weight(FontWeight::BOLD)
                        .text_color(rgb(0xFFFFFF))
                        .child(title_text),
                )
                .when_some(track, |el, t| {
                    let artist_click = t.artist.clone();
                    el.child(
                        h_flex()
                            .w_full()
                            .min_w_0()
                            .items_center()
                            .gap(px(5.))
                            .child(
                                h_flex()
                                    .id("full-vinyl-artist-btn")
                                    .cursor_pointer()
                                    .min_w_0()
                                    .overflow_hidden()
                                    .ml(px(-5.))
                                    .px(px(5.))
                                    .py(px(2.))
                                    .rounded(px(7.))
                                    .hover(|s| s.bg(rgba(0xFFFFFF18)))
                                    .items_center()
                                    .gap(px(2.))
                                    .on_click(cx.listener(move |this, _, window, cx| {
                                        this.click_artist_label(&artist_click, window, cx);
                                    }))
                                    .child(
                                        div()
                                            .min_w_0()
                                            .overflow_hidden()
                                            .whitespace_nowrap()
                                            .truncate()
                                            .text_size(px(14.))
                                            .font_weight(FontWeight::MEDIUM)
                                            .text_color(rgba(0xFFFFFFD9))
                                            .child(if t.artist.trim().is_empty() {
                                                "未知歌手".to_string()
                                            } else {
                                                t.artist.clone()
                                            }),
                                    )
                                    .child(
                                        Icon::new(IconName::ChevronRight)
                                            .size(px(13.))
                                            .text_color(rgba(0xFFFFFF88)),
                                    ),
                            )
                            .when(!t.album.trim().is_empty(), |el| {
                                el.child(
                                    div()
                                        .min_w_0()
                                        .overflow_hidden()
                                        .whitespace_nowrap()
                                        .truncate()
                                        .text_size(px(13.5))
                                        .text_color(rgba(0xFFFFFF78))
                                        .child(format!("· {}", t.album)),
                                )
                            }),
                    )
                })
                .when(track.is_none(), |el| {
                    el.child(
                        div()
                            .text_size(px(13.5))
                            .text_color(rgba(0xFFFFFF78))
                            .child("请从本地音乐或歌单选择曲目"),
                    )
                }),
        )
        .child(
            div()
                .id("full-vinyl-fav")
                .flex_shrink_0()
                .cursor_pointer()
                .size(px(42.))
                .rounded(px(99.))
                .hover(|s| s.bg(rgba(0xFFFFFF18)))
                .flex()
                .items_center()
                .justify_center()
                .on_click(cx.listener(|this, _, _, cx| {
                    this.toggle_current_favorite(cx);
                }))
                .child(
                    Icon::new(IconName::Heart)
                        .size(px(22.))
                        .text_color(if is_fav {
                            rgb(0xFB7185)
                        } else {
                            rgba(0xFFFFFFC4)
                        }),
                ),
        );

    let right_col = v_flex()
        .flex_1()
        .min_w_0()
        .max_w(px(520.))
        .gap(px(if compact { 12. } else { 16. }))
        .child(info_header)
        .child(lyric_card)
        .child(render_progress_section(app))
        .child(render_core_transport(app, cx))
        .child(render_utility_and_volume(app, cx));

    h_flex()
        .flex_1()
        .w_full()
        .min_h_0()
        .min_w_0()
        .items_center()
        .justify_center()
        .px(px(if compact { 24. } else { 48. }))
        .pb(px(if compact { 18. } else { 28. }))
        .pt(px(8.))
        .child(
            h_flex()
                .w_full()
                .max_w(px(1160.))
                .h_full()
                .min_h_0()
                .items_center()
                .justify_center()
                .gap(px(if compact { 28. } else { 56. }))
                .child(render_vinyl_deck(app, cover, disc_sz, cx))
                .child(right_col),
        )
        .into_any_element()
}

/// 36 symmetrical, softly breathing ambient spectrum bars along the bottom edge.
fn render_ambient_visualizer(app: &LxPureApp) -> AnyElement {
    let ambient = app.ambient_colors();
    let is_playing = app.snapshot().is_playing;
    let bars_count = 36usize;
    let mut bars = h_flex()
        .w_full()
        .h_full()
        .items_end()
        .justify_center()
        .gap(px(4.));
    for i in 0..bars_count {
        let dist = (i as f32 - (bars_count - 1) as f32 / 2.0).abs()
            / ((bars_count - 1) as f32 / 2.0);
        let envelope = (1.0 - dist).max(0.0).powf(1.4) * 0.92 + 0.08;
        let bar = div()
            .w(px(4.))
            .flex_shrink_0()
            .rounded(px(2.))
            .bg(linear_gradient(
                0.,
                linear_color_stop(ambient_rgba(ambient.accent_rgb, 0x70), 0.),
                linear_color_stop(rgba(0xFFFFFF22), 1.),
            ));
        let bar_el: AnyElement = if is_playing {
            let phase = i as f32 * 0.71;
            bar.h(px(6.))
                .with_animation(
                    SharedString::from(format!("full-ambient-viz-{i}")),
                    Animation::new(Duration::from_millis(2200))
                        .repeat()
                        .with_max_fps(24.),
                    move |el, progress| {
                        let t = progress * std::f32::consts::TAU;
                        let wave = (t * 2.0 + phase).sin() * 0.42
                            + (t * 3.0 + phase * 1.61).sin() * 0.24
                            + (t * 5.0 + phase * 2.27).sin() * 0.16
                            + (t + phase * 0.53).sin() * 0.18;
                        let organic = (wave * 0.5 + 0.5).clamp(0.0, 1.0);
                        let height = 4.0 + envelope * (0.34 + 0.66 * organic) * 34.0;
                        el.h(px(height.clamp(4.0, 38.0)))
                    },
                )
                .into_any_element()
        } else {
            bar.h(px(3.)).into_any_element()
        };
        bars = bars.child(bar_el);
    }
    div()
        .absolute()
        .bottom_0()
        .left_0()
        .right_0()
        .h(px(46.))
        .px(px(48.))
        .child(bars)
        .into_any_element()
}

pub fn render_full_player(
    app: &LxPureApp,
    window: &Window,
    cx: &mut Context<LxPureApp>,
) -> impl IntoElement {
    let ambient = app.ambient_colors();
    let fluid = app.fluid_ambient_bg();
    let (primary_bg, secondary_bg) = if fluid {
        (rgb(ambient.primary_rgb), rgb(ambient.secondary_rgb))
    } else {
        (rgb(0x141A26), rgb(0x090B10))
    };

    let snap = app.snapshot();
    let is_playing = snap.is_playing;
    let cover = snap
        .current_track
        .as_ref()
        .and_then(|t| app.resolved_cover_for(t));

    let vp_w = f32::from(window.viewport_size().width);
    let vp_h = f32::from(window.viewport_size().height);
    let compact = vp_w < 1040.0;

    let stage_content: AnyElement = match app.full_player_tab {
        FullPlayerTab::Split => h_flex()
            .flex_1()
            .w_full()
            .min_h_0()
            .min_w_0()
            .items_center()
            .justify_center()
            .px(px(if compact { 24. } else { 48. }))
            .pb(px(if compact { 18. } else { 28. }))
            .pt(px(8.))
            .child(
                // Centered gallery stage (max 1200px) so 1920px+ ultrawide screens stay balanced!
                h_flex()
                    .w_full()
                    .max_w(px(1200.))
                    .h_full()
                    .min_h_0()
                    .items_center()
                    .justify_center()
                    .gap(px(if compact { 28. } else { 56. }))
                    .child(render_split_left(app, cover.as_deref(), compact, vp_h, cx))
                    .child(render_lyrics_stage(app, primary_bg, secondary_bg, cx)),
            )
            .into_any_element(),
        FullPlayerTab::Vinyl => render_vinyl_view(app, cover.as_deref(), compact, vp_h, cx),
        FullPlayerTab::Cover => render_cover_focus_view(app, cover.as_deref(), vp_h, cx),
        FullPlayerTab::AlbumArtist => render_album_artist_view(app, cx),
    };

    v_flex()
        .id("full-player-root")
        .relative()
        .flex_1()
        .size_full()
        .min_w_0()
        .min_h_0()
        .overflow_hidden()
        .on_mouse_move(cx.listener(|this, _, _, cx| {
            this.full_last_mouse_move = Instant::now();
            if this.full_idle_dimmed {
                this.full_idle_dimmed = false;
                cx.notify();
            }
        }))
        // Zero-lag GPU-native multi-layer fluid gradient (NO heavy 190px BoxShadow shaders!)
        .bg(linear_gradient(
            135.,
            linear_color_stop(primary_bg, 0.),
            linear_color_stop(secondary_bg, 1.),
        ))
        .text_color(rgb(0xF8FAFC))
        // Subtle diagonal accent sheen + 3 slow orbiting aurora orbs (static when paused)
        .when(fluid, |el| {
            el.child(fluid_sheen_layer(
                "full-fluid-sheen-a",
                14,
                315.,
                ambient_rgba(ambient.accent_rgb, 0x36),
                ambient_rgba(ambient.primary_rgb, 0x00),
                0.55,
                false,
                is_playing,
            ))
            .child(fluid_sheen_layer(
                "full-fluid-sheen-b",
                19,
                45.,
                ambient_rgba(ambient.secondary_rgb, 0x55),
                ambient_rgba(ambient.accent_rgb, 0x16),
                1.0,
                true,
                is_playing,
            ))
            .child(render_aurora_orb(
                "full-aurora-orb-a",
                560.,
                16,
                vp_w,
                vp_h,
                0.24,
                0.30,
                84.,
                72.,
                0.0,
                ambient_rgba(ambient.accent_rgb, 0xFF),
                is_playing,
            ))
            .child(render_aurora_orb(
                "full-aurora-orb-b",
                520.,
                21,
                vp_w,
                vp_h,
                0.76,
                0.30,
                90.,
                76.,
                1.7,
                ambient_rgba(ambient.primary_rgb, 0xFF),
                is_playing,
            ))
            .child(render_aurora_orb(
                "full-aurora-orb-c",
                460.,
                26,
                vp_w,
                vp_h,
                0.50,
                0.74,
                78.,
                70.,
                3.4,
                shift_hue_rgb(ambient.secondary_rgb, 0.12),
                is_playing,
            ))
        })
        // Bottom-weighted soft dark vignette keeps white lyrics legible over bright covers
        .child(
            div().absolute().inset_0().bg(linear_gradient(
                180.,
                linear_color_stop(rgba(0x05070B30), 0.),
                linear_color_stop(rgba(0x05070B9C), 1.),
            )),
        )
        .when(app.full_visualizer_enabled, |el| {
            el.child(render_ambient_visualizer(app))
        })
        .child(render_top_bar(app, window, compact, cx))
        .child(stage_content)
        .when(app.quality_sheet_open, |el| {
            el.child(render_quality_overlay(app, cx))
        })
        .when(app.sleep_timer_open, |el| {
            el.child(render_sleep_timer_overlay(app, cx))
        })
}
