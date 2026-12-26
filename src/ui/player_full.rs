use gpui::{
    AnyElement, BoxShadow, ClickEvent, Context, Div, FontWeight, InteractiveElement, IntoElement,
    MouseButton, ObjectFit, ParentElement, Rgba, ScrollStrategy, SharedString,
    StatefulInteractiveElement, Styled, StyledImage, Window, WindowControlArea, div, img,
    linear_color_stop, linear_gradient, prelude::FluentBuilder as _, px, rgb, rgba,
    transparent_black, uniform_list,
};
use gpui_component::{Icon, TitleBar, h_flex, slider::Slider, v_flex};
use gpui_kit_assets::IconName;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Instant;

use crate::core::lyrics::{extract_lyric_credits, split_artists};
use crate::core::models::{AudioQuality, LyricLine, LyricWord, MusicSource, PlayMode, Track};
use crate::ui::shell::{ConfirmAction, FullPlayerTab, LxPureApp, SleepTimer};

pub fn play_mode_icon(mode: PlayMode) -> IconName {
    match mode {
        PlayMode::ListLoop => IconName::Repeat,
        PlayMode::SingleLoop => IconName::Repeat1,
        PlayMode::Shuffle => IconName::Shuffle,
    }
}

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
                .border_color(rgba(0xFFFFFF1F))
                .child(img(pb).size(px(size_px)).object_fit(ObjectFit::Cover))
                .into_any_element();
        }
    }
    div()
        .size(px(size_px))
        .rounded(px(radius_px))
        .flex_shrink_0()
        .bg(linear_gradient(
            135.,
            linear_color_stop(rgba(0x38BDF840), 0.),
            linear_color_stop(rgba(0x6366F14A), 1.),
        ))
        .border_1()
        .border_color(rgba(0xFFFFFF1E))
        .flex()
        .items_center()
        .justify_center()
        .child(
            Icon::new(IconName::Music2)
                .size(px((size_px * 0.38).clamp(15., 60.)))
                .text_color(rgba(0xE0F2FEBB)),
        )
        .into_any_element()
}

pub fn render_overlay_window_controls(window: &Window) -> impl IntoElement {
    let is_max = window.is_maximized();
    h_flex()
        .items_center()
        .flex_shrink_0()
        .h_full()
        .child(
            div()
                .id("overlay-win-min")
                .w(px(38.))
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
                .w(px(38.))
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
                .w(px(40.))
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

/// Composes an RGBA color from a 24-bit ambient RGB triplet (`0xRRGGBB`) and an alpha byte.
fn ambient_color(rgb24: u32, alpha: u8) -> Rgba {
    rgba(((rgb24 & 0x00FF_FFFF) << 8) | u32::from(alpha))
}

fn ambient_orb(diameter: f32, fill: Rgba, glow: Rgba, blur: f32) -> Div {
    div()
        .size(px(diameter))
        .rounded(px(diameter * 0.5))
        .bg(fill)
        .shadow(vec![
            BoxShadow::new(px(0.), px(0.), glow.into()).blur_radius(px(blur)),
        ])
}

fn glass_card() -> Div {
    v_flex()
        .w_full()
        .p(px(16.))
        .rounded(px(18.))
        .bg(rgba(0xFFFFFF0C))
        .border_1()
        .border_color(rgba(0xFFFFFF1C))
        .gap(px(10.))
}

fn section_header(icon: IconName, title: &'static str) -> Div {
    h_flex()
        .items_center()
        .gap(px(8.))
        .child(Icon::new(icon).size(px(14.)).text_color(rgba(0xFFFFFF88)))
        .child(
            div()
                .text_size(px(12.5))
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(rgba(0xFFFFFFCC))
                .child(title),
        )
}

fn player_tab_button(
    id: &'static str,
    label: String,
    tab: FullPlayerTab,
    active_tab: FullPlayerTab,
    cx: &mut Context<LxPureApp>,
) -> impl IntoElement {
    let active = tab == active_tab;
    div()
        .id(id)
        .cursor_pointer()
        .px(px(14.))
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
            rgba(0xFFFFFF99)
        })
        .when(active, |el| el.bg(rgba(0xFFFFFF24)))
        .when(!active, |el| {
            el.hover(|s| s.bg(rgba(0xFFFFFF14)).text_color(rgba(0xFFFFFFDD)))
        })
        .on_click(cx.listener(move |this, _, _, cx| {
            this.set_full_player_tab(tab, cx);
        }))
        .child(label)
}

fn quick_action_button(
    id: &'static str,
    icon: IconName,
    icon_color: Rgba,
    highlighted: bool,
    on_click: impl Fn(&mut LxPureApp, &ClickEvent, &mut Window, &mut Context<LxPureApp>) + 'static,
    cx: &mut Context<LxPureApp>,
) -> impl IntoElement {
    div()
        .id(id)
        .cursor_pointer()
        .size(px(42.))
        .rounded(px(99.))
        .bg(if highlighted {
            rgba(0xFFFFFF26)
        } else {
            rgba(0xFFFFFF0F)
        })
        .border_1()
        .border_color(if highlighted {
            rgba(0xFFFFFF40)
        } else {
            rgba(0xFFFFFF1A)
        })
        .hover(|s| s.bg(rgba(0xFFFFFF26)).border_color(rgba(0xFFFFFF3D)))
        .flex()
        .items_center()
        .justify_center()
        .on_click(cx.listener(on_click))
        .child(Icon::new(icon).size(px(17.5)).text_color(icon_color))
}

fn lyric_tool_button(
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
        .py(px(5.))
        .rounded(px(99.))
        .border_1()
        .border_color(if active {
            rgba(0xFFFFFF3D)
        } else {
            rgba(0xFFFFFF00)
        })
        .bg(if active {
            rgba(0xFFFFFF24)
        } else {
            rgba(0xFFFFFF00)
        })
        .text_size(px(11.5))
        .font_weight(if active {
            FontWeight::SEMIBOLD
        } else {
            FontWeight::MEDIUM
        })
        .text_color(if active {
            rgb(0xFFFFFF)
        } else {
            rgba(0xFFFFFFA6)
        })
        .when(active, |el| el.hover(|s| s.bg(rgba(0xFFFFFF2E))))
        .when(!active, |el| {
            el.hover(|s| s.bg(rgba(0xFFFFFF18)).text_color(rgb(0xFFFFFF)))
        })
        .on_click(cx.listener(on_click))
        .child(label)
}

fn lyric_offset_step_button(
    id: &'static str,
    label: &'static str,
    delta_ms: i64,
    cx: &mut Context<LxPureApp>,
) -> impl IntoElement {
    div()
        .id(id)
        .flex_shrink_0()
        .cursor_pointer()
        .px(px(7.))
        .py(px(4.))
        .rounded(px(99.))
        .text_size(px(11.))
        .font_weight(FontWeight::MEDIUM)
        .text_color(rgba(0xFFFFFFA6))
        .hover(|s| s.bg(rgba(0xFFFFFF18)).text_color(rgb(0xFFFFFF)))
        .on_click(cx.listener(move |this, _, _, cx| {
            this.adjust_lyric_offset_ms(delta_ms, cx);
        }))
        .child(label)
}

fn sleep_option_row(
    id: SharedString,
    icon: IconName,
    label: String,
    hint: Option<String>,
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
        .gap(px(10.))
        .px(px(12.))
        .py(px(10.))
        .rounded(px(13.))
        .border_1()
        .border_color(if active {
            rgba(0xA78BFA66)
        } else {
            rgba(0xFFFFFF12)
        })
        .bg(if active {
            rgba(0x8B5CF62E)
        } else {
            rgba(0xFFFFFF08)
        })
        .when(!active, |el| {
            el.hover(|s| s.bg(rgba(0xFFFFFF16)).border_color(rgba(0xFFFFFF26)))
        })
        .on_click(cx.listener(on_click))
        .child(
            h_flex()
                .flex_1()
                .min_w_0()
                .items_center()
                .gap(px(10.))
                .child(
                    Icon::new(icon).size(px(15.)).text_color(if active {
                        rgb(0xDDD6FE)
                    } else {
                        rgba(0xFFFFFF99)
                    }),
                )
                .child(
                    v_flex()
                        .flex_1()
                        .min_w_0()
                        .gap(px(1.))
                        .child(
                            div()
                                .text_size(px(12.5))
                                .font_weight(if active {
                                    FontWeight::SEMIBOLD
                                } else {
                                    FontWeight::MEDIUM
                                })
                                .text_color(if active {
                                    rgb(0xFFFFFF)
                                } else {
                                    rgba(0xFFFFFFD9)
                                })
                                .child(label),
                        )
                        .when_some(hint, |el, hint| {
                            el.child(
                                div()
                                    .text_size(px(10.5))
                                    .text_color(rgba(0xFFFFFF5E))
                                    .child(hint),
                            )
                        }),
                ),
        )
        .when(active, |el| {
            el.child(
                Icon::new(IconName::Check)
                    .size(px(15.))
                    .text_color(rgb(0xC4B5FD)),
            )
        })
}

