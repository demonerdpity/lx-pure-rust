use gpui::{
    AnyElement, Context, FontWeight, InteractiveElement, IntoElement, ObjectFit, ParentElement,
    SharedString, StatefulInteractiveElement, Styled, StyledImage, Window, WindowControlArea, div,
    img, linear_color_stop, linear_gradient, prelude::FluentBuilder as _, px, rgb, rgba,
    transparent_black,
};
use gpui_component::{Icon, TitleBar, h_flex, slider::Slider, v_flex};
use gpui_kit_assets::IconName;
use std::path::PathBuf;

use crate::core::models::{LyricLine, PlayMode, Track};
use crate::ui::shell::LxPureApp;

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

pub fn render_full_player(
    app: &LxPureApp,
    window: &Window,
    cx: &mut Context<LxPureApp>,
) -> impl IntoElement {
    let snap = app.snapshot();
    let track = snap.current_track.as_ref();
    let ambient = app.ambient_colors();
    let is_fav = track.is_some_and(|t| app.is_favorite(&t.id));
    let lyrics = app.current_lyrics();
    let active_idx = lyrics.active_index_at(snap.position_ms);

    let title_text = track
        .map(|t| t.title.clone())
        .unwrap_or_else(|| "轻雪音乐 · 暂未播放".to_string());
    let subtitle_text = track
        .map(|t| {
            if t.album.is_empty() {
                t.artist.clone()
            } else {
                format!("{} · {}", t.artist, t.album)
            }
        })
        .unwrap_or_else(|| "请从本地音乐或歌单选择曲目".to_string());
    let badge_text = track.and_then(|t| t.format_badge.clone());
    let cover = track.and_then(|t| app.resolved_cover_for(t));
    let track_for_playlist = track.cloned();

    let vp_w = f32::from(window.viewport_size().width);
    let compact = vp_w < 1040.0;
    let stage_px = if compact { 28. } else { 56. };
    let stage_gap = if compact { 28. } else { 56. };
    let left_col_w = if compact { 290. } else { 360. };
    let cover_sz = if compact { 230. } else { 300. };

    let primary_bg = if app.fluid_ambient_bg() {
        rgb(ambient.primary_rgb)
    } else {
        rgb(0x10131C)
    };
    let secondary_bg = if app.fluid_ambient_bg() {
        rgb(ambient.secondary_rgb)
    } else {
        rgb(0x090B10)
    };

    v_flex()
        .flex_1()
        .size_full()
        .min_w_0()
        .bg(linear_gradient(
            145.,
            linear_color_stop(primary_bg, 0.),
            linear_color_stop(secondary_bg, 1.),
        ))
        .text_color(rgb(0xF8FAFC))
        .child(
            // Seamless transparent TitleBar integrated into full-screen ambient canvas
            TitleBar::new()
                .window_controls(false)
                .bg(transparent_black())
                .border_0()
                .h(px(46.))
                .pl(px(20.))
                .pr(px(0.))
                .child(
                    h_flex()
                        .w_full()
                        .h_full()
                        .items_center()
                        .justify_between()
                        .gap(px(12.))
                        .child(
                            div()
                                .id("full-player-collapse")
                                .cursor_pointer()
                                .px(px(12.))
                                .py(px(6.))
                                .rounded(px(99.))
                                .bg(rgba(0xFFFFFF16))
                                .border_1()
                                .border_color(rgba(0xFFFFFF24))
                                .hover(|s| s.bg(rgba(0xFFFFFF28)))
                                .flex()
                                .items_center()
                                .gap(px(6.))
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.set_full_player(false, cx);
                                }))
                                .child(
                                    Icon::new(IconName::ChevronDown)
                                        .size(px(14.))
                                        .text_color(rgb(0xF8FAFC)),
                                )
                                .child(div().text_size(px(12.)).child("收起播放器")),
                        )
                        .child(
                            div()
                                .text_size(px(12.))
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(rgba(0xFFFFFF88))
                                .child(if snap.is_playing { "正在播放" } else { "已暂停" }),
                        )
                        .child(
                            h_flex()
                                .h_full()
                                .items_center()
                                .gap(px(10.))
                                .child(
                                    div()
                                        .id("full-player-queue-btn")
                                        .cursor_pointer()
                                        .px(px(11.))
                                        .py(px(5.))
                                        .rounded(px(99.))
                                        .bg(rgba(0xFFFFFF16))
                                        .border_1()
                                        .border_color(rgba(0xFFFFFF22))
                                        .hover(|s| s.bg(rgba(0xFFFFFF28)))
                                        .flex()
                                        .items_center()
                                        .gap(px(5.))
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            this.toggle_queue_drawer(cx);
                                        }))
                                        .child(
                                            Icon::new(IconName::ListMusic)
                                                .size(px(13.5))
                                                .text_color(rgb(0xF8FAFC)),
                                        )
                                        .child(
                                            div()
                                                .text_size(px(11.5))
                                                .child(format!("队列 ({})", snap.queue_len)),
                                        ),
                                )
                                .child(render_overlay_window_controls(window)),
                        ),
                ),
        )
        .child(
            // Main two-column immersive stage
            h_flex()
                .flex_1()
                .w_full()
                .min_h_0()
                .min_w_0()
                .px(px(stage_px))
                .pb(px(32.))
                .pt(px(12.))
                .gap(px(stage_gap))
                .items_center()
                .child(
                    // Left column: Album art + metadata + full transport
                    v_flex()
                        .w(px(left_col_w))
                        .flex_shrink_0()
                        .items_center()
                        .gap(px(18.))
                        .child(
                            div()
                                .rounded(px(22.))
                                .shadow_lg()
                                .child(render_cover_art(cover.as_deref(), cover_sz, 22.)),
                        )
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
                                        .overflow_hidden()
                                        .gap(px(4.))
                                        .child(
                                            div()
                                                .w_full()
                                                .overflow_hidden()
                                                .whitespace_nowrap()
                                                .truncate()
                                                .text_size(px(20.))
                                                .font_weight(FontWeight::BOLD)
                                                .text_color(rgb(0xFFFFFF))
                                                .child(title_text),
                                        )
                                        .child(
                                            div()
                                                .w_full()
                                                .overflow_hidden()
                                                .whitespace_nowrap()
                                                .truncate()
                                                .text_size(px(13.))
                                                .text_color(rgba(0xFFFFFFA6))
                                                .child(subtitle_text),
                                        ),
                                )
                                .child(
                                    h_flex()
                                        .flex_shrink_0()
                                        .items_center()
                                        .gap(px(6.))
                                        .when_some(badge_text, |el, badge| {
                                            el.child(
                                                div()
                                                    .px(px(7.))
                                                    .py(px(2.))
                                                    .rounded(px(6.))
                                                    .bg(rgba(0x38BDF82E))
                                                    .border_1()
                                                    .border_color(rgba(0x38BDF855))
                                                    .text_size(px(10.5))
                                                    .font_weight(FontWeight::SEMIBOLD)
                                                    .text_color(rgb(0x7DD3FC))
                                                    .child(badge),
                                            )
                                        })
                                        .when_some(track_for_playlist, |el, t| {
                                            el.child(
                                                div()
                                                    .id("full-player-add-pl")
                                                    .cursor_pointer()
                                                    .size(px(34.))
                                                    .rounded(px(99.))
                                                    .bg(rgba(0xFFFFFF12))
                                                    .hover(|s| s.bg(rgba(0xFFFFFF24)))
                                                    .flex()
                                                    .items_center()
                                                    .justify_center()
                                                    .on_click(cx.listener(move |this, _, _, cx| {
                                                        this.open_playlist_picker(
                                                            vec![t.clone()],
                                                            cx,
                                                        );
                                                    }))
                                                    .child(
                                                        Icon::new(IconName::ListPlus)
                                                            .size(px(16.))
                                                            .text_color(rgba(0xFFFFFFCC)),
                                                    ),
                                            )
                                        })
                                        .child(
                                            div()
                                                .id("full-player-fav")
                                                .cursor_pointer()
                                                .size(px(34.))
                                                .rounded(px(99.))
                                                .bg(rgba(0xFFFFFF12))
                                                .hover(|s| s.bg(rgba(0xFFFFFF24)))
                                                .flex()
                                                .items_center()
                                                .justify_center()
                                                .on_click(cx.listener(|this, _, _, cx| {
                                                    this.toggle_current_favorite(cx);
                                                }))
                                                .child(
                                                    Icon::new(IconName::Heart)
                                                        .size(px(16.5))
                                                        .text_color(if is_fav {
                                                            rgb(0xFB7185)
                                                        } else {
                                                            rgba(0xFFFFFFAA)
                                                        }),
                                                ),
                                        ),
                                ),
                        )
                        .child(
                            // Scrub bar + timestamps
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
                            // Transport buttons
                            h_flex()
                                .w_full()
                                .items_center()
                                .justify_center()
                                .gap(px(20.))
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
                                        .size(px(40.))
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
                                        .hover(|s| s.bg(rgba(0xFFFFFFE6)))
                                        .flex()
                                        .items_center()
                                        .justify_center()
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            this.toggle_play_pause(cx);
                                        }))
                                        .child(
                                            Icon::new(if snap.is_playing {
                                                IconName::Pause
                                            } else {
                                                IconName::Play
                                            })
                                            .size(px(22.))
                                            .text_color(rgb(0x0B0C10)),
                                        ),
                                )
                                .child(
                                    div()
                                        .id("full-next")
                                        .cursor_pointer()
                                        .size(px(40.))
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
                                )
                                .child(
                                    div()
                                        .id("full-mute")
                                        .cursor_pointer()
                                        .size(px(36.))
                                        .rounded(px(99.))
                                        .hover(|s| s.bg(rgba(0xFFFFFF18)))
                                        .flex()
                                        .items_center()
                                        .justify_center()
                                        .on_click(cx.listener(|this, _, window, cx| {
                                            this.toggle_mute(window, cx);
                                        }))
                                        .child(
                                            Icon::new(if app.volume() <= 0.001 {
                                                IconName::VolumeX
                                            } else {
                                                IconName::Volume2
                                            })
                                            .size(px(17.))
                                            .text_color(rgba(0xFFFFFFB3)),
                                        ),
                                ),
                        )
                        .child(
                            // Volume slider row
                            h_flex()
                                .w_full()
                                .px(px(10.))
                                .items_center()
                                .gap(px(10.))
                                .child(
                                    Icon::new(IconName::Volume2)
                                        .size(px(14.))
                                        .text_color(rgba(0xFFFFFF88)),
                                )
                                .child(div().flex_1().child(Slider::new(app.volume_slider())))
                                .child(
                                    div()
                                        .w(px(36.))
                                        .text_size(px(11.5))
                                        .text_color(rgba(0xFFFFFF88))
                                        .child(format!("{}%", (app.volume() * 100.0).round() as i32)),
                                ),
                        ),
                )
                .child(
                    // Right column: Immersive synced lyrics window
                    render_lyrics_pane(
                        &lyrics.lines,
                        active_idx,
                        snap.position_ms,
                        app.show_translation_lyrics(),
                        cx,
                    ),
                ),
        )
}

