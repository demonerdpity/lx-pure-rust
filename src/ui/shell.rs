use gpui::{
    Context, InteractiveElement, IntoElement, ParentElement, Render, SharedString,
    StatefulInteractiveElement, Styled, Window, div, linear_color_stop, linear_gradient,
    prelude::FluentBuilder as _, px, rgb, rgba,
};
use gpui_component::{Icon, Theme, ThemeMode, TitleBar, h_flex, v_flex};
use gpui_kit_assets::IconName;

use crate::native::audio::{AudioCapabilities, NativeAudioApi};
use crate::native::karaoke::NativeKaraokeApi;
use crate::ui::theme::LxPalette;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Destination {
    Library,
    Discover,
    Search,
    Favorites,
    LocalMusic,
    Downloads,
    Recent,
    KaraokePlaylist,
    Sources,
    Settings,
}

impl Destination {
    pub fn title(self) -> &'static str {
        match self {
            Self::Library => "音乐库",
            Self::Discover => "发现",
            Self::Search => "搜索",
            Self::Favorites => "我喜欢的",
            Self::LocalMusic => "本地音乐",
            Self::Downloads => "离线下载",
            Self::Recent => "最近播放",
            Self::KaraokePlaylist => "卡拉OK歌单",
            Self::Sources => "音源",
            Self::Settings => "设置",
        }
    }

    pub fn subtitle(self) -> &'static str {
        match self {
            Self::Library => "统一管理你的本地曲库、收藏歌单与近期聆听",
            Self::Discover => "热门榜单、精选歌单与跨平台音乐发现",
            Self::Search => "支持全平台歌曲、歌手、专辑与歌词聚合检索",
            Self::Favorites => "你点亮红心的全部珍藏单曲",
            Self::LocalMusic => "零延迟本地无损 FLAC / WAV / MP3 / OGG / OPUS 播放",
            Self::Downloads => "多选批量下载、音质自动向下兼容与离线标识",
            Self::Recent => "按播放时间倒序记录的历史足迹",
            Self::KaraokePlaylist => "加入即后台排队分离人声，支持本机 GPU 与云端缓存同步",
            Self::Sources => "内置 QuickJS 沙箱运行自定义音源脚本，隔离安全",
            Self::Settings => "音频输出、K 歌服务、热键录制与数据同步配置",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PlayMode {
    ListLoop,
    SingleLoop,
    Shuffle,
}

impl PlayMode {
    fn next(self) -> Self {
        match self {
            Self::ListLoop => Self::SingleLoop,
            Self::SingleLoop => Self::Shuffle,
            Self::Shuffle => Self::ListLoop,
        }
    }

    fn icon(self) -> IconName {
        match self {
            Self::ListLoop => IconName::Repeat,
            Self::SingleLoop => IconName::Repeat1,
            Self::Shuffle => IconName::Shuffle,
        }
    }

    fn label(self) -> &'static str {
        match self {
            Self::ListLoop => "列表循环",
            Self::SingleLoop => "单曲循环",
            Self::Shuffle => "随机播放",
        }
    }
}

pub struct NativeDiagnostics {
    pub audio_caps: Option<AudioCapabilities>,
    pub default_output: String,
    pub playback_device_count: usize,
    pub capture_device_count: usize,
    pub error: Option<String>,
}

impl NativeDiagnostics {
    pub fn probe() -> Self {
        let mut error = None;
        let audio_caps = match NativeAudioApi::global() {
            Ok(api) => Some(api.capabilities()),
            Err(err) => {
                error = Some(format!("{err}"));
                None
            }
        };
        let (default_output, playback_device_count, capture_device_count) =
            match NativeKaraokeApi::global() {
                Ok(api) => {
                    let def = api
                        .default_output_device()
                        .unwrap_or_else(|| "系统默认输出".to_string());
                    let pb = api.list_devices(false).len();
                    let cap = api.list_devices(true).len();
                    (def, pb, cap)
                }
                Err(err) => {
                    if error.is_none() {
                        error = Some(format!("{err}"));
                    }
                    ("未检测到音频设备".to_string(), 0, 0)
                }
            };
        Self {
            audio_caps,
            default_output,
            playback_device_count,
            capture_device_count,
            error,
        }
    }
}