/// Word-by-word karaoke sweep: sung words are crisp white, the current word fades in, upcoming words stay dim.
fn lyric_word_color(eff_pos_ms: u64, word: &LyricWord) -> Rgba {
    if eff_pos_ms < word.start_ms {
        return rgba(0xFFFFFF59);
    }
    if word.duration_ms == 0 {
        return rgb(0xFFFFFF);
    }
    let progress =
        ((eff_pos_ms - word.start_ms) as f32 / word.duration_ms as f32).clamp(0.0, 1.0);
    let alpha = 0x59 + ((0xFFu32 - 0x59) as f32 * progress) as u32;
    rgba(0xFFFF_FF00 | alpha)
}

fn render_player_top_bar(
    app: &LxPureApp,
    window: &Window,
    compact: bool,
    cx: &mut Context<LxPureApp>,
) -> impl IntoElement {
    let active_tab = app.full_player_tab;
    let queue_len = app.snapshot().queue_len;
    let sleep_badge = app.sleep_timer_badge_text();
    let sleep_active = sleep_badge.is_some();
    let side_w = if compact { 214. } else { 236. };

    TitleBar::new()
        .window_controls(false)
        .bg(transparent_black())
        .border_0()
        .h(px(54.))
        .pl(px(18.))
        .pr(px(0.))
        .child(
            h_flex()
                .w_full()
                .h_full()
                .items_center()
                .gap(px(12.))
                .child(
                    h_flex()
                        .w(px(side_w))
                        .flex_shrink_0()
                        .items_center()
                        .child(
                            div()
                                .id("full-player-collapse")
                                .cursor_pointer()
                                .px(px(12.))
                                .py(px(6.))
                                .rounded(px(99.))
                                .bg(rgba(0xFFFFFF14))
                                .border_1()
                                .border_color(rgba(0xFFFFFF24))
                                .hover(|s| s.bg(rgba(0xFFFFFF26)).border_color(rgba(0xFFFFFF3A)))
                                .flex()
                                .items_center()
                                .gap(px(6.))
                                .text_size(px(12.))
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(rgba(0xFFFFFFE6))
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.set_full_player(false, cx);
                                }))
                                .child(
                                    Icon::new(IconName::ChevronDown)
                                        .size(px(14.))
                                        .text_color(rgb(0xFFFFFF)),
                                )
                                .child("收起播放器"),
                        ),
                )
                .child(
                    h_flex()
                        .flex_1()
                        .min_w_0()
                        .h_full()
                        .items_center()
                        .justify_center()
                        .child(
                            h_flex()
                                .items_center()
                                .gap(px(2.))
                                .p(px(3.))
                                .rounded(px(99.))
                                .bg(rgba(0xFFFFFF0D))
                                .border_1()
                                .border_color(rgba(0xFFFFFF1A))
                                .child(player_tab_button(
                                    "full-tab-lyrics",
                                    "歌词".to_string(),
                                    FullPlayerTab::Lyrics,
                                    active_tab,
                                    cx,
                                ))
                                .child(player_tab_button(
                                    "full-tab-info",
                                    "歌曲信息".to_string(),
                                    FullPlayerTab::Info,
                                    active_tab,
                                    cx,
                                ))
                                .child(player_tab_button(
                                    "full-tab-queue",
                                    format!("队列 · {queue_len}"),
                                    FullPlayerTab::Queue,
                                    active_tab,
                                    cx,
                                )),
                        ),
                )
                .child(
                    h_flex()
                        .w(px(side_w))
                        .flex_shrink_0()
                        .h_full()
                        .items_center()
                        .justify_end()
                        .gap(px(8.))
                        .child(
                            div()
                                .id("full-sleep-btn")
                                .cursor_pointer()
                                .px(px(10.))
                                .py(px(7.))
                                .rounded(px(99.))
                                .border_1()
                                .border_color(if sleep_active {
                                    rgba(0xA78BFA66)
                                } else {
                                    rgba(0xFFFFFF24)
                                })
                                .bg(if sleep_active {
                                    rgba(0x8B5CF630)
                                } else {
                                    rgba(0xFFFFFF14)
                                })
                                .when(sleep_active, |el| {
                                    el.hover(|s| s.bg(rgba(0x8B5CF645)))
                                })
                                .when(!sleep_active, |el| {
                                    el.hover(|s| {
                                        s.bg(rgba(0xFFFFFF26))
                                            .border_color(rgba(0xFFFFFF3A))
                                    })
                                })
                                .flex()
                                .items_center()
                                .gap(px(5.))
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.sleep_timer_open = !this.sleep_timer_open;
                                    this.quality_sheet_open = false;
                                    cx.notify();
                                }))
                                .child(
                                    Icon::new(IconName::Moon)
                                        .size(px(13.5))
                                        .text_color(if sleep_active {
                                            rgb(0xC4B5FD)
                                        } else {
                                            rgba(0xFFFFFFCC)
                                        }),
                                )
                                .when_some(sleep_badge, |el, badge| {
                                    el.child(
                                        div()
                                            .text_size(px(11.))
                                            .font_weight(FontWeight::SEMIBOLD)
                                            .text_color(rgb(0xDDD6FE))
                                            .child(badge),
                                    )
                                }),
                        )
                        .child(render_overlay_window_controls(window)),
                ),
        )
}