fn render_lyrics_pane(
    lines: &[LyricLine],
    active_idx: Option<usize>,
    position_ms: u64,
    show_translation: bool,
    cx: &mut Context<LxPureApp>,
) -> impl IntoElement {
    if lines.is_empty() {
        return v_flex()
            .flex_1()
            .min_w_0()
            .overflow_hidden()
            .h_full()
            .items_center()
            .justify_center()
            .gap(px(10.))
            .child(Icon::new(IconName::AudioLines).size(px(32.)).text_color(rgba(0xFFFFFF44)))
            .child(
                div()
                    .text_size(px(18.))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(rgba(0xFFFFFFAA))
                    .child("纯音乐 / 暂无本地歌词"),
            )
            .child(
                div()
                    .text_size(px(13.))
                    .text_color(rgba(0xFFFFFF66))
                    .child("同目录存在同名 .lrc 文件时将自动逐句/逐字同步"),
            );
    }

    // Center a focused sliding window around the active lyric line so lyrics glide smoothly
    let center = active_idx.unwrap_or(0);
    let start = center.saturating_sub(4);
    let end = (start + 11).min(lines.len());
    let start = end.saturating_sub(11);

    let mut col = v_flex()
        .flex_1()
        .min_w_0()
        .overflow_hidden()
        .h_full()
        .justify_center()
        .gap(px(18.))
        .px(px(12.));

    for idx in start..end {
        let line = &lines[idx];
        let is_active = active_idx == Some(idx);
        let dist = center.abs_diff(idx);
        let alpha_color = if is_active {
            rgb(0xFFFFFF)
        } else if dist == 1 {
            rgba(0xFFFFFF88)
        } else if dist == 2 {
            rgba(0xFFFFFF55)
        } else {
            rgba(0xFFFFFF33)
        };
        let time_ms = line.time_ms;
        let row_id = SharedString::from(format!("lyric-line-{idx}"));

        let main_line_el: AnyElement = if is_active && !line.words.is_empty() {
            // Word-by-word karaoke sweep highlight
            let mut words_row = h_flex().flex_wrap().items_baseline();
            for word in &line.words {
                let lit = position_ms >= word.start_ms;
                words_row = words_row.child(
                    div()
                        .text_size(px(25.))
                        .font_weight(FontWeight::BOLD)
                        .text_color(if lit { rgb(0xFFFFFF) } else { rgba(0xFFFFFF66) })
                        .child(word.text.clone()),
                );
            }
            words_row.into_any_element()
        } else {
            div()
                .text_size(if is_active { px(25.) } else { px(18.) })
                .font_weight(if is_active {
                    FontWeight::BOLD
                } else {
                    FontWeight::MEDIUM
                })
                .text_color(alpha_color)
                .child(line.text.clone())
                .into_any_element()
        };

        col = col.child(
            v_flex()
                .id(row_id)
                .cursor_pointer()
                .px(px(14.))
                .py(px(6.))
                .rounded(px(12.))
                .hover(|s| s.bg(rgba(0xFFFFFF10)))
                .gap(px(4.))
                .on_click(cx.listener(move |this, _, window, cx| {
                    this.seek_to_ms(time_ms, window, cx);
                }))
                .child(main_line_el)
                .when(show_translation, |el| {
                    el.when_some(line.translation.as_ref(), |el, trans| {
                        el.child(
                            div()
                                .text_size(if is_active { px(14.5) } else { px(12.5) })
                                .text_color(if is_active {
                                    rgba(0xFFFFFFB3)
                                } else {
                                    rgba(0xFFFFFF44)
                                })
                                .child(trans.clone()),
                        )
                    })
                }),
        );
    }

    col
}