pub struct LxPureApp {
    is_dark: bool,
    destination: Destination,
    is_playing: bool,
    is_favorite: bool,
    play_mode: PlayMode,
    volume: f32,
    diagnostics: NativeDiagnostics,
}

impl LxPureApp {
    pub fn new(_window: &mut Window, _cx: &mut Context<Self>) -> Self {
        Self {
            is_dark: true,
            destination: Destination::Library,
            is_playing: false,
            is_favorite: false,
            play_mode: PlayMode::ListLoop,
            volume: 0.80,
            diagnostics: NativeDiagnostics::probe(),
        }
    }

    fn palette(&self) -> LxPalette {
        if self.is_dark {
            LxPalette::dark()
        } else {
            LxPalette::light()
        }
    }

    fn toggle_theme(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.is_dark = !self.is_dark;
        let mode = if self.is_dark {
            ThemeMode::Dark
        } else {
            ThemeMode::Light
        };
        Theme::change(mode, Some(window), cx);
        cx.notify();
    }

    fn render_title_bar(&self, p: LxPalette, cx: &mut Context<Self>) -> impl IntoElement {
        TitleBar::new()
            .bg(p.sidebar)
            .border_b_1()
            .border_color(p.hairline)
            .child(
                h_flex()
                    .w_full()
                    .items_center()
                    .justify_between()
                    .pr(px(8.))
                    .child(
                        h_flex()
                            .items_center()
                            .gap(px(8.))
                            .child(
                                div()
                                    .size(px(20.))
                                    .rounded(px(6.))
                                    .bg(linear_gradient(
                                        135.,
                                        linear_color_stop(rgb(0x38BDF8), 0.),
                                        linear_color_stop(rgb(0x6366F1), 1.),
                                    ))
                                    .flex()
                                    .items_center()
                                    .justify_center()
                                    .child(Icon::new(IconName::Music2).size(px(12.)).text_color(rgb(0xFFFFFF))),
                            )
                            .child(
                                div()
                                    .text_size(px(13.))
                                    .font_weight(gpui::FontWeight::SEMIBOLD)
                                    .text_color(p.text_primary)
                                    .child("轻雪音乐"),
                            )
                            .child(
                                div()
                                    .px(px(6.))
                                    .py(px(1.))
                                    .rounded(px(99.))
                                    .bg(p.accent_soft)
                                    .text_size(px(10.))
                                    .font_weight(gpui::FontWeight::SEMIBOLD)
                                    .text_color(p.accent)
                                    .child("Rust · GPUI"),
                            ),
                    )
                    .child(
                        h_flex()
                            .items_center()
                            .gap(px(6.))
                            .child(
                                div()
                                    .id("theme-toggle")
                                    .cursor_pointer()
                                    .px(px(8.))
                                    .py(px(4.))
                                    .rounded(px(8.))
                                    .hover(move |s| s.bg(p.surface_hover))
                                    .flex()
                                    .items_center()
                                    .gap(px(5.))
                                    .text_size(px(11.5))
                                    .text_color(p.text_secondary)
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        this.toggle_theme(window, cx);
                                    }))
                                    .child(
                                        Icon::new(if self.is_dark {
                                            IconName::Sun
                                        } else {
                                            IconName::Moon
                                        })
                                        .size(px(13.))
                                        .text_color(p.text_secondary),
                                    )
                                    .child(if self.is_dark { "浅色" } else { "深色" }),
                            ),
                    ),
            )
    }

    fn render_sidebar_item(
        &self,
        p: LxPalette,
        dest: Destination,
        icon: IconName,
        badge: Option<&'static str>,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let selected = self.destination == dest;
        let id = SharedString::from(format!("nav-{dest:?}"));
        h_flex()
            .id(id)
            .w_full()
            .h(px(34.))
            .px(px(10.))
            .rounded(px(10.))
            .cursor_pointer()
            .items_center()
            .gap(px(10.))
            .when(selected, |el| {
                el.bg(p.accent_soft)
                    .border_1()
                    .border_color(p.accent_border)
            })
            .when(!selected, |el| el.hover(move |s| s.bg(p.surface_hover)))
            .on_click(cx.listener(move |this, _, _, cx| {
                this.destination = dest;
                cx.notify();
            }))
            .child(
                Icon::new(icon)
                    .size(px(15.))
                    .text_color(if selected { p.accent } else { p.text_secondary }),
            )
            .child(
                div()
                    .flex_1()
                    .text_size(px(13.))
                    .font_weight(if selected {
                        gpui::FontWeight::SEMIBOLD
                    } else {
                        gpui::FontWeight::NORMAL
                    })
                    .text_color(if selected {
                        p.text_primary
                    } else {
                        p.text_secondary
                    })
                    .child(dest.title()),
            )
            .when_some(badge, |el, text| {
                el.child(
                    div()
                        .px(px(6.))
                        .py(px(1.))
                        .rounded(px(99.))
                        .bg(if selected { p.accent_soft } else { p.surface_elevated })
                        .text_size(px(10.5))
                        .text_color(if selected { p.accent } else { p.text_tertiary })
                        .child(text),
                )
            })
    }

    fn render_group_label(p: LxPalette, label: &'static str) -> impl IntoElement {
        div()
            .px(px(10.))
            .pt(px(10.))
            .pb(px(4.))
            .text_size(px(11.))
            .font_weight(gpui::FontWeight::SEMIBOLD)
            .text_color(p.text_tertiary)
            .child(label)
    }

    fn render_sidebar(&self, p: LxPalette, cx: &mut Context<Self>) -> impl IntoElement {
        let engine_ok = self.diagnostics.audio_caps.is_some();
        v_flex()
            .w(px(224.))
            .h_full()
            .flex_shrink_0()
            .bg(p.sidebar)
            .border_r_1()
            .border_color(p.hairline)
            .p(px(10.))
            .justify_between()
            .child(
                v_flex()
                    .gap(px(2.))
                    .child(Self::render_group_label(p, "浏览"))
                    .child(self.render_sidebar_item(p, Destination::Library, IconName::Disc3, None, cx))
                    .child(self.render_sidebar_item(p, Destination::Discover, IconName::Compass, None, cx))
                    .child(self.render_sidebar_item(p, Destination::Search, IconName::Search, None, cx))
                    .child(Self::render_group_label(p, "我的音乐"))
                    .child(self.render_sidebar_item(p, Destination::Favorites, IconName::Heart, None, cx))
                    .child(self.render_sidebar_item(p, Destination::LocalMusic, IconName::FolderOpen, None, cx))
                    .child(self.render_sidebar_item(p, Destination::Downloads, IconName::Download, None, cx))
                    .child(self.render_sidebar_item(p, Destination::Recent, IconName::AudioLines, None, cx))
                    .child(self.render_sidebar_item(p, Destination::KaraokePlaylist, IconName::MicVocal, Some("K歌"), cx))
                    .child(
                        h_flex()
                            .w_full()
                            .items_center()
                            .justify_between()
                            .pr(px(4.))
                            .child(Self::render_group_label(p, "我的歌单"))
                            .child(
                                div()
                                    .id("sidebar-add-playlist")
                                    .cursor_pointer()
                                    .size(px(22.))
                                    .rounded(px(6.))
                                    .hover(move |s| s.bg(p.surface_hover))
                                    .flex()
                                    .items_center()
                                    .justify_center()
                                    .child(Icon::new(IconName::Plus).size(px(13.)).text_color(p.text_tertiary)),
                            ),
                    )
                    .child(
                        div()
                            .px(px(10.))
                            .py(px(6.))
                            .text_size(px(12.))
                            .text_color(p.text_tertiary)
                            .child("Batch 2 接入本地与云同步歌单"),
                    ),
            )
            .child(
                v_flex()
                    .gap(px(2.))
                    .pt(px(8.))
                    .border_t_1()
                    .border_color(p.hairline)
                    .child(self.render_sidebar_item(p, Destination::Sources, IconName::Zap, None, cx))
                    .child(self.render_sidebar_item(p, Destination::Settings, IconName::Settings, None, cx))
                    .child(
                        h_flex()
                            .mt(px(6.))
                            .px(px(10.))
                            .py(px(6.))
                            .rounded(px(10.))
                            .bg(p.surface)
                            .border_1()
                            .border_color(p.hairline)
                            .items_center()
                            .gap(px(8.))
                            .child(
                                div()
                                    .size(px(7.))
                                    .rounded(px(99.))
                                    .bg(if engine_ok { p.success } else { p.danger }),
                            )
                            .child(
                                div()
                                    .text_size(px(11.))
                                    .text_color(p.text_secondary)
                                    .child(if engine_ok {
                                        "lxaudio 原生引擎就绪"
                                    } else {
                                        "未加载原生音频库"
                                    }),
                            ),
                    ),
            )
    }

    fn render_stat_card(
        p: LxPalette,
        icon: IconName,
        title: &'static str,
        value: String,
        detail: String,
    ) -> impl IntoElement {
        v_flex()
            .flex_1()
            .p(px(16.))
            .rounded(px(16.))
            .bg(p.surface)
            .border_1()
            .border_color(p.hairline)
            .gap(px(10.))
            .child(
                h_flex()
                    .items_center()
                    .justify_between()
                    .child(
                        div()
                            .text_size(px(12.))
                            .font_weight(gpui::FontWeight::MEDIUM)
                            .text_color(p.text_secondary)
                            .child(title),
                    )
                    .child(
                        div()
                            .size(px(28.))
                            .rounded(px(8.))
                            .bg(p.accent_soft)
                            .flex()
                            .items_center()
                            .justify_center()
                            .child(Icon::new(icon).size(px(14.)).text_color(p.accent)),
                    ),
            )
            .child(
                div()
                    .text_size(px(20.))
                    .font_weight(gpui::FontWeight::BOLD)
                    .text_color(p.text_primary)
                    .child(value),
            )
            .child(
                div()
                    .text_size(px(12.))
                    .text_color(p.text_tertiary)
                    .child(detail),
            )
    }

    fn render_content(&self, p: LxPalette) -> impl IntoElement {
        let codec_summary = match &self.diagnostics.audio_caps {
            Some(c) => format!(
                "ABI v{} · Vorbis {} · Opus {}",
                c.abi_version,
                if c.supports_vorbis { "✓" } else { "—" },
                if c.supports_opus { "✓" } else { "—" }
            ),
            None => self
                .diagnostics
                .error
                .clone()
                .unwrap_or_else(|| "未加载".to_string()),
        };

        v_flex()
            .flex_1()
            .h_full()
            .bg(p.background)
            .p(px(28.))
            .gap(px(22.))
            .child(
                // Hero header
                v_flex()
                    .gap(px(6.))
                    .child(
                        div()
                            .text_size(px(28.))
                            .font_weight(gpui::FontWeight::BOLD)
                            .text_color(p.text_primary)
                            .child(self.destination.title()),
                    )
                    .child(
                        div()
                            .text_size(px(13.5))
                            .text_color(p.text_secondary)
                            .child(self.destination.subtitle()),
                    ),
            )
            .child(
                // Live native hardware & engine readiness strip
                h_flex()
                    .w_full()
                    .gap(px(14.))
                    .child(Self::render_stat_card(
                        p,
                        IconName::AudioLines,
                        "原生音频引擎 (lxaudio.dll)",
                        if self.diagnostics.audio_caps.is_some() {
                            "已连接".to_string()
                        } else {
                            "离线".to_string()
                        },
                        codec_summary,
                    ))
                    .child(Self::render_stat_card(
                        p,
                        IconName::Headphones,
                        "默认输出设备",
                        self.diagnostics.default_output.clone(),
                        format!(
                            "{} 个输出设备 · {} 个录音设备",
                            self.diagnostics.playback_device_count,
                            self.diagnostics.capture_device_count
                        ),
                    ))
                    .child(Self::render_stat_card(
                        p,
                        IconName::MicVocal,
                        "K 歌原生引擎",
                        "Pro DSP + ±6 升降调".to_string(),
                        "Dattorro 板式混响 · De-Esser · 零拷贝 FFI".to_string(),
                    )),
            )
            .child(
                // Clean elevated canvas card for current destination
                v_flex()
                    .flex_1()
                    .w_full()
                    .p(px(22.))
                    .rounded(px(18.))
                    .bg(p.surface)
                    .border_1()
                    .border_color(p.hairline)
                    .justify_between()
                    .child(
                        v_flex()
                            .gap(px(8.))
                            .child(
                                h_flex()
                                    .items_center()
                                    .gap(px(8.))
                                    .child(Icon::new(IconName::Sparkles).size(px(16.)).text_color(p.accent))
                                    .child(
                                        div()
                                            .text_size(px(15.))
                                            .font_weight(gpui::FontWeight::SEMIBOLD)
                                            .text_color(p.text_primary)
                                            .child(format!("{} · 原生 Rust + GPUI 重构基座", self.destination.title())),
                                    ),
                            )
                            .child(
                                div()
                                    .text_size(px(13.))
                                    .text_color(p.text_secondary)
                                    .child("Batch 1 已完成主窗体、Obsidian/Snow 双主题、全量导航壳与 lxaudio / lxkaraoke / lxmedia 原生 FFI 桥接。"),
                            ),
                    )
                    .child(
                        h_flex()
                            .gap(px(10.))
                            .child(Self::render_batch_pill(p, "Batch 1 · 架构与壳体", true))
                            .child(Self::render_batch_pill(p, "Batch 2 · 本地曲库与全屏播放", false))
                            .child(Self::render_batch_pill(p, "Batch 3 · 音源/搜索/批量下载", false))
                            .child(Self::render_batch_pill(p, "Batch 4 · 托盘/SMTC/热键/同步", false))
                            .child(Self::render_batch_pill(p, "Batch 5 · 完整桌面 K 歌", false)),
                    ),
            )
    }

    fn render_batch_pill(p: LxPalette, text: &'static str, done: bool) -> impl IntoElement {
        h_flex()
            .px(px(10.))
            .py(px(6.))
            .rounded(px(99.))
            .bg(if done { p.accent_soft } else { p.surface_elevated })
            .border_1()
            .border_color(if done { p.accent_border } else { p.hairline })
            .items_center()
            .gap(px(6.))
            .child(
                div()
                    .size(px(6.))
                    .rounded(px(99.))
                    .bg(if done { p.success } else { p.text_tertiary }),
            )
            .child(
                div()
                    .text_size(px(11.5))
                    .font_weight(if done {
                        gpui::FontWeight::SEMIBOLD
                    } else {
                        gpui::FontWeight::NORMAL
                    })
                    .text_color(if done { p.text_primary } else { p.text_secondary })
                    .child(text),
            )
    }

    fn render_player_bar(&self, p: LxPalette, cx: &mut Context<Self>) -> impl IntoElement {
        let vol_pct = format!("{}%", (self.volume * 100.0).round() as i32);
        h_flex()
            .w_full()
            .h(px(78.))
            .flex_shrink_0()
            .px(px(20.))
            .bg(p.player_bar)
            .border_t_1()
            .border_color(p.hairline_strong)
            .items_center()
            .justify_between()
            .gap(px(16.))
            .child(
                // Left: artwork + track title/artist + favorite
                h_flex()
                    .w(px(270.))
                    .items_center()
                    .gap(px(12.))
                    .child(
                        div()
                            .size(px(50.))
                            .rounded(px(12.))
                            .bg(linear_gradient(
                                135.,
                                linear_color_stop(rgba(0x38BDF844), 0.),
                                linear_color_stop(rgba(0x6366F144), 1.),
                            ))
                            .border_1()
                            .border_color(p.hairline_strong)
                            .flex()
                            .items_center()
                            .justify_center()
                            .child(Icon::new(IconName::Music2).size(px(22.)).text_color(p.accent)),
                    )
                    .child(
                        v_flex()
                            .flex_1()
                            .gap(px(2.))
                            .child(
                                div()
                                    .text_size(px(13.5))
                                    .font_weight(gpui::FontWeight::SEMIBOLD)
                                    .text_color(p.text_primary)
                                    .child("轻雪音乐 · 就绪"),
                            )
                            .child(
                                div()
                                    .text_size(px(12.))
                                    .text_color(p.text_secondary)
                                    .child("等待选择本地或在线曲目"),
                            ),
                    )
                    .child(
                        div()
                            .id("player-fav")
                            .cursor_pointer()
                            .size(px(32.))
                            .rounded(px(99.))
                            .hover(move |s| s.bg(p.surface_hover))
                            .flex()
                            .items_center()
                            .justify_center()
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.is_favorite = !this.is_favorite;
                                cx.notify();
                            }))
                            .child(
                                Icon::new(IconName::Heart)
                                    .size(px(16.))
                                    .text_color(if self.is_favorite {
                                        p.danger
                                    } else {
                                        p.text_tertiary
                                    }),
                            ),
                    ),
            )
            .child(
                // Center: transport controls + slim progress bar
                v_flex()
                    .flex_1()
                    .max_w(px(480.))
                    .items_center()
                    .gap(px(7.))
                    .child(
                        h_flex()
                            .items_center()
                            .gap(px(14.))
                            .child(
                                div()
                                    .id("player-mode")
                                    .cursor_pointer()
                                    .size(px(30.))
                                    .rounded(px(99.))
                                    .hover(move |s| s.bg(p.surface_hover))
                                    .flex()
                                    .items_center()
                                    .justify_center()
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.play_mode = this.play_mode.next();
                                        cx.notify();
                                    }))
                                    .child(
                                        Icon::new(self.play_mode.icon())
                                            .size(px(15.))
                                            .text_color(p.text_secondary),
                                    ),
                            )
                            .child(
                                div()
                                    .id("player-prev")
                                    .cursor_pointer()
                                    .size(px(32.))
                                    .rounded(px(99.))
                                    .hover(move |s| s.bg(p.surface_hover))
                                    .flex()
                                    .items_center()
                                    .justify_center()
                                    .child(Icon::new(IconName::SkipBack).size(px(17.)).text_color(p.text_primary)),
                            )
                            .child(
                                div()
                                    .id("player-play-pause")
                                    .cursor_pointer()
                                    .size(px(38.))
                                    .rounded(px(99.))
                                    .bg(p.text_primary)
                                    .flex()
                                    .items_center()
                                    .justify_center()
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.is_playing = !this.is_playing;
                                        cx.notify();
                                    }))
                                    .child(
                                        Icon::new(if self.is_playing {
                                            IconName::Pause
                                        } else {
                                            IconName::Play
                                        })
                                        .size(px(17.))
                                        .text_color(p.background),
                                    ),
                            )
                            .child(
                                div()
                                    .id("player-next")
                                    .cursor_pointer()
                                    .size(px(32.))
                                    .rounded(px(99.))
                                    .hover(move |s| s.bg(p.surface_hover))
                                    .flex()
                                    .items_center()
                                    .justify_center()
                                    .child(Icon::new(IconName::SkipForward).size(px(17.)).text_color(p.text_primary)),
                            )
                            .child(
                                div()
                                    .id("player-karaoke-btn")
                                    .cursor_pointer()
                                    .px(px(9.))
                                    .py(px(4.))
                                    .rounded(px(99.))
                                    .bg(p.accent_soft)
                                    .border_1()
                                    .border_color(p.accent_border)
                                    .flex()
                                    .items_center()
                                    .gap(px(4.))
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.destination = Destination::KaraokePlaylist;
                                        cx.notify();
                                    }))
                                    .child(Icon::new(IconName::MicVocal).size(px(13.)).text_color(p.accent))
                                    .child(
                                        div()
                                            .text_size(px(11.5))
                                            .font_weight(gpui::FontWeight::SEMIBOLD)
                                            .text_color(p.accent)
                                            .child("K歌"),
                                    ),
                            ),
                    )
                    .child(
                        h_flex()
                            .w_full()
                            .items_center()
                            .gap(px(10.))
                            .child(
                                div()
                                    .text_size(px(11.))
                                    .text_color(p.text_tertiary)
                                    .child("00:00"),
                            )
                            .child(
                                div()
                                    .flex_1()
                                    .h(px(4.))
                                    .rounded(px(99.))
                                    .bg(p.surface_elevated)
                                    .child(
                                        div()
                                            .w(px(0.))
                                            .h_full()
                                            .rounded(px(99.))
                                            .bg(p.accent),
                                    ),
                            )
                            .child(
                                div()
                                    .text_size(px(11.))
                                    .text_color(p.text_tertiary)
                                    .child("00:00"),
                            ),
                    ),
            )
            .child(
                // Right: play mode label + volume + queue + fullscreen
                h_flex()
                    .w(px(240.))
                    .items_center()
                    .justify_end()
                    .gap(px(10.))
                    .child(
                        div()
                            .text_size(px(11.))
                            .text_color(p.text_tertiary)
                            .child(self.play_mode.label()),
                    )
                    .child(
                        h_flex()
                            .items_center()
                            .gap(px(6.))
                            .child(Icon::new(IconName::Volume2).size(px(15.)).text_color(p.text_secondary))
                            .child(
                                div()
                                    .w(px(64.))
                                    .h(px(4.))
                                    .rounded(px(99.))
                                    .bg(p.surface_elevated)
                                    .child(
                                        div()
                                            .w(px(64. * self.volume))
                                            .h_full()
                                            .rounded(px(99.))
                                            .bg(p.text_primary),
                                    ),
                            )
                            .child(
                                div()
                                    .text_size(px(11.))
                                    .text_color(p.text_tertiary)
                                    .child(vol_pct),
                            ),
                    )
                    .child(
                        div()
                            .id("player-fullscreen")
                            .cursor_pointer()
                            .size(px(30.))
                            .rounded(px(8.))
                            .hover(move |s| s.bg(p.surface_hover))
                            .flex()
                            .items_center()
                            .justify_center()
                            .child(Icon::new(IconName::Maximize2).size(px(14.)).text_color(p.text_secondary)),
                    ),
            )
    }
}

impl Render for LxPureApp {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let p = self.palette();
        v_flex()
            .size_full()
            .bg(p.background)
            .text_color(p.text_primary)
            .font_family("Microsoft YaHei UI")
            .child(self.render_title_bar(p, cx))
            .child(
                h_flex()
                    .flex_1()
                    .w_full()
                    .min_h_0()
                    .child(self.render_sidebar(p, cx))
                    .child(self.render_content(p)),
            )
            .child(self.render_player_bar(p, cx))
    }
}