fn render_left_column(
    app: &LxPureApp,
    cover: Option<&str>,
    compact: bool,
    wide: bool,
    vp_h: f32,
    cx: &mut Context<LxPureApp>,
) -> impl IntoElement {
    let snap = app.snapshot();
    let track = snap.current_track.as_ref();
    let is_fav = track.is_some_and(|t| app.is_favorite(&t.id));
    let downloaded = track.and_then(|t| app.downloaded_quality(&t.id));
    let pref_q = app.library.preferred_quality;
    let desktop_lyrics_on = app.library.desktop_lyrics_enabled;
    let is_playing = snap.is_playing;
    let volume = app.volume();

    let left_col_w = if compact {
        295.
    } else if wide {
        410.
    } else {
        365.
    };
    let desired_cover: f32 = if compact {
        235.
    } else if wide {
        340.
    } else {
        305.
    };
    let cover_sz = desired_cover.min((vp_h - 404.).clamp(168., desired_cover));

    let title_text = track
        .map(|t| t.title.clone())
        .unwrap_or_else(|| "轻雪音乐 · 暂未播放".to_string());

    let quality_pill_text = match track {
        Some(t) => {
            if t.source == MusicSource::Local {
                t.format_badge
                    .clone()
                    .filter(|b| !b.trim().is_empty())
                    .unwrap_or_else(|| "本地音频".to_string())
            } else {
                let q_text = t
                    .format_badge
                    .clone()
                    .filter(|b| !b.trim().is_empty())
                    .unwrap_or_else(|| pref_q.downloaded_label().to_string());
                format!("{} · {}", t.source.short_badge(), q_text)
            }
        }
        None => "偏好音质".to_string(),
    };

    let download_hint = match downloaded {
        Some(q) => Some((format!("已离线 · {}", q.downloaded_label()), rgb(0x6EE7B7))),
        None => track.map(|t| {
            if t.source == MusicSource::Local {
                ("本地文件".to_string(), rgba(0xFFFFFF66))
            } else {
                ("在线流媒体".to_string(), rgba(0xFFFFFF55))
            }
        }),
    };

    let playlist_track = track.cloned();
    let download_track = track.cloned();
    let karaoke_track = track.cloned();

    v_flex()
        .w(px(left_col_w))
        .flex_shrink_0()
        .h_full()
        .min_h_0()
        .justify_center()
        .gap(px(if compact { 12. } else { 15. }))
        .child(
            // Hero album cover with layered shadow and delicate rim highlight
            h_flex()
                .w_full()
                .justify_center()
                .child(
                    div()
                        .relative()
                        .rounded(px(22.))
                        .shadow_2xl()
                        .child(render_cover_art(cover, cover_sz, 22.))
                        .child(
                            div()
                                .absolute()
                                .inset_0()
                                .rounded(px(22.))
                                .border_1()
                                .border_color(rgba(0xFFFFFF28)),
                        ),
                ),
        )
        .child(
            // Title + interactive artist / album line
            v_flex()
                .w_full()
                .min_w_0()
                .gap(px(5.))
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
                .child(
                    h_flex()
                        .w_full()
                        .min_w_0()
                        .items_center()
                        .gap(px(5.))
                        .when_some(track, |el, t| {
                            let artist_click = t.artist.clone();
                            el.child(
                                div()
                                    .id("full-artist-btn")
                                    .cursor_pointer()
                                    .min_w_0()
                                    .overflow_hidden()
                                    .whitespace_nowrap()
                                    .truncate()
                                    .ml(px(-6.))
                                    .px(px(6.))
                                    .py(px(2.))
                                    .rounded(px(7.))
                                    .text_size(px(13.5))
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(rgba(0xFFFFFFBB))
                                    .hover(|s| {
                                        s.bg(rgba(0xFFFFFF18)).text_color(rgb(0xFFFFFF))
                                    })
                                    .on_click(cx.listener(move |this, _, window, cx| {
                                        this.click_artist_label(&artist_click, window, cx);
                                    }))
                                    .child(if t.artist.trim().is_empty() {
                                        "未知歌手".to_string()
                                    } else {
                                        t.artist.clone()
                                    }),
                            )
                            .when(!t.album.trim().is_empty(), |el| {
                                el.child(
                                    div()
                                        .min_w_0()
                                        .overflow_hidden()
                                        .whitespace_nowrap()
                                        .truncate()
                                        .text_size(px(13.))
                                        .text_color(rgba(0xFFFFFF5E))
                                        .child(format!("· {}", t.album)),
                                )
                            })
                        })
                        .when(track.is_none(), |el| {
                            el.child(
                                div()
                                    .text_size(px(13.))
                                    .text_color(rgba(0xFFFFFF70))
                                    .child("请从本地音乐或歌单选择曲目"),
                            )
                        }),
                ),
        )
        .child(
            // Quality / source pill + offline state hint
            h_flex()
                .w_full()
                .items_center()
                .justify_between()
                .gap(px(8.))
                .child(
                    div()
                        .id("full-quality-pill")
                        .cursor_pointer()
                        .flex()
                        .items_center()
                        .gap(px(5.))
                        .px(px(10.))
                        .py(px(5.))
                        .rounded(px(99.))
                        .bg(rgba(0xFFFFFF14))
                        .border_1()
                        .border_color(rgba(0xFFFFFF24))
                        .hover(|s| {
                            s.bg(rgba(0xFFFFFF26)).border_color(rgba(0xFFFFFF3D))
                        })
                        .text_size(px(11.5))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(rgba(0xFFFFFFDD))
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.quality_sheet_open = !this.quality_sheet_open;
                            this.sleep_timer_open = false;
                            cx.notify();
                        }))
                        .child(
                            Icon::new(IconName::SlidersHorizontal)
                                .size(px(12.5))
                                .text_color(rgba(0xFFFFFFCC)),
                        )
                        .child(quality_pill_text)
                        .child(
                            Icon::new(IconName::ChevronDown)
                                .size(px(12.))
                                .text_color(rgba(0xFFFFFF99)),
                        ),
                )
                .when_some(download_hint, |el, (hint, color)| {
                    el.child(
                        h_flex()
                            .flex_shrink_0()
                            .items_center()
                            .gap(px(4.))
                            .when(downloaded.is_some(), |el| {
                                el.child(
                                    Icon::new(IconName::CircleCheck)
                                        .size(px(12.))
                                        .text_color(rgb(0x34D399)),
                                )
                            })
                            .child(
                                div()
                                    .text_size(px(10.5))
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(color)
                                    .child(hint),
                            ),
                    )
                }),
        )
        .child(
            // Quick action strip
            h_flex()
                .w_full()
                .items_center()
                .justify_between()
                .child(quick_action_button(
                    "full-act-fav",
                    IconName::Heart,
                    if is_fav {
                        rgb(0xFB7185)
                    } else {
                        rgba(0xFFFFFFD0)
                    },
                    is_fav,
                    |this, _, _, cx| this.toggle_current_favorite(cx),
                    cx,
                ))
                .child(quick_action_button(
                    "full-act-playlist",
                    IconName::ListPlus,
                    rgba(0xFFFFFFD0),
                    false,
                    move |this, _, _, cx| match playlist_track.clone() {
                        Some(t) => this.open_playlist_picker(vec![t], cx),
                        None => this.show_toast("请先播放一首歌曲", cx),
                    },
                    cx,
                ))
                .child(quick_action_button(
                    "full-act-download",
                    if downloaded.is_some() {
                        IconName::CircleCheck
                    } else {
                        IconName::Download
                    },
                    if downloaded.is_some() {
                        rgb(0x34D399)
                    } else {
                        rgba(0xFFFFFFD0)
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
                ))
                .child(quick_action_button(
                    "full-act-karaoke",
                    IconName::MicVocal,
                    rgba(0xFFFFFFD0),
                    false,
                    move |this, _, _, cx| match karaoke_track.clone() {
                        Some(t) => this.open_karaoke_for_track(t, cx),
                        None => this.show_toast("请先播放一首歌曲", cx),
                    },
                    cx,
                ))
                .child(quick_action_button(
                    "full-act-desktop-lyrics",
                    IconName::AudioLines,
                    if desktop_lyrics_on {
                        rgb(0x7DD3FC)
                    } else {
                        rgba(0xFFFFFFD0)
                    },
                    desktop_lyrics_on,
                    |this, _, _, cx| {
                        this.toggle_desktop_lyrics(cx);
                    },
                    cx,
                )),
        )
        .child(
            // Scrub slider + timestamps
            v_flex()
                .w_full()
                .gap(px(6.))
                .child(Slider::new(app.seek_slider()))
                .child(
                    h_flex()
                        .w_full()
                        .justify_between()
                        .text_size(px(11.5))
                        .text_color(rgba(0xFFFFFF80))
                        .child(Track::format_duration(snap.position_ms))
                        .child(Track::format_duration(snap.duration_ms)),
                ),
        )
        .child(
            // Transport controls
            h_flex()
                .w_full()
                .items_center()
                .justify_center()
                .gap(px(if compact { 14. } else { 20. }))
                .child(
                    div()
                        .id("full-mode")
                        .cursor_pointer()
                        .size(px(36.))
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
                                .size(px(17.))
                                .text_color(rgba(0xFFFFFFB3)),
                        ),
                )
                .child(
                    div()
                        .id("full-prev")
                        .cursor_pointer()
                        .size(px(42.))
                        .rounded(px(99.))
                        .hover(|s| s.bg(rgba(0xFFFFFF18)))
                        .flex()
                        .items_center()
                        .justify_center()
                        .on_click(cx.listener(|this, _, window, cx| {
                            this.play_prev(window, cx);
                        }))
                        .child(
                            Icon::new(IconName::SkipBack)
                                .size(px(21.))
                                .text_color(rgb(0xFFFFFF)),
                        ),
                )
                .child(
                    div()
                        .id("full-play-pause")
                        .cursor_pointer()
                        .size(px(54.))
                        .rounded(px(99.))
                        .bg(rgb(0xFFFFFF))
                        .shadow(vec![
                            BoxShadow::new(px(0.), px(8.), rgba(0xFFFFFF59).into())
                                .blur_radius(px(26.)),
                        ])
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
                            .size(px(23.))
                            .text_color(rgb(0x0B0C10)),
                        ),
                )
                .child(
                    div()
                        .id("full-next")
                        .cursor_pointer()
                        .size(px(42.))
                        .rounded(px(99.))
                        .hover(|s| s.bg(rgba(0xFFFFFF18)))
                        .flex()
                        .items_center()
                        .justify_center()
                        .on_click(cx.listener(|this, _, window, cx| {
                            this.play_next(window, cx);
                        }))
                        .child(
                            Icon::new(IconName::SkipForward)
                                .size(px(21.))
                                .text_color(rgb(0xFFFFFF)),
                        ),
                ),
        )
        .child(
            // Mute + volume slider row
            h_flex()
                .w_full()
                .items_center()
                .gap(px(8.))
                .child(
                    div()
                        .id("full-mute")
                        .cursor_pointer()
                        .size(px(30.))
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
                            .size(px(16.))
                            .text_color(rgba(0xFFFFFFB8)),
                        ),
                )
                .child(div().flex_1().min_w_0().child(Slider::new(app.volume_slider())))
                .child(
                    div()
                        .w(px(38.))
                        .text_size(px(11.))
                        .text_color(rgba(0xFFFFFF80))
                        .child(format!("{}%", (volume * 100.0).round() as i32)),
                ),
        )
}

fn render_lyrics_tab(app: &LxPureApp, cx: &mut Context<LxPureApp>) -> AnyElement {
    let lyrics = app.current_lyrics();
    if lyrics.lines.is_empty() {
        return v_flex()
            .flex_1()
            .min_w_0()
            .h_full()
            .min_h_0()
            .items_center()
            .justify_center()
            .gap(px(10.))
            .child(
                div()
                    .size(px(74.))
                    .rounded(px(99.))
                    .bg(rgba(0xFFFFFF0A))
                    .border_1()
                    .border_color(rgba(0xFFFFFF14))
                    .flex()
                    .items_center()
                    .justify_center()
                    .child(
                        Icon::new(IconName::AudioLines)
                            .size(px(32.))
                            .text_color(rgba(0xFFFFFF44)),
                    ),
            )
            .child(
                div()
                    .text_size(px(17.))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(rgba(0xFFFFFFAA))
                    .child("纯音乐 / 暂无歌词"),
            )
            .child(
                div()
                    .text_size(px(12.5))
                    .text_color(rgba(0xFFFFFF5C))
                    .child("支持在线自动匹配，或放置同目录同名 .lrc 文件逐句 / 逐字同步"),
            )
            .into_any_element();
    }

    let eff_pos = app.effective_lyric_position_ms();
    let active_idx = lyrics.active_index_at(eff_pos);
    let font_scale = app.lyric_font_scale();
    let align_center = app.lyric_align_center();
    let show_translation = app.show_translation_lyrics();
    let has_translation = lyrics.has_translation;
    let manual_paused = app.is_lyric_manual_paused();
    let offset_ms = app.current_lyric_offset_ms();

    let active_size = match font_scale {
        0 => 22.,
        1 => 26.,
        _ => 30.,
    };
    let inactive_size = match font_scale {
        0 => 17.,
        1 => 19.,
        _ => 21.,
    };
    let row_h = match (show_translation && has_translation, font_scale) {
        (true, 2) => 104.,
        (true, 1) => 88.,
        (true, _) => 78.,
        (false, 2) => 88.,
        (false, 1) => 72.,
        (false, _) => 64.,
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
                let dist = active_idx.map_or(usize::MAX, |a| a.abs_diff(idx));
                let row_text_color = if is_active {
                    rgb(0xFFFFFF)
                } else if dist == 1 {
                    rgba(0xFFFFFF88)
                } else if dist == 2 {
                    rgba(0xFFFFFF58)
                } else {
                    rgba(0xFFFFFF38)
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
                        .font_weight(if is_active {
                            FontWeight::BOLD
                        } else {
                            FontWeight::MEDIUM
                        })
                        .text_color(if is_active {
                            rgb(0xFFFFFF)
                        } else {
                            row_text_color
                        })
                        .when(!is_active, |el| {
                            el.group_hover(group_name.clone(), |s| {
                                s.text_color(rgba(0xFFFFFFBB))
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
                            .text_size(px(if is_active { 14.5 } else { 12.5 }))
                            .text_color(if is_active {
                                rgba(0xFFFFFFB8)
                            } else {
                                rgba(0xFFFFFF4D)
                            })
                            .when(!is_active, |el| {
                                el.group_hover(group_name.clone(), |s| {
                                    s.text_color(rgba(0xFFFFFF88))
                                })
                            })
                            .child(tr.clone())
                            .into_any_element()
                    })
                } else {
                    None
                };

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
                        .rounded(px(16.))
                        .overflow_hidden()
                        .cursor_pointer()
                        .when(is_active, |el| {
                            el.bg(rgba(0xFFFFFF10))
                                .border_1()
                                .border_color(rgba(0xFFFFFF1A))
                        })
                        .when(!is_active, |el| el.hover(|s| s.bg(rgba(0xFFFFFF0A))))
                        .on_click(cx.listener(move |this, _, window, cx| {
                            this.seek_to_ms(time_ms, window, cx);
                            this.return_to_active_lyric(cx);
                        }))
                        .child(
                            div()
                                .w(px(38.))
                                .flex_shrink_0()
                                .text_size(px(10.5))
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(rgba(0xFFFFFF99))
                                .opacity(0.)
                                .group_hover(group_name.clone(), |s| s.opacity(1.))
                                .child(Track::format_duration(line.time_ms)),
                        )
                        .child(
                            v_flex()
                                .flex_1()
                                .min_w_0()
                                .gap(px(3.))
                                .child(main_line)
                                .when_some(translation_el, |el, t| el.child(t)),
                        )
                        .when(align_center, |el| {
                            el.child(div().w(px(38.)).flex_shrink_0())
                        }),
                );
            }
            out
        }),
    )
    .track_scroll(&app.lyric_scroll)
    .on_scroll(cx.listener(|this, _, _, cx| {
        this.on_lyric_manual_scroll(cx);
    }))
    .size_full();

    let font_label = match font_scale {
        0 => "小",
        1 => "中",
        _ => "大",
    };
    let offset_label = format!("{:+.1}s", offset_ms as f64 / 1000.0);

    v_flex()
        .flex_1()
        .min_w_0()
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
                .child(lyrics_list)
                .when(manual_paused, |el| {
                    el.child(
                        div()
                            .id("full-lyric-return-active")
                            .absolute()
                            .right(px(14.))
                            .bottom(px(14.))
                            .cursor_pointer()
                            .px(px(12.))
                            .py(px(6.))
                            .rounded(px(99.))
                            .bg(rgba(0x0B0D14D9))
                            .border_1()
                            .border_color(rgba(0xFFFFFF33))
                            .shadow_lg()
                            .hover(|s| {
                                s.bg(rgba(0x1E2332F2)).border_color(rgba(0xFFFFFF55))
                            })
                            .flex()
                            .items_center()
                            .gap(px(6.))
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.return_to_active_lyric(cx);
                            }))
                            .child(
                                Icon::new(IconName::LocateFixed)
                                    .size(px(13.))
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
        .child(
            // Compact glass lyrics toolbar
            h_flex()
                .w_full()
                .flex_shrink_0()
                .items_center()
                .justify_between()
                .gap(px(8.))
                .px(px(10.))
                .py(px(7.))
                .rounded(px(18.))
                .bg(rgba(0xFFFFFF0D))
                .border_1()
                .border_color(rgba(0xFFFFFF1A))
                .child(
                    h_flex()
                        .items_center()
                        .gap(px(5.))
                        .child(lyric_tool_button(
                            "full-lyric-trans",
                            "译".to_string(),
                            show_translation,
                            |this, _, _, cx| this.toggle_translation_lyrics(cx),
                            cx,
                        ))
                        .child(lyric_tool_button(
                            "full-lyric-font",
                            format!("字号 {font_label}"),
                            false,
                            |this, _, _, cx| this.cycle_lyric_font_scale(cx),
                            cx,
                        ))
                        .child(lyric_tool_button(
                            "full-lyric-align",
                            if align_center {
                                "居中".to_string()
                            } else {
                                "左对齐".to_string()
                            },
                            align_center,
                            |this, _, _, cx| this.toggle_lyric_align(cx),
                            cx,
                        )),
                )
                .child(
                    h_flex()
                        .items_center()
                        .gap(px(8.))
                        .child(
                            h_flex()
                                .items_center()
                                .gap(px(1.))
                                .px(px(3.))
                                .py(px(2.))
                                .rounded(px(99.))
                                .bg(rgba(0xFFFFFF0A))
                                .border_1()
                                .border_color(rgba(0xFFFFFF14))
                                .child(lyric_offset_step_button(
                                    "full-lyric-offset-minus",
                                    "-0.5s",
                                    -500,
                                    cx,
                                ))
                                .child(
                                    div()
                                        .id("full-lyric-offset-reset")
                                        .flex_shrink_0()
                                        .cursor_pointer()
                                        .px(px(8.))
                                        .py(px(4.))
                                        .rounded(px(99.))
                                        .text_size(px(11.))
                                        .font_weight(FontWeight::SEMIBOLD)
                                        .text_color(if offset_ms == 0 {
                                            rgba(0xFFFFFFB8)
                                        } else {
                                            rgb(0x93C5FD)
                                        })
                                        .hover(|s| s.bg(rgba(0xFFFFFF18)))
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            this.reset_lyric_offset(cx);
                                        }))
                                        .child(offset_label),
                                )
                                .child(lyric_offset_step_button(
                                    "full-lyric-offset-plus",
                                    "+0.5s",
                                    500,
                                    cx,
                                )),
                        )
                        .child(lyric_tool_button(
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

fn info_row(label: &'static str, value: String, value_color: Rgba) -> impl IntoElement {
    h_flex()
        .w_full()
        .items_center()
        .justify_between()
        .gap(px(14.))
        .child(
            div()
                .flex_shrink_0()
                .text_size(px(12.))
                .text_color(rgba(0xFFFFFF73))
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
                .text_size(px(12.5))
                .font_weight(FontWeight::MEDIUM)
                .text_color(value_color)
                .child(value),
        )
}

fn render_info_tab(app: &LxPureApp, cx: &mut Context<LxPureApp>) -> AnyElement {
    let Some(track) = app.snapshot().current_track.as_ref() else {
        return v_flex()
            .flex_1()
            .min_w_0()
            .h_full()
            .min_h_0()
            .items_center()
            .justify_center()
            .gap(px(10.))
            .child(
                div()
                    .size(px(64.))
                    .rounded(px(99.))
                    .bg(rgba(0xFFFFFF0A))
                    .border_1()
                    .border_color(rgba(0xFFFFFF14))
                    .flex()
                    .items_center()
                    .justify_center()
                    .child(
                        Icon::new(IconName::Info)
                            .size(px(28.))
                            .text_color(rgba(0xFFFFFF3D)),
                    ),
            )
            .child(
                div()
                    .text_size(px(14.))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(rgba(0xFFFFFF99))
                    .child("暂无歌曲信息"),
            )
            .child(
                div()
                    .text_size(px(12.))
                    .text_color(rgba(0xFFFFFF55))
                    .child("播放任意曲目后可在这里查看制作人员与音频信息"),
            )
            .into_any_element();
    };

    let lyrics = app.current_lyrics();
    let artists = split_artists(&track.artist);
    let credits = extract_lyric_credits(&lyrics.lines);
    let downloaded = app.downloaded_quality(&track.id);
    let pref_q = app.library.preferred_quality;
    let cover = app.resolved_cover_for(track);

    let mut cards = v_flex().w_full().gap(px(12.));

    // --- Artists card ---
    let mut artists_card = glass_card().child(section_header(IconName::User, "歌手"));
    if artists.is_empty() {
        artists_card = artists_card.child(
            div()
                .text_size(px(12.5))
                .text_color(rgba(0xFFFFFF70))
                .child("未知歌手"),
        );
    } else {
        for (i, artist) in artists.iter().enumerate() {
            let display_name = artist.clone();
            let click_name = artist.clone();
            let avatar_char = display_name
                .chars()
                .next()
                .map(|c| c.to_uppercase().to_string())
                .unwrap_or_else(|| "♪".to_string());
            artists_card = artists_card.child(
                h_flex()
                    .id(SharedString::from(format!("full-info-artist-{i}")))
                    .w_full()
                    .cursor_pointer()
                    .items_center()
                    .justify_between()
                    .gap(px(10.))
                    .px(px(11.))
                    .py(px(9.))
                    .rounded(px(13.))
                    .bg(rgba(0xFFFFFF0A))
                    .border_1()
                    .border_color(rgba(0xFFFFFF16))
                    .hover(|s| {
                        s.bg(rgba(0xFFFFFF18)).border_color(rgba(0xFFFFFF30))
                    })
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
                                    .size(px(32.))
                                    .flex_shrink_0()
                                    .rounded(px(99.))
                                    .bg(rgba(0xFFFFFF16))
                                    .border_1()
                                    .border_color(rgba(0xFFFFFF22))
                                    .flex()
                                    .items_center()
                                    .justify_center()
                                    .text_size(px(13.))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(rgb(0xFFFFFF))
                                    .child(avatar_char),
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
                                            .text_size(px(13.))
                                            .font_weight(FontWeight::SEMIBOLD)
                                            .text_color(rgb(0xFFFFFF))
                                            .child(display_name),
                                    )
                                    .child(
                                        div()
                                            .text_size(px(11.))
                                            .text_color(rgba(0xFFFFFF66))
                                            .child("点击搜索该歌手全部歌曲 →"),
                                    ),
                            ),
                    )
                    .child(
                        Icon::new(IconName::Search)
                            .size(px(14.))
                            .text_color(rgba(0xFFFFFF88)),
                    ),
            );
        }
    }
    cards = cards.child(artists_card);

    // --- Album & audio info card ---
    let album_name = if track.album.trim().is_empty() {
        "未知专辑".to_string()
    } else {
        track.album.clone()
    };
    let quality_value = match track.format_badge.as_deref() {
        Some(badge) if !badge.trim().is_empty() => {
            format!("{badge} · 偏好 {}", pref_q.downloaded_label())
        }
        _ => format!("偏好 {}", pref_q.label()),
    };
    let alternate_text = match track.alternates.len() {
        0 => "无备选音源".to_string(),
        n => format!("{n} 个备选音源"),
    };
    let duration_text = Track::format_duration(track.duration_ms);
    let is_local = track.source == MusicSource::Local || track.local_path.is_some();
    let (offline_text, offline_color) = match downloaded {
        Some(q) => (format!("已离线下载 · {}", q.downloaded_label()), rgb(0x6EE7B7)),
        None if is_local => ("本地文件".to_string(), rgb(0x7DD3FC)),
        None => ("在线流媒体".to_string(), rgba(0xFFFFFFCC)),
    };

    let mut info_card = glass_card().child(section_header(IconName::Album, "专辑与音频信息"));
    info_card = info_card.child(
        h_flex()
            .w_full()
            .items_center()
            .gap(px(12.))
            .pb(px(2.))
            .child(render_cover_art(cover.as_deref(), 58., 13.))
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
                            .text_size(px(14.5))
                            .font_weight(FontWeight::BOLD)
                            .text_color(rgb(0xFFFFFF))
                            .child(track.title.clone()),
                    )
                    .child(
                        div()
                            .w_full()
                            .overflow_hidden()
                            .whitespace_nowrap()
                            .truncate()
                            .text_size(px(11.5))
                            .text_color(rgba(0xFFFFFF70))
                            .child(if track.album.trim().is_empty() {
                                track.artist.clone()
                            } else {
                                format!("{} · {}", track.artist, track.album)
                            }),
                    ),
            ),
    );
    info_card = info_card
        .child(div().w_full().h(px(1.)).bg(rgba(0xFFFFFF12)))
        .child(info_row("专辑", album_name, rgba(0xFFFFFFE6)))
        .child(info_row(
            "音源平台",
            track.source.display_name().to_string(),
            rgba(0xFFFFFFE6),
        ))
        .child(info_row("当前音质", quality_value, rgb(0x7DD3FC)))
        .child(info_row("备选音源", alternate_text, rgba(0xFFFFFFE6)))
        .child(info_row("时长", duration_text, rgba(0xFFFFFFE6)))
        .child(info_row("离线状态", offline_text, offline_color));
    cards = cards.child(info_card);

    // --- Production credits card (from leading lyric lines) ---
    if !credits.is_empty() {
        let mut credits_card =
            glass_card().child(section_header(IconName::Sparkles, "制作人员 Credits"));
        let mut grid = v_flex().w_full().gap(px(8.));
        for chunk in credits.chunks(2) {
            let mut row = h_flex().w_full().items_start().gap(px(8.));
            for (key, value) in chunk {
                row = row.child(
                    v_flex()
                        .flex_1()
                        .min_w_0()
                        .gap(px(2.))
                        .px(px(11.))
                        .py(px(8.))
                        .rounded(px(12.))
                        .bg(rgba(0xFFFFFF0A))
                        .border_1()
                        .border_color(rgba(0xFFFFFF14))
                        .child(
                            div()
                                .text_size(px(10.5))
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(rgba(0xFFFFFF61))
                                .child(key.clone()),
                        )
                        .child(
                            div()
                                .text_size(px(12.5))
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(rgba(0xFFFFFFE6))
                                .child(value.clone()),
                        ),
                );
            }
            if chunk.len() == 1 {
                row = row.child(div().flex_1());
            }
            grid = grid.child(row);
        }
        credits_card = credits_card.child(grid);
        cards = cards.child(credits_card);
    }

    v_flex()
        .flex_1()
        .min_w_0()
        .h_full()
        .min_h_0()
        .child(
            div()
                .id("full-info-scroll")
                .flex_1()
                .min_h_0()
                .w_full()
                .overflow_y_scroll()
                .pr(px(4.))
                .child(cards),
        )
        .into_any_element()
}

fn render_queue_tab(app: &LxPureApp, cx: &mut Context<LxPureApp>) -> AnyElement {
    let queue = Arc::new(app.play_queue_snapshot());
    let queue_len = queue.len();
    let has_tracks = queue_len > 0;

    let header = h_flex()
        .w_full()
        .items_center()
        .justify_between()
        .gap(px(10.))
        .pb(px(4.))
        .child(
            v_flex()
                .min_w_0()
                .gap(px(2.))
                .child(
                    h_flex()
                        .items_center()
                        .gap(px(8.))
                        .child(
                            div()
                                .text_size(px(15.))
                                .font_weight(FontWeight::BOLD)
                                .text_color(rgb(0xFFFFFF))
                                .child(format!("当前播放队列 ({queue_len} 首)")),
                        )
                        .when(!has_tracks, |el| {
                            el.child(
                                div()
                                    .px(px(7.))
                                    .py(px(2.))
                                    .rounded(px(99.))
                                    .bg(rgba(0xFFFFFF14))
                                    .text_size(px(10.5))
                                    .text_color(rgba(0xFFFFFF70))
                                    .child("空"),
                            )
                        }),
                )
                .child(
                    div()
                        .text_size(px(11.5))
                        .text_color(rgba(0xFFFFFF61))
                        .child("点击任意曲目立即切换播放，支持滚轮快速浏览"),
                ),
        )
        .child(
            h_flex()
                .flex_shrink_0()
                .items_center()
                .gap(px(8.))
                .child(
                    div()
                        .id("full-queue-locate")
                        .cursor_pointer()
                        .px(px(11.))
                        .py(px(6.))
                        .rounded(px(99.))
                        .bg(rgba(0xFFFFFF14))
                        .border_1()
                        .border_color(rgba(0xFFFFFF22))
                        .hover(|s| s.bg(rgba(0xFFFFFF24)))
                        .flex()
                        .items_center()
                        .gap(px(5.))
                        .text_size(px(11.5))
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(rgba(0xFFFFFFD9))
                        .on_click(cx.listener(|this, _, _, cx| {
                            if let Some(idx) = this.snapshot.current_index {
                                this.queue_list_scroll
                                    .scroll_to_item(idx, ScrollStrategy::Center);
                                cx.notify();
                            } else {
                                this.show_toast("当前没有正在播放的歌曲", cx);
                            }
                        }))
                        .child(
                            Icon::new(IconName::LocateFixed)
                                .size(px(13.))
                                .text_color(rgba(0xFFFFFFCC)),
                        )
                        .child("定位当前"),
                )
                .child(
                    div()
                        .id("full-queue-clear")
                        .cursor_pointer()
                        .px(px(11.))
                        .py(px(6.))
                        .rounded(px(99.))
                        .bg(rgba(0xE11D4824))
                        .border_1()
                        .border_color(rgba(0xF43F5E4D))
                        .hover(|s| {
                            s.bg(rgba(0xE11D4840)).border_color(rgba(0xFB718588))
                        })
                        .flex()
                        .items_center()
                        .gap(px(5.))
                        .text_size(px(11.5))
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(rgb(0xFCA5A5))
                        .on_click(cx.listener(|this, _, _, cx| {
                            if this.play_queue_snapshot().is_empty() {
                                this.show_toast("播放队列已为空", cx);
                            } else {
                                this.request_confirm(
                                    "清空播放队列",
                                    "确定清空当前播放队列吗？正在播放的曲目不会中断，但之后将无法继续切歌。",
                                    "确认清空",
                                    ConfirmAction::ClearPlaybackQueue,
                                    cx,
                                );
                            }
                        }))
                        .child(
                            Icon::new(IconName::Trash)
                                .size(px(13.))
                                .text_color(rgb(0xFCA5A5)),
                        )
                        .child("清空队列"),
                ),
        );

    let body: AnyElement = if !has_tracks {
        v_flex()
            .flex_1()
            .min_h_0()
            .w_full()
            .items_center()
            .justify_center()
            .gap(px(10.))
            .child(
                div()
                    .size(px(64.))
                    .rounded(px(99.))
                    .bg(rgba(0xFFFFFF0A))
                    .border_1()
                    .border_color(rgba(0xFFFFFF14))
                    .flex()
                    .items_center()
                    .justify_center()
                    .child(
                        Icon::new(IconName::ListMusic)
                            .size(px(28.))
                            .text_color(rgba(0xFFFFFF3D)),
                    ),
            )
            .child(
                div()
                    .text_size(px(14.))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(rgba(0xFFFFFF99))
                    .child("播放队列为空"),
            )
            .child(
                div()
                    .text_size(px(12.))
                    .text_color(rgba(0xFFFFFF55))
                    .child("从音乐库或歌单点击任意歌曲即可加入队列"),
            )
            .into_any_element()
    } else {
        let list_arc = Arc::clone(&queue);
        uniform_list(
            "full-queue-uniform",
            queue_len,
            cx.processor(move |this, range: std::ops::Range<usize>, _window, cx| {
                let end = range.end.min(list_arc.len());
                let start = range.start.min(end);
                this.ensure_visible_covers(&list_arc[start..end], cx);
                let cur_idx = this.snapshot.current_index;
                let mut out = Vec::with_capacity(end - start);
                for idx in start..end {
                    let track = &list_arc[idx];
                    let active = cur_idx == Some(idx);
                    let q_arc = Arc::clone(&list_arc);
                    let cover = this.resolved_cover_for(track);
                    let row = h_flex()
                        .id(SharedString::from(format!("full-queue-item-{idx}")))
                        .w_full()
                        .h_full()
                        .cursor_pointer()
                        .items_center()
                        .gap(px(11.))
                        .px(px(11.))
                        .rounded(px(13.))
                        .when(active, |el| {
                            el.bg(rgba(0x38BDF824))
                                .border_1()
                                .border_color(rgba(0x38BDF855))
                        })
                        .when(!active, |el| {
                            el.bg(rgba(0xFFFFFF08))
                                .border_1()
                                .border_color(rgba(0xFFFFFF10))
                                .hover(|s| {
                                    s.bg(rgba(0xFFFFFF16))
                                        .border_color(rgba(0xFFFFFF24))
                                })
                        })
                        .on_click(cx.listener(move |this, _, window, cx| {
                            this.play_tracks((*q_arc).clone(), idx, window, cx);
                        }))
                        .child(render_cover_art(cover.as_deref(), 42., 9.))
                        .child(
                            v_flex()
                                .flex_1()
                                .min_w_0()
                                .gap(px(2.))
                                .child(
                                    h_flex()
                                        .w_full()
                                        .min_w_0()
                                        .items_center()
                                        .gap(px(6.))
                                        .when(active, |el| {
                                            el.child(
                                                Icon::new(IconName::AudioLines)
                                                    .size(px(13.))
                                                    .text_color(rgb(0x7DD3FC)),
                                            )
                                        })
                                        .child(
                                            div()
                                                .flex_1()
                                                .min_w_0()
                                                .overflow_hidden()
                                                .whitespace_nowrap()
                                                .truncate()
                                                .text_size(px(13.))
                                                .font_weight(if active {
                                                    FontWeight::SEMIBOLD
                                                } else {
                                                    FontWeight::MEDIUM
                                                })
                                                .text_color(if active {
                                                    rgb(0x7DD3FC)
                                                } else {
                                                    rgb(0xFFFFFF)
                                                })
                                                .child(track.title.clone()),
                                        ),
                                )
                                .child(
                                    div()
                                        .w_full()
                                        .overflow_hidden()
                                        .whitespace_nowrap()
                                        .truncate()
                                        .text_size(px(11.))
                                        .text_color(if active {
                                            rgba(0x7DD3FCCC)
                                        } else {
                                            rgba(0xFFFFFF70)
                                        })
                                        .child(if track.album.trim().is_empty() {
                                            track.artist.clone()
                                        } else {
                                            format!("{} · {}", track.artist, track.album)
                                        }),
                                ),
                        )
                        .when_some(track.format_badge.as_ref(), |el, badge| {
                            el.child(
                                div()
                                    .flex_shrink_0()
                                    .px(px(6.))
                                    .py(px(2.))
                                    .rounded(px(5.))
                                    .bg(rgba(0xFFFFFF14))
                                    .border_1()
                                    .border_color(rgba(0xFFFFFF1F))
                                    .text_size(px(9.5))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(rgba(0xFFFFFF99))
                                    .child(badge.clone()),
                            )
                        })
                        .child(
                            div()
                                .flex_shrink_0()
                                .w(px(38.))
                                .text_right()
                                .text_size(px(11.))
                                .text_color(if active {
                                    rgba(0x7DD3FCCC)
                                } else {
                                    rgba(0xFFFFFF70)
                                })
                                .child(Track::format_duration(track.duration_ms)),
                        );
                    out.push(
                        div()
                            .w_full()
                            .h(px(68.))
                            .px(px(2.))
                            .py(px(3.))
                            .child(row.h_full()),
                    );
                }
                out
            }),
        )
        .track_scroll(&app.queue_list_scroll)
        .flex_1()
        .min_h_0()
        .w_full()
        .into_any_element()
    };

    v_flex()
        .flex_1()
        .min_w_0()
        .h_full()
        .min_h_0()
        .gap(px(8.))
        .child(header)
        .child(body)
        .into_any_element()
}

fn render_quality_overlay(app: &LxPureApp, cx: &mut Context<LxPureApp>) -> AnyElement {
    let active_q = app.library.preferred_quality;
    let mut options = v_flex().w_full().gap(px(7.));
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
                .id(SharedString::from(format!(
                    "full-quality-opt-{}",
                    q.lx_type()
                )))
                .w_full()
                .cursor_pointer()
                .items_center()
                .justify_between()
                .gap(px(10.))
                .px(px(13.))
                .py(px(10.))
                .rounded(px(13.))
                .border_1()
                .border_color(if active {
                    rgba(0x38BDF866)
                } else {
                    rgba(0xFFFFFF14)
                })
                .bg(if active {
                    rgba(0x38BDF826)
                } else {
                    rgba(0xFFFFFF08)
                })
                .when(!active, |el| {
                    el.hover(|s| s.bg(rgba(0xFFFFFF16)).border_color(rgba(0xFFFFFF2B)))
                })
                .on_click(cx.listener(move |this, _, window, cx| {
                    this.switch_current_track_quality(q, window, cx);
                }))
                .child(
                    h_flex()
                        .flex_1()
                        .min_w_0()
                        .items_center()
                        .gap(px(11.))
                        .child(
                            div()
                                .size(px(32.))
                                .flex_shrink_0()
                                .rounded(px(99.))
                                .bg(if active {
                                    rgba(0x38BDF833)
                                } else {
                                    rgba(0xFFFFFF12)
                                })
                                .flex()
                                .items_center()
                                .justify_center()
                                .child(
                                    Icon::new(if active {
                                        IconName::CircleCheck
                                    } else {
                                        IconName::Disc3
                                    })
                                    .size(px(15.))
                                    .text_color(if active {
                                        rgb(0x7DD3FC)
                                    } else {
                                        rgba(0xFFFFFF99)
                                    }),
                                ),
                        )
                        .child(
                            v_flex()
                                .flex_1()
                                .min_w_0()
                                .gap(px(2.))
                                .child(
                                    div()
                                        .text_size(px(13.))
                                        .font_weight(FontWeight::SEMIBOLD)
                                        .text_color(if active {
                                            rgb(0xFFFFFF)
                                        } else {
                                            rgba(0xFFFFFFDD)
                                        })
                                        .child(q.label()),
                                )
                                .child(
                                    div()
                                        .text_size(px(11.))
                                        .text_color(rgba(0xFFFFFF66))
                                        .child(desc),
                                ),
                        ),
                )
                .when(active, |el| {
                    el.child(
                        div()
                            .flex_shrink_0()
                            .px(px(8.))
                            .py(px(3.))
                            .rounded(px(99.))
                            .bg(rgba(0x38BDF833))
                            .text_size(px(10.5))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(rgb(0x7DD3FC))
                            .child("当前"),
                    )
                }),
        );
    }

    let card = v_flex()
        .id("full-quality-sheet")
        .w(px(430.))
        .p(px(20.))
        .rounded(px(22.))
        .bg(rgba(0x0D1018F5))
        .border_1()
        .border_color(rgba(0xFFFFFF26))
        .shadow(vec![
            BoxShadow::new(px(0.), px(26.), rgba(0x000000B8).into())
                .blur_radius(px(70.)),
        ])
        .gap(px(12.))
        .on_mouse_down(MouseButton::Left, |_, _, cx| {
            cx.stop_propagation();
        })
        .child(
            h_flex()
                .w_full()
                .items_start()
                .justify_between()
                .gap(px(12.))
                .child(
                    v_flex()
                        .flex_1()
                        .min_w_0()
                        .gap(px(3.))
                        .child(
                            h_flex()
                                .items_center()
                                .gap(px(8.))
                                .child(
                                    Icon::new(IconName::SlidersHorizontal)
                                        .size(px(16.))
                                        .text_color(rgb(0x7DD3FC)),
                                )
                                .child(
                                    div()
                                        .text_size(px(16.))
                                        .font_weight(FontWeight::BOLD)
                                        .text_color(rgb(0xFFFFFF))
                                        .child("音质与音源"),
                                ),
                        )
                        .child(
                            div()
                                .text_size(px(11.5))
                                .text_color(rgba(0xFFFFFF66))
                                .child("切换当前曲目的音质偏好，或自动切换备选平台重新解析"),
                        ),
                )
                .child(
                    div()
                        .id("full-quality-sheet-close")
                        .flex_shrink_0()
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
                        .child(
                            Icon::new(IconName::X)
                                .size(px(14.))
                                .text_color(rgba(0xFFFFFFB3)),
                        ),
                ),
        )
        .child(options)
        .child(div().w_full().h(px(1.)).bg(rgba(0xFFFFFF14)))
        .child(
            h_flex()
                .id("full-quality-retry")
                .w_full()
                .cursor_pointer()
                .items_center()
                .justify_between()
                .gap(px(10.))
                .px(px(13.))
                .py(px(11.))
                .rounded(px(14.))
                .bg(rgba(0xFFFFFF12))
                .border_1()
                .border_color(rgba(0xFFFFFF22))
                .hover(|s| {
                    s.bg(rgba(0xFFFFFF20)).border_color(rgba(0xFFFFFF38))
                })
                .on_click(cx.listener(|this, _, window, cx| {
                    this.retry_current_track_alternate_source(window, cx);
                }))
                .child(
                    h_flex()
                        .flex_1()
                        .min_w_0()
                        .items_center()
                        .gap(px(10.))
                        .child(
                            div()
                                .size(px(30.))
                                .flex_shrink_0()
                                .rounded(px(99.))
                                .bg(rgba(0xFFFFFF16))
                                .flex()
                                .items_center()
                                .justify_center()
                                .child(
                                    Icon::new(IconName::RefreshCw)
                                        .size(px(14.))
                                        .text_color(rgba(0xFFFFFFD9)),
                                ),
                        )
                        .child(
                            v_flex()
                                .flex_1()
                                .min_w_0()
                                .gap(px(1.))
                                .child(
                                    div()
                                        .text_size(px(12.5))
                                        .font_weight(FontWeight::SEMIBOLD)
                                        .text_color(rgb(0xFFFFFF))
                                        .child("自动换源重试（切换备选平台/音源）"),
                                )
                                .child(
                                    div()
                                        .text_size(px(10.5))
                                        .text_color(rgba(0xFFFFFF61))
                                        .child("当前音源失效或音质不理想时，自动尝试备选平台"),
                                ),
                        ),
                )
                .child(
                    Icon::new(IconName::ChevronRight)
                        .size(px(14.))
                        .text_color(rgba(0xFFFFFF66)),
                ),
        );

    div()
        .id("full-quality-backdrop")
        .absolute()
        .inset_0()
        .bg(rgba(0x0000007A))
        .flex()
        .items_center()
        .justify_center()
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

fn render_sleep_timer_overlay(app: &LxPureApp, cx: &mut Context<LxPureApp>) -> AnyElement {
    let timer = app.sleep_timer;
    let selected_minutes = match timer {
        SleepTimer::Deadline(deadline) => {
            let rem = deadline
                .saturating_duration_since(Instant::now())
                .as_secs();
            [15u64, 30, 45, 60].into_iter().find(|&m| rem <= m * 60)
        }
        _ => None,
    };
    let off_active = matches!(timer, SleepTimer::Off);
    let after_active = matches!(timer, SleepTimer::AfterCurrentTrack);
    let badge = app.sleep_timer_badge_text();

    let mut options = v_flex().w_full().gap(px(6.));
    options = options.child(sleep_option_row(
        SharedString::from("full-sleep-off"),
        IconName::TimerOff,
        "关闭定时".to_string(),
        None,
        off_active,
        |this, _, _, cx| this.set_sleep_timer_minutes(None, cx),
        cx,
    ));
    options = options.child(sleep_option_row(
        SharedString::from("full-sleep-after-track"),
        IconName::ListEnd,
        "播完当前曲目后暂停".to_string(),
        Some("当前歌曲播放结束后自动暂停，不再继续下一首".to_string()),
        after_active,
        |this, _, _, cx| this.set_sleep_timer_after_track(cx),
        cx,
    ));
    for m in [15u64, 30, 45, 60] {
        options = options.child(sleep_option_row(
            SharedString::from(format!("full-sleep-{m}")),
            IconName::Timer,
            format!("{m} 分钟后暂停"),
            None,
            selected_minutes == Some(m),
            move |this, _, _, cx| this.set_sleep_timer_minutes(Some(m), cx),
            cx,
        ));
    }

    let card = v_flex()
        .id("full-sleep-sheet")
        .w(px(380.))
        .p(px(20.))
        .rounded(px(22.))
        .bg(rgba(0x0D1018F5))
        .border_1()
        .border_color(rgba(0xFFFFFF26))
        .shadow(vec![
            BoxShadow::new(px(0.), px(26.), rgba(0x000000B8).into())
                .blur_radius(px(70.)),
        ])
        .gap(px(12.))
        .on_mouse_down(MouseButton::Left, |_, _, cx| {
            cx.stop_propagation();
        })
        .child(
            h_flex()
                .w_full()
                .items_start()
                .justify_between()
                .gap(px(12.))
                .child(
                    v_flex()
                        .flex_1()
                        .min_w_0()
                        .gap(px(3.))
                        .child(
                            h_flex()
                                .items_center()
                                .gap(px(8.))
                                .child(
                                    Icon::new(IconName::Moon)
                                        .size(px(16.))
                                        .text_color(rgb(0xC4B5FD)),
                                )
                                .child(
                                    div()
                                        .text_size(px(16.))
                                        .font_weight(FontWeight::BOLD)
                                        .text_color(rgb(0xFFFFFF))
                                        .child("睡眠定时"),
                                )
                                .when_some(badge, |el, badge| {
                                    el.child(
                                        div()
                                            .px(px(8.))
                                            .py(px(2.))
                                            .rounded(px(99.))
                                            .bg(rgba(0x8B5CF633))
                                            .border_1()
                                            .border_color(rgba(0xA78BFA55))
                                            .text_size(px(10.5))
                                            .font_weight(FontWeight::SEMIBOLD)
                                            .text_color(rgb(0xDDD6FE))
                                            .child(badge),
                                    )
                                }),
                        )
                        .child(
                            div()
                                .text_size(px(11.5))
                                .text_color(rgba(0xFFFFFF66))
                                .child("到点自动暂停播放，适合睡前或离场聆听"),
                        ),
                )
                .child(
                    div()
                        .id("full-sleep-sheet-close")
                        .flex_shrink_0()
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
                        .child(
                            Icon::new(IconName::X)
                                .size(px(14.))
                                .text_color(rgba(0xFFFFFFB3)),
                        ),
                ),
        )
        .child(div().w_full().h(px(1.)).bg(rgba(0xFFFFFF14)))
        .child(options);

    div()
        .id("full-sleep-backdrop")
        .absolute()
        .inset_0()
        .bg(rgba(0x0000007A))
        .flex()
        .items_center()
        .justify_center()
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
        (rgb(0x0B0D14), rgb(0x05070B))
    };
    let cover = app
        .snapshot()
        .current_track
        .as_ref()
        .and_then(|t| app.resolved_cover_for(t));

    let vp_w = f32::from(window.viewport_size().width);
    let vp_h = f32::from(window.viewport_size().height);
    let compact = vp_w < 1080.0;
    let wide = vp_w >= 1440.0;
    let stage_px = if compact {
        24.
    } else if wide {
        52.
    } else {
        38.
    };
    let stage_gap = if compact {
        24.
    } else if wide {
        48.
    } else {
        36.
    };

    let (orb_fill_a, orb_fill_b, orb_fill_c) = if fluid {
        (0x5C, 0x70, 0x30)
    } else {
        (0x30, 0x40, 0x1C)
    };

    let tab_content: AnyElement = match app.full_player_tab {
        FullPlayerTab::Lyrics => render_lyrics_tab(app, cx),
        FullPlayerTab::Info => render_info_tab(app, cx),
        FullPlayerTab::Queue => render_queue_tab(app, cx),
    };

    v_flex()
        .relative()
        .flex_1()
        .size_full()
        .min_w_0()
        .min_h_0()
        .overflow_hidden()
        .bg(linear_gradient(
            145.,
            linear_color_stop(primary_bg, 0.),
            linear_color_stop(secondary_bg, 1.),
        ))
        .text_color(rgb(0xF8FAFC))
        // Layered ambient glow orbs
        .child(
            ambient_orb(
                560.,
                ambient_color(ambient.primary_rgb, orb_fill_a),
                ambient_color(ambient.primary_rgb, 0x4D),
                170.,
            )
            .absolute()
            .left(px(-150.))
            .top(px(-190.)),
        )
        .child(
            ambient_orb(
                660.,
                ambient_color(ambient.secondary_rgb, orb_fill_b),
                ambient_color(ambient.primary_rgb, 0x40),
                190.,
            )
            .absolute()
            .right(px(-210.))
            .bottom(px(-280.)),
        )
        .child(
            ambient_orb(
                420.,
                ambient_color(ambient.primary_rgb, orb_fill_c),
                ambient_color(ambient.secondary_rgb, 0x38),
                150.,
            )
            .absolute()
            .right(px(vp_w * 0.16))
            .top(px(-150.)),
        )
        // Soft dark vignette overlay so white lyrics stay consistently legible
        .child(div().absolute().inset_0().bg(rgba(0x05070B58)))
        .child(render_player_top_bar(app, window, compact, cx))
        .child(
            // Main two-column immersive stage
            h_flex()
                .flex_1()
                .w_full()
                .min_h_0()
                .min_w_0()
                .px(px(stage_px))
                .pb(px(if compact { 20. } else { 28. }))
                .pt(px(if compact { 8. } else { 10. }))
                .gap(px(stage_gap))
                .items_center()
                .child(render_left_column(app, cover.as_deref(), compact, wide, vp_h, cx))
                .child(
                    v_flex()
                        .flex_1()
                        .min_w_0()
                        .h_full()
                        .min_h_0()
                        .child(tab_content),
                ),
        )
        // In-player glass popover overlays
        .when(app.quality_sheet_open, |el| {
            el.child(render_quality_overlay(app, cx))
        })
        .when(app.sleep_timer_open, |el| {
            el.child(render_sleep_timer_overlay(app, cx))
        })
}
