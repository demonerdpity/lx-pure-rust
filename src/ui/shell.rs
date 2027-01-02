use gpui::{
    Animation, AnimationExt, AnyElement, App, AppContext, BoxShadow, ClickEvent, Context, Entity,
    FocusHandle, Focusable, FontWeight, Image, ImageCache, ImageCacheError, ImageCacheItem,
    ImageFormat, InteractiveElement, IntoElement, MouseButton, MouseDownEvent, ObjectFit,
    ParentElement, Render,
    RenderImage, Resource, SharedString, StatefulInteractiveElement, Styled, StyledImage,
    Subscription, UniformListScrollHandle, Window, WindowControlArea, div, image_cache, img,
    linear_color_stop, linear_gradient, prelude::FluentBuilder as _, px, relative, rgb, rgba,
    uniform_list,
};
use std::cmp::Ordering;
use gpui_component::{
    Icon, Theme, ThemeMode, h_flex,
    input::{Input, InputEvent, InputState},
    slider::{Slider, SliderEvent, SliderState},
    tooltip::Tooltip,
    v_flex,
};
use gpui_kit_assets::IconName;
use std::collections::{HashMap, HashSet};
use std::hash::{Hash, Hasher};
use std::path::{Path, PathBuf};
use std::sync::mpsc::Receiver;
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

use crate::core::catalog::{ensure_cached_cover, fetch_lyrics};
use crate::core::downloads::{DownloadRecord, DownloadStore, DownloadTaskState, stage_stream_file};
use crate::core::karaoke_models::{KaraokeLocalStore, KaraokePlaylistItem, KaraokeServerConfig};
use crate::core::karaoke_prep::{KaraokeQueueManager, PymssAddonStatus};
use crate::core::local_music::{extract_ambient_colors, scan_folders};
use crate::core::lyrics::load_sidecar_lrc;
use crate::core::models::{
    AmbientColors, AudioQuality, DiscoveryPlaylist, MusicSource, ParsedLyrics, PlayMode,
    PlaylistDetailResult, Track,
};
use crate::core::player::{PlaybackController, PlaybackSnapshot};
use crate::core::range_stream::HttpRangeStream;
use crate::core::sources::{SourceStore, StoredSource, resolve_playable_url};
use crate::core::store::{LibraryData, LibraryStore};
use crate::core::sync::{LxSyncDevice, SyncDeviceStore, SyncState, push_favorite_delta};
use crate::core::updater::UpdateCheckResult;
use crate::native::audio::{AudioCapabilities, NativeAudioApi};
use crate::native::desktop_lyrics::{
    DesktopLyricsCommand, DesktopLyricsState, DesktopLyricsWindow,
};
use crate::native::karaoke::NativeKaraokeApi;
use crate::native::media::{NativeMediaApi, SmtcStatus};
use crate::native::win_host::{
    HotkeyAction, HotkeyBindings, HotkeyStore, MediaMetaUpdate, SystemCommand, WinSystemHost,
    find_window_by_title, hide_window, is_window_minimized, restore_window,
};
use crate::ui::karaoke_ui::KaraokeRoomState;
use crate::ui::online_pages::SearchScope;
use crate::ui::player_full::{play_mode_icon, render_cover_art, render_full_player};
use crate::ui::theme::{AccentPreset, LxPalette, sync_gpui_theme};

const MAX_GPU_CACHED_IMAGES: usize = 72;

/// Sona adaptive brand icon: obsidian plate on dark UI, warm porcelain on light UI.
fn sona_brand_image(is_dark: bool) -> Arc<Image> {
    static DARK: OnceLock<Arc<Image>> = OnceLock::new();
    static LIGHT: OnceLock<Arc<Image>> = OnceLock::new();
    if is_dark {
        DARK.get_or_init(|| {
            Arc::new(Image::from_bytes(
                ImageFormat::Png,
                include_bytes!("../../assets/brand/sona-icon-dark.png").to_vec(),
            ))
        })
        .clone()
    } else {
        LIGHT
            .get_or_init(|| {
                Arc::new(Image::from_bytes(
                    ImageFormat::Png,
                    include_bytes!("../../assets/brand/sona-icon-light.png").to_vec(),
                ))
            })
            .clone()
    }
}

/// Index cell content shared by local/playlist and online song rows:
/// - current & playing: 3 animated equalizer bars
/// - current & paused: accent play icon
/// - otherwise: 01-style index that swaps to a play icon on row hover
pub(crate) fn render_row_index(
    p: LxPalette,
    idx: usize,
    is_current: bool,
    is_playing: bool,
    row_group: SharedString,
) -> AnyElement {
    if is_current && is_playing {
        let mut bars = h_flex().h(px(14.)).items_end().justify_center().gap(px(2.));
        for bar_idx in 0..3u64 {
            let phase = bar_idx as f32 * 2.1;
            bars = bars.child(
                div()
                    .w(px(2.5))
                    .h(px(4.))
                    .rounded(px(99.))
                    .bg(p.accent)
                    .with_animation(
                        SharedString::from(format!("eq-{row_group}-{bar_idx}")),
                        Animation::new(Duration::from_millis(900))
                            .repeat()
                            .with_max_fps(20.),
                        move |el, progress| {
                            let wave = ((progress * std::f32::consts::TAU) + phase).sin().abs();
                            el.h(px(4. + wave * 9.))
                        },
                    ),
            );
        }
        return div()
            .size_full()
            .flex()
            .items_center()
            .justify_center()
            .child(bars)
            .into_any_element();
    }
    if is_current {
        return div()
            .size_full()
            .flex()
            .items_center()
            .justify_center()
            .child(Icon::new(IconName::Play).size(px(12.)).text_color(p.accent))
            .into_any_element();
    }
    div()
        .relative()
        .size_full()
        .flex()
        .items_center()
        .justify_center()
        .child(
            div()
                .text_size(px(11.5))
                .text_color(p.text_tertiary)
                .group_hover(row_group.clone(), |s| s.opacity(0.))
                .child(format!("{:02}", idx + 1)),
        )
        .child(
            div()
                .absolute()
                .top(px(0.))
                .bottom(px(0.))
                .left(px(0.))
                .right(px(0.))
                .flex()
                .items_center()
                .justify_center()
                .opacity(0.)
                .group_hover(row_group, |s| s.opacity(1.))
                .child(Icon::new(IconName::Play).size(px(12.)).text_color(p.accent)),
        )
        .into_any_element()
}

/// Bounded LRU GPU image cache so scrolling large playlists never leaks RAM/VRAM.
pub struct BoundedImageCache {
    entries: HashMap<u64, (ImageCacheItem, u64)>,
    clock: u64,
}

impl BoundedImageCache {
    pub fn new(cx: &mut App) -> Entity<Self> {
        let entity = cx.new(|_| Self {
            entries: HashMap::new(),
            clock: 0,
        });
        cx.observe_release(&entity, |cache, cx| {
            for (_, (item, _)) in std::mem::take(&mut cache.entries) {
                if let Some(Ok(image)) = item.get() {
                    cx.drop_image(image, None);
                }
            }
        })
        .detach();
        entity
    }

    pub fn clear(&mut self, window: &mut Window, cx: &mut App) {
        for (_, (item, _)) in std::mem::take(&mut self.entries) {
            if let Some(Ok(image)) = item.get() {
                cx.drop_image(image, Some(window));
            }
        }
    }

    fn resource_hash(resource: &Resource) -> u64 {
        let mut hasher = std::collections::hash_map::DefaultHasher::new();
        resource.hash(&mut hasher);
        hasher.finish()
    }
}

impl ImageCache for BoundedImageCache {
    fn load(
        &mut self,
        resource: &Resource,
        window: &mut Window,
        cx: &mut App,
    ) -> Option<Result<Arc<RenderImage>, ImageCacheError>> {
        self.clock = self.clock.wrapping_add(1);
        let key = Self::resource_hash(resource);
        if let Some((item, stamp)) = self.entries.get_mut(&key) {
            *stamp = self.clock;
            return item.use_image(window);
        }
        while self.entries.len() >= MAX_GPU_CACHED_IMAGES {
            let oldest_key = self
                .entries
                .iter()
                .min_by_key(|(_, (_, stamp))| *stamp)
                .map(|(k, _)| *k);
            let Some(victim_key) = oldest_key else {
                break;
            };
            if let Some((victim, _)) = self.entries.remove(&victim_key) {
                if let Some(Ok(image)) = victim.get() {
                    cx.drop_image(image, Some(window));
                }
            }
        }
        let item = ImageCacheItem::new(resource, cx);
        let result = item.use_image(window);
        self.entries.insert(key, (item, self.clock));
        result
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FullPlayerTab {
    Split,
    Vinyl,
    Cover,
    AlbumArtist,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SleepTimer {
    Off,
    Deadline(Instant),
    AfterCurrentTrack,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TrackSortKey {
    Default,
    Title,
    Artist,
    Duration,
}

impl TrackSortKey {
    pub fn label(self) -> &'static str {
        match self {
            Self::Default => "默认顺序",
            Self::Title => "按歌名",
            Self::Artist => "按歌手",
            Self::Duration => "按时长",
        }
    }
}

#[derive(Clone)]
pub(crate) struct PlaylistContextMenu {
    pub x: f32,
    pub y: f32,
    pub id: String,
    pub name: String,
    pub track_count: usize,
}

#[derive(Clone)]
pub(crate) struct RenamingPlaylist {
    pub id: String,
    pub current_name: String,
}

#[derive(Clone)]
enum CollectionHeroKind {
    Playlist { id: String, name: String },
    Favorites,
    LocalMusic,
    Recent,
}

impl CollectionHeroKind {
    fn tag_label(&self) -> &'static str {
        match self {
            Self::Playlist { .. } => "自建歌单",
            Self::Favorites => "红心收藏",
            Self::LocalMusic => "本地无损曲库",
            Self::Recent => "近期足迹",
        }
    }

    fn icon(&self) -> IconName {
        match self {
            Self::Playlist { .. } => IconName::ListMusic,
            Self::Favorites => IconName::Heart,
            Self::LocalMusic => IconName::FolderOpen,
            Self::Recent => IconName::AudioLines,
        }
    }
}

/// Displayed rows for a collection track table, plus the playback queue and
/// the mapping from each displayed row to its index in that queue.
struct TrackTableView {
    display: Vec<Track>,
    queue: Arc<Vec<Track>>,
    index_map: Vec<usize>,
}

fn format_total_duration(total_ms: u64) -> String {
    let total_secs = total_ms / 1000;
    let hours = total_secs / 3600;
    let mins = (total_secs % 3600) / 60;
    if hours > 0 {
        format!("{hours} 小时 {mins} 分钟")
    } else {
        format!("{mins} 分钟")
    }
}

#[derive(Clone, Debug)]
pub(crate) enum ConfirmAction {
    DeletePlaylist { id: String, name: String },
    RemovePlaylistTracks { playlist_id: String, track_ids: Vec<String> },
    RemoveLocalFolder { folder: String },
    DeleteDownloads { track_ids: Vec<String> },
    DeleteSource { id: String, name: String },
    ClearCaches,
    ResetHotkeys,
    DisconnectSync,
    RemoveKaraokeItem { song_key: String },
    DeleteKaraokeRecord { record_id: String },
    ClearPlaybackQueue,
}

#[derive(Clone, Debug)]
pub(crate) struct ConfirmDialog {
    pub title: String,
    pub message: String,
    pub confirm_label: String,
    pub action: ConfirmAction,
}

#[derive(Clone)]
pub(crate) struct TrackContextMenu {
    pub x: f32,
    pub y: f32,
    pub track: Track,
    pub list: Arc<Vec<Track>>,
    pub index: usize,
    pub playlist_id: Option<String>,
    pub is_download_item: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Destination {
    Library,
    Discover,
    Search,
    Favorites,
    LocalMusic,
    Downloads,
    Recent,
    KaraokePlaylist,
    Playlist(String),
    Sources,
    Settings,
}

impl Destination {
    pub fn title<'a>(&'a self, library: &'a LibraryData) -> String {
        match self {
            Self::Library => "音乐库".to_string(),
            Self::Discover => "发现".to_string(),
            Self::Search => "搜索".to_string(),
            Self::Favorites => "我喜欢的".to_string(),
            Self::LocalMusic => "本地音乐".to_string(),
            Self::Downloads => "离线下载".to_string(),
            Self::Recent => "最近播放".to_string(),
            Self::KaraokePlaylist => "卡拉OK歌单".to_string(),
            Self::Playlist(id) => library
                .playlists
                .iter()
                .find(|p| &p.id == id)
                .map(|p| p.name.clone())
                .unwrap_or_else(|| "歌单".to_string()),
            Self::Sources => "音源".to_string(),
            Self::Settings => "设置".to_string(),
        }
    }

    pub fn subtitle(&self) -> &'static str {
        match self {
            Self::Library => "统一管理你的本地曲库、收藏歌单与近期聆听",
            Self::Discover => "官方榜单、热门精选歌单与跨平台网络歌单导入",
            Self::Search => "支持网易云 / QQ / 酷我 / 酷狗聚合搜索与多选批量下载",
            Self::Favorites => "你点亮红心的全部珍藏单曲",
            Self::LocalMusic => "零延迟本地无损 FLAC / WAV / MP3 / OGG / OPUS 播放",
            Self::Downloads => "多选批量下载、音质自动向下兼容与离线标识",
            Self::Recent => "按播放时间倒序记录的历史足迹",
            Self::KaraokePlaylist => "加入即后台排队分离人声，支持本机 RTX GPU 与云端缓存同步",
            Self::Playlist(_) => "自建精选歌单 · 点击任意曲目立即无隙播放",
            Self::Sources => "内置 QuickJS 沙箱运行自定义 LX 音源脚本（支持链接/本地 .js 导入）",
            Self::Settings => "音频输出、托盘低内存模式、全局快捷键、云同步与自动更新",
        }
    }
}

#[allow(dead_code)]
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
    pub(crate) store: LibraryStore,
    pub(crate) library: LibraryData,
    pub(crate) source_store: SourceStore,
    pub(crate) sources: Vec<StoredSource>,
    pub(crate) download_store: DownloadStore,
    pub(crate) downloads: Vec<DownloadRecord>,
    pub(crate) download_tasks: Vec<DownloadTaskState>,
    pub(crate) download_quality: AudioQuality,

    playback: PlaybackController,
    pub(crate) snapshot: PlaybackSnapshot,
    current_lyrics: ParsedLyrics,
    ambient: AmbientColors,
    resolve_generation: u64,
    lyric_generation: u64,

    pub(crate) destination: Destination,
    pub(crate) sidebar_collapsed: bool,
    pub(crate) theme_picker_open: bool,
    pub(crate) full_player_open: bool,
    pub(crate) full_player_tab: FullPlayerTab,
    pub(crate) full_visualizer_enabled: bool,
    pub(crate) full_last_mouse_move: Instant,
    pub(crate) full_idle_dimmed: bool,
    pub(crate) sleep_timer: SleepTimer,
    pub(crate) sleep_timer_open: bool,
    pub(crate) quality_sheet_open: bool,
    pub(crate) artist_picker: Option<Vec<String>>,
    pub(crate) playlist_context_menu: Option<PlaylistContextMenu>,
    pub(crate) renaming_playlist: Option<RenamingPlaylist>,
    pub(crate) collection_search_active: bool,
    pub(crate) track_sort_key: TrackSortKey,
    pub(crate) track_sort_desc: bool,
    pub(crate) lyric_scroll: UniformListScrollHandle,
    pub(crate) lyric_manual_until: Option<Instant>,
    pub(crate) last_auto_lyric_idx: Option<usize>,
    pub(crate) queue_drawer_open: bool,
    pub(crate) active_provider_name: Option<String>,
    creating_playlist: bool,
    pub(crate) playlist_picker_tracks: Option<Vec<Track>>,
    pub(crate) confirm_dialog: Option<ConfirmDialog>,
    pub(crate) context_menu: Option<TrackContextMenu>,
    scanning_local: bool,
    pub(crate) status_toast: Option<String>,
    toast_shown_at: Option<Instant>,
    saved_volume_before_mute: f32,

    // Batch 3 UI state
    pub(crate) search_scope: SearchScope,
    pub(crate) search_results: Vec<Track>,
    pub(crate) searching: bool,
    pub(crate) multi_select_mode: bool,
    pub(crate) selected_track_ids: HashSet<String>,
    pub(crate) discover_source: MusicSource,
    pub(crate) discover_playlists: Vec<DiscoveryPlaylist>,
    pub(crate) discover_detail: Option<PlaylistDetailResult>,
    pub(crate) discover_loading: bool,
    pub(crate) source_importing: bool,
    pub(crate) source_busy_id: Option<String>,
    pub(crate) cover_cache_map: HashMap<String, String>,
    pub(crate) cover_inflight: HashSet<String>,
    pub(crate) cover_failed: HashSet<String>,
    pub(crate) cover_image_cache: Entity<BoundedImageCache>,
    pub(crate) track_list_scroll: UniformListScrollHandle,
    pub(crate) online_list_scroll: UniformListScrollHandle,
    pub(crate) download_list_scroll: UniformListScrollHandle,
    pub(crate) queue_list_scroll: UniformListScrollHandle,

    filter_input: Entity<InputState>,
    new_playlist_input: Entity<InputState>,
    picker_new_playlist_input: Entity<InputState>,
    pub(crate) rename_playlist_input: Entity<InputState>,
    pub(crate) collection_search_input: Entity<InputState>,
    pub(crate) source_url_input: Entity<InputState>,
    pub(crate) search_input: Entity<InputState>,
    pub(crate) share_url_input: Entity<InputState>,
    pub(crate) sync_address_input: Entity<InputState>,
    pub(crate) sync_code_input: Entity<InputState>,
    pub(crate) karaoke_url_input: Entity<InputState>,
    pub(crate) karaoke_token_input: Entity<InputState>,
    seek_slider: Entity<SliderState>,
    volume_slider: Entity<SliderState>,
    is_scrubbing: bool,
    programmatic_seek_update: bool,
    _subscriptions: Vec<Subscription>,

    // Batch 4 system, hotkeys, sync & updater state
    pub(crate) win_host: Option<WinSystemHost>,
    sys_rx: Option<Receiver<SystemCommand>>,
    desktop_lyrics: Option<DesktopLyricsWindow>,
    desktop_lyrics_rx: Option<Receiver<DesktopLyricsCommand>>,
    last_desktop_lyrics_key: String,
    pub(crate) hotkey_store: HotkeyStore,
    pub(crate) hotkey_bindings: HotkeyBindings,
    pub(crate) recording_hotkey: Option<HotkeyAction>,
    pub(crate) hotkey_error: Option<String>,
    pub(crate) hotkey_focus: FocusHandle,
    pub(crate) sync_store: SyncDeviceStore,
    pub(crate) sync_device: Option<LxSyncDevice>,
    pub(crate) sync_state: SyncState,
    pub(crate) update_checking: bool,
    pub(crate) update_result: Option<UpdateCheckResult>,
    pub(crate) update_downloading: bool,
    pub(crate) update_download_progress: f32,
    pub(crate) update_downloaded_path: Option<PathBuf>,
    pub(crate) storage_downloads_bytes: u64,
    pub(crate) storage_cache_bytes: u64,
    pub(crate) allow_quit: bool,
    window_hidden: bool,
    window_minimized: bool,
    cached_hwnd: Option<isize>,
    last_ui_pos_bucket: u64,
    last_smtc_key: String,

    // Batch 5 Desktop Karaoke suite state
    pub(crate) karaoke_store: KaraokeLocalStore,
    pub(crate) karaoke_config: KaraokeServerConfig,
    pub(crate) karaoke_playlist: Vec<KaraokePlaylistItem>,
    pub(crate) karaoke_queue: KaraokeQueueManager,
    pub(crate) karaoke_room: KaraokeRoomState,
    pub(crate) pymss_status: Option<PymssAddonStatus>,
    pub(crate) karaoke_health_text: Option<String>,

    pub(crate) diagnostics: NativeDiagnostics,
}

impl LxPureApp {
    pub fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
        let store = LibraryStore::default_store();
        let library = store.load();
        let source_store = SourceStore::default_store();
        let sources = source_store.load();
        let download_store = DownloadStore::default_store();
        let mut downloads = download_store.load();
        if download_store.prune_missing(&mut downloads) > 0 {
            let _ = download_store.save(&downloads);
        }
        let download_quality = library.preferred_quality;

        let hotkey_store = HotkeyStore::default_store();
        let hotkey_bindings = hotkey_store.load();
        let (win_host, sys_rx) = match WinSystemHost::start(hotkey_bindings.clone(), true) {
            Ok((host, rx)) => (Some(host), Some(rx)),
            Err(err) => {
                tracing::warn!("Failed to start WinSystemHost: {err:#}");
                (None, None)
            }
        };
        let sync_store = SyncDeviceStore::default_store();
        let sync_device = sync_store.load();
        let sync_state = if sync_device.is_some() {
            SyncState::Connected
        } else {
            SyncState::Disconnected
        };
        let hotkey_focus = cx.focus_handle();

        Theme::change(
            if library.is_dark {
                ThemeMode::Dark
            } else {
                ThemeMode::Light
            },
            Some(window),
            cx,
        );
        sync_gpui_theme(
            LxPalette::resolve(
                library.is_dark,
                AccentPreset::from_key(&library.accent_preset),
                None,
            ),
            cx,
        );
        if let (Some(hwnd), Ok(api)) = (find_window_by_title("Sona"), NativeMediaApi::global()) {
            api.set_window_chrome(hwnd, library.is_dark, true);
        }

        let playback = PlaybackController::new(false, library.volume, library.play_mode);
        let snapshot = playback.snapshot();

        let filter_input = cx.new(|cx| InputState::new(window, cx).placeholder("筛选曲名、歌手或专辑…"));
        let new_playlist_input = cx.new(|cx| InputState::new(window, cx).placeholder("输入歌单名称，回车创建"));
        let picker_new_playlist_input =
            cx.new(|cx| InputState::new(window, cx).placeholder("新建歌单名称，回车并直接加入…"));
        let rename_playlist_input =
            cx.new(|cx| InputState::new(window, cx).placeholder("输入新的歌单名称，回车保存…"));
        let collection_search_input =
            cx.new(|cx| InputState::new(window, cx).placeholder("在当前列表中搜索歌名、歌手或专辑…"));
        let cover_image_cache = BoundedImageCache::new(cx);
        let cached_hwnd = find_window_by_title("Sona");
        let source_url_input = cx.new(|cx| {
            InputState::new(window, cx).placeholder("粘贴 LX 自定义音源 .js 链接（支持 GitHub）…")
        });
        let search_input =
            cx.new(|cx| InputState::new(window, cx).placeholder("搜索歌曲、歌手或专辑，回车立即检索…"));
        let share_url_input = cx.new(|cx| {
            InputState::new(window, cx).placeholder("粘贴网易云 / QQ / 酷我歌单链接或 ID…")
        });
        let sync_address_input = cx.new(|cx| {
            InputState::new(window, cx).placeholder("https://sync.example.com（洛雪同步服务地址）")
        });
        let sync_code_input =
            cx.new(|cx| InputState::new(window, cx).placeholder("连接码（首次配对）"));
        let karaoke_store = KaraokeLocalStore::default();
        let karaoke_config = karaoke_store.load_config();
        let karaoke_playlist = karaoke_store.list_playlist();
        let karaoke_queue = KaraokeQueueManager::new(karaoke_store.clone());
        karaoke_queue.refresh_statuses(&karaoke_playlist);
        let init_k_url = karaoke_config.server_url.clone();
        let init_k_tok = karaoke_config.api_token.clone();
        let karaoke_url_input = cx.new(|cx| {
            let mut s = InputState::new(window, cx).placeholder("K 歌服务地址（可选，https://...）");
            if !init_k_url.is_empty() {
                s.set_value(init_k_url, window, cx);
            }
            s
        });
        let karaoke_token_input = cx.new(|cx| {
            let mut s = InputState::new(window, cx).placeholder("访问密钥 Token");
            if !init_k_tok.is_empty() {
                s.set_value(init_k_tok, window, cx);
            }
            s
        });

        let seek_slider = cx.new(|_| SliderState::new().min(0.0).max(1.0).step(0.001).default_value(0.0));
        let volume_slider = cx.new(|_| {
            SliderState::new()
                .min(0.0)
                .max(1.0)
                .step(0.01)
                .default_value(library.volume)
        });

        let mut subscriptions = Vec::new();
        subscriptions.push(cx.subscribe(&filter_input, |_, _, event: &InputEvent, cx| {
            if matches!(event, InputEvent::Change) {
                cx.notify();
            }
        }));
        subscriptions.push(cx.subscribe_in(
            &new_playlist_input,
            window,
            |this, _, event: &InputEvent, window, cx| {
                if matches!(event, InputEvent::PressEnter { .. }) {
                    this.confirm_create_playlist(window, cx);
                }
            },
        ));
        subscriptions.push(cx.subscribe_in(
            &picker_new_playlist_input,
            window,
            |this, _, event: &InputEvent, window, cx| {
                if matches!(event, InputEvent::PressEnter { .. }) {
                    this.create_playlist_and_add_picker_tracks(window, cx);
                }
            },
        ));
        subscriptions.push(cx.subscribe_in(
            &rename_playlist_input,
            window,
            |this, _, event: &InputEvent, window, cx| {
                if matches!(event, InputEvent::PressEnter { .. }) {
                    this.confirm_rename_playlist(window, cx);
                }
            },
        ));
        subscriptions.push(cx.subscribe_in(
            &collection_search_input,
            window,
            |_this, _, event: &InputEvent, _window, cx| {
                if matches!(event, InputEvent::Change) {
                    cx.notify();
                }
            },
        ));
        subscriptions.push(cx.subscribe_in(
            &source_url_input,
            window,
            |this, _, event: &InputEvent, window, cx| {
                if matches!(event, InputEvent::PressEnter { .. }) {
                    this.import_source_from_url(window, cx);
                }
            },
        ));
        subscriptions.push(cx.subscribe(&search_input, |this, _, event: &InputEvent, cx| {
            if matches!(event, InputEvent::PressEnter { .. }) {
                this.run_online_search(cx);
            }
        }));
        subscriptions.push(cx.subscribe_in(
            &share_url_input,
            window,
            |this, _, event: &InputEvent, window, cx| {
                if matches!(event, InputEvent::PressEnter { .. }) {
                    this.import_network_playlist_from_input(window, cx);
                }
            },
        ));
        subscriptions.push(cx.subscribe(&seek_slider, |this, _, event: &SliderEvent, cx| {
            if this.programmatic_seek_update {
                return;
            }
            match event {
                SliderEvent::Change(_) => {
                    this.is_scrubbing = true;
                }
                SliderEvent::Release(val) => {
                    this.is_scrubbing = false;
                    let dur = this.snapshot.duration_ms;
                    if dur > 0 {
                        let target_ms = ((val.start().clamp(0.0, 1.0) as f64) * dur as f64) as u64;
                        this.playback.seek_ms(target_ms);
                        this.snapshot = this.playback.snapshot();
                    }
                    cx.notify();
                }
            }
        }));
        subscriptions.push(cx.subscribe(&volume_slider, |this, _, event: &SliderEvent, cx| {
            match event {
                SliderEvent::Change(val) => {
                    let v = val.start().clamp(0.0, 1.0);
                    this.library.volume = v;
                    this.playback.set_volume(v);
                    cx.notify();
                }
                SliderEvent::Release(val) => {
                    let v = val.start().clamp(0.0, 1.0);
                    this.library.volume = v;
                    this.playback.set_volume(v);
                    this.save_library();
                    cx.notify();
                }
            }
        }));

        // Intercept window close button to hide to system tray & trim memory when enabled
        let weak_close = cx.weak_entity();
        window.on_window_should_close(cx, move |window, cx| {
            let Some(entity) = weak_close.upgrade() else {
                return true;
            };
            entity.update(cx, |this, cx| {
                if !this.allow_quit && this.library.close_to_tray && this.win_host.is_some() {
                    this.hide_to_tray_low_memory(window, cx);
                    false
                } else {
                    this.close_karaoke_sessions();
                    this.desktop_lyrics = None;
                    this.desktop_lyrics_rx = None;
                    this.win_host = None;
                    this.save_library();
                    true
                }
            })
        });

        // 100 ms playback + system command (tray / SMTC / hotkeys) poller
        let weak_self = cx.weak_entity();
        let win_handle = window.window_handle();
        cx.spawn(async move |_, cx| loop {
            cx.background_executor().timer(Duration::from_millis(100)).await;
            let keep_going = cx.update(|cx| {
                let Some(entity) = weak_self.upgrade() else {
                    return false;
                };
                let _ = cx.update_window(win_handle, |_, window, cx| {
                    entity.update(cx, |this, cx| this.on_playback_tick(window, cx));
                });
                true
            });
            if !keep_going {
                break;
            }
        })
        .detach();

        // Non-blocking startup update check + pymss GPU status probe
        let weak_upd = cx.weak_entity();
        cx.spawn(async move |_, cx| {
            cx.background_executor().timer(Duration::from_secs(2)).await;
            let _ = cx.update(|cx| {
                if let Some(entity) = weak_upd.upgrade() {
                    entity.update(cx, |this, cx| {
                        this.refresh_pymss_status_async(cx);
                        this.check_for_updates(false, cx);
                    });
                }
            });
        })
        .detach();

        let mut app = Self {
            store,
            library,
            source_store,
            sources,
            download_store,
            downloads,
            download_tasks: Vec::new(),
            download_quality,
            playback,
            snapshot,
            current_lyrics: ParsedLyrics::default(),
            ambient: AmbientColors::default(),
            resolve_generation: 0,
            lyric_generation: 0,
            destination: Destination::Library,
            sidebar_collapsed: false,
            theme_picker_open: false,
            full_player_open: false,
            full_player_tab: FullPlayerTab::Split,
            full_visualizer_enabled: true,
            full_last_mouse_move: Instant::now(),
            full_idle_dimmed: false,
            sleep_timer: SleepTimer::Off,
            sleep_timer_open: false,
            quality_sheet_open: false,
            artist_picker: None,
            playlist_context_menu: None,
            renaming_playlist: None,
            collection_search_active: false,
            track_sort_key: TrackSortKey::Default,
            track_sort_desc: false,
            lyric_scroll: UniformListScrollHandle::new(),
            lyric_manual_until: None,
            last_auto_lyric_idx: None,
            queue_drawer_open: false,
            active_provider_name: None,
            creating_playlist: false,
            playlist_picker_tracks: None,
            confirm_dialog: None,
            context_menu: None,
            scanning_local: false,
            status_toast: None,
            toast_shown_at: None,
            saved_volume_before_mute: 0.80,
            search_scope: SearchScope::All,
            search_results: Vec::new(),
            searching: false,
            multi_select_mode: false,
            selected_track_ids: HashSet::new(),
            discover_source: MusicSource::Wy,
            discover_playlists: Vec::new(),
            discover_detail: None,
            discover_loading: false,
            source_importing: false,
            source_busy_id: None,
            cover_cache_map: HashMap::new(),
            cover_inflight: HashSet::new(),
            cover_failed: HashSet::new(),
            cover_image_cache,
            track_list_scroll: UniformListScrollHandle::new(),
            online_list_scroll: UniformListScrollHandle::new(),
            download_list_scroll: UniformListScrollHandle::new(),
            queue_list_scroll: UniformListScrollHandle::new(),
            filter_input,
            new_playlist_input,
            picker_new_playlist_input,
            rename_playlist_input,
            collection_search_input,
            source_url_input,
            search_input,
            share_url_input,
            sync_address_input,
            sync_code_input,
            karaoke_url_input,
            karaoke_token_input,
            seek_slider,
            volume_slider,
            is_scrubbing: false,
            programmatic_seek_update: false,
            _subscriptions: subscriptions,
            win_host,
            sys_rx,
            desktop_lyrics: None,
            desktop_lyrics_rx: None,
            last_desktop_lyrics_key: String::new(),
            hotkey_store,
            hotkey_bindings,
            recording_hotkey: None,
            hotkey_error: None,
            hotkey_focus,
            sync_store,
            sync_device,
            sync_state,
            update_checking: false,
            update_result: None,
            update_downloading: false,
            update_download_progress: 0.0,
            update_downloaded_path: None,
            storage_downloads_bytes: 0,
            storage_cache_bytes: 0,
            allow_quit: false,
            window_hidden: false,
            window_minimized: false,
            cached_hwnd,
            last_ui_pos_bucket: u64::MAX,
            last_smtc_key: String::new(),
            karaoke_store,
            karaoke_config,
            karaoke_playlist,
            karaoke_queue,
            karaoke_room: KaraokeRoomState::default(),
            pymss_status: None,
            karaoke_health_text: None,
            diagnostics: NativeDiagnostics::probe(),
        };
        app.refresh_storage_stats();
        if app.library.desktop_lyrics_enabled {
            let _ = app.sync_desktop_lyrics_window();
        }
        app
    }

    pub fn snapshot(&self) -> &PlaybackSnapshot {
        &self.snapshot
    }

    pub fn ambient_colors(&self) -> AmbientColors {
        self.ambient
    }

    pub fn current_lyrics(&self) -> &ParsedLyrics {
        &self.current_lyrics
    }

    pub fn is_favorite(&self, track_id: &str) -> bool {
        self.library.is_favorite(track_id)
    }

    pub fn play_mode(&self) -> PlayMode {
        self.library.play_mode
    }

    pub fn volume(&self) -> f32 {
        self.library.volume
    }

    pub fn seek_slider(&self) -> &Entity<SliderState> {
        &self.seek_slider
    }

    pub fn volume_slider(&self) -> &Entity<SliderState> {
        &self.volume_slider
    }

    pub fn fluid_ambient_bg(&self) -> bool {
        self.library.fluid_ambient_bg
    }

    pub fn show_translation_lyrics(&self) -> bool {
        self.library.show_translation_lyrics
    }

    pub(crate) fn show_toast(&mut self, msg: impl Into<String>, cx: &mut Context<Self>) {
        self.status_toast = Some(msg.into());
        self.toast_shown_at = Some(Instant::now());
        cx.notify();
    }

    pub(crate) fn open_playlist_picker(&mut self, tracks: Vec<Track>, cx: &mut Context<Self>) {
        if tracks.is_empty() {
            return;
        }
        self.context_menu = None;
        self.playlist_picker_tracks = Some(tracks);
        cx.notify();
    }

    pub(crate) fn request_confirm(
        &mut self,
        title: impl Into<String>,
        message: impl Into<String>,
        confirm_label: impl Into<String>,
        action: ConfirmAction,
        cx: &mut Context<Self>,
    ) {
        self.context_menu = None;
        self.confirm_dialog = Some(ConfirmDialog {
            title: title.into(),
            message: message.into(),
            confirm_label: confirm_label.into(),
            action,
        });
        cx.notify();
    }

    pub(crate) fn execute_confirm_action(&mut self, cx: &mut Context<Self>) {
        let Some(dialog) = self.confirm_dialog.take() else {
            return;
        };
        match dialog.action {
            ConfirmAction::DeletePlaylist { id, name } => {
                self.library.delete_playlist(&id);
                self.save_library();
                if self.destination == Destination::Playlist(id) {
                    self.destination = Destination::Library;
                }
                self.multi_select_mode = false;
                self.selected_track_ids.clear();
                self.show_toast(format!("已删除歌单「{name}」"), cx);
            }
            ConfirmAction::RemovePlaylistTracks {
                playlist_id,
                track_ids,
            } => {
                let count = track_ids.len();
                for tid in &track_ids {
                    self.library.remove_track_from_playlist(&playlist_id, tid);
                    self.selected_track_ids.remove(tid);
                }
                self.save_library();
                if self.selected_track_ids.is_empty() {
                    self.multi_select_mode = false;
                }
                self.show_toast(
                    if count == 1 {
                        "已从歌单移除曲目".to_string()
                    } else {
                        format!("已从歌单移除 {count} 首曲目")
                    },
                    cx,
                );
            }
            ConfirmAction::RemoveLocalFolder { folder } => {
                self.remove_local_folder(&folder, cx);
            }
            ConfirmAction::DeleteDownloads { track_ids } => {
                let count = track_ids.len();
                for tid in &track_ids {
                    self.remove_download_by_id_silent(tid);
                    self.selected_track_ids.remove(tid);
                }
                self.save_downloads();
                if self.selected_track_ids.is_empty() {
                    self.multi_select_mode = false;
                }
                self.refresh_storage_stats();
                self.show_toast(format!("已删除 {count} 个离线音频文件"), cx);
            }
            ConfirmAction::DeleteSource { id, name } => {
                self.sources.retain(|s| s.id != id);
                self.save_sources();
                self.show_toast(format!("已删除音源「{name}」"), cx);
            }
            ConfirmAction::ClearCaches => {
                self.clear_app_caches(cx);
            }
            ConfirmAction::ResetHotkeys => {
                self.clear_all_hotkeys(cx);
            }
            ConfirmAction::DisconnectSync => {
                self.disconnect_lx_sync(cx);
            }
            ConfirmAction::RemoveKaraokeItem { song_key } => {
                self.remove_from_karaoke_playlist(&song_key, cx);
            }
            ConfirmAction::DeleteKaraokeRecord { record_id } => {
                let _ = self.karaoke_store.delete_record(&record_id);
                if let Some(t) = self.karaoke_room.track.as_ref() {
                    let sk = crate::core::karaoke_models::karaoke_song_key(&t.title, &t.artist);
                    self.karaoke_room.song_records =
                        self.karaoke_store.list_records(Some(&sk));
                }
                self.show_toast("已删除录唱记录", cx);
            }
            ConfirmAction::ClearPlaybackQueue => {
                self.playback.clear_queue();
                self.snapshot = self.playback.snapshot();
                self.current_lyrics = ParsedLyrics::default();
                self.show_toast("已清空播放队列", cx);
            }
        }
    }

    // -----------------------------------------------------------------------
    // Flagship Player, Lyrics, Sleep Timer, Quality & Playlist Helpers
    // -----------------------------------------------------------------------

    pub fn current_lyric_offset_ms(&self) -> i64 {
        self.snapshot
            .current_track
            .as_ref()
            .and_then(|t| self.library.lyric_offsets_ms.get(&t.id).copied())
            .unwrap_or(0)
    }

    pub fn effective_lyric_position_ms(&self) -> u64 {
        let pos = self.snapshot.position_ms as i64;
        (pos + self.current_lyric_offset_ms()).max(0) as u64
    }

    pub fn adjust_lyric_offset_ms(&mut self, delta_ms: i64, cx: &mut Context<Self>) {
        let Some(id) = self.snapshot.current_track.as_ref().map(|t| t.id.clone()) else {
            return;
        };
        let next = (self.current_lyric_offset_ms() + delta_ms).clamp(-15_000, 15_000);
        if next == 0 {
            self.library.lyric_offsets_ms.remove(&id);
        } else {
            self.library.lyric_offsets_ms.insert(id, next);
        }
        self.save_library();
        let secs = next as f64 / 1000.0;
        self.show_toast(format!("歌词时间偏移：{secs:+.1} 秒"), cx);
    }

    pub fn reset_lyric_offset(&mut self, cx: &mut Context<Self>) {
        let Some(id) = self.snapshot.current_track.as_ref().map(|t| t.id.clone()) else {
            return;
        };
        self.library.lyric_offsets_ms.remove(&id);
        self.save_library();
        self.show_toast("已重置歌词时间偏移", cx);
    }

    pub fn lyric_font_scale(&self) -> u8 {
        self.library.lyric_font_scale.min(2)
    }

    pub fn lyric_align_center(&self) -> bool {
        self.library.lyric_align_center
    }

    pub fn cycle_lyric_font_scale(&mut self, cx: &mut Context<Self>) {
        self.library.lyric_font_scale = (self.library.lyric_font_scale + 1) % 3;
        self.save_library();
        let label = match self.library.lyric_font_scale {
            0 => "小",
            2 => "大",
            _ => "中",
        };
        self.show_toast(format!("歌词字号：{label}"), cx);
    }

    pub fn toggle_lyric_align(&mut self, cx: &mut Context<Self>) {
        self.library.lyric_align_center = !self.library.lyric_align_center;
        self.save_library();
        cx.notify();
    }

    pub fn toggle_translation_lyrics(&mut self, cx: &mut Context<Self>) {
        self.library.show_translation_lyrics = !self.library.show_translation_lyrics;
        self.save_library();
        cx.notify();
    }

    pub fn copy_current_lyrics(&mut self, cx: &mut Context<Self>) {
        if self.current_lyrics.lines.is_empty() {
            self.show_toast("当前歌曲暂无可复制的歌词", cx);
            return;
        }
        let mut text = String::new();
        for line in &self.current_lyrics.lines {
            text.push_str(&line.text);
            text.push('\n');
            if self.library.show_translation_lyrics {
                if let Some(tr) = line.translation.as_deref() {
                    text.push_str(tr);
                    text.push('\n');
                }
            }
        }
        cx.write_to_clipboard(gpui::ClipboardItem::new_string(text));
        self.show_toast("已复制完整歌词到剪贴板", cx);
    }

    pub fn set_full_player_tab(&mut self, tab: FullPlayerTab, cx: &mut Context<Self>) {
        self.full_player_tab = tab;
        cx.notify();
    }

    pub fn on_lyric_manual_scroll(&mut self, cx: &mut Context<Self>) {
        self.lyric_manual_until = Some(Instant::now() + Duration::from_secs(3));
        cx.notify();
    }

    pub fn is_lyric_manual_paused(&self) -> bool {
        self.lyric_manual_until
            .is_some_and(|until| Instant::now() < until)
    }

    pub fn return_to_active_lyric(&mut self, cx: &mut Context<Self>) {
        self.lyric_manual_until = None;
        let pos = self.effective_lyric_position_ms();
        if let Some(idx) = self.current_lyrics.active_index_at(pos) {
            self.lyric_scroll
                .scroll_to_item(idx, gpui::ScrollStrategy::Center);
            self.last_auto_lyric_idx = Some(idx);
        }
        cx.notify();
    }

    pub fn set_sleep_timer_minutes(&mut self, mins: Option<u64>, cx: &mut Context<Self>) {
        self.sleep_timer_open = false;
        match mins {
            Some(m) if m > 0 => {
                self.sleep_timer = SleepTimer::Deadline(Instant::now() + Duration::from_secs(m * 60));
                self.show_toast(format!("已开启睡眠定时：{m} 分钟后暂停播放"), cx);
            }
            _ => {
                self.sleep_timer = SleepTimer::Off;
                self.show_toast("已关闭睡眠定时", cx);
            }
        }
    }

    pub fn set_sleep_timer_after_track(&mut self, cx: &mut Context<Self>) {
        self.sleep_timer_open = false;
        self.sleep_timer = SleepTimer::AfterCurrentTrack;
        self.show_toast("已设定：播完当前曲目后自动暂停", cx);
    }

    pub fn sleep_timer_badge_text(&self) -> Option<String> {
        match self.sleep_timer {
            SleepTimer::Off => None,
            SleepTimer::AfterCurrentTrack => Some("本曲后停".to_string()),
            SleepTimer::Deadline(deadline) => {
                let rem = deadline.saturating_duration_since(Instant::now()).as_secs();
                let mins = rem / 60;
                let secs = rem % 60;
                Some(format!("{mins:02}:{secs:02}"))
            }
        }
    }

    pub fn switch_current_track_quality(
        &mut self,
        quality: AudioQuality,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.quality_sheet_open = false;
        self.library.preferred_quality = quality;
        self.save_library();
        let Some(idx) = self.snapshot.current_index else {
            self.show_toast(format!("已切换偏好音质为 {}", quality.label()), cx);
            return;
        };
        let Some(mut track) = self.snapshot.current_track.clone() else {
            return;
        };
        if track.source == MusicSource::Local {
            self.show_toast(format!("偏好音质已设为 {}（本地文件按原文件播放）", quality.label()), cx);
            return;
        }
        track.local_path = None;
        self.resolve_and_play_online_at(idx, track, window, cx);
    }

    pub fn switch_current_track_source(
        &mut self,
        source_id: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.quality_sheet_open = false;
        let Some(idx) = self.snapshot.current_index else {
            return;
        };
        let Some(mut track) = self.snapshot.current_track.clone() else {
            return;
        };
        if track.source == MusicSource::Local {
            self.show_toast("本地音频无需切换音源", cx);
            return;
        }
        // Promote the chosen source to the front of self.sources so resolve_playable_url tries it first
        if let Some(pos) = self.sources.iter().position(|s| s.id == source_id) {
            if pos > 0 {
                let picked = self.sources.remove(pos);
                self.sources.insert(0, picked);
                let _ = self.source_store.save(&self.sources);
            }
        }
        track.local_path = None;
        self.resolve_and_play_online_at(idx, track, window, cx);
    }

    pub fn retry_current_track_alternate_source(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.quality_sheet_open = false;
        let Some(idx) = self.snapshot.current_index else {
            return;
        };
        let Some(mut track) = self.snapshot.current_track.clone() else {
            return;
        };
        if track.source == MusicSource::Local {
            self.show_toast("本地音频无需换源", cx);
            return;
        }
        // Rotate alternates so next candidate platform is tried first
        if !track.alternates.is_empty() {
            let next_primary = track.alternates.remove(0);
            let mut old = track.clone();
            old.alternates.clear();
            let mut rotated = next_primary;
            rotated.alternates = track.alternates;
            rotated.alternates.push(old);
            rotated.local_path = None;
            self.resolve_and_play_online_at(idx, rotated, window, cx);
        } else {
            track.local_path = None;
            self.resolve_and_play_online_at(idx, track, window, cx);
        }
    }

    pub fn search_for_artist(
        &mut self,
        artist: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let query = artist.trim().to_string();
        if query.is_empty() {
            return;
        }
        self.artist_picker = None;
        self.full_player_open = false;
        self.destination = Destination::Search;
        self.search_input
            .update(cx, |input, cx| input.set_value(query, window, cx));
        self.run_online_search(cx);
    }

    pub fn click_artist_label(
        &mut self,
        raw_artist: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let artists = crate::core::lyrics::split_artists(raw_artist);
        match artists.len() {
            0 => {}
            1 => self.search_for_artist(artists[0].clone(), window, cx),
            _ => {
                self.artist_picker = Some(artists);
                cx.notify();
            }
        }
    }

    pub fn open_rename_playlist(
        &mut self,
        id: String,
        current_name: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.playlist_context_menu = None;
        self.rename_playlist_input
            .update(cx, |input, cx| input.set_value(current_name.clone(), window, cx));
        self.renaming_playlist = Some(RenamingPlaylist { id, current_name });
        let focus = self.rename_playlist_input.read(cx).focus_handle(cx);
        window.focus(&focus, cx);
        cx.notify();
    }

    pub fn confirm_rename_playlist(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(target) = self.renaming_playlist.take() else {
            return;
        };
        let next_name = self
            .rename_playlist_input
            .read(cx)
            .value()
            .trim()
            .to_string();
        if next_name.is_empty() {
            self.show_toast("歌单名称不能为空", cx);
            return;
        }
        if self.library.rename_playlist(&target.id, &next_name) {
            self.save_library();
            self.rename_playlist_input
                .update(cx, |input, cx| input.set_value("", window, cx));
            self.show_toast(format!("歌单已重命名为「{next_name}」"), cx);
        }
    }

    pub fn shuffle_play_tracks(
        &mut self,
        tracks: Vec<Track>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if tracks.is_empty() {
            return;
        }
        self.library.play_mode = PlayMode::Shuffle;
        self.playback.set_play_mode(PlayMode::Shuffle);
        self.save_library();
        let start = (rand::random::<u64>() as usize) % tracks.len();
        self.play_tracks(tracks, start, window, cx);
    }

    pub fn jump_to_playing_in_list(&mut self, tracks: &[Track], cx: &mut Context<Self>) {
        let Some(cur_id) = self
            .snapshot
            .current_track
            .as_ref()
            .map(|t| t.id.as_str())
        else {
            self.show_toast("当前没有正在播放的歌曲", cx);
            return;
        };
        if let Some(pos) = tracks.iter().position(|t| t.id == cur_id) {
            self.track_list_scroll
                .scroll_to_item(pos, gpui::ScrollStrategy::Center);
            cx.notify();
        } else {
            self.show_toast("当前播放歌曲不在此列表中", cx);
        }
    }

    pub fn toggle_desktop_lyrics(&mut self, cx: &mut Context<Self>) {
        self.library.desktop_lyrics_enabled = !self.library.desktop_lyrics_enabled;
        if !self.library.desktop_lyrics_enabled {
            self.library.desktop_lyrics_locked = false;
        }
        self.save_library();
        match self.sync_desktop_lyrics_window() {
            Ok(()) => self.show_toast(
                if self.library.desktop_lyrics_enabled {
                    "已开启桌面悬浮歌词（悬停可拖动或锁定穿透）"
                } else {
                    "已关闭桌面悬浮歌词"
                },
                cx,
            ),
            Err(err) => self.show_toast(format!("桌面歌词启动失败：{err}"), cx),
        }
    }

    pub fn set_desktop_lyrics_locked(&mut self, locked: bool, cx: &mut Context<Self>) {
        self.library.desktop_lyrics_locked = locked;
        self.save_library();
        if let Some(win) = self.desktop_lyrics.as_ref() {
            win.set_locked(locked);
        }
        self.last_desktop_lyrics_key.clear();
        self.push_desktop_lyrics_update();
        self.show_toast(
            if locked {
                "桌面歌词已锁定鼠标穿透（可在托盘右键或播放栏解锁）"
            } else {
                "桌面歌词已解锁，可拖动位置"
            },
            cx,
        );
    }

    pub(crate) fn close_desktop_lyrics(&mut self) {
        self.desktop_lyrics = None;
        self.desktop_lyrics_rx = None;
        self.last_desktop_lyrics_key.clear();
    }

    pub(crate) fn sync_desktop_lyrics_window(&mut self) -> Result<(), String> {
        if self.library.desktop_lyrics_enabled {
            if self.desktop_lyrics.is_none() {
                let init = self.build_desktop_lyrics_state();
                match DesktopLyricsWindow::open(self.library.desktop_lyrics_pos, init) {
                    Ok((win, rx)) => {
                        self.desktop_lyrics = Some(win);
                        self.desktop_lyrics_rx = Some(rx);
                        self.last_desktop_lyrics_key.clear();
                    }
                    Err(err) => {
                        let msg = format!("{err:#}");
                        tracing::warn!("Desktop lyrics window failed to open: {msg}");
                        self.library.desktop_lyrics_enabled = false;
                        self.save_library();
                        return Err(msg);
                    }
                }
            }
            self.push_desktop_lyrics_update();
        } else {
            self.desktop_lyrics = None;
            self.desktop_lyrics_rx = None;
            self.last_desktop_lyrics_key.clear();
        }
        Ok(())
    }

    fn build_desktop_lyrics_state(&self) -> DesktopLyricsState {
        let pos_ms = self.effective_lyric_position_ms();
        let active_idx = self.current_lyrics.active_index_at(pos_ms);
        let (primary, secondary, word_progress) = match active_idx {
            Some(idx) => {
                let line = &self.current_lyrics.lines[idx];
                let progress = if !line.words.is_empty() {
                    let first = line.words.first().map(|w| w.start_ms).unwrap_or(line.time_ms);
                    let last_end = line
                        .words
                        .last()
                        .map(|w| w.start_ms + w.duration_ms.max(120))
                        .unwrap_or(first + 1);
                    let span = last_end.saturating_sub(first).max(1);
                    (pos_ms.saturating_sub(first) as f32 / span as f32).clamp(0.0, 1.0)
                } else {
                    let next_ms = self
                        .current_lyrics
                        .lines
                        .get(idx + 1)
                        .map(|n| n.time_ms)
                        .unwrap_or(line.time_ms + 4_000);
                    let span = next_ms.saturating_sub(line.time_ms).max(500);
                    (pos_ms.saturating_sub(line.time_ms) as f32 / span as f32).clamp(0.0, 1.0)
                };
                let sec = if self.library.show_translation_lyrics {
                    line.translation.clone().or_else(|| {
                        self.current_lyrics
                            .lines
                            .get(idx + 1)
                            .map(|n| n.text.clone())
                    })
                } else {
                    self.current_lyrics
                        .lines
                        .get(idx + 1)
                        .map(|n| n.text.clone())
                }
                .unwrap_or_default();
                (line.text.clone(), sec, progress)
            }
            None => {
                let title = self
                    .snapshot
                    .current_track
                    .as_ref()
                    .map(|t| format!("{} — {}", t.title, t.artist))
                    .unwrap_or_else(|| "Sona · 桌面歌词".to_string());
                (title, String::new(), 0.0)
            }
        };
        DesktopLyricsState {
            primary,
            secondary,
            word_progress,
            is_playing: self.snapshot.is_playing,
            font_size: self.library.desktop_lyrics_font_size.clamp(18, 48),
            locked: self.library.desktop_lyrics_locked,
        }
    }

    fn push_desktop_lyrics_update(&mut self) {
        if !self.library.desktop_lyrics_enabled {
            return;
        }
        let state = self.build_desktop_lyrics_state();
        let prog_bucket = (state.word_progress * 40.0).round() as i32;
        let key = format!(
            "{}|{}|{}|{}|{}|{}",
            state.primary,
            state.secondary,
            prog_bucket,
            state.is_playing,
            state.font_size,
            state.locked
        );
        if key == self.last_desktop_lyrics_key {
            return;
        }
        self.last_desktop_lyrics_key = key;
        if let Some(win) = self.desktop_lyrics.as_ref() {
            win.update(state);
        }
    }

    fn drain_desktop_lyrics_commands(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let mut cmds = Vec::new();
        if let Some(rx) = self.desktop_lyrics_rx.as_ref() {
            while let Ok(cmd) = rx.try_recv() {
                cmds.push(cmd);
            }
        }
        for cmd in cmds {
            match cmd {
                DesktopLyricsCommand::Previous => self.play_prev(window, cx),
                DesktopLyricsCommand::TogglePlayPause => self.toggle_play_pause(cx),
                DesktopLyricsCommand::Next => self.play_next(window, cx),
                DesktopLyricsCommand::ToggleLock => {
                    let next = !self.library.desktop_lyrics_locked;
                    self.set_desktop_lyrics_locked(next, cx);
                }
                DesktopLyricsCommand::FontSmaller => {
                    self.library.desktop_lyrics_font_size =
                        self.library.desktop_lyrics_font_size.saturating_sub(2).clamp(18, 48);
                    self.save_library();
                    self.push_desktop_lyrics_update();
                }
                DesktopLyricsCommand::FontLarger => {
                    self.library.desktop_lyrics_font_size =
                        (self.library.desktop_lyrics_font_size + 2).clamp(18, 48);
                    self.save_library();
                    self.push_desktop_lyrics_update();
                }
                DesktopLyricsCommand::Close => {
                    self.library.desktop_lyrics_enabled = false;
                    self.library.desktop_lyrics_locked = false;
                    self.save_library();
                    let _ = self.sync_desktop_lyrics_window();
                    cx.notify();
                }
                DesktopLyricsCommand::PositionChanged(x, y) => {
                    self.library.desktop_lyrics_pos = Some((x, y));
                    self.save_library();
                }
            }
        }
    }

    pub fn cycle_track_sort(&mut self, key: TrackSortKey, cx: &mut Context<Self>) {
        if self.track_sort_key == key && key != TrackSortKey::Default {
            self.track_sort_desc = !self.track_sort_desc;
        } else {
            self.track_sort_key = key;
            self.track_sort_desc = false;
        }
        let order = if self.track_sort_key == TrackSortKey::Default {
            self.track_sort_key.label().to_string()
        } else {
            format!(
                "{}{}",
                self.track_sort_key.label(),
                if self.track_sort_desc { " ↓" } else { " ↑" }
            )
        };
        self.show_toast(format!("当前排序：{order}"), cx);
        self.track_list_scroll
            .scroll_to_item(0, gpui::ScrollStrategy::Top);
        cx.notify();
    }

    pub(crate) fn any_input_focused(&self, window: &Window, cx: &App) -> bool {
        [
            &self.filter_input,
            &self.new_playlist_input,
            &self.picker_new_playlist_input,
            &self.rename_playlist_input,
            &self.collection_search_input,
            &self.source_url_input,
            &self.search_input,
            &self.share_url_input,
            &self.sync_address_input,
            &self.sync_code_input,
            &self.karaoke_url_input,
            &self.karaoke_token_input,
        ]
        .into_iter()
        .any(|input| input.read(cx).focus_handle(cx).is_focused(window))
    }

    pub(crate) fn focus_collection_search_input(
        &self,
        window: &mut Window,
        cx: &mut App,
    ) {
        let focus = if matches!(self.destination, Destination::LocalMusic) {
            self.filter_input.read(cx).focus_handle(cx)
        } else {
            self.collection_search_input.read(cx).focus_handle(cx)
        };
        window.focus(&focus, cx);
    }

    pub(crate) fn focus_global_search_input(&self, window: &mut Window, cx: &mut App) {
        let focus = self.search_input.read(cx).focus_handle(cx);
        window.focus(&focus, cx);
    }

    fn active_collection_query(&self, cx: &App, is_local: bool) -> String {
        if !self.collection_search_active {
            return String::new();
        }
        let raw = if is_local {
            self.filter_input.read(cx).value()
        } else {
            self.collection_search_input.read(cx).value()
        };
        raw.trim().to_lowercase()
    }

    fn sorted_track_indices(&self, tracks: &[Track]) -> Vec<usize> {
        let mut indices: Vec<usize> = (0..tracks.len()).collect();
        if self.track_sort_key == TrackSortKey::Default {
            return indices;
        }
        let desc = self.track_sort_desc;
        indices.sort_by(|&a, &b| {
            let ordering = match self.track_sort_key {
                TrackSortKey::Default => Ordering::Equal,
                TrackSortKey::Title => tracks[a]
                    .title
                    .to_lowercase()
                    .cmp(&tracks[b].title.to_lowercase()),
                TrackSortKey::Artist => tracks[a]
                    .artist
                    .to_lowercase()
                    .cmp(&tracks[b].artist.to_lowercase()),
                TrackSortKey::Duration => tracks[a].duration_ms.cmp(&tracks[b].duration_ms),
            };
            if desc {
                ordering.reverse()
            } else {
                ordering
            }
        });
        indices
    }

    fn build_track_view(&self, full: &[Track], query: &str) -> TrackTableView {
        let sorted = self.sorted_track_indices(full);
        if query.is_empty() {
            let display: Vec<Track> = sorted.iter().map(|&i| full[i].clone()).collect();
            let count = display.len();
            TrackTableView {
                queue: Arc::new(display.clone()),
                display,
                index_map: (0..count).collect(),
            }
        } else {
            let matched: Vec<usize> = sorted
                .into_iter()
                .filter(|&i| {
                    let track = &full[i];
                    track.title.to_lowercase().contains(query)
                        || track.artist.to_lowercase().contains(query)
                        || track.album.to_lowercase().contains(query)
                })
                .collect();
            let display: Vec<Track> = matched.iter().map(|&i| full[i].clone()).collect();
            TrackTableView {
                display,
                queue: Arc::new(full.to_vec()),
                index_map: matched,
            }
        }
    }

    pub(crate) fn create_playlist_and_add_picker_tracks(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let name = self
            .picker_new_playlist_input
            .read(cx)
            .value()
            .trim()
            .to_string();
        if name.is_empty() {
            return;
        }
        let pl_id = self.library.create_playlist(&name);
        let mut added = 0usize;
        if let Some(tracks) = self.playlist_picker_tracks.take() {
            for t in &tracks {
                if self.library.add_track_to_playlist(&pl_id, t) {
                    added += 1;
                }
            }
        }
        self.save_library();
        self.picker_new_playlist_input
            .update(cx, |input, cx| input.set_value("", window, cx));
        self.multi_select_mode = false;
        self.selected_track_ids.clear();
        self.show_toast(format!("已创建歌单「{name}」并加入 {added} 首曲目"), cx);
    }

    pub(crate) fn add_picker_tracks_to_playlist(
        &mut self,
        pl_id: &str,
        pl_name: &str,
        cx: &mut Context<Self>,
    ) {
        let Some(tracks) = self.playlist_picker_tracks.take() else {
            return;
        };
        let total = tracks.len();
        let mut added = 0usize;
        for t in &tracks {
            if self.library.add_track_to_playlist(pl_id, t) {
                added += 1;
            }
        }
        self.save_library();
        self.multi_select_mode = false;
        self.selected_track_ids.clear();
        let msg = if added == 0 {
            format!("歌单「{pl_name}」中已有选中的曲目")
        } else if total == 1 {
            format!("已加入歌单「{pl_name}」")
        } else {
            format!("已加入 {added} 首曲目到歌单「{pl_name}」")
        };
        self.show_toast(msg, cx);
    }

    pub(crate) fn open_track_context_menu(
        &mut self,
        event: &MouseDownEvent,
        track: Track,
        list: Arc<Vec<Track>>,
        index: usize,
        playlist_id: Option<String>,
        is_download_item: bool,
        cx: &mut Context<Self>,
    ) {
        self.context_menu = Some(TrackContextMenu {
            x: f32::from(event.position.x),
            y: f32::from(event.position.y),
            track,
            list,
            index,
            playlist_id,
            is_download_item,
        });
        cx.notify();
    }

    fn release_inactive_ui_memory(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.cover_image_cache
            .update(cx, |cache, cx| cache.clear(window, cx));
        cx.spawn(async move |_, cx| {
            cx.background_executor()
                .timer(Duration::from_millis(600))
                .await;
            if let Ok(api) = NativeMediaApi::global() {
                api.trim_working_set();
            }
        })
        .detach();
    }

    pub(crate) fn hide_to_tray_low_memory(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let hwnd = self.cached_hwnd.or_else(|| {
            let found = find_window_by_title("Sona");
            self.cached_hwnd = found;
            found
        });
        if let Some(hwnd) = hwnd {
            hide_window(hwnd);
            self.window_hidden = true;
            self.context_menu = None;
            // Drop transient GPU image textures & online listings for ultra-low background RAM
            self.search_results.clear();
            self.discover_playlists.clear();
            self.cover_image_cache
                .update(cx, |cache, cx| cache.clear(window, cx));
            if self.sync_device.is_some() {
                self.sync_state = SyncState::PausedBackground;
            }
            cx.spawn(async move |_, cx| {
                cx.background_executor().timer(Duration::from_millis(900)).await;
                if let Ok(api) = NativeMediaApi::global() {
                    api.trim_working_set();
                }
            })
            .detach();
            cx.notify();
        }
    }

    fn restore_from_tray(&mut self, cx: &mut Context<Self>) {
        if let Some(hwnd) = self
            .cached_hwnd
            .or_else(|| find_window_by_title("Sona"))
        {
            self.cached_hwnd = Some(hwnd);
            restore_window(hwnd);
        }
        self.window_hidden = false;
        self.window_minimized = false;
        if self.sync_device.is_some() && self.sync_state == SyncState::PausedBackground {
            self.sync_state = SyncState::Connected;
        }
        if matches!(self.destination, Destination::Discover)
            && self.discover_playlists.is_empty()
            && self.discover_detail.is_none()
            && !self.discover_loading
        {
            let src = self.discover_source;
            self.load_discover_overview(src, cx);
        } else {
            cx.notify();
        }
    }

    fn push_smtc_update(&mut self) {
        let Some(host) = self.win_host.as_ref() else {
            return;
        };
        let track = self.snapshot.current_track.as_ref();
        let status = match track {
            None => SmtcStatus::Closed,
            Some(_) if self.snapshot.is_playing => SmtcStatus::Playing,
            Some(_) => SmtcStatus::Paused,
        };
        let can_nav = self.snapshot.queue_len > 1;
        let title = track.map(|t| t.title.clone()).unwrap_or_default();
        let artist = track.map(|t| t.artist.clone()).unwrap_or_default();
        let bucket = self.snapshot.position_ms / 5_000;
        let key = format!(
            "{:?}|{}|{}|{}|{}|{}",
            status, can_nav, title, artist, self.snapshot.duration_ms, bucket
        );
        if key == self.last_smtc_key {
            return;
        }
        self.last_smtc_key = key;
        host.update_media(MediaMetaUpdate {
            status,
            can_prev: track.is_some() && (can_nav || self.snapshot.position_ms > 3_000),
            can_next: can_nav,
            title,
            artist,
            position_ms: self.snapshot.position_ms,
            duration_ms: self.snapshot.duration_ms,
        });
    }

    pub fn set_full_player(&mut self, open: bool, cx: &mut Context<Self>) {
        if open {
            self.full_last_mouse_move = Instant::now();
            self.full_idle_dimmed = false;
        }
        self.full_player_open = open;
        cx.notify();
    }

    pub fn toggle_queue_drawer(&mut self, cx: &mut Context<Self>) {
        self.queue_drawer_open = !self.queue_drawer_open;
        cx.notify();
    }

    fn palette(&self) -> LxPalette {
        LxPalette::resolve(
            self.library.is_dark,
            AccentPreset::from_key(&self.library.accent_preset),
            self.snapshot.current_track.as_ref().map(|_| self.ambient),
        )
    }

    fn set_accent_preset(&mut self, key: &str, cx: &mut Context<Self>) {
        if self.library.accent_preset != key {
            self.library.accent_preset = key.to_string();
            self.save_library();
        }
        let p = self.palette();
        sync_gpui_theme(p, cx);
        cx.notify();
    }

    pub(crate) fn save_library(&self) {
        if let Err(err) = self.store.save(&self.library) {
            tracing::warn!("Failed to persist library.json: {err:#}");
        }
    }

    fn on_track_started(&mut self, track: &Track, window: &mut Window, cx: &mut Context<Self>) {
        if track.source == MusicSource::Local {
            self.active_provider_name = None;
        }
        self.library.record_recent(track);
        self.save_library();
        let sidecar = track
            .local_path
            .as_deref()
            .and_then(|p| load_sidecar_lrc(Path::new(p)));
        let need_online_lyrics = sidecar.is_none();
        self.current_lyrics = sidecar.unwrap_or_default();

        let cover_local = self.resolved_cover_for(track);
        self.ambient = extract_ambient_colors(cover_local.as_deref().map(Path::new));
        let pal = self.palette();
        sync_gpui_theme(pal, cx);
        self.programmatic_seek_update = true;
        self.seek_slider.update(cx, |s, cx| s.set_value(0.0, window, cx));
        self.programmatic_seek_update = false;
        self.status_toast = None;

        // Fetch online lyrics & cover art in background when missing locally.
        if need_online_lyrics || (cover_local.is_none() && track.cover_url.is_some()) {
            self.lyric_generation += 1;
            let seq = self.lyric_generation;
            let track_clone = track.clone();
            let covers_dir = self.store.covers_dir();
            cx.spawn(async move |weak, cx| {
                let (lyrics_opt, cover_opt) = cx
                    .background_executor()
                    .spawn(async move {
                        let lyrics_opt = if need_online_lyrics {
                            fetch_lyrics(&track_clone)
                        } else {
                            None
                        };
                        let cover_opt = if cover_local.is_none() {
                            track_clone
                                .cover_url
                                .as_deref()
                                .and_then(|u| ensure_cached_cover(u, &covers_dir))
                        } else {
                            None
                        };
                        (lyrics_opt, cover_opt)
                    })
                    .await;
                let _ = weak.update(cx, |this, cx| {
                    if this.lyric_generation != seq {
                        return;
                    }
                    let mut changed = false;
                    if let Some(lyrics) = lyrics_opt {
                        if !lyrics.is_empty() {
                            this.current_lyrics = lyrics;
                            changed = true;
                        }
                    }
                    if let Some(cover_path) = cover_opt {
                        if let Some(url) = this
                            .snapshot
                            .current_track
                            .as_ref()
                            .and_then(|t| t.cover_url.clone())
                        {
                            this.cover_cache_map.insert(url, cover_path.clone());
                        }
                        if let Some(cur) = this.snapshot.current_track.as_mut() {
                            cur.cover_path = Some(cover_path.clone());
                        }
                        this.ambient = extract_ambient_colors(Some(Path::new(&cover_path)));
                        let pal = this.palette();
                        sync_gpui_theme(pal, cx);
                        changed = true;
                    }
                    if changed {
                        cx.notify();
                    }
                });
            })
            .detach();
        }
    }

    fn on_playback_tick(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        // 1. Drain tray / SMTC / global hotkey commands
        let mut commands = Vec::new();
        if let Some(rx) = self.sys_rx.as_ref() {
            while let Ok(cmd) = rx.try_recv() {
                commands.push(cmd);
            }
        }
        for cmd in commands {
            match cmd {
                SystemCommand::ShowWindow => self.restore_from_tray(cx),
                SystemCommand::QuitApp => {
                    self.allow_quit = true;
                    self.close_karaoke_sessions();
                    self.desktop_lyrics = None;
                    self.desktop_lyrics_rx = None;
                    self.win_host = None;
                    self.save_library();
                    cx.quit();
                    return;
                }
                SystemCommand::TogglePlayPause => self.toggle_play_pause(cx),
                SystemCommand::SetPlaying(want_play) => {
                    if self.snapshot.is_playing != want_play {
                        self.toggle_play_pause(cx);
                    }
                }
                SystemCommand::Previous => self.play_prev(window, cx),
                SystemCommand::Next => self.play_next(window, cx),
                SystemCommand::SeekMs(ms) => self.seek_to_ms(ms, window, cx),
                SystemCommand::ToggleDesktopLyrics => self.toggle_desktop_lyrics(cx),
                SystemCommand::UnlockDesktopLyrics => {
                    if self.library.desktop_lyrics_enabled && self.library.desktop_lyrics_locked {
                        self.set_desktop_lyrics_locked(false, cx);
                    }
                }
            }
        }
        self.drain_desktop_lyrics_commands(window, cx);

        // 2. Detect minimized state so minimized taskbar playback also trims RAM & skips UI repaints
        if !self.window_hidden {
            let hwnd = self.cached_hwnd.or_else(|| {
                let h = find_window_by_title("Sona");
                self.cached_hwnd = h;
                h
            });
            let minimized = hwnd.is_some_and(is_window_minimized);
            if minimized && !self.window_minimized {
                self.window_minimized = true;
                self.release_inactive_ui_memory(window, cx);
            } else if !minimized && self.window_minimized {
                self.window_minimized = false;
                self.last_ui_pos_bucket = u64::MAX;
                cx.notify();
            }
        }

        // 3. Auto-dismiss any transient toast after 4 seconds
        let mut toast_expired = false;
        if self.status_toast.is_some() {
            match self.toast_shown_at {
                None => self.toast_shown_at = Some(Instant::now()),
                Some(at) if at.elapsed() >= Duration::from_secs(4) => {
                    self.status_toast = None;
                    self.toast_shown_at = None;
                    toast_expired = true;
                }
                _ => {}
            }
        } else {
            self.toast_shown_at = None;
        }

        // 4. Sleep timer check
        if let SleepTimer::Deadline(deadline) = self.sleep_timer {
            if Instant::now() >= deadline {
                self.sleep_timer = SleepTimer::Off;
                self.playback.pause();
                self.snapshot = self.playback.snapshot();
                self.show_toast("睡眠定时时间到，已自动暂停播放", cx);
            }
        }

        // 5. Poll native gapless playback engine
        let (snap, advanced) = self.playback.poll();
        let pending_online = self.playback.take_pending_online();
        let state_changed = snap.is_playing != self.snapshot.is_playing
            || snap.duration_ms != self.snapshot.duration_ms
            || snap.current_index != self.snapshot.current_index
            || snap.error != self.snapshot.error;
        let pos_changed = snap.position_ms != self.snapshot.position_ms;
        self.snapshot = snap;
        if let Some(track) = advanced {
            self.on_track_started(&track, window, cx);
            if self.sleep_timer == SleepTimer::AfterCurrentTrack {
                self.sleep_timer = SleepTimer::Off;
                self.playback.pause();
                self.snapshot = self.playback.snapshot();
                self.show_toast("当前曲目已播完，睡眠定时已自动暂停", cx);
            }
        } else if let Some((idx, track)) = pending_online {
            if self.sleep_timer == SleepTimer::AfterCurrentTrack {
                self.sleep_timer = SleepTimer::Off;
                self.playback.pause();
                self.snapshot = self.playback.snapshot();
                self.show_toast("当前曲目已播完，睡眠定时已自动暂停", cx);
            } else {
                self.resolve_and_play_online_at(idx, track, window, cx);
            }
        }
        self.push_smtc_update();
        self.push_desktop_lyrics_update();

        // 6. Auto-center active lyric line in full-screen player unless user is manually browsing
        if self.full_player_open && !self.current_lyrics.lines.is_empty() {
            if !self.is_lyric_manual_paused() {
                let eff_pos = self.effective_lyric_position_ms();
                let active_idx = self.current_lyrics.active_index_at(eff_pos);
                if active_idx != self.last_auto_lyric_idx {
                    if let Some(idx) = active_idx {
                        self.lyric_scroll
                            .scroll_to_item(idx, gpui::ScrollStrategy::Center);
                    }
                    self.last_auto_lyric_idx = active_idx;
                }
            }
        }

        // 6b. Auto-dim full-player chrome after 5s of pointer inactivity during playback
        if self.full_player_open
            && self.snapshot.is_playing
            && !self.quality_sheet_open
            && !self.sleep_timer_open
            && !self.queue_drawer_open
            && !self.full_idle_dimmed
            && self.full_last_mouse_move.elapsed() >= Duration::from_secs(5)
        {
            self.full_idle_dimmed = true;
            cx.notify();
        }

        let ui_visible = !self.window_hidden && !self.window_minimized;
        if !ui_visible {
            return;
        }
        let step_ms = if self.full_player_open { 180 } else { 500 };
        let pos_bucket = self.snapshot.position_ms / step_ms;
        let bucket_changed = pos_changed && pos_bucket != self.last_ui_pos_bucket;
        if state_changed || bucket_changed {
            self.last_ui_pos_bucket = pos_bucket;
            if !self.is_scrubbing && self.snapshot.duration_ms > 0 {
                let frac = (self.snapshot.position_ms as f32 / self.snapshot.duration_ms as f32)
                    .clamp(0.0, 1.0);
                self.programmatic_seek_update = true;
                self.seek_slider
                    .update(cx, |s, cx| s.set_value(frac, window, cx));
                self.programmatic_seek_update = false;
            }
            cx.notify();
        } else if toast_expired {
            cx.notify();
        }
    }

    fn hydrate_track_local(&self, mut track: Track) -> Track {
        if track.local_path.as_deref().is_some_and(|p| {
            let path = Path::new(p);
            path.starts_with(self.download_store.stream_cache_dir()) && !crate::core::downloads::valid_cached_audio(path)
        }) { track.local_path = None; }
        if track
            .local_path
            .as_deref()
            .is_none_or(|p| !Path::new(p).is_file())
        {
            if let Some(path) = self.downloaded_path(&track.id) {
                track.local_path = Some(path);
                if let Some(q) = self.downloaded_quality(&track.id) {
                    track.format_badge = Some(q.downloaded_label().to_string());
                }
            }
        }
        if track.cover_path.is_none() {
            if let Some(c) = self.resolved_cover_for(&track) {
                track.cover_path = Some(c);
            }
        }
        track
    }

    fn resolve_and_play_online_at(
        &mut self,
        index: usize,
        track: Track,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.sources.iter().any(|s| s.enabled) {
            self.status_toast =
                Some("请先在「音源」页导入并启用至少一个自定义音源，再播放在线歌曲".to_string());
            cx.notify();
            return;
        }
        self.resolve_generation += 1;
        let seq = self.resolve_generation;
        let preferred = self.library.preferred_quality;
        let sources = self.sources.clone();
        let auto_fallback = self.library.auto_fallback_source;
        let cache_dir = self.download_store.stream_cache_dir();
        let pages_dir = cache_dir.join("pages");
        self.status_toast = Some(format!("正在连接音源「{}」…", track.title));
        cx.notify();

        let win_handle = window.window_handle();
        cx.spawn(async move |weak, cx| {
            let res = cx
                .background_executor()
                .spawn(async move {
                    let resolved = resolve_playable_url(&sources, &track, preferred, auto_fallback)?;
                    // Prefer instant 64 KiB HTTP 206 range streaming (exact parity with original desktop);
                    // only fall back to staged file caching for M4A/OGG/OPUS or servers without HTTP 206.
                    let range_stream = HttpRangeStream::probe(&resolved.url, Some(&pages_dir));
                    let local_file = if range_stream.is_none() {
                        Some(stage_stream_file(&track.id, &resolved.url, &cache_dir)?)
                    } else {
                        None
                    };
                    let mut ready = track;
                    if ready.id != resolved.resolved_track.id
                        && !ready
                            .alternates
                            .iter()
                            .any(|a| a.id == resolved.resolved_track.id)
                    {
                        ready.alternates.insert(0, resolved.resolved_track);
                    }
                    ready.local_path = local_file.map(|p| p.to_string_lossy().into_owned());
                    ready.format_badge = Some(resolved.quality.downloaded_label().to_string());
                    anyhow::Ok((ready, range_stream, resolved.source_name, resolved.quality))
                })
                .await;

            let _ = cx.update_window(win_handle, |_, window, cx| {
                let _ = weak.update(cx, |this, cx| {
                    if this.resolve_generation != seq {
                        return;
                    }
                    match res {
                        Ok((ready_track, range_stream, src_name, q)) => {
                            let started = if let Some(stream) = range_stream {
                                this.playback.play_resolved_range_at(index, ready_track, stream)
                            } else {
                                this.playback.play_resolved_at(index, ready_track)
                            };
                            if let Some(started) = started {
                                this.active_provider_name = Some(src_name.clone());
                                this.snapshot = this.playback.snapshot();
                                this.on_track_started(&started, window, cx);
                                this.status_toast = Some(format!(
                                    "正在播放 · {} ({})",
                                    src_name,
                                    q.downloaded_label()
                                ));
                            } else {
                                this.snapshot = this.playback.snapshot();
                                if let Some(err) = this.snapshot.error.clone() {
                                    this.status_toast = Some(format!("播放失败：{err}"));
                                }
                            }
                        }
                        Err(err) => {
                            this.status_toast = Some(format!("在线解析失败：{err:#}"));
                        }
                    }
                    cx.notify();
                });
            });
        })
        .detach();
    }

    pub(crate) fn play_tracks(
        &mut self,
        tracks: Vec<Track>,
        index: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if tracks.is_empty() {
            return;
        }
        let hydrated: Vec<Track> = tracks
            .into_iter()
            .map(|t| self.hydrate_track_local(t))
            .collect();
        let target_idx = index.min(hydrated.len() - 1);
        let has_local = hydrated[target_idx]
            .local_path
            .as_deref()
            .is_some_and(|p| Path::new(p).is_file());

        if has_local {
            self.resolve_generation += 1;
            if let Some(started) = self.playback.play_queue(hydrated, target_idx) {
                self.snapshot = self.playback.snapshot();
                self.on_track_started(&started, window, cx);
            } else {
                self.snapshot = self.playback.snapshot();
                if let Some(err) = self.snapshot.error.clone() {
                    self.status_toast = Some(format!("播放失败：{err}"));
                }
            }
            cx.notify();
        } else {
            let target_track = hydrated[target_idx].clone();
            self.playback.set_queue_pending(hydrated, target_idx);
            self.snapshot = self.playback.snapshot();
            self.resolve_and_play_online_at(target_idx, target_track, window, cx);
        }
    }

    pub fn toggle_play_pause(&mut self, cx: &mut Context<Self>) {
        self.playback.toggle_play_pause();
        self.snapshot = self.playback.snapshot();
        cx.notify();
    }

    pub fn play_next(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some((idx, track)) = self.playback.peek_next() {
            let hydrated = self.hydrate_track_local(track);
            if hydrated
                .local_path
                .as_deref()
                .is_some_and(|p| Path::new(p).is_file())
            {
                self.resolve_generation += 1;
                if let Some(started) = self.playback.play_resolved_at(idx, hydrated) {
                    self.snapshot = self.playback.snapshot();
                    self.on_track_started(&started, window, cx);
                }
            } else {
                self.resolve_and_play_online_at(idx, hydrated, window, cx);
            }
        }
        cx.notify();
    }

    pub fn play_prev(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some((idx, track)) = self.playback.peek_prev() {
            let hydrated = self.hydrate_track_local(track);
            if hydrated
                .local_path
                .as_deref()
                .is_some_and(|p| Path::new(p).is_file())
            {
                self.resolve_generation += 1;
                if let Some(started) = self.playback.play_resolved_at(idx, hydrated) {
                    self.snapshot = self.playback.snapshot();
                    self.on_track_started(&started, window, cx);
                }
            } else {
                self.resolve_and_play_online_at(idx, hydrated, window, cx);
            }
        }
        cx.notify();
    }

    pub fn seek_to_ms(&mut self, ms: u64, window: &mut Window, cx: &mut Context<Self>) {
        self.playback.seek_ms(ms);
        self.snapshot = self.playback.snapshot();
        if self.snapshot.duration_ms > 0 {
            let frac = (self.snapshot.position_ms as f32 / self.snapshot.duration_ms as f32).clamp(0.0, 1.0);
            self.programmatic_seek_update = true;
            self.seek_slider.update(cx, |s, cx| s.set_value(frac, window, cx));
            self.programmatic_seek_update = false;
        }
        cx.notify();
    }

    pub fn cycle_play_mode(&mut self, cx: &mut Context<Self>) {
        self.library.play_mode = self.library.play_mode.next();
        self.playback.set_play_mode(self.library.play_mode);
        self.save_library();
        cx.notify();
    }

    pub fn toggle_mute(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let next = if self.library.volume > 0.001 {
            self.saved_volume_before_mute = self.library.volume;
            0.0
        } else {
            self.saved_volume_before_mute.max(0.25)
        };
        self.library.volume = next;
        self.playback.set_volume(next);
        self.volume_slider.update(cx, |s, cx| s.set_value(next, window, cx));
        self.save_library();
        cx.notify();
    }

    pub(crate) fn adjust_volume_by(
        &mut self,
        delta: f32,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let next = (self.library.volume + delta).clamp(0.0, 1.0);
        self.library.volume = next;
        self.playback.set_volume(next);
        self.volume_slider.update(cx, |s, cx| s.set_value(next, window, cx));
        self.save_library();
        cx.notify();
    }

    pub fn toggle_current_favorite(&mut self, cx: &mut Context<Self>) {
        if let Some(track) = self.snapshot.current_track.clone() {
            self.toggle_track_favorite(&track, cx);
        }
    }

    pub(crate) fn toggle_track_favorite(&mut self, track: &Track, cx: &mut Context<Self>) {
        let added = self.library.toggle_favorite(track);
        self.save_library();
        if let Some(device) = self.sync_device.clone() {
            let track_clone = track.clone();
            cx.background_executor()
                .spawn(async move {
                    if let Err(err) = push_favorite_delta(&device, &track_clone, added) {
                        tracing::debug!("LX Sync favorite delta skipped: {err:#}");
                    }
                })
                .detach();
        }
        cx.notify();
    }

    pub(crate) fn toggle_theme(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.library.is_dark = !self.library.is_dark;
        Theme::change(
            if self.library.is_dark {
                ThemeMode::Dark
            } else {
                ThemeMode::Light
            },
            Some(window),
            cx,
        );
        let p = self.palette();
        sync_gpui_theme(p, cx);
        if let (Some(hwnd), Ok(api)) = (find_window_by_title("Sona"), NativeMediaApi::global()) {
            api.set_window_chrome(hwnd, self.library.is_dark, true);
        }
        self.save_library();
        cx.notify();
    }

    fn pick_and_add_local_folder(&mut self, cx: &mut Context<Self>) {
        if self.scanning_local {
            return;
        }
        self.scanning_local = true;
        self.status_toast = Some("正在打开系统文件夹选择器…".to_string());
        cx.notify();

        let existing_folders = self.library.local_folders.clone();
        let covers_dir = self.store.covers_dir();
        cx.spawn(async move |weak, cx| {
            let result = cx
                .background_executor()
                .spawn(async move {
                    let api = NativeMediaApi::global().ok()?;
                    let picked = api.pick_folder("选择本地音乐文件夹")?;
                    let folder_str = picked.to_string_lossy().into_owned();
                    let mut all_folders = existing_folders;
                    let lower = folder_str.to_lowercase();
                    if !all_folders.iter().any(|f| f.to_lowercase() == lower) {
                        all_folders.push(folder_str.clone());
                    }
                    let tracks = scan_folders(&all_folders, &covers_dir);
                    Some((folder_str, tracks))
                })
                .await;

            let _ = weak.update(cx, |this, cx| {
                this.scanning_local = false;
                if let Some((folder, tracks)) = result {
                    this.library.add_local_folder(folder);
                    let count = tracks.len();
                    this.library.local_tracks = tracks;
                    this.save_library();
                    this.destination = Destination::LocalMusic;
                    this.status_toast = Some(format!("扫描完成，共发现 {count} 首本地歌曲"));
                } else {
                    this.status_toast = None;
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn rescan_local_folders(&mut self, cx: &mut Context<Self>) {
        if self.scanning_local {
            return;
        }
        let folders = self.library.local_folders.clone();
        if folders.is_empty() {
            self.status_toast = Some("请先添加至少一个本地音乐文件夹".to_string());
            cx.notify();
            return;
        }
        self.scanning_local = true;
        self.status_toast = Some("正在扫描本地曲库与封面…".to_string());
        cx.notify();

        let covers_dir = self.store.covers_dir();
        cx.spawn(async move |weak, cx| {
            let tracks = cx
                .background_executor()
                .spawn(async move { scan_folders(&folders, &covers_dir) })
                .await;
            let _ = weak.update(cx, |this, cx| {
                this.scanning_local = false;
                let count = tracks.len();
                this.library.local_tracks = tracks;
                this.save_library();
                this.status_toast = Some(format!("已更新本地曲库，共 {count} 首歌曲"));
                cx.notify();
            });
        })
        .detach();
    }

    fn remove_local_folder(&mut self, folder: &str, cx: &mut Context<Self>) {
        self.library
            .local_folders
            .retain(|f| !f.eq_ignore_ascii_case(folder));
        if self.library.local_folders.is_empty() {
            self.library.local_tracks.clear();
            self.save_library();
            self.status_toast = Some("已移除本地文件夹".to_string());
            cx.notify();
        } else {
            self.save_library();
            self.rescan_local_folders(cx);
        }
    }

    fn confirm_create_playlist(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let name = self.new_playlist_input.read(cx).value().trim().to_string();
        if name.is_empty() {
            self.creating_playlist = false;
            cx.notify();
            return;
        }
        let id = self.library.create_playlist(&name);
        self.save_library();
        self.new_playlist_input
            .update(cx, |input, cx| input.set_value("", window, cx));
        self.creating_playlist = false;
        self.destination = Destination::Playlist(id);
        self.status_toast = Some(format!("已创建歌单「{name}」"));
        cx.notify();
    }

    fn render_title_bar(&self, p: LxPalette, window: &Window, cx: &mut Context<Self>) -> impl IntoElement {
        let is_max = window.is_maximized();
        let sidebar_collapsed = self.sidebar_collapsed;
        // Frameless transparent title bar blended into the deep canvas: only the drag
        // regions carry WindowControlArea::Drag so all controls stay clickable on Windows.
        h_flex()
            .w_full()
            .h(px(44.))
            .flex_shrink_0()
            .pl(px(12.))
            .pr(px(0.))
            .items_center()
            .child(
                h_flex()
                    .flex_shrink_0()
                    .h_full()
                    .items_center()
                    .gap(px(6.))
                    .child(
                        h_flex()
                            .h_full()
                            .window_control_area(WindowControlArea::Drag)
                            .items_center()
                            .gap(px(8.))
                            .child(
                                img(sona_brand_image(p.is_dark))
                                    .size(px(24.))
                                    .rounded(px(7.))
                                    .object_fit(ObjectFit::Cover),
                            )
                            .child(
                                div()
                                    .text_size(px(13.5))
                                    .font_weight(FontWeight::BOLD)
                                    .text_color(p.text_primary)
                                    .child("Sona"),
                            ),
                    )
                    .child(
                        div()
                            .id("titlebar-sidebar-toggle")
                            .cursor_pointer()
                            .size(px(26.))
                            .rounded(px(7.))
                            .hover(move |s| s.bg(p.surface_hover))
                            .active(move |s| s.bg(p.surface_elevated))
                            .tooltip(move |window, cx| {
                                Tooltip::new(if sidebar_collapsed {
                                    "展开侧边栏"
                                } else {
                                    "折叠侧边栏"
                                })
                                .build(window, cx)
                            })
                            .flex()
                            .items_center()
                            .justify_center()
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.sidebar_collapsed = !this.sidebar_collapsed;
                                cx.notify();
                            }))
                            .child(
                                Icon::new(if sidebar_collapsed {
                                    IconName::PanelLeftOpen
                                } else {
                                    IconName::PanelLeftClose
                                })
                                .size(px(14.))
                                .text_color(p.text_secondary),
                            ),
                    ),
            )
            .child(
                div()
                    .flex_1()
                    .h_full()
                    .window_control_area(WindowControlArea::Drag),
            )
            .child(
                div()
                    .id("titlebar-quick-search")
                    .cursor_pointer()
                    .flex_shrink_0()
                    .w(px(320.))
                    .h(px(30.))
                    .px(px(12.))
                    .rounded(px(99.))
                    .bg(p.surface)
                    .border_1()
                    .border_color(p.hairline_strong)
                    .hover(move |s| s.border_color(p.accent_border).bg(p.surface_elevated))
                    .active(|s| s.opacity(0.82))
                    .flex()
                    .items_center()
                    .gap(px(7.))
                    .on_click(cx.listener(|this, _, window, cx| {
                        this.theme_picker_open = false;
                        this.full_player_open = false;
                        this.destination = Destination::Search;
                        this.focus_global_search_input(window, cx);
                        cx.notify();
                    }))
                    .child(
                        Icon::new(IconName::Search)
                            .size(px(13.))
                            .text_color(p.text_tertiary),
                    )
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .overflow_hidden()
                            .whitespace_nowrap()
                            .truncate()
                            .text_size(px(12.5))
                            .text_color(p.text_tertiary)
                            .child("搜索歌曲、歌手或专辑..."),
                    )
                    .child(
                        div()
                            .flex_shrink_0()
                            .px(px(6.))
                            .py(px(1.))
                            .rounded(px(6.))
                            .bg(p.surface_elevated)
                            .border_1()
                            .border_color(p.hairline)
                            .text_size(px(10.))
                            .text_color(p.text_secondary)
                            .child("Ctrl+F"),
                    ),
            )
            .child(
                div()
                    .flex_1()
                    .h_full()
                    .window_control_area(WindowControlArea::Drag),
            )
            .child(
                h_flex()
                    .flex_shrink_0()
                    .h_full()
                    .items_center()
                    .gap(px(4.))
                    .child(
                        div()
                            .id("theme-palette-btn")
                            .relative()
                            .cursor_pointer()
                            .size(px(28.))
                            .mr(px(4.))
                            .rounded(px(7.))
                            .when(self.theme_picker_open, |el| el.bg(p.accent_soft))
                            .when(!self.theme_picker_open, move |el| {
                                el.hover(move |s| s.bg(p.surface_hover))
                                    .active(move |s| s.bg(p.surface_elevated))
                            })
                            .tooltip(|window, cx| {
                                Tooltip::new("主题配色与封面自适应").build(window, cx)
                            })
                            .flex()
                            .items_center()
                            .justify_center()
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.theme_picker_open = !this.theme_picker_open;
                                this.quality_sheet_open = false;
                                this.sleep_timer_open = false;
                                cx.notify();
                            }))
                            .child(
                                Icon::new(IconName::Palette)
                                    .size(px(14.5))
                                    .text_color(if self.theme_picker_open {
                                        p.accent
                                    } else {
                                        p.text_secondary
                                    }),
                            )
                            .child(
                                div()
                                    .absolute()
                                    .bottom(px(4.))
                                    .right(px(4.))
                                    .size(px(6.))
                                    .rounded(px(99.))
                                    .bg(p.accent)
                                    .border_1()
                                    .border_color(p.canvas_bg),
                            ),
                    )
                    .child(
                        div()
                            .id("theme-toggle")
                            .cursor_pointer()
                            .size(px(28.))
                            .mr(px(4.))
                            .rounded(px(7.))
                            .hover(move |s| s.bg(p.surface_hover))
                            .active(move |s| s.bg(p.surface_elevated))
                            .tooltip(|window, cx| {
                                Tooltip::new("切换浅色 / 深色主题").build(window, cx)
                            })
                            .flex()
                            .items_center()
                            .justify_center()
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.toggle_theme(window, cx);
                            }))
                            .child(
                                Icon::new(if self.library.is_dark {
                                    IconName::Sun
                                } else {
                                    IconName::Moon
                                })
                                .size(px(14.))
                                .text_color(p.text_secondary),
                            ),
                    )
                    .child(
                        div()
                            .id("main-win-min")
                            .w(px(40.))
                            .h_full()
                            .window_control_area(WindowControlArea::Min)
                            .cursor_pointer()
                            .hover(move |s| s.bg(p.surface_hover))
                            .active(move |s| s.bg(p.surface_elevated))
                            .tooltip(|window, cx| Tooltip::new("最小化").build(window, cx))
                            .flex()
                            .items_center()
                            .justify_center()
                            .child(Icon::new(IconName::Minus).size(px(12.5)).text_color(p.text_secondary)),
                    )
                    .child(
                        div()
                            .id("main-win-max")
                            .w(px(40.))
                            .h_full()
                            .window_control_area(WindowControlArea::Max)
                            .cursor_pointer()
                            .hover(move |s| s.bg(p.surface_hover))
                            .active(move |s| s.bg(p.surface_elevated))
                            .tooltip(move |window, cx| {
                                Tooltip::new(if is_max { "还原窗口" } else { "最大化" })
                                    .build(window, cx)
                            })
                            .flex()
                            .items_center()
                            .justify_center()
                            .child(
                                Icon::new(if is_max { IconName::Copy } else { IconName::Square })
                                    .size(px(11.))
                                    .text_color(p.text_secondary),
                            ),
                    )
                    .child(
                        div()
                            .id("main-win-close")
                            .group("win-close")
                            .w(px(42.))
                            .h_full()
                            .window_control_area(WindowControlArea::Close)
                            .cursor_pointer()
                            .hover(|s| s.bg(rgb(0xE11D48)))
                            .active(|s| s.bg(rgb(0xBE123C)))
                            .tooltip(|window, cx| Tooltip::new("关闭").build(window, cx))
                            .flex()
                            .items_center()
                            .justify_center()
                            .child(
                                div()
                                    .text_color(p.text_secondary)
                                    .group_hover("win-close", |s| s.text_color(rgb(0xFFFFFF)))
                                    .child(Icon::new(IconName::X).size(px(13.))),
                            ),
                    ),
            )
    }

    fn render_theme_picker_popover(&self, p: LxPalette, cx: &mut Context<Self>) -> AnyElement {
        let current = AccentPreset::from_key(&self.library.accent_preset);
        let is_dark_now = self.library.is_dark;
        let has_track = self.snapshot.current_track.is_some();

        let mode_button = |id: &'static str,
                           icon: IconName,
                           label: &'static str,
                           active: bool,
                           target_dark: bool,
                           cx: &mut Context<Self>| {
            h_flex()
                .id(id)
                .flex_1()
                .h(px(32.))
                .rounded(px(10.))
                .cursor_pointer()
                .items_center()
                .justify_center()
                .gap(px(6.))
                .bg(if active { p.accent_soft } else { p.surface_elevated })
                .border_1()
                .border_color(if active { p.accent_border } else { p.hairline })
                .when(!active, move |el| el.hover(move |s| s.border_color(p.accent_border)))
                .text_size(px(11.5))
                .font_weight(if active {
                    FontWeight::SEMIBOLD
                } else {
                    FontWeight::NORMAL
                })
                .text_color(if active { p.accent } else { p.text_secondary })
                .on_click(cx.listener(move |this, _, window, cx| {
                    if this.library.is_dark != target_dark {
                        this.toggle_theme(window, cx);
                    }
                }))
                .child(
                    Icon::new(icon)
                        .size(px(13.))
                        .text_color(if active { p.accent } else { p.text_secondary }),
                )
                .child(label)
        };

        let mut preset_grid = h_flex().w_full().flex_wrap().gap(px(6.));
        for &preset in AccentPreset::all()
            .iter()
            .filter(|preset| **preset != AccentPreset::Dynamic)
        {
            let active = current == preset;
            let swatch: gpui::Hsla = rgb(preset.swatch_rgb()).into();
            preset_grid = preset_grid.child(
                v_flex()
                    .id(SharedString::from(format!("theme-preset-{}", preset.key())))
                    .w(px(88.))
                    .items_center()
                    .gap(px(6.))
                    .py(px(10.))
                    .px(px(6.))
                    .rounded(px(12.))
                    .cursor_pointer()
                    .bg(if active {
                        p.accent_soft
                    } else {
                        p.surface_elevated
                    })
                    .border_1()
                    .border_color(if active { p.accent_border } else { p.hairline })
                    .hover(move |s| s.border_color(p.accent_border))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.set_accent_preset(preset.key(), cx);
                    }))
                    .child(
                        div()
                            .size(px(26.))
                            .rounded(px(99.))
                            .bg(swatch)
                            .border_2()
                            .border_color(if active {
                                p.text_primary
                            } else {
                                p.surface
                            }),
                    )
                    .child(
                        div()
                            .text_size(px(10.5))
                            .font_weight(if active {
                                FontWeight::SEMIBOLD
                            } else {
                                FontWeight::NORMAL
                            })
                            .text_color(if active {
                                p.text_primary
                            } else {
                                p.text_secondary
                            })
                            .child(preset.label()),
                    ),
            );
        }

        let panel = v_flex()
            .id("theme-picker-panel")
            .w(px(316.))
            .p(px(16.))
            .rounded(px(20.))
            .bg(p.surface)
            .border_1()
            .border_color(p.hairline_strong)
            .shadow_xl()
            .gap(px(12.))
            .on_mouse_down(MouseButton::Left, |_, _, cx| {
                cx.stop_propagation();
            })
            .child(
                h_flex()
                    .w_full()
                    .items_center()
                    .justify_between()
                    .gap(px(10.))
                    .child(
                        h_flex()
                            .flex_1()
                            .min_w_0()
                            .items_center()
                            .gap(px(9.))
                            .child(
                                Icon::new(IconName::Palette)
                                    .size(px(16.))
                                    .text_color(p.accent),
                            )
                            .child(
                                v_flex()
                                    .flex_1()
                                    .min_w_0()
                                    .gap(px(1.))
                                    .child(
                                        div()
                                            .text_size(px(14.))
                                            .font_weight(FontWeight::BOLD)
                                            .text_color(p.text_primary)
                                            .child("主题配色"),
                                    )
                                    .child(
                                        div()
                                            .text_size(px(10.5))
                                            .text_color(p.text_tertiary)
                                            .child("随封面律动，或固定专属强调色"),
                                    ),
                            ),
                    )
                    .child(
                        div()
                            .id("theme-picker-close")
                            .flex_shrink_0()
                            .cursor_pointer()
                            .size(px(26.))
                            .rounded(px(99.))
                            .hover(move |s| s.bg(p.surface_hover))
                            .flex()
                            .items_center()
                            .justify_center()
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.theme_picker_open = false;
                                cx.notify();
                            }))
                            .child(
                                Icon::new(IconName::X)
                                    .size(px(13.))
                                    .text_color(p.text_secondary),
                            ),
                    ),
            )
            .child(
                h_flex()
                    .id("theme-preset-dynamic")
                    .w_full()
                    .cursor_pointer()
                    .items_center()
                    .gap(px(10.))
                    .p(px(11.))
                    .rounded(px(14.))
                    .bg(if current == AccentPreset::Dynamic {
                        p.accent_soft
                    } else {
                        p.surface_elevated
                    })
                    .border_1()
                    .border_color(if current == AccentPreset::Dynamic {
                        p.accent_border
                    } else {
                        p.hairline
                    })
                    .hover(move |s| s.border_color(p.accent_border))
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.set_accent_preset(AccentPreset::Dynamic.key(), cx);
                    }))
                    .child(
                        div()
                            .size(px(30.))
                            .flex_shrink_0()
                            .rounded(px(99.))
                            .bg(p.accent_soft)
                            .border_1()
                            .border_color(p.accent_border)
                            .flex()
                            .items_center()
                            .justify_center()
                            .child(
                                Icon::new(IconName::Sparkles)
                                    .size(px(15.))
                                    .text_color(p.accent),
                            ),
                    )
                    .child(
                        v_flex()
                            .flex_1()
                            .min_w_0()
                            .gap(px(2.))
                            .child(
                                h_flex()
                                    .items_center()
                                    .gap(px(6.))
                                    .child(
                                        div()
                                            .text_size(px(12.5))
                                            .font_weight(FontWeight::SEMIBOLD)
                                            .text_color(p.text_primary)
                                            .child("封面自适应动态主色"),
                                    )
                                    .when(current == AccentPreset::Dynamic, |el| {
                                        el.child(
                                            div()
                                                .px(px(6.))
                                                .py(px(1.))
                                                .rounded(px(99.))
                                                .bg(p.accent)
                                                .text_size(px(9.5))
                                                .font_weight(FontWeight::SEMIBOLD)
                                                .text_color(p.accent_fg)
                                                .child("当前"),
                                        )
                                    }),
                            )
                            .child(
                                div()
                                    .text_size(px(10.5))
                                    .text_color(p.text_tertiary)
                                    .child(if has_track {
                                        "正随当前专辑封面实时提取氛围主色"
                                    } else {
                                        "播放歌曲后自动提取封面主色"
                                    }),
                            ),
                    )
                    .child(
                        div()
                            .flex_shrink_0()
                            .size(px(20.))
                            .rounded(px(99.))
                            .bg(p.accent)
                            .flex()
                            .items_center()
                            .justify_center()
                            .when(current == AccentPreset::Dynamic, |el| {
                                el.child(
                                    Icon::new(IconName::Check)
                                        .size(px(11.))
                                        .text_color(p.accent_fg),
                                )
                            }),
                    ),
            )
            .child(preset_grid)
            .child(div().w_full().h(px(1.)).bg(p.hairline))
            .child(
                h_flex()
                    .w_full()
                    .items_center()
                    .gap(px(8.))
                    .child(
                        div()
                            .flex_shrink_0()
                            .text_size(px(11.))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(p.text_tertiary)
                            .child("界面外观"),
                    )
                    .child(mode_button(
                        "theme-mode-light",
                        IconName::Sun,
                        "浅色",
                        !is_dark_now,
                        false,
                        cx,
                    ))
                    .child(mode_button(
                        "theme-mode-dark",
                        IconName::Moon,
                        "深色",
                        is_dark_now,
                        true,
                        cx,
                    )),
            );

        div()
            .id("theme-picker-backdrop")
            .absolute()
            .inset_0()
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, _, _, cx| {
                    this.theme_picker_open = false;
                    cx.notify();
                }),
            )
            .child(
                div()
                    .absolute()
                    .top(px(48.))
                    .right(px(14.))
                    .on_mouse_down(MouseButton::Left, |_, _, cx| {
                        cx.stop_propagation();
                    })
                    .child(panel),
            )
            .into_any_element()
    }

    fn render_sidebar_item(
        &self,
        p: LxPalette,
        dest: Destination,
        icon: IconName,
        label: String,
        badge: Option<String>,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let selected = self.destination == dest;
        let collapsed = self.sidebar_collapsed;
        let label_for_tip = label.clone();
        let id = SharedString::from(format!("nav-{dest:?}"));
        h_flex()
            .id(id)
            .w_full()
            .h(px(34.))
            .px(px(10.))
            .when(collapsed, |el| el.px(px(0.)).justify_center())
            .rounded(px(10.))
            .cursor_pointer()
            .items_center()
            .gap(px(10.))
            .when(collapsed, move |el| {
                el.tooltip(move |window, cx| Tooltip::new(label_for_tip.clone()).build(window, cx))
            })
            .when(selected, |el| {
                el.bg(p.accent_soft)
                    .border_1()
                    .border_color(p.accent_border)
            })
            .when(!selected, |el| el.hover(move |s| s.bg(p.surface_hover)))
            .on_click(cx.listener(move |this, _, window, cx| {
                this.destination = dest.clone();
                this.playlist_picker_tracks = None;
                this.context_menu = None;
                this.playlist_context_menu = None;
                this.multi_select_mode = false;
                this.selected_track_ids.clear();
                this.recording_hotkey = None;
                this.collection_search_active = false;
                this.collection_search_input
                    .update(cx, |input, cx| input.set_value("", window, cx));
                this.filter_input
                    .update(cx, |input, cx| input.set_value("", window, cx));
                this.track_list_scroll
                    .scroll_to_item(0, gpui::ScrollStrategy::Top);
                if matches!(this.destination, Destination::Settings) {
                    this.refresh_storage_stats();
                }
                if matches!(this.destination, Destination::KaraokePlaylist) {
                    let urls: Vec<String> = this
                        .karaoke_playlist
                        .iter()
                        .filter(|item| !item.cover_url.trim().is_empty())
                        .map(|item| item.cover_url.clone())
                        .collect();
                    this.cache_cover_urls_async(urls, cx);
                }
                if matches!(this.destination, Destination::Discover)
                    && this.discover_playlists.is_empty()
                    && !this.discover_loading
                {
                    let src = this.discover_source;
                    this.load_discover_overview(src, cx);
                } else {
                    cx.notify();
                }
            }))
            .child(
                Icon::new(icon)
                    .size(px(15.))
                    .text_color(if selected { p.accent } else { p.text_secondary }),
            )
            .when(!collapsed, |el| {
                el.child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .overflow_hidden()
                        .whitespace_nowrap()
                        .truncate()
                        .text_size(px(13.))
                        .font_weight(if selected {
                            FontWeight::SEMIBOLD
                        } else {
                            FontWeight::NORMAL
                        })
                        .text_color(if selected {
                            p.text_primary
                        } else {
                            p.text_secondary
                        })
                        .child(label),
                )
                .when_some(badge, |el, text| {
                    el.child(
                        div()
                            .flex_shrink_0()
                            .px(px(6.))
                            .py(px(1.))
                            .rounded(px(99.))
                            .bg(if selected { p.accent_soft } else { p.surface_elevated })
                            .text_size(px(10.5))
                            .text_color(if selected { p.accent } else { p.text_tertiary })
                            .child(text),
                    )
                })
            })
    }

    fn render_group_label(p: LxPalette, label: &'static str) -> impl IntoElement {
        div()
            .px(px(10.))
            .pt(px(10.))
            .pb(px(4.))
            .text_size(px(11.))
            .font_weight(FontWeight::SEMIBOLD)
            .text_color(p.text_tertiary)
            .child(label)
    }

    fn render_sidebar(&mut self, p: LxPalette, cx: &mut Context<Self>) -> impl IntoElement {
        let playlist_cover_tracks: Vec<Track> = self
            .library
            .playlists
            .iter()
            .filter_map(|pl| pl.tracks.first().cloned())
            .collect();
        self.ensure_visible_covers(&playlist_cover_tracks, cx);
        let engine_ok = self.diagnostics.audio_caps.is_some();
        let local_badge = (!self.library.local_tracks.is_empty())
            .then(|| self.library.local_tracks.len().to_string());
        let fav_badge = (!self.library.favorites.is_empty())
            .then(|| self.library.favorites.len().to_string());
        let recent_badge =
            (!self.library.recent.is_empty()).then(|| self.library.recent.len().to_string());
        let dl_badge =
            (!self.downloads.is_empty()).then(|| self.downloads.len().to_string());
        let enabled_sources = self.sources.iter().filter(|s| s.enabled).count();
        let sources_badge = (enabled_sources > 0).then(|| format!("{enabled_sources} 启用"));
        let karaoke_badge = if self.karaoke_playlist.is_empty() {
            Some("K歌".to_string())
        } else {
            Some(self.karaoke_playlist.len().to_string())
        };

        let mut playlist_rows = v_flex().gap(px(2.));
        for pl in &self.library.playlists {
            let selected = self.destination == Destination::Playlist(pl.id.clone());
            let pl_id_nav = pl.id.clone();
            let pl_id_del = pl.id.clone();
            let pl_name_del = pl.name.clone();
            let pl_id_ctx = pl.id.clone();
            let pl_name_ctx = pl.name.clone();
            let pl_count = pl.tracks.len();
            let pl_cover = pl
                .tracks
                .first()
                .and_then(|track| self.resolved_cover_for(track));
            let pl_group = SharedString::from(format!("sidebar-pl-{}", pl.id));
            playlist_rows = playlist_rows.child(
                h_flex()
                    .id(SharedString::from(format!("nav-pl-{}", pl.id)))
                    .group(pl_group.clone())
                    .w_full()
                    .h(px(40.))
                    .px(px(8.))
                    .rounded(px(10.))
                    .cursor_pointer()
                    .items_center()
                    .gap(px(9.))
                    .when(selected, |el| {
                        el.bg(p.accent_soft)
                            .border_1()
                            .border_color(p.accent_border)
                    })
                    .when(!selected, |el| el.hover(move |s| s.bg(p.surface_hover)))
                    .on_mouse_down(
                        MouseButton::Right,
                        cx.listener(move |this, event: &MouseDownEvent, _, cx| {
                            this.context_menu = None;
                            this.playlist_context_menu = Some(PlaylistContextMenu {
                                x: f32::from(event.position.x),
                                y: f32::from(event.position.y),
                                id: pl_id_ctx.clone(),
                                name: pl_name_ctx.clone(),
                                track_count: pl_count,
                            });
                            cx.notify();
                        }),
                    )
                    .on_click(cx.listener(move |this, _, window, cx| {
                        this.destination = Destination::Playlist(pl_id_nav.clone());
                        this.playlist_picker_tracks = None;
                        this.context_menu = None;
                        this.playlist_context_menu = None;
                        this.multi_select_mode = false;
                        this.selected_track_ids.clear();
                        this.collection_search_active = false;
                        this.collection_search_input
                            .update(cx, |input, cx| input.set_value("", window, cx));
                        this.filter_input
                            .update(cx, |input, cx| input.set_value("", window, cx));
                        this.track_list_scroll
                            .scroll_to_item(0, gpui::ScrollStrategy::Top);
                        cx.notify();
                    }))
                    .child(render_cover_art(pl_cover.as_deref(), 28., 6.))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .overflow_hidden()
                            .whitespace_nowrap()
                            .truncate()
                            .text_size(px(13.))
                            .font_weight(if selected {
                                FontWeight::SEMIBOLD
                            } else {
                                FontWeight::NORMAL
                            })
                            .text_color(if selected {
                                p.text_primary
                            } else {
                                p.text_secondary
                            })
                            .child(pl.name.clone()),
                    )
                    .child(
                        div()
                            .flex_shrink_0()
                            .text_size(px(10.5))
                            .text_color(if selected { p.accent } else { p.text_tertiary })
                            .child(pl_count.to_string()),
                    )
                    .child(
                        div()
                            .id(SharedString::from(format!("sidebar-del-pl-{}", pl.id)))
                            .flex_shrink_0()
                            .cursor_pointer()
                            .size(px(20.))
                            .rounded(px(6.))
                            .opacity(0.)
                            .group_hover(pl_group, |s| s.opacity(1.))
                            .hover(move |s| s.bg(rgba(0xE11D4822)))
                            .active(move |s| s.bg(rgba(0xE11D4844)))
                            .tooltip(|window, cx| Tooltip::new("删除歌单").build(window, cx))
                            .flex()
                            .items_center()
                            .justify_center()
                            .on_click(cx.listener(move |this, _, _, cx| {
                                cx.stop_propagation();
                                this.request_confirm(
                                    "删除歌单",
                                    format!(
                                        "确定删除歌单「{pl_name_del}」吗？歌单内的 {pl_count} 首曲目记录将被移除，此操作无法撤销。"
                                    ),
                                    "确认删除",
                                    ConfirmAction::DeletePlaylist {
                                        id: pl_id_del.clone(),
                                        name: pl_name_del.clone(),
                                    },
                                    cx,
                                );
                            }))
                            .child(
                                Icon::new(IconName::X)
                                    .size(px(11.))
                                    .text_color(p.text_tertiary),
                            ),
                    ),
            );
        }

        let collapsed = self.sidebar_collapsed;
        v_flex()
            .w(px(if collapsed { 64. } else { 236. }))
            .h_full()
            .flex_shrink_0()
            .rounded(px(16.))
            .bg(p.sidebar)
            .border_1()
            .border_color(p.hairline)
            .shadow_sm()
            .overflow_hidden()
            .p(px(if collapsed { 8. } else { 10. }))
            .justify_between()
            .child(
                v_flex()
                    .flex_1()
                    .min_h_0()
                    .gap(px(2.))
                    .when(!collapsed, |el| {
                        el.child(Self::render_group_label(p, "浏览"))
                    })
                    .child(self.render_sidebar_item(p, Destination::Library, IconName::Disc3, "音乐库".into(), None, cx))
                    .child(self.render_sidebar_item(p, Destination::Discover, IconName::Compass, "发现".into(), None, cx))
                    .child(self.render_sidebar_item(p, Destination::Search, IconName::Search, "搜索".into(), None, cx))
                    .when(!collapsed, |el| {
                        el.child(Self::render_group_label(p, "我的音乐"))
                    })
                    .child(self.render_sidebar_item(p, Destination::Favorites, IconName::Heart, "我喜欢的".into(), fav_badge, cx))
                    .child(self.render_sidebar_item(p, Destination::LocalMusic, IconName::FolderOpen, "本地音乐".into(), local_badge, cx))
                    .child(self.render_sidebar_item(p, Destination::Downloads, IconName::Download, "离线下载".into(), dl_badge, cx))
                    .child(self.render_sidebar_item(p, Destination::Recent, IconName::AudioLines, "最近播放".into(), recent_badge, cx))
                    .child(self.render_sidebar_item(p, Destination::KaraokePlaylist, IconName::MicVocal, "卡拉OK歌单".into(), karaoke_badge, cx))
                    .when(!collapsed, |el| {
                        el.child(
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
                                        .active(move |s| s.bg(p.surface_elevated))
                                        .tooltip(|window, cx| Tooltip::new("新建歌单").build(window, cx))
                                        .flex()
                                        .items_center()
                                        .justify_center()
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            this.creating_playlist = !this.creating_playlist;
                                            cx.notify();
                                        }))
                                        .child(Icon::new(IconName::Plus).size(px(13.)).text_color(p.text_secondary)),
                                ),
                        )
                        .when(self.creating_playlist, |el| {
                            el.child(
                                v_flex()
                                    .p(px(8.))
                                    .my(px(4.))
                                    .rounded(px(10.))
                                    .bg(p.surface)
                                    .border_1()
                                    .border_color(p.accent_border)
                                    .gap(px(6.))
                                    .child(Input::new(&self.new_playlist_input))
                                    .child(
                                        h_flex()
                                            .justify_end()
                                            .gap(px(6.))
                                            .child(
                                                div()
                                                    .id("cancel-create-pl")
                                                    .cursor_pointer()
                                                    .px(px(8.))
                                                    .py(px(3.))
                                                    .rounded(px(6.))
                                                    .text_size(px(11.5))
                                                    .text_color(p.text_secondary)
                                                    .hover(move |s| s.bg(p.surface_hover))
                                                    .on_click(cx.listener(|this, _, _, cx| {
                                                        this.creating_playlist = false;
                                                        cx.notify();
                                                    }))
                                                    .child("取消"),
                                            )
                                            .child(
                                                div()
                                                    .id("confirm-create-pl")
                                                    .cursor_pointer()
                                                    .px(px(10.))
                                                    .py(px(3.))
                                                    .rounded(px(6.))
                                                    .bg(p.accent)
                                                    .text_size(px(11.5))
                                                    .font_weight(FontWeight::SEMIBOLD)
                                                    .text_color(p.accent_fg)
                                                    .hover(|s| s.opacity(0.88))
                                                    .active(|s| s.opacity(0.75))
                                                    .on_click(cx.listener(|this, _, window, cx| {
                                                        this.confirm_create_playlist(window, cx);
                                                    }))
                                                    .child("创建"),
                                            ),
                                    ),
                            )
                        })
                        .child(
                            div()
                                .id("sidebar-playlists-scroll")
                                .flex_1()
                                .min_h_0()
                                .overflow_y_scroll()
                                .child(if self.library.playlists.is_empty() {
                                    div()
                                        .px(px(10.))
                                        .py(px(6.))
                                        .text_size(px(12.))
                                        .text_color(p.text_tertiary)
                                        .child("点右上角 + 新建歌单")
                                        .into_any_element()
                                } else {
                                    playlist_rows.into_any_element()
                                }),
                        )
                    }),
            )
            .child(
                v_flex()
                    .gap(px(2.))
                    .pt(px(8.))
                    .border_t_1()
                    .border_color(p.hairline)
                    .child(self.render_sidebar_item(p, Destination::Sources, IconName::Zap, "音源".into(), sources_badge, cx))
                    .child(self.render_sidebar_item(p, Destination::Settings, IconName::Settings, "设置".into(), None, cx))
                    .when(!collapsed && !engine_ok, |el| {
                        el.child(
                            h_flex()
                                .mt(px(6.))
                                .px(px(10.))
                                .py(px(6.))
                                .rounded(px(10.))
                                .bg(rgba(0xE11D481A))
                                .border_1()
                                .border_color(rgba(0xE11D4844))
                                .items_center()
                                .gap(px(8.))
                                .child(div().size(px(7.)).rounded(px(99.)).bg(p.danger))
                                .child(
                                    div()
                                        .text_size(px(11.))
                                        .text_color(p.danger)
                                        .child("未加载原生音频库"),
                                ),
                        )
                    }),
            )
    }

    /// Hero track for the library page: current playback first, then most
    /// recent, then the first local track, paired with its playback queue.
    fn library_hero_selection(&self) -> Option<(Track, Vec<Track>)> {
        if let Some(track) = self.snapshot.current_track.clone() {
            return Some((track, self.playback.queue().to_vec()));
        }
        if let Some(track) = self.library.recent.first().cloned() {
            return Some((track, self.library.recent.clone()));
        }
        if let Some(track) = self.library.local_tracks.first().cloned() {
            return Some((track, self.library.local_tracks.clone()));
        }
        None
    }

    fn start_hero_playback(
        &mut self,
        track: &Track,
        queue: &[Track],
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let mut play_queue = queue.to_vec();
        if play_queue.is_empty() {
            play_queue.push(track.clone());
        }
        let idx = play_queue
            .iter()
            .position(|t| t.id == track.id)
            .unwrap_or(0);
        self.play_tracks(play_queue, idx, window, cx);
    }

    fn render_library_hero(
        p: LxPalette,
        hero: Option<(Track, Vec<Track>, Option<String>)>,
        is_playing: bool,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let card = h_flex()
            .flex_1()
            .min_w(px(280.))
            .h(px(176.))
            .rounded(px(20.))
            .p(px(20.))
            .overflow_hidden()
            .relative()
            .items_center()
            .gap(px(14.))
            .bg(linear_gradient(
                135.,
                linear_color_stop(
                    p.ambient_wash.opacity(if p.is_dark { 0.45 } else { 0.25 }),
                    0.,
                ),
                linear_color_stop(p.surface, 1.),
            ))
            .border_1()
            .border_color(p.hairline_strong)
            .shadow_lg();

        let Some((track, queue, cover)) = hero else {
            return card
                .child(
                    img(sona_brand_image(p.is_dark))
                        .flex_shrink_0()
                        .size(px(128.))
                        .rounded(px(28.))
                        .object_fit(ObjectFit::Cover)
                        .shadow_xl(),
                )
                .child(
                    v_flex()
                        .flex_1()
                        .min_w_0()
                        .gap(px(4.))
                        .child(
                            h_flex()
                                .w_full()
                                .items_center()
                                .child(
                                    h_flex()
                                        .items_center()
                                        .gap(px(6.))
                                        .px(px(10.))
                                        .py(px(3.))
                                        .rounded(px(99.))
                                        .bg(p.accent_soft)
                                        .child(
                                            div()
                                                .size(px(6.))
                                                .rounded(px(99.))
                                                .bg(p.accent),
                                        )
                                        .child(
                                            div()
                                                .text_size(px(11.))
                                                .font_weight(FontWeight::SEMIBOLD)
                                                .text_color(p.accent)
                                                .child("Sona"),
                                        ),
                                ),
                        )
                        .child(
                            div()
                                .w_full()
                                .min_w_0()
                                .overflow_hidden()
                                .whitespace_nowrap()
                                .truncate()
                                .text_size(px(22.))
                                .font_weight(FontWeight::BOLD)
                                .text_color(p.text_primary)
                                .child("开始你的 Sona 音乐之旅"),
                        )
                        .child(
                            div()
                                .w_full()
                                .min_w_0()
                                .overflow_hidden()
                                .whitespace_nowrap()
                                .truncate()
                                .text_size(px(13.))
                                .text_color(p.text_secondary)
                                .child("导入本地文件夹，或在发现页收藏喜欢的歌曲"),
                        )
                        .child(
                            h_flex()
                                .items_center()
                                .gap(px(6.))
                                .mt(px(2.))
                                .child(
                                    div()
                                        .id("lib-hero-empty-import")
                                        .cursor_pointer()
                                        .px(px(18.))
                                        .py(px(8.))
                                        .rounded(px(99.))
                                        .bg(p.accent)
                                        .flex()
                                        .items_center()
                                        .gap(px(4.))
                                        .text_size(px(12.))
                                        .font_weight(FontWeight::SEMIBOLD)
                                        .text_color(p.accent_fg)
                                        .hover(|s| s.opacity(0.9))
                                        .active(|s| s.opacity(0.78))
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            this.pick_and_add_local_folder(cx);
                                        }))
                                        .child(
                                            Icon::new(IconName::FolderPlus)
                                                .size(px(12.))
                                                .text_color(p.accent_fg),
                                        )
                                        .child("导入本地文件夹"),
                                )
                                .child(
                                    div()
                                        .id("lib-hero-empty-discover")
                                        .cursor_pointer()
                                        .px(px(12.))
                                        .py(px(8.))
                                        .rounded(px(99.))
                                        .bg(p.surface_elevated)
                                        .border_1()
                                        .border_color(p.hairline)
                                        .hover(move |s| {
                                            s.bg(p.surface_hover)
                                                .border_color(p.accent_border)
                                        })
                                        .active(|s| s.opacity(0.8))
                                        .flex()
                                        .items_center()
                                        .gap(px(4.))
                                        .text_size(px(12.))
                                        .font_weight(FontWeight::MEDIUM)
                                        .text_color(p.text_primary)
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            this.destination = Destination::Discover;
                                            cx.notify();
                                        }))
                                        .child(
                                            Icon::new(IconName::Compass)
                                                .size(px(12.))
                                                .text_color(p.accent),
                                        )
                                        .child("去发现好歌"),
                                ),
                        ),
                )
                .into_any_element();
        };

        let track_cover = track.clone();
        let queue_cover = queue.clone();
        let track_btn = track.clone();
        let queue_btn = queue.clone();
        let meta = if track.album.is_empty() {
            track.artist.clone()
        } else {
            format!("{} · {}", track.artist, track.album)
        };
        let primary_label = if is_playing {
            "进入沉浸播放"
        } else {
            "立即播放"
        };

        card.child(
            div()
                .id("lib-hero-cover")
                .flex_shrink_0()
                .rounded(px(16.))
                .shadow_xl()
                .cursor_pointer()
                .active(|s| s.opacity(0.9))
                .on_click(cx.listener(move |this, _, window, cx| {
                    if is_playing {
                        this.full_player_open = true;
                        this.full_last_mouse_move = Instant::now();
                        this.full_idle_dimmed = false;
                        cx.notify();
                    } else {
                        this.start_hero_playback(&track_cover, &queue_cover, window, cx);
                    }
                }))
                .child(render_cover_art(cover.as_deref(), 128., 16.)),
        )
        .child(
            v_flex()
                .flex_1()
                .min_w_0()
                .gap(px(4.))
                .child(
                    h_flex().w_full().items_center().child(
                        h_flex()
                            .items_center()
                            .gap(px(6.))
                            .px(px(10.))
                            .py(px(3.))
                            .rounded(px(99.))
                            .bg(if is_playing {
                                p.accent_soft
                            } else {
                                p.surface_elevated
                            })
                            .child(
                                div()
                                    .size(px(6.))
                                    .rounded(px(99.))
                                    .bg(if is_playing {
                                        p.accent
                                    } else {
                                        p.text_tertiary
                                    }),
                            )
                            .child(
                                div()
                                    .text_size(px(11.))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(if is_playing {
                                        p.accent
                                    } else {
                                        p.text_secondary
                                    })
                                    .child(if is_playing { "正在播放" } else { "继续聆听" }),
                            ),
                    ),
                )
                .child(
                    div()
                        .w_full()
                        .min_w_0()
                        .overflow_hidden()
                        .whitespace_nowrap()
                        .truncate()
                        .text_size(px(22.))
                        .font_weight(FontWeight::BOLD)
                        .text_color(p.text_primary)
                        .child(track.title.clone()),
                )
                .child(
                    div()
                        .w_full()
                        .min_w_0()
                        .overflow_hidden()
                        .whitespace_nowrap()
                        .truncate()
                        .text_size(px(13.))
                        .text_color(p.text_secondary)
                        .child(meta),
                )
                .child(
                    h_flex()
                        .w_full()
                        .items_center()
                        .gap(px(6.))
                        .mt(px(2.))
                        .child(
                            div()
                                .id("lib-hero-primary")
                                .cursor_pointer()
                                .px(px(18.))
                                .py(px(8.))
                                .rounded(px(99.))
                                .bg(p.accent)
                                .flex()
                                .items_center()
                                .gap(px(4.))
                                .text_size(px(12.))
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(p.accent_fg)
                                .hover(|s| s.opacity(0.9))
                                .active(|s| s.opacity(0.78))
                                .on_click(cx.listener(move |this, _, window, cx| {
                                    if is_playing {
                                        this.full_player_open = true;
                                        this.full_last_mouse_move = Instant::now();
                                        this.full_idle_dimmed = false;
                                        cx.notify();
                                    } else {
                                        this.start_hero_playback(
                                            &track_btn,
                                            &queue_btn,
                                            window,
                                            cx,
                                        );
                                    }
                                }))
                                .child(
                                    Icon::new(if is_playing {
                                        IconName::Maximize2
                                    } else {
                                        IconName::Play
                                    })
                                    .size(px(12.))
                                    .text_color(p.accent_fg),
                                )
                                .child(primary_label),
                        )
                        .child(
                            div()
                                .id("lib-hero-import")
                                .cursor_pointer()
                                .px(px(10.))
                                .py(px(8.))
                                .rounded(px(99.))
                                .bg(p.surface_elevated)
                                .border_1()
                                .border_color(p.hairline)
                                .hover(move |s| {
                                    s.bg(p.surface_hover).border_color(p.accent_border)
                                })
                                .active(|s| s.opacity(0.8))
                                .flex()
                                .items_center()
                                .gap(px(4.))
                                .text_size(px(12.))
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(p.text_primary)
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.pick_and_add_local_folder(cx);
                                }))
                                .child(
                                    Icon::new(IconName::FolderPlus)
                                        .size(px(12.))
                                        .text_color(p.accent),
                                )
                                .child("导入本地文件夹"),
                        ),
                ),
        )
        .into_any_element()
    }

    fn render_library_quick_card(
        p: LxPalette,
        id: &'static str,
        title: &'static str,
        subtitle: String,
        cover: Option<String>,
        gradient: (u32, u32),
        fallback_icon: IconName,
        dest: Destination,
        queue: Vec<Track>,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let dest_nav = dest.clone();
        let dest_play = dest;
        let queue_play = queue;
        let cover_el: AnyElement = if let Some(path) = cover {
            div()
                .flex_shrink_0()
                .size(px(83.))
                .overflow_hidden()
                .child(
                    img(PathBuf::from(path))
                        .size(px(83.))
                        .object_fit(ObjectFit::Cover),
                )
                .into_any_element()
        } else {
            div()
                .flex_shrink_0()
                .size(px(83.))
                .bg(linear_gradient(
                    135.,
                    linear_color_stop(rgb(gradient.0), 0.),
                    linear_color_stop(rgb(gradient.1), 1.),
                ))
                .flex()
                .items_center()
                .justify_center()
                .child(
                    Icon::new(fallback_icon)
                        .size(px(28.))
                        .text_color(rgb(0xFFFFFF)),
                )
                .into_any_element()
        };

        h_flex()
            .id(id)
            .relative()
            .group(id)
            .flex_1()
            .min_w_0()
            .h(px(83.))
            .items_center()
            .rounded(px(14.))
            .bg(p.surface)
            .overflow_hidden()
            .cursor_pointer()
            .hover(move |s| s.bg(p.surface_elevated))
            .active(|s| s.opacity(0.92))
            .on_click(cx.listener(move |this, _, _, cx| {
                this.destination = dest_nav.clone();
                cx.notify();
            }))
            .child(cover_el)
            .child(
                v_flex()
                    .flex_1()
                    .min_w_0()
                    .px(px(12.))
                    .gap(px(2.))
                    .child(
                        div()
                            .w_full()
                            .overflow_hidden()
                            .whitespace_nowrap()
                            .truncate()
                            .text_size(px(13.5))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(p.text_primary)
                            .child(title),
                    )
                    .child(
                        div()
                            .w_full()
                            .overflow_hidden()
                            .whitespace_nowrap()
                            .truncate()
                            .text_size(px(11.5))
                            .text_color(p.text_tertiary)
                            .child(subtitle),
                    ),
            )
            .child(
                div()
                    .id(SharedString::from(format!("{id}-play")))
                    .absolute()
                    .right(px(10.))
                    .top(px(25.5))
                    .size(px(32.))
                    .rounded(px(99.))
                    .bg(p.accent)
                    .shadow_md()
                    .opacity(0.)
                    .group_hover(id, |s| s.opacity(1.))
                    .active(|s| s.opacity(0.8))
                    .flex()
                    .items_center()
                    .justify_center()
                    .on_click(cx.listener(move |this, _, window, cx| {
                        cx.stop_propagation();
                        if queue_play.is_empty() {
                            this.destination = dest_play.clone();
                            cx.notify();
                        } else {
                            this.play_tracks(queue_play.clone(), 0, window, cx);
                        }
                    }))
                    .child(
                        Icon::new(IconName::Play)
                            .size(px(13.))
                            .text_color(p.accent_fg),
                    ),
            )
            .into_any_element()
    }

    fn render_library_quick_grid(&self, p: LxPalette, cx: &mut Context<Self>) -> AnyElement {
        let favorites = self.library.favorites.clone();
        let local_tracks = self.library.local_tracks.clone();
        let download_tracks: Vec<Track> = self
            .downloads
            .iter()
            .map(|record| record.track.clone())
            .collect();
        let favorites_cover = favorites
            .first()
            .and_then(|track| self.resolved_cover_for(track));
        let local_cover = local_tracks
            .first()
            .and_then(|track| self.resolved_cover_for(track));
        let downloads_cover = self
            .downloads
            .first()
            .and_then(|record| self.resolved_cover_for(&record.track));

        let first_row = h_flex()
            .w_full()
            .gap(px(10.))
            .child(Self::render_library_quick_card(
                p,
                "lib-quick-favorites",
                "我喜欢的",
                format!("{} 首", favorites.len()),
                favorites_cover,
                (0xFB3B58, 0xE11D48),
                IconName::Heart,
                Destination::Favorites,
                favorites,
                cx,
            ))
            .child(Self::render_library_quick_card(
                p,
                "lib-quick-local",
                "本地音乐",
                format!("{} 首", local_tracks.len()),
                local_cover,
                (0x38BDF8, 0x2563EB),
                IconName::FolderOpen,
                Destination::LocalMusic,
                local_tracks,
                cx,
            ));

        let second_row = h_flex()
            .w_full()
            .gap(px(10.))
            .child(Self::render_library_quick_card(
                p,
                "lib-quick-downloads",
                "离线下载",
                format!("{} 首", download_tracks.len()),
                downloads_cover,
                (0x10B981, 0x059669),
                IconName::Download,
                Destination::Downloads,
                download_tracks,
                cx,
            ))
            .child(Self::render_library_quick_card(
                p,
                "lib-quick-discover",
                "发现好歌",
                "榜单与热门歌单".to_string(),
                None,
                (0x8B5CF6, 0x06B6D4),
                IconName::Compass,
                Destination::Discover,
                Vec::new(),
                cx,
            ));

        v_flex()
            .flex_1()
            .min_w(px(280.))
            .max_w(px(416.))
            .gap(px(10.))
            .child(first_row)
            .child(second_row)
            .into_any_element()
    }

    pub(crate) fn render_list_batch_bar(
        &self,
        p: LxPalette,
        prefix: &'static str,
        tracks: &[Track],
        playlist_id: Option<String>,
        is_downloads_page: bool,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let total = tracks.len();
        let selected_tracks: Vec<Track> = tracks
            .iter()
            .filter(|t| self.selected_track_ids.contains(&t.id))
            .cloned()
            .collect();
        let selected_count = selected_tracks.len();
        let all_ids: HashSet<String> = tracks.iter().map(|t| t.id.clone()).collect();
        let all_selected = total > 0 && selected_count == total;
        let has_online_selected = selected_tracks
            .iter()
            .any(|t| t.source != MusicSource::Local);
        let preferred = self.download_quality;
        let sel_for_play = selected_tracks.clone();
        let sel_for_pl = selected_tracks.clone();
        let sel_for_dl = selected_tracks.clone();
        let sel_ids_rm: Vec<String> = selected_tracks.iter().map(|t| t.id.clone()).collect();

        h_flex()
            .w_full()
            .flex_wrap()
            .items_center()
            .justify_between()
            .gap(px(8.))
            .child(
                h_flex()
                    .flex_wrap()
                    .items_center()
                    .gap(px(8.))
                    .child(
                        div()
                            .id(SharedString::from(format!("{prefix}-toggle-multi")))
                            .cursor_pointer()
                            .px(px(11.))
                            .py(px(5.))
                            .rounded(px(99.))
                            .bg(if self.multi_select_mode {
                                p.accent_soft
                            } else {
                                p.surface
                            })
                            .border_1()
                            .border_color(if self.multi_select_mode {
                                p.accent_border
                            } else {
                                p.hairline
                            })
                            .hover(move |s| s.border_color(p.accent_border))
                            .flex()
                            .items_center()
                            .gap(px(5.))
                            .text_size(px(12.))
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(if self.multi_select_mode {
                                p.accent
                            } else {
                                p.text_secondary
                            })
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.multi_select_mode = !this.multi_select_mode;
                                if !this.multi_select_mode {
                                    this.selected_track_ids.clear();
                                }
                                cx.notify();
                            }))
                            .child(
                                Icon::new(IconName::ListChecks)
                                    .size(px(13.))
                                    .text_color(if self.multi_select_mode {
                                        p.accent
                                    } else {
                                        p.text_secondary
                                    }),
                            )
                            .child(if self.multi_select_mode { "退出多选" } else { "多选" }),
                    )
                    .when(self.multi_select_mode, |el| {
                        el.child(
                            div()
                                .id(SharedString::from(format!("{prefix}-select-all")))
                                .cursor_pointer()
                                .px(px(10.))
                                .py(px(5.))
                                .rounded(px(99.))
                                .bg(p.surface)
                                .border_1()
                                .border_color(p.hairline)
                                .hover(move |s| s.bg(p.surface_elevated))
                                .text_size(px(11.5))
                                .text_color(p.text_secondary)
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    if all_selected {
                                        this.selected_track_ids.clear();
                                    } else {
                                        this.selected_track_ids = all_ids.clone();
                                    }
                                    cx.notify();
                                }))
                                .child(if all_selected { "取消全选" } else { "全选" }),
                        )
                        .child(
                            div()
                                .text_size(px(12.))
                                .text_color(p.text_secondary)
                                .child(format!("已选 {selected_count} / {total} 首")),
                        )
                    })
                    .when(!self.multi_select_mode, |el| {
                        el.child(
                            div()
                                .text_size(px(11.5))
                                .text_color(p.text_tertiary)
                                .child("右键歌曲可打开菜单或进入多选"),
                        )
                    }),
            )
            .when(self.multi_select_mode && selected_count > 0, |el| {
                let rm_pl = playlist_id.clone();
                let rm_ids_pl = sel_ids_rm.clone();
                let rm_ids_dl = sel_ids_rm.clone();
                el.child(
                    h_flex()
                        .flex_wrap()
                        .items_center()
                        .gap(px(6.))
                        .child(
                            div()
                                .id(SharedString::from(format!("{prefix}-batch-play")))
                                .cursor_pointer()
                                .px(px(11.))
                                .py(px(5.))
                                .rounded(px(99.))
                                .bg(p.surface)
                                .border_1()
                                .border_color(p.hairline_strong)
                                .hover(move |s| s.bg(p.surface_elevated))
                                .flex()
                                .items_center()
                                .gap(px(4.))
                                .text_size(px(11.5))
                                .text_color(p.text_primary)
                                .on_click(cx.listener(move |this, _, window, cx| {
                                    this.play_tracks(sel_for_play.clone(), 0, window, cx);
                                }))
                                .child(Icon::new(IconName::Play).size(px(12.)).text_color(p.accent))
                                .child("播放所选"),
                        )
                        .child(
                            div()
                                .id(SharedString::from(format!("{prefix}-batch-add-pl")))
                                .cursor_pointer()
                                .px(px(11.))
                                .py(px(5.))
                                .rounded(px(99.))
                                .bg(p.accent_soft)
                                .border_1()
                                .border_color(p.accent_border)
                                .flex()
                                .items_center()
                                .gap(px(4.))
                                .text_size(px(11.5))
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(p.accent)
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.open_playlist_picker(sel_for_pl.clone(), cx);
                                }))
                                .child(
                                    Icon::new(IconName::ListPlus)
                                        .size(px(12.5))
                                        .text_color(p.accent),
                                )
                                .child(format!("加到歌单 ({selected_count})")),
                        )
                        .when(has_online_selected && !is_downloads_page, |el| {
                            el.child(
                                div()
                                    .id(SharedString::from(format!("{prefix}-batch-dl")))
                                    .cursor_pointer()
                                    .px(px(11.))
                                    .py(px(5.))
                                    .rounded(px(99.))
                                    .bg(p.accent)
                                    .flex()
                                    .items_center()
                                    .gap(px(4.))
                                    .text_size(px(11.5))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(p.accent_fg)
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        this.enqueue_batch_downloads(
                                            sel_for_dl.clone(),
                                            preferred,
                                            cx,
                                        );
                                    }))
                                    .child(
                                        Icon::new(IconName::Download)
                                            .size(px(12.))
                                            .text_color(p.accent_fg),
                                    )
                                    .child(format!("批量下载 ({selected_count})")),
                            )
                        })
                        .when_some(rm_pl, |el, pl_id| {
                            el.child(
                                div()
                                    .id(SharedString::from(format!("{prefix}-batch-rm-pl")))
                                    .cursor_pointer()
                                    .px(px(11.))
                                    .py(px(5.))
                                    .rounded(px(99.))
                                    .bg(rgba(0xE11D481A))
                                    .border_1()
                                    .border_color(rgba(0xE11D4844))
                                    .text_size(px(11.5))
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(p.danger)
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        let n = rm_ids_pl.len();
                                        this.request_confirm(
                                            "批量移出歌单",
                                            format!("确定将选中的 {n} 首歌曲从当前歌单移出吗？"),
                                            "确认移出",
                                            ConfirmAction::RemovePlaylistTracks {
                                                playlist_id: pl_id.clone(),
                                                track_ids: rm_ids_pl.clone(),
                                            },
                                            cx,
                                        );
                                    }))
                                    .child(format!("移出歌单 ({selected_count})")),
                            )
                        })
                        .when(is_downloads_page, |el| {
                            el.child(
                                div()
                                    .id(SharedString::from(format!("{prefix}-batch-rm-dl")))
                                    .cursor_pointer()
                                    .px(px(11.))
                                    .py(px(5.))
                                    .rounded(px(99.))
                                    .bg(rgba(0xE11D481A))
                                    .border_1()
                                    .border_color(rgba(0xE11D4844))
                                    .text_size(px(11.5))
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(p.danger)
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        let n = rm_ids_dl.len();
                                        this.request_confirm(
                                            "删除离线文件",
                                            format!("确定永久删除选中的 {n} 个本地离线音频文件吗？此操作无法撤销。"),
                                            "确认删除",
                                            ConfirmAction::DeleteDownloads {
                                                track_ids: rm_ids_dl.clone(),
                                            },
                                            cx,
                                        );
                                    }))
                                    .child(format!("删除离线文件 ({selected_count})")),
                            )
                        }),
                )
            })
    }

    fn render_track_table(
        &self,
        p: LxPalette,
        prefix: &'static str,
        view: TrackTableView,
        playlist_id_for_remove: Option<String>,
        empty_title: &'static str,
        empty_hint: &'static str,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        if view.display.is_empty() {
            let has_query = !view.queue.is_empty();
            let (title, hint) = if has_query {
                (
                    "未找到匹配的曲目",
                    "换个关键词试试，或点击「清空搜索」恢复完整列表",
                )
            } else {
                (empty_title, empty_hint)
            };
            let show_add_folder_cta = !has_query && matches!(prefix, "lib" | "local");
            return v_flex()
                .flex_1()
                .w_full()
                .rounded(px(18.))
                .bg(p.surface)
                .border_1()
                .border_color(p.hairline)
                .items_center()
                .justify_center()
                .gap(px(8.))
                .child(Icon::new(IconName::Music2).size(px(28.)).text_color(p.text_tertiary))
                .child(
                    div()
                        .text_size(px(15.))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(p.text_primary)
                        .child(title),
                )
                .child(
                    div()
                        .text_size(px(12.5))
                        .text_color(p.text_secondary)
                        .child(hint),
                )
                .when(show_add_folder_cta, |el| {
                    el.child(
                        div()
                            .id(SharedString::from(format!("{prefix}-empty-add-folder")))
                            .mt(px(6.))
                            .cursor_pointer()
                            .px(px(14.))
                            .py(px(7.))
                            .rounded(px(99.))
                            .bg(p.accent)
                            .flex()
                            .items_center()
                            .gap(px(6.))
                            .text_size(px(12.5))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(p.accent_fg)
                            .hover(|s| s.opacity(0.88))
                            .active(|s| s.opacity(0.75))
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.pick_and_add_local_folder(cx);
                            }))
                            .child(
                                Icon::new(IconName::FolderPlus)
                                    .size(px(14.))
                                    .text_color(p.accent_fg),
                            )
                            .child("添加本地文件夹"),
                    )
                })
                .into_any_element();
        }

        let show_album = f32::from(window.viewport_size().width) >= 1080.0;
        let item_count = view.display.len();
        let display_arc = Arc::new(view.display);
        let queue_arc = view.queue;
        let index_map_arc = Arc::new(view.index_map);
        let list_id = SharedString::from(format!("{prefix}-uniform-list"));
        let scroll_handle = self.track_list_scroll.clone();
        let action_slots_width = if playlist_id_for_remove.is_some() {
            124.
        } else {
            92.
        };
        let sort_key = self.track_sort_key;
        let sort_desc = self.track_sort_desc;

        let header = h_flex()
            .w_full()
            .h(px(32.))
            .flex_shrink_0()
            .px(px(18.))
            .gap(px(10.))
            .items_center()
            .border_b_1()
            .border_color(p.hairline)
            .text_size(px(11.))
            .text_color(p.text_tertiary)
            .child(
                div()
                    .id(SharedString::from(format!("{prefix}-sort-default")))
                    .w(px(26.))
                    .flex_shrink_0()
                    .cursor_pointer()
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(if sort_key == TrackSortKey::Default {
                        p.accent
                    } else {
                        p.text_tertiary
                    })
                    .hover(move |s| s.text_color(p.accent))
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.cycle_track_sort(TrackSortKey::Default, cx);
                    }))
                    .child("#"),
            )
            .child(
                h_flex()
                    .flex_1()
                    .min_w_0()
                    .items_center()
                    .gap(px(8.))
                    .child(
                        div()
                            .id(SharedString::from(format!("{prefix}-sort-title")))
                            .cursor_pointer()
                            .flex()
                            .items_center()
                            .gap(px(3.))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(if sort_key == TrackSortKey::Title {
                                p.accent
                            } else {
                                p.text_tertiary
                            })
                            .hover(move |s| s.text_color(p.accent))
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.cycle_track_sort(TrackSortKey::Title, cx);
                            }))
                            .child("标题")
                            .when(sort_key == TrackSortKey::Title, |el| {
                                el.child(
                                    Icon::new(if sort_desc {
                                        IconName::ArrowDown
                                    } else {
                                        IconName::ArrowUp
                                    })
                                    .size(px(11.))
                                    .text_color(p.accent),
                                )
                            }),
                    )
                    .child(
                        div()
                            .id(SharedString::from(format!("{prefix}-sort-artist")))
                            .cursor_pointer()
                            .flex()
                            .items_center()
                            .gap(px(3.))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(if sort_key == TrackSortKey::Artist {
                                p.accent
                            } else {
                                p.text_tertiary
                            })
                            .hover(move |s| s.text_color(p.accent))
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.cycle_track_sort(TrackSortKey::Artist, cx);
                            }))
                            .child("歌手")
                            .when(sort_key == TrackSortKey::Artist, |el| {
                                el.child(
                                    Icon::new(if sort_desc {
                                        IconName::ArrowDown
                                    } else {
                                        IconName::ArrowUp
                                    })
                                    .size(px(11.))
                                    .text_color(p.accent),
                                )
                            }),
                    ),
            )
            .when(show_album, |el| {
                el.child(
                    div()
                        .w(px(150.))
                        .flex_shrink_0()
                        .text_size(px(11.))
                        .text_color(p.text_tertiary)
                        .child("专辑"),
                )
            })
            .child(
                h_flex()
                    .flex_shrink_0()
                    .items_center()
                    .gap(px(4.))
                    .child(
                        div()
                            .id(SharedString::from(format!("{prefix}-sort-duration")))
                            .cursor_pointer()
                            .w(px(42.))
                            .flex()
                            .items_center()
                            .justify_end()
                            .gap(px(3.))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(if sort_key == TrackSortKey::Duration {
                                p.accent
                            } else {
                                p.text_tertiary
                            })
                            .hover(move |s| s.text_color(p.accent))
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.cycle_track_sort(TrackSortKey::Duration, cx);
                            }))
                            .child("时长")
                            .when(sort_key == TrackSortKey::Duration, |el| {
                                el.child(
                                    Icon::new(if sort_desc {
                                        IconName::ArrowDown
                                    } else {
                                        IconName::ArrowUp
                                    })
                                    .size(px(11.))
                                    .text_color(p.accent),
                                )
                            }),
                    )
                    .child(div().w(px(action_slots_width))),
            );

        let batch_display = Arc::clone(&display_arc);
        v_flex()
            .flex_1()
            .min_h_0()
            .w_full()
            .gap(px(10.))
            .child(self.render_list_batch_bar(
                p,
                prefix,
                batch_display.as_slice(),
                playlist_id_for_remove.clone(),
                false,
                cx,
            ))
            .child(
                v_flex()
                    .flex_1()
                    .min_h_0()
                    .w_full()
                    .rounded(px(16.))
                    .bg(p.surface)
                    .border_1()
                    .border_color(p.hairline)
                    .overflow_hidden()
                    .child(header)
                    .child(
                        v_flex()
                            .flex_1()
                            .min_h_0()
                            .w_full()
                            .px(px(8.))
                            .pb(px(8.))
                            .pt(px(4.))
                            .child(
                                uniform_list(
                                    list_id,
                                    item_count,
                                    cx.processor(move |this, range: std::ops::Range<usize>, _window, cx| {
                                        let tracks_arc = Arc::clone(&display_arc);
                                        let index_map = Arc::clone(&index_map_arc);
                                        let queue = Arc::clone(&queue_arc);
                                        let end = range.end.min(tracks_arc.len());
                                        let start = range.start.min(end);
                                        this.ensure_visible_covers(&tracks_arc[start..end], cx);

                                        let playing_id = this
                                            .snapshot
                                            .current_track
                                            .as_ref()
                                            .map(|t| t.id.as_str());
                                        let is_playing = this.snapshot.is_playing;
                                        let multi_mode = this.multi_select_mode;
                                        let mut out = Vec::with_capacity(end - start);

                                        for idx in start..end {
                                            let track = &tracks_arc[idx];
                                            let queue_idx = index_map
                                                .get(idx)
                                                .copied()
                                                .unwrap_or(idx)
                                                .min(queue.len().saturating_sub(1));
                                            let is_current = playing_id == Some(track.id.as_str());
                                            let is_fav = this.library.is_favorite(&track.id);
                                            let is_selected =
                                                this.selected_track_ids.contains(&track.id);
                                            let cover_local = this.resolved_cover_for(track);
                                            let list_play = Arc::clone(&queue);
                                            let list_ctx = Arc::clone(&queue);
                                            let list_more = Arc::clone(&queue);
                                            let track_for_fav = track.clone();
                                            let track_for_pl = track.clone();
                                            let track_for_ctx = track.clone();
                                            let track_for_more = track.clone();
                                            let tid_toggle = track.id.clone();
                                            let remove_pl_id = playlist_id_for_remove.clone();
                                            let ctx_pl_id = playlist_id_for_remove.clone();
                                            let more_pl_id = playlist_id_for_remove.clone();
                                            let track_id_rm = track.id.clone();
                                            let track_title_rm = track.title.clone();
                                            let row_group = SharedString::from(format!(
                                                "{prefix}-row-group-{idx}"
                                            ));

                                            out.push(
                                                h_flex()
                                                    .id(SharedString::from(format!(
                                                        "{prefix}-row-{idx}"
                                                    )))
                                                    .group(row_group.clone())
                                                    .relative()
                                                    .w_full()
                                                    .h(px(58.))
                                                    .px(px(10.))
                                                    .py(px(4.))
                                                    .rounded(px(11.))
                                                    .cursor_pointer()
                                                    .items_center()
                                                    .gap(px(10.))
                                                    .when(is_selected, |el| {
                                                        el.bg(p.accent_soft)
                                                            .border_1()
                                                            .border_color(p.accent_border)
                                                    })
                                                    .when(is_current && !is_selected, |el| {
                                                        el.bg(p.surface_elevated)
                                                    })
                                                    .when(!is_current && !is_selected, |el| {
                                                        el.hover(move |s| s.bg(p.surface_hover))
                                                    })
                                                    .when(is_current && !is_selected, |el| {
                                                        el.child(
                                                            div()
                                                                .absolute()
                                                                .left(px(0.))
                                                                .top(px(10.))
                                                                .bottom(px(10.))
                                                                .w(px(3.))
                                                                .rounded(px(99.))
                                                                .bg(p.accent),
                                                        )
                                                    })
                                                    .on_mouse_down(
                                                        MouseButton::Right,
                                                        cx.listener(move |this, ev, _, cx| {
                                                            this.open_track_context_menu(
                                                                ev,
                                                                track_for_ctx.clone(),
                                                                Arc::clone(&list_ctx),
                                                                queue_idx,
                                                                ctx_pl_id.clone(),
                                                                false,
                                                                cx,
                                                            );
                                                        }),
                                                    )
                                                    .on_click(cx.listener(move |this, _, window, cx| {
                                                        this.context_menu = None;
                                                        if multi_mode {
                                                            if !this
                                                                .selected_track_ids
                                                                .remove(&tid_toggle)
                                                            {
                                                                this.selected_track_ids
                                                                    .insert(tid_toggle.clone());
                                                            }
                                                            cx.notify();
                                                        } else {
                                                            this.play_tracks(
                                                                (*list_play).clone(),
                                                                queue_idx,
                                                                window,
                                                                cx,
                                                            );
                                                        }
                                                    }))
                                                    .when(multi_mode, |el| {
                                                        el.child(
                                                            div()
                                                                .flex_shrink_0()
                                                                .size(px(18.))
                                                                .rounded(px(5.))
                                                                .border_1()
                                                                .border_color(if is_selected {
                                                                    p.accent
                                                                } else {
                                                                    p.hairline_strong
                                                                })
                                                                .bg(if is_selected {
                                                                    p.accent
                                                                } else {
                                                                    p.surface_elevated
                                                                })
                                                                .flex()
                                                                .items_center()
                                                                .justify_center()
                                                                .when(is_selected, |box_el| {
                                                                    box_el.child(
                                                                        Icon::new(IconName::Check)
                                                                            .size(px(11.5))
                                                                            .text_color(p.accent_fg),
                                                                    )
                                                                }),
                                                        )
                                                    })
                                                    .child(
                                                        div()
                                                            .w(px(26.))
                                                            .h(px(44.))
                                                            .flex_shrink_0()
                                                            .child(render_row_index(
                                                                p,
                                                                idx,
                                                                is_current,
                                                                is_playing,
                                                                row_group.clone(),
                                                            )),
                                                    )
                                                    .child(
                                                        div()
                                                            .relative()
                                                            .flex_shrink_0()
                                                            .size(px(44.))
                                                            .rounded(px(9.))
                                                            .overflow_hidden()
                                                            .child(render_cover_art(
                                                                cover_local.as_deref(),
                                                                44.,
                                                                9.,
                                                            ))
                                                            .child(
                                                                div()
                                                                    .absolute()
                                                                    .inset_0()
                                                                    .bg(rgba(0x00000066))
                                                                    .opacity(0.)
                                                                    .group_hover(
                                                                        row_group.clone(),
                                                                        |s| s.opacity(1.),
                                                                    )
                                                                    .flex()
                                                                    .items_center()
                                                                    .justify_center()
                                                                    .child(
                                                                        Icon::new(IconName::Play)
                                                                            .size(px(16.))
                                                                            .text_color(rgb(
                                                                                0xFFFFFF,
                                                                            )),
                                                                    ),
                                                            ),
                                                    )
                                                    .child(
                                                        v_flex()
                                                            .flex_1()
                                                            .min_w_0()
                                                            .overflow_hidden()
                                                            .gap(px(2.))
                                                            .child(
                                                                h_flex()
                                                                    .w_full()
                                                                    .min_w_0()
                                                                    .items_center()
                                                                    .gap(px(6.))
                                                                    .child(
                                                                        div()
                                                                            .min_w_0()
                                                                            .overflow_hidden()
                                                                            .whitespace_nowrap()
                                                                            .truncate()
                                                                            .text_size(px(14.))
                                                                            .font_weight(
                                                                                FontWeight::SEMIBOLD,
                                                                            )
                                                                            .text_color(if is_current {
                                                                                p.accent
                                                                            } else {
                                                                                p.text_primary
                                                                            })
                                                                            .child(track.title.clone()),
                                                                    )
                                                                    .when_some(
                                                                        this.render_downloaded_badge(
                                                                            p, &track.id,
                                                                        ),
                                                                        |el, badge| {
                                                                            el.child(
                                                                                div()
                                                                                    .flex_shrink_0()
                                                                                    .child(badge),
                                                                            )
                                                                        },
                                                                    )
                                                                    .when(
                                                                        this.downloaded_quality(
                                                                            &track.id,
                                                                        )
                                                                        .is_none(),
                                                                        |el| {
                                                                            el.when_some(
                                                                                track.format_badge
                                                                                    .clone(),
                                                                                |el, badge| {
                                                                                    el.child(
                                                                                        div()
                                                                                            .flex_shrink_0()
                                                                                            .px(px(6.))
                                                                                            .py(px(2.))
                                                                                            .rounded(px(5.))
                                                                                            .bg(p.surface_elevated)
                                                                                            .text_size(px(10.))
                                                                                            .font_weight(FontWeight::SEMIBOLD)
                                                                                            .text_color(p.text_secondary)
                                                                                            .child(badge),
                                                                                    )
                                                                                },
                                                                            )
                                                                        },
                                                                    ),
                                                            )
                                                            .child(
                                                                div()
                                                                    .w_full()
                                                                    .overflow_hidden()
                                                                    .whitespace_nowrap()
                                                                    .truncate()
                                                                    .text_size(px(12.))
                                                                    .text_color(p.text_secondary)
                                                                    .child(track.artist.clone()),
                                                            ),
                                                    )
                                                    .when(show_album, |el| {
                                                        el.child(
                                                            div()
                                                                .w(px(150.))
                                                                .flex_shrink_0()
                                                                .overflow_hidden()
                                                                .whitespace_nowrap()
                                                                .truncate()
                                                                .text_size(px(12.))
                                                                .text_color(p.text_tertiary)
                                                                .child(if track.album.is_empty() {
                                                                    "—".to_string()
                                                                } else {
                                                                    track.album.clone()
                                                                }),
                                                        )
                                                    })
                                                    .child(
                                                        h_flex()
                                                            .flex_shrink_0()
                                                            .items_center()
                                                            .gap(px(4.))
                                                            .child(
                                                                div()
                                                                    .w(px(42.))
                                                                    .text_size(px(11.5))
                                                                    .text_color(p.text_tertiary)
                                                                    .child(track.formatted_duration()),
                                                            )
                                                            .child(
                                                                div()
                                                                    .id(SharedString::from(format!(
                                                                        "{prefix}-fav-{idx}"
                                                                    )))
                                                                    .cursor_pointer()
                                                                    .size(px(28.))
                                                                    .rounded(px(99.))
                                                                    .when(!is_fav, |el| {
                                                                        el.opacity(0.)
                                                                            .group_hover(
                                                                                row_group.clone(),
                                                                                |s| s.opacity(1.),
                                                                            )
                                                                    })
                                                                    .hover(move |s| {
                                                                        s.bg(p.surface_elevated)
                                                                    })
                                                                    .active(move |s| {
                                                                        s.opacity(0.7)
                                                                    })
                                                                    .tooltip(|window, cx| {
                                                                        Tooltip::new("收藏 / 取消收藏")
                                                                            .build(window, cx)
                                                                    })
                                                                    .flex()
                                                                    .items_center()
                                                                    .justify_center()
                                                                    .on_click(cx.listener(
                                                                        move |this, _, _, cx| {
                                                                            cx.stop_propagation();
                                                                            this.toggle_track_favorite(
                                                                                &track_for_fav,
                                                                                cx,
                                                                            );
                                                                        },
                                                                    ))
                                                                    .child(
                                                                        Icon::new(IconName::Heart)
                                                                            .size(px(14.))
                                                                            .text_color(if is_fav {
                                                                                p.danger
                                                                            } else {
                                                                                p.text_tertiary
                                                                            }),
                                                                    ),
                                                            )
                                                            .child(
                                                                div()
                                                                    .id(SharedString::from(format!(
                                                                        "{prefix}-add-{idx}"
                                                                    )))
                                                                    .cursor_pointer()
                                                                    .size(px(28.))
                                                                    .rounded(px(99.))
                                                                    .opacity(0.)
                                                                    .group_hover(row_group.clone(), |s| {
                                                                        s.opacity(1.)
                                                                    })
                                                                    .hover(move |s| {
                                                                        s.bg(p.surface_elevated)
                                                                    })
                                                                    .active(move |s| {
                                                                        s.opacity(0.7)
                                                                    })
                                                                    .tooltip(|window, cx| {
                                                                        Tooltip::new("加入歌单")
                                                                            .build(window, cx)
                                                                    })
                                                                    .flex()
                                                                    .items_center()
                                                                    .justify_center()
                                                                    .on_click(cx.listener(
                                                                        move |this, _, _, cx| {
                                                                            cx.stop_propagation();
                                                                            this.open_playlist_picker(
                                                                                vec![track_for_pl
                                                                                    .clone()],
                                                                                cx,
                                                                            );
                                                                        },
                                                                    ))
                                                                    .child(
                                                                        Icon::new(IconName::ListPlus)
                                                                            .size(px(14.5))
                                                                            .text_color(p.text_secondary),
                                                                    ),
                                                            )
                                                            .when_some(remove_pl_id, |el, pl_id| {
                                                                el.child(
                                                                    div()
                                                                        .id(SharedString::from(
                                                                            format!(
                                                                                "{prefix}-rm-{idx}"
                                                                            ),
                                                                        ))
                                                                        .cursor_pointer()
                                                                        .size(px(28.))
                                                                        .rounded(px(99.))
                                                                        .opacity(0.)
                                                                        .group_hover(
                                                                            row_group.clone(),
                                                                            |s| s.opacity(1.),
                                                                        )
                                                                        .hover(move |s| {
                                                                            s.bg(rgba(0xE11D4822))
                                                                        })
                                                                        .active(move |s| {
                                                                            s.opacity(0.7)
                                                                        })
                                                                        .tooltip(|window, cx| {
                                                                            Tooltip::new("移出歌单")
                                                                                .build(window, cx)
                                                                        })
                                                                        .flex()
                                                                        .items_center()
                                                                        .justify_center()
                                                                        .on_click(cx.listener(
                                                                            move |this, _, _, cx| {
                                                                                cx.stop_propagation();
                                                                                this.request_confirm(
                                                                                    "移出歌单",
                                                                                    format!(
                                                                                        "确定将「{track_title_rm}」从当前歌单移出吗？"
                                                                                    ),
                                                                                    "确认移出",
                                                                                    ConfirmAction::RemovePlaylistTracks {
                                                                                        playlist_id: pl_id
                                                                                            .clone(),
                                                                                        track_ids: vec![
                                                                                            track_id_rm
                                                                                                .clone(),
                                                                                        ],
                                                                                    },
                                                                                    cx,
                                                                                );
                                                                            },
                                                                        ))
                                                                        .child(
                                                                            Icon::new(IconName::X)
                                                                                .size(px(13.))
                                                                                .text_color(
                                                                                    p.text_tertiary,
                                                                                ),
                                                                        ),
                                                                )
                                                            })
                                                            .child(
                                                                div()
                                                                    .id(SharedString::from(format!(
                                                                        "{prefix}-more-{idx}"
                                                                    )))
                                                                    .cursor_pointer()
                                                                    .size(px(28.))
                                                                    .rounded(px(99.))
                                                                    .opacity(0.)
                                                                    .group_hover(row_group, |s| {
                                                                        s.opacity(1.)
                                                                    })
                                                                    .hover(move |s| {
                                                                        s.bg(p.surface_elevated)
                                                                    })
                                                                    .active(move |s| {
                                                                        s.opacity(0.7)
                                                                    })
                                                                    .tooltip(|window, cx| {
                                                                        Tooltip::new("更多操作")
                                                                            .build(window, cx)
                                                                    })
                                                                    .flex()
                                                                    .items_center()
                                                                    .justify_center()
                                                                    .on_mouse_down(
                                                                        MouseButton::Left,
                                                                        cx.listener(
                                                                            move |this, ev, _, cx| {
                                                                                cx.stop_propagation();
                                                                                this.open_track_context_menu(
                                                                                    ev,
                                                                                    track_for_more.clone(),
                                                                                    Arc::clone(&list_more),
                                                                                    queue_idx,
                                                                                    more_pl_id.clone(),
                                                                                    false,
                                                                                    cx,
                                                                                );
                                                                            },
                                                                        ),
                                                                    )
                                                                    .child(
                                                                        Icon::new(IconName::Ellipsis)
                                                                            .size(px(14.))
                                                                            .text_color(p.text_secondary),
                                                                    ),
                                                            ),
                                                    ),
                                            );
                                        }
                                        out
                                    }),
                                )
                                .track_scroll(&scroll_handle)
                                .flex_1()
                                .size_full(),
                            ),
                    ),
            )
            .into_any_element()
    }

    fn render_collection_hero(
        &self,
        p: LxPalette,
        kind: CollectionHeroKind,
        title: String,
        tracks: &[Track],
        visible_tracks: &[Track],
        matched: Option<(usize, usize)>,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let mut covers: Vec<String> = Vec::new();
        for track in tracks {
            if covers.len() >= 4 {
                break;
            }
            if let Some(cover) = self.resolved_cover_for(track) {
                if !covers.iter().any(|existing| existing == &cover) {
                    covers.push(cover);
                }
            }
        }

        let cover_el: AnyElement = if covers.len() >= 4 {
            let mut rows = v_flex().gap(px(0.));
            for row in 0..2 {
                let mut row_el = h_flex().gap(px(0.));
                for col in 0..2 {
                    let path = covers[row * 2 + col].clone();
                    let tile = img(PathBuf::from(path))
                        .size(px(72.))
                        .object_fit(ObjectFit::Cover)
                        .when(row == 0 && col == 0, |el| el.rounded_tl(px(16.)))
                        .when(row == 0 && col == 1, |el| el.rounded_tr(px(16.)))
                        .when(row == 1 && col == 0, |el| el.rounded_bl(px(16.)))
                        .when(row == 1 && col == 1, |el| el.rounded_br(px(16.)));
                    row_el = row_el.child(div().size(px(72.)).overflow_hidden().child(tile));
                }
                rows = rows.child(row_el);
            }
            div()
                .flex_shrink_0()
                .size(px(144.))
                .rounded(px(16.))
                .overflow_hidden()
                .shadow_xl()
                .child(rows)
                .into_any_element()
        } else if let Some(first) = covers.first() {
            div()
                .flex_shrink_0()
                .rounded(px(16.))
                .shadow_xl()
                .child(render_cover_art(Some(first.as_str()), 144., 16.))
                .into_any_element()
        } else {
            div()
                .flex_shrink_0()
                .size(px(144.))
                .rounded(px(16.))
                .bg(linear_gradient(
                    135.,
                    linear_color_stop(p.accent.opacity(0.24), 0.),
                    linear_color_stop(p.ambient_glow, 1.),
                ))
                .shadow_xl()
                .flex()
                .items_center()
                .justify_center()
                .child(Icon::new(kind.icon()).size(px(54.)).text_color(p.accent))
                .into_any_element()
        };

        let total_ms: u64 = tracks.iter().map(|t| t.duration_ms).sum();
        let count = tracks.len();
        let is_local = matches!(kind, CollectionHeroKind::LocalMusic);
        let (playlist_id, playlist_name) = match &kind {
            CollectionHeroKind::Playlist { id, name } => (Some(id.clone()), Some(name.clone())),
            _ => (None, None),
        };

        let play_all = tracks.to_vec();
        let shuffle_all = tracks.to_vec();
        let locate_all = visible_tracks.to_vec();
        let count_del = count;
        let play_btn_fg = p.accent_fg;

        let search_active = self.collection_search_active;
        let search_input_el = if is_local {
            Input::new(&self.filter_input)
        } else {
            Input::new(&self.collection_search_input)
        };

        v_flex()
            .w_full()
            .flex_shrink_0()
            .gap(px(10.))
            .child(
                h_flex()
                    .w_full()
                    .items_center()
                    .gap(px(20.))
                    .p(px(16.))
                    .rounded(px(20.))
                    .bg(linear_gradient(
                        135.,
                        linear_color_stop(
                            p.ambient_wash.opacity(if p.is_dark { 0.40 } else { 0.22 }),
                            0.,
                        ),
                        linear_color_stop(p.surface, 1.),
                    ))
                    .child(cover_el)
                    .child(
                        v_flex()
                            .flex_1()
                            .min_w_0()
                            .gap(px(8.))
                            .child(
                                h_flex()
                                    .items_center()
                                    .gap(px(8.))
                                    .child(
                                        div()
                                            .px(px(8.))
                                            .py(px(2.5))
                                            .rounded(px(99.))
                                            .bg(p.accent_soft)
                                            .border_1()
                                            .border_color(p.accent_border)
                                            .text_size(px(10.5))
                                            .font_weight(FontWeight::SEMIBOLD)
                                            .text_color(p.accent)
                                            .child(kind.tag_label()),
                                    )
                                    .child(
                                        div()
                                            .text_size(px(12.))
                                            .text_color(p.text_secondary)
                                            .child(format!(
                                                "{count} 首 · {}",
                                                format_total_duration(total_ms)
                                            )),
                                    ),
                            )
                            .child(
                                div()
                                    .w_full()
                                    .min_w_0()
                                    .overflow_hidden()
                                    .whitespace_nowrap()
                                    .truncate()
                                    .text_size(px(26.))
                                    .font_weight(FontWeight::BOLD)
                                    .text_color(p.text_primary)
                                    .child(title),
                            )
                            .child(
                                h_flex()
                                    .w_full()
                                    .flex_wrap()
                                    .items_center()
                                    .gap(px(8.))
                                    .child(
                                        div()
                                            .id("hero-play-all")
                                            .cursor_pointer()
                                            .px(px(14.))
                                            .py(px(7.))
                                            .rounded(px(99.))
                                            .bg(p.accent)
                                            .flex()
                                            .items_center()
                                            .gap(px(6.))
                                            .text_size(px(12.5))
                                            .font_weight(FontWeight::SEMIBOLD)
                                            .text_color(play_btn_fg)
                                            .on_click(cx.listener(move |this, _, window, cx| {
                                                if !play_all.is_empty() {
                                                    this.play_tracks(play_all.clone(), 0, window, cx);
                                                }
                                            }))
                                            .child(
                                                Icon::new(IconName::Play)
                                                    .size(px(13.))
                                                    .text_color(play_btn_fg),
                                            )
                                            .child("播放全部"),
                                    )
                                    .child(
                                        div()
                                            .id("hero-shuffle")
                                            .cursor_pointer()
                                            .px(px(12.))
                                            .py(px(7.))
                                            .rounded(px(99.))
                                            .bg(p.surface)
                                            .border_1()
                                            .border_color(p.hairline_strong)
                                            .hover(move |s| s.bg(p.surface_elevated))
                                            .flex()
                                            .items_center()
                                            .gap(px(5.))
                                            .text_size(px(12.5))
                                            .font_weight(FontWeight::MEDIUM)
                                            .text_color(p.text_primary)
                                            .on_click(cx.listener(move |this, _, window, cx| {
                                                this.shuffle_play_tracks(
                                                    shuffle_all.clone(),
                                                    window,
                                                    cx,
                                                );
                                            }))
                                            .child(
                                                Icon::new(IconName::Shuffle)
                                                    .size(px(13.))
                                                    .text_color(p.text_secondary),
                                            )
                                            .child("随机播放"),
                                    )
                                    .child(
                                        div()
                                            .id("hero-search-toggle")
                                            .cursor_pointer()
                                            .px(px(12.))
                                            .py(px(7.))
                                            .rounded(px(99.))
                                            .bg(if search_active {
                                                p.accent_soft
                                            } else {
                                                p.surface
                                            })
                                            .border_1()
                                            .border_color(if search_active {
                                                p.accent_border
                                            } else {
                                                p.hairline_strong
                                            })
                                            .hover(move |s| s.border_color(p.accent_border))
                                            .flex()
                                            .items_center()
                                            .gap(px(5.))
                                            .text_size(px(12.5))
                                            .font_weight(FontWeight::MEDIUM)
                                            .text_color(if search_active {
                                                p.accent
                                            } else {
                                                p.text_primary
                                            })
                                            .on_click(cx.listener(move |this, _, window, cx| {
                                                this.collection_search_active =
                                                    !this.collection_search_active;
                                                let input = if is_local {
                                                    &this.filter_input
                                                } else {
                                                    &this.collection_search_input
                                                };
                                                if this.collection_search_active {
                                                    let focus = input.read(cx).focus_handle(cx);
                                                    window.focus(&focus, cx);
                                                } else {
                                                    input.update(cx, |state, cx| {
                                                        state.set_value("", window, cx)
                                                    });
                                                }
                                                cx.notify();
                                            }))
                                            .child(
                                                Icon::new(IconName::Search)
                                                    .size(px(13.))
                                                    .text_color(if search_active {
                                                        p.accent
                                                    } else {
                                                        p.text_secondary
                                                    }),
                                            )
                                            .child("搜索"),
                                    )
                                    .child(
                                        div()
                                            .id("hero-locate-current")
                                            .cursor_pointer()
                                            .px(px(12.))
                                            .py(px(7.))
                                            .rounded(px(99.))
                                            .bg(p.surface)
                                            .border_1()
                                            .border_color(p.hairline)
                                            .hover(move |s| s.bg(p.surface_elevated))
                                            .flex()
                                            .items_center()
                                            .gap(px(5.))
                                            .text_size(px(12.5))
                                            .text_color(p.text_secondary)
                                            .on_click(cx.listener(move |this, _, _, cx| {
                                                this.jump_to_playing_in_list(&locate_all, cx);
                                            }))
                                            .child(
                                                Icon::new(IconName::Crosshair)
                                                    .size(px(13.))
                                                    .text_color(p.text_secondary),
                                            )
                                            .child("定位当前"),
                                    )
                                    .when_some(playlist_id.clone(), |el, id| {
                                        let name = playlist_name.clone().unwrap_or_default();
                                        el.child(
                                            div()
                                                .id("hero-rename-playlist")
                                                .cursor_pointer()
                                                .px(px(12.))
                                                .py(px(7.))
                                                .rounded(px(99.))
                                                .bg(p.surface)
                                                .border_1()
                                                .border_color(p.hairline)
                                                .hover(move |s| s.bg(p.surface_elevated))
                                                .flex()
                                                .items_center()
                                                .gap(px(5.))
                                                .text_size(px(12.5))
                                                .text_color(p.text_secondary)
                                                .on_click(cx.listener(
                                                    move |this, _, window, cx| {
                                                        this.open_rename_playlist(
                                                            id.clone(),
                                                            name.clone(),
                                                            window,
                                                            cx,
                                                        );
                                                    },
                                                ))
                                                .child(
                                                    Icon::new(IconName::Pencil)
                                                        .size(px(13.))
                                                        .text_color(p.text_secondary),
                                                )
                                                .child("重命名"),
                                        )
                                    })
                                    .when_some(playlist_id, |el, id| {
                                        let name = playlist_name.unwrap_or_default();
                                        el.child(
                                            div()
                                                .id("hero-delete-playlist")
                                                .cursor_pointer()
                                                .px(px(12.))
                                                .py(px(7.))
                                                .rounded(px(99.))
                                                .bg(rgba(0xE11D481A))
                                                .border_1()
                                                .border_color(rgba(0xE11D4844))
                                                .hover(move |s| s.border_color(p.danger))
                                                .text_size(px(12.5))
                                                .font_weight(FontWeight::MEDIUM)
                                                .text_color(p.danger)
                                                .on_click(cx.listener(
                                                    move |this, _, _, cx| {
                                                        this.request_confirm(
                                                            "删除歌单",
                                                            format!(
                                                                "确定删除歌单「{name}」吗？歌单内的 {count_del} 首曲目记录将被移除，此操作无法撤销。"
                                                            ),
                                                            "确认删除",
                                                            ConfirmAction::DeletePlaylist {
                                                                id: id.clone(),
                                                                name: name.clone(),
                                                            },
                                                            cx,
                                                        );
                                                    },
                                                ))
                                                .child("删除歌单"),
                                        )
                                    })
                                    .when(is_local, |el| {
                                        el.child(
                                            div()
                                                .id("hero-local-add-folder")
                                                .cursor_pointer()
                                                .px(px(12.))
                                                .py(px(7.))
                                                .rounded(px(99.))
                                                .bg(p.surface)
                                                .border_1()
                                                .border_color(p.hairline_strong)
                                                .hover(move |s| s.bg(p.surface_elevated))
                                                .flex()
                                                .items_center()
                                                .gap(px(5.))
                                                .text_size(px(12.5))
                                                .font_weight(FontWeight::MEDIUM)
                                                .text_color(p.text_primary)
                                                .on_click(cx.listener(|this, _, _, cx| {
                                                    this.pick_and_add_local_folder(cx);
                                                }))
                                                .child(
                                                    Icon::new(IconName::FolderPlus)
                                                        .size(px(13.))
                                                        .text_color(p.accent),
                                                )
                                                .child("添加文件夹"),
                                        )
                                        .child(
                                            div()
                                                .id("hero-local-rescan")
                                                .cursor_pointer()
                                                .px(px(12.))
                                                .py(px(7.))
                                                .rounded(px(99.))
                                                .bg(p.surface)
                                                .border_1()
                                                .border_color(p.hairline)
                                                .hover(move |s| s.bg(p.surface_elevated))
                                                .flex()
                                                .items_center()
                                                .gap(px(5.))
                                                .text_size(px(12.5))
                                                .text_color(p.text_secondary)
                                                .on_click(cx.listener(|this, _, _, cx| {
                                                    this.rescan_local_folders(cx);
                                                }))
                                                .child(
                                                    Icon::new(IconName::RefreshCw)
                                                        .size(px(13.))
                                                        .text_color(p.text_secondary),
                                                )
                                                .child(if self.scanning_local {
                                                    "扫描中…"
                                                } else {
                                                    "重新扫描"
                                                }),
                                        )
                                    }),
                            ),
                    ),
            )
            .when(search_active, |el| {
                el.child(
                    h_flex()
                        .w_full()
                        .items_center()
                        .gap(px(8.))
                        .child(
                            h_flex()
                                .flex_1()
                                .min_w_0()
                                .h(px(36.))
                                .px(px(4.))
                                .rounded(px(10.))
                                .bg(p.surface)
                                .border_1()
                                .border_color(p.accent_border)
                                .items_center()
                                .child(div().flex_1().min_w_0().child(search_input_el))
                                .child(
                                    div()
                                        .id("hero-search-clear")
                                        .cursor_pointer()
                                        .size(px(26.))
                                        .rounded(px(8.))
                                        .hover(move |s| s.bg(p.surface_hover))
                                        .flex()
                                        .items_center()
                                        .justify_center()
                                        .on_click(cx.listener(move |this, _, window, cx| {
                                            let input = if is_local {
                                                &this.filter_input
                                            } else {
                                                &this.collection_search_input
                                            };
                                            input.update(cx, |state, cx| {
                                                state.set_value("", window, cx)
                                            });
                                            cx.notify();
                                        }))
                                        .child(
                                            Icon::new(IconName::X)
                                                .size(px(13.))
                                                .text_color(p.text_secondary),
                                        ),
                                ),
                        ),
                )
            })
            .when_some(matched, |el, (found, total)| {
                el.child(
                    h_flex()
                        .w_full()
                        .items_center()
                        .justify_between()
                        .gap(px(10.))
                        .px(px(12.))
                        .py(px(6.))
                        .rounded(px(10.))
                        .bg(p.accent_soft)
                        .border_1()
                        .border_color(p.accent_border)
                        .child(
                            div()
                                .text_size(px(11.5))
                                .text_color(p.text_secondary)
                                .child(format!(
                                    "找到 {found} / {total} 首匹配曲目 · 点击播放将保留完整列表队列"
                                )),
                        )
                        .child(
                            div()
                                .id("hero-search-reset")
                                .cursor_pointer()
                                .px(px(9.))
                                .py(px(3.))
                                .rounded(px(99.))
                                .bg(p.surface)
                                .border_1()
                                .border_color(p.hairline)
                                .hover(move |s| s.bg(p.surface_elevated))
                                .text_size(px(11.))
                                .text_color(p.text_primary)
                                .on_click(cx.listener(move |this, _, window, cx| {
                                    let input = if is_local {
                                        &this.filter_input
                                    } else {
                                        &this.collection_search_input
                                    };
                                    input.update(cx, |state, cx| state.set_value("", window, cx));
                                    cx.notify();
                                }))
                                .child("清空搜索"),
                        ),
                )
            })
    }

    fn render_content(
        &self,
        p: LxPalette,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let title = self.destination.title(&self.library);
        let subtitle = self.destination.subtitle();
        let uses_collection_hero = matches!(
            self.destination,
            Destination::Library
                | Destination::Playlist(_)
                | Destination::Favorites
                | Destination::LocalMusic
                | Destination::Recent
        );

        let mut container = v_flex()
            .relative()
            .flex_1()
            .min_w_0()
            .h_full()
            .min_h_0()
            .rounded(px(16.))
            .bg(p.background)
            .border_1()
            .border_color(p.hairline)
            .overflow_hidden()
            .px(px(24.))
            .pt(px(20.))
            .pb(px(14.))
            .gap(px(14.))
            .child(
                div()
                    .absolute()
                    .top(px(0.))
                    .left(px(0.))
                    .right(px(0.))
                    .h(px(220.))
                    .bg(linear_gradient(
                        180.,
                        linear_color_stop(p.ambient_wash, 0.),
                        linear_color_stop(p.ambient_wash.opacity(0.), 1.),
                    )),
            );

        if !uses_collection_hero {
            container = container.child(
                v_flex()
                    .gap(px(3.))
                    .child(
                        div()
                            .text_size(px(24.))
                            .font_weight(FontWeight::BOLD)
                            .text_color(p.text_primary)
                            .child(title.clone()),
                    )
                    .child(
                        div()
                            .text_size(px(12.5))
                            .text_color(p.text_secondary)
                            .child(subtitle),
                    ),
            );
        }

        match &self.destination {
            Destination::Library => {
                let full: Vec<Track> = if self.library.recent.is_empty() {
                    self.library.local_tracks.iter().take(100).cloned().collect()
                } else {
                    self.library.recent.iter().take(100).cloned().collect()
                };
                let view = self.build_track_view(&full, "");
                let hero = self.library_hero_selection().map(|(track, queue)| {
                    let cover = self.resolved_cover_for(&track);
                    (track, queue, cover)
                });
                let hero_playing = self.snapshot.is_playing
                    && hero.as_ref().is_some_and(|(track, _, _)| {
                        self.snapshot
                            .current_track
                            .as_ref()
                            .is_some_and(|current| current.id == track.id)
                    });

                container = container.child(
                    h_flex()
                        .w_full()
                        .flex_wrap()
                        .gap(px(14.))
                        .child(Self::render_library_hero(p, hero, hero_playing, cx))
                        .child(self.render_library_quick_grid(p, cx)),
                );

                if !self.library.playlists.is_empty() {
                    let mut gallery = h_flex().w_full().gap(px(12.));
                    for pl in self.library.playlists.iter().take(6) {
                        let pl_id_nav = pl.id.clone();
                        let pl_id_play = pl.id.clone();
                        let pl_tracks_play = pl.tracks.clone();
                        let pl_name = pl.name.clone();
                        let pl_cover = pl
                            .tracks
                            .first()
                            .and_then(|track| self.resolved_cover_for(track));
                        let pl_group =
                            SharedString::from(format!("lib-pl-group-{}", pl.id));
                        let cover_el: AnyElement = if let Some(path) = pl_cover {
                            render_cover_art(Some(path.as_str()), 108., 12.)
                        } else {
                            div()
                                .size(px(108.))
                                .rounded(px(12.))
                                .bg(linear_gradient(
                                    135.,
                                    linear_color_stop(rgba(0x8B5CF640), 0.),
                                    linear_color_stop(rgba(0x06B6D440), 1.),
                                ))
                                .flex()
                                .items_center()
                                .justify_center()
                                .child(
                                    Icon::new(IconName::ListMusic)
                                        .size(px(34.))
                                        .text_color(p.accent),
                                )
                                .into_any_element()
                        };
                        gallery = gallery.child(
                            v_flex()
                                .id(SharedString::from(format!("lib-pl-{}", pl.id)))
                                .group(pl_group.clone())
                                .w(px(108.))
                                .flex_shrink_0()
                                .gap(px(6.))
                                .cursor_pointer()
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.destination = Destination::Playlist(pl_id_nav.clone());
                                    cx.notify();
                                }))
                                .child(
                                    div()
                                        .relative()
                                        .size(px(108.))
                                        .rounded(px(12.))
                                        .shadow_md()
                                        .child(cover_el)
                                        .child(
                                            div()
                                                .id(SharedString::from(format!(
                                                    "lib-pl-play-{}",
                                                    pl.id
                                                )))
                                                .absolute()
                                                .right(px(6.))
                                                .bottom(px(6.))
                                                .size(px(30.))
                                                .rounded(px(99.))
                                                .bg(p.accent)
                                                .shadow_md()
                                                .opacity(0.)
                                                .group_hover(pl_group, |s| s.opacity(1.))
                                                .active(|s| s.opacity(0.8))
                                                .flex()
                                                .items_center()
                                                .justify_center()
                                                .on_click(cx.listener(
                                                    move |this, _, window, cx| {
                                                        cx.stop_propagation();
                                                        if pl_tracks_play.is_empty() {
                                                            this.destination = Destination::Playlist(
                                                                pl_id_play.clone(),
                                                            );
                                                            cx.notify();
                                                        } else {
                                                            this.play_tracks(
                                                                pl_tracks_play.clone(),
                                                                0,
                                                                window,
                                                                cx,
                                                            );
                                                        }
                                                    },
                                                ))
                                                .child(
                                                    Icon::new(IconName::Play)
                                                        .size(px(13.))
                                                        .text_color(p.accent_fg),
                                                ),
                                        ),
                                )
                                .child(
                                    div()
                                        .w_full()
                                        .text_size(px(12.))
                                        .font_weight(FontWeight::MEDIUM)
                                        .text_color(p.text_primary)
                                        .overflow_hidden()
                                        .whitespace_nowrap()
                                        .truncate()
                                        .child(pl_name),
                                ),
                        );
                    }
                    container = container.child(
                        v_flex()
                            .w_full()
                            .gap(px(8.))
                            .child(
                                div()
                                    .text_size(px(15.))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(p.text_primary)
                                    .child("我的歌单"),
                            )
                            .child(gallery),
                    );
                }

                container = container
                    .child(
                        h_flex().items_center().justify_between().child(
                            div()
                                .text_size(px(15.))
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(p.text_primary)
                                .child(if self.library.recent.is_empty() {
                                    "本地曲库精选"
                                } else {
                                    "最近播放"
                                }),
                        ),
                    )
                    .child(self.render_track_table(
                        p,
                        "lib",
                        view,
                        None,
                        "还没有导入本地曲库",
                        "点击上方「导入本地文件夹」或前往「搜索 / 发现」开始聆听",
                        window,
                        cx,
                    ));
            }
            Destination::LocalMusic => {
                let full = self.library.local_tracks.clone();
                let query = self.active_collection_query(cx, true);
                let view = self.build_track_view(&full, &query);
                let matched = if query.is_empty() {
                    None
                } else {
                    Some((view.display.len(), full.len()))
                };

                let mut folder_chips = h_flex().flex_wrap().items_center().gap(px(8.));
                for folder in &self.library.local_folders {
                    let f_remove = folder.clone();
                    let chip_id = SharedString::from(format!("rm-folder-{folder}"));
                    folder_chips = folder_chips.child(
                        h_flex()
                            .px(px(10.))
                            .py(px(4.))
                            .rounded(px(99.))
                            .bg(p.surface)
                            .border_1()
                            .border_color(p.hairline)
                            .items_center()
                            .gap(px(6.))
                            .child(
                                Icon::new(IconName::FolderOpen)
                                    .size(px(12.))
                                    .text_color(p.text_secondary),
                            )
                            .child(
                                div()
                                    .text_size(px(11.5))
                                    .text_color(p.text_secondary)
                                    .child(folder.clone()),
                            )
                            .child(
                                div()
                                    .id(chip_id)
                                    .cursor_pointer()
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        this.request_confirm(
                                            "移除本地文件夹",
                                            format!(
                                                "确定从音乐库移除文件夹「{f_remove}」吗？磁盘上的音频文件不会被删除。"
                                            ),
                                            "确认移除",
                                            ConfirmAction::RemoveLocalFolder {
                                                folder: f_remove.clone(),
                                            },
                                            cx,
                                        );
                                    }))
                                    .child(
                                        Icon::new(IconName::X)
                                            .size(px(11.))
                                            .text_color(p.text_tertiary),
                                    ),
                            ),
                    );
                }

                container = container
                    .child(self.render_collection_hero(
                        p,
                        CollectionHeroKind::LocalMusic,
                        title,
                        &full,
                        &view.display,
                        matched,
                        cx,
                    ))
                    .when(!self.library.local_folders.is_empty(), |el| {
                        el.child(folder_chips)
                    })
                    .child(self.render_track_table(
                        p,
                        "local",
                        view,
                        None,
                        "本地音乐列表为空",
                        "点击「添加文件夹」导入 FLAC / WAV / MP3 / M4A / OGG / OPUS 音频",
                        window,
                        cx,
                    ));
            }
            Destination::Favorites => {
                let full = self.library.favorites.clone();
                let query = self.active_collection_query(cx, false);
                let view = self.build_track_view(&full, &query);
                let matched = if query.is_empty() {
                    None
                } else {
                    Some((view.display.len(), full.len()))
                };
                container = container
                    .child(self.render_collection_hero(
                        p,
                        CollectionHeroKind::Favorites,
                        title,
                        &full,
                        &view.display,
                        matched,
                        cx,
                    ))
                    .child(self.render_track_table(
                        p,
                        "fav",
                        view,
                        None,
                        "还没有喜欢的歌曲",
                        "点击任意曲目右侧的红心即可收藏到这里",
                        window,
                        cx,
                    ));
            }
            Destination::Recent => {
                let full = self.library.recent.clone();
                let query = self.active_collection_query(cx, false);
                let view = self.build_track_view(&full, &query);
                let matched = if query.is_empty() {
                    None
                } else {
                    Some((view.display.len(), full.len()))
                };
                container = container
                    .child(self.render_collection_hero(
                        p,
                        CollectionHeroKind::Recent,
                        title,
                        &full,
                        &view.display,
                        matched,
                        cx,
                    ))
                    .child(self.render_track_table(
                        p,
                        "recent",
                        view,
                        None,
                        "还没有最近播放记录",
                        "播放任意歌曲后会自动记录在这里",
                        window,
                        cx,
                    ));
            }
            Destination::Playlist(pl_id) => {
                let pl_id_owned = pl_id.clone();
                let (pl_name, full) = self
                    .library
                    .playlists
                    .iter()
                    .find(|pl| pl.id == pl_id_owned)
                    .map(|pl| (pl.name.clone(), pl.tracks.clone()))
                    .unwrap_or_else(|| ("歌单".to_string(), Vec::new()));
                let query = self.active_collection_query(cx, false);
                let view = self.build_track_view(&full, &query);
                let matched = if query.is_empty() {
                    None
                } else {
                    Some((view.display.len(), full.len()))
                };
                container = container
                    .child(self.render_collection_hero(
                        p,
                        CollectionHeroKind::Playlist {
                            id: pl_id_owned.clone(),
                            name: pl_name.clone(),
                        },
                        pl_name,
                        &full,
                        &view.display,
                        matched,
                        cx,
                    ))
                    .child(self.render_track_table(
                        p,
                        "pl",
                        view,
                        Some(pl_id_owned),
                        "该歌单暂无歌曲",
                        "在任意列表点击歌曲右侧的「加到歌单」图标或右键菜单即可加入",
                        window,
                        cx,
                    ));
            }
            Destination::Sources => {
                container = container.child(self.render_sources_page(p, cx));
            }
            Destination::Search => {
                container = container.child(self.render_search_page(p, window, cx));
            }
            Destination::Discover => {
                container = container.child(self.render_discover_page(p, window, cx));
            }
            Destination::Downloads => {
                container = container.child(self.render_downloads_page(p, window, cx));
            }
            Destination::KaraokePlaylist => {
                container = container.child(self.render_karaoke_playlist_page(p, cx));
            }
            Destination::Settings => {
                container = container.child(self.render_settings_page(p, cx));
            }
        }

        container
    }

    fn render_queue_drawer(&self, p: LxPalette, cx: &mut Context<Self>) -> impl IntoElement {
        let queue_arc = Arc::new(self.playback.queue().to_vec());
        let queue_len = queue_arc.len();
        let scroll_handle = self.queue_list_scroll.clone();

        v_flex()
            .w(px(320.))
            .h_full()
            .flex_shrink_0()
            .rounded(px(16.))
            .bg(p.sidebar)
            .border_1()
            .border_color(p.hairline)
            .shadow_md()
            .overflow_hidden()
            .p(px(14.))
            .gap(px(10.))
            .child(
                h_flex()
                    .items_center()
                    .justify_between()
                    .child(
                        div()
                            .text_size(px(14.))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(p.text_primary)
                            .child(format!("播放队列 ({queue_len})")),
                    )
                    .child(
                        h_flex()
                            .items_center()
                            .gap(px(6.))
                            .when(queue_len > 0, |el| {
                                el.child(
                                    div()
                                        .id("queue-locate-current")
                                        .cursor_pointer()
                                        .size(px(26.))
                                        .rounded(px(99.))
                                        .hover(move |s| s.bg(p.surface_hover))
                                        .active(move |s| s.bg(p.surface_elevated))
                                        .tooltip(|window, cx| {
                                            Tooltip::new("定位到当前播放").build(window, cx)
                                        })
                                        .flex()
                                        .items_center()
                                        .justify_center()
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            if let Some(idx) = this.snapshot.current_index {
                                                this.queue_list_scroll.scroll_to_item(
                                                    idx,
                                                    gpui::ScrollStrategy::Center,
                                                );
                                            }
                                            cx.notify();
                                        }))
                                        .child(
                                            Icon::new(IconName::LocateFixed)
                                                .size(px(13.5))
                                                .text_color(p.text_secondary),
                                        ),
                                )
                            })
                            .when(queue_len > 0, |el| {
                                el.child(
                                    div()
                                        .id("clear-queue-drawer")
                                        .cursor_pointer()
                                        .px(px(8.))
                                        .py(px(3.))
                                        .rounded(px(99.))
                                        .hover(move |s| s.bg(p.surface_hover))
                                        .text_size(px(11.5))
                                        .text_color(p.text_secondary)
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            this.request_confirm(
                                                "清空播放队列",
                                                "确定清空当前播放队列吗？当前播放将被停止。",
                                                "确认清空",
                                                ConfirmAction::ClearPlaybackQueue,
                                                cx,
                                            );
                                        }))
                                        .child("清空"),
                                )
                            })
                            .child(
                                div()
                                    .id("close-queue-drawer")
                                    .cursor_pointer()
                                    .size(px(26.))
                                    .rounded(px(99.))
                                    .hover(move |s| s.bg(p.surface_hover))
                                    .flex()
                                    .items_center()
                                    .justify_center()
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.queue_drawer_open = false;
                                        cx.notify();
                                    }))
                                    .child(
                                        Icon::new(IconName::X)
                                            .size(px(14.))
                                            .text_color(p.text_secondary),
                                    ),
                            ),
                    ),
            )
            .child(if queue_len == 0 {
                div()
                    .flex_1()
                    .py(px(24.))
                    .text_size(px(12.5))
                    .text_color(p.text_tertiary)
                    .child("当前队列为空")
                    .into_any_element()
            } else {
                uniform_list(
                    "queue-drawer-uniform",
                    queue_len,
                    cx.processor(move |this, range: std::ops::Range<usize>, _window, cx| {
                        let end = range.end.min(queue_arc.len());
                        let start = range.start.min(end);
                        this.ensure_visible_covers(&queue_arc[start..end], cx);
                        let cur_idx = this.snapshot.current_index;
                        let mut out = Vec::with_capacity(end - start);
                        for idx in start..end {
                            let track = &queue_arc[idx];
                            let active = cur_idx == Some(idx);
                            let q_arc = Arc::clone(&queue_arc);
                            let cover = this.resolved_cover_for(track);
                            out.push(
                                h_flex()
                                    .id(SharedString::from(format!("queue-item-{idx}")))
                                    .w_full()
                                    .h(px(52.))
                                    .px(px(10.))
                                    .py(px(6.))
                                    .rounded(px(10.))
                                    .cursor_pointer()
                                    .items_center()
                                    .gap(px(10.))
                                    .when(active, |el| {
                                        el.bg(p.accent_soft)
                                            .border_1()
                                            .border_color(p.accent_border)
                                    })
                                    .when(!active, |el| el.hover(move |s| s.bg(p.surface_hover)))
                                    .on_click(cx.listener(move |this, _, window, cx| {
                                        this.play_tracks((*q_arc).clone(), idx, window, cx);
                                    }))
                                    .child(render_cover_art(cover.as_deref(), 34., 7.))
                                    .child(
                                        v_flex()
                                            .flex_1()
                                            .min_w_0()
                                            .overflow_hidden()
                                            .gap(px(1.))
                                            .child(
                                                div()
                                                    .w_full()
                                                    .overflow_hidden()
                                                    .whitespace_nowrap()
                                                    .truncate()
                                                    .text_size(px(12.5))
                                                    .font_weight(FontWeight::SEMIBOLD)
                                                    .text_color(if active {
                                                        p.accent
                                                    } else {
                                                        p.text_primary
                                                    })
                                                    .child(track.title.clone()),
                                            )
                                            .child(
                                                div()
                                                    .w_full()
                                                    .overflow_hidden()
                                                    .whitespace_nowrap()
                                                    .truncate()
                                                    .text_size(px(11.))
                                                    .text_color(p.text_secondary)
                                                    .child(track.artist.clone()),
                                            ),
                                    )
                                    .child(
                                        div()
                                            .flex_shrink_0()
                                            .text_size(px(11.))
                                            .text_color(p.text_tertiary)
                                            .child(track.formatted_duration()),
                                    ),
                            );
                        }
                        out
                    }),
                )
                .track_scroll(&scroll_handle)
                .flex_1()
                .size_full()
                .into_any_element()
            })
    }

    fn render_player_bar(
        &self,
        p: LxPalette,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let vp_w = f32::from(window.viewport_size().width);
        let compact = vp_w < 980.0;
        let track = self.snapshot.current_track.as_ref();
        let is_fav = track.is_some_and(|t| self.library.is_favorite(&t.id));
        let title_str = track
            .map(|t| t.title.clone())
            .unwrap_or_else(|| "Sona · 就绪".to_string());
        let cover = track.and_then(|t| self.resolved_cover_for(t));
        let track_for_pl = track.cloned();
        let quality_pill = track.map(|t| {
            t.format_badge
                .clone()
                .filter(|b| !b.trim().is_empty())
                .unwrap_or_else(|| {
                    if t.source == MusicSource::Local {
                        "本地".to_string()
                    } else {
                        self.library.preferred_quality.downloaded_label().to_string()
                    }
                })
        });
        let artist_el: AnyElement = if let Some(t) = track {
            let artist_click = t.artist.clone();
            div()
                .id("player-artist-btn")
                .cursor_pointer()
                .min_w_0()
                .overflow_hidden()
                .whitespace_nowrap()
                .truncate()
                .text_size(px(11.5))
                .text_color(p.text_secondary)
                .hover(move |s| s.text_color(p.accent))
                .on_click(cx.listener(move |this, _, window, cx| {
                    this.click_artist_label(&artist_click, window, cx);
                }))
                .child(if t.artist.trim().is_empty() {
                    "未知歌手".to_string()
                } else {
                    t.artist.clone()
                })
                .into_any_element()
        } else {
            div()
                .w_full()
                .min_w_0()
                .overflow_hidden()
                .whitespace_nowrap()
                .truncate()
                .text_size(px(11.5))
                .text_color(p.text_secondary)
                .child("点击任意歌曲开始无隙播放")
                .into_any_element()
        };
        let desktop_lyrics_on = self.library.desktop_lyrics_enabled;
        let desktop_lyrics_locked = self.library.desktop_lyrics_locked;
        let sleep_badge = self.sleep_timer_badge_text();
        let sleep_active = sleep_badge.is_some();
        let sleep_timer_open = self.sleep_timer_open;
        let quality_sheet_open = self.quality_sheet_open;
        let progress = if self.snapshot.duration_ms > 0 {
            (self.snapshot.position_ms as f32 / self.snapshot.duration_ms as f32).clamp(0., 1.)
        } else {
            0.
        };

        div()
            .w_full()
            .flex_shrink_0()
            .px(px(10.))
            .pb(px(10.))
            .pt(px(8.))
            .child(
                v_flex()
                    .relative()
                    .w_full()
                    .h(px(82.))
                    .rounded(px(18.))
                    .bg(p.player_bar)
                    .border_1()
                    .border_color(p.ambient_glow)
                    .shadow_xl()
                    .overflow_hidden()
                    .child(
                        div()
                            .absolute()
                            .top(px(0.))
                            .left(px(0.))
                            .right(px(0.))
                            .h(px(2.5))
                            .bg(p.hairline)
                            .child(
                                div()
                                    .h_full()
                                    .w(relative(progress))
                                    .bg(p.accent),
                            ),
                    )
                    .child(
                        div()
                            .absolute()
                            .top(px(0.))
                            .bottom(px(0.))
                            .left(px(0.))
                            .w(px(340.))
                            .bg(linear_gradient(
                                90.,
                                linear_color_stop(p.ambient_wash, 0.),
                                linear_color_stop(p.ambient_wash.opacity(0.), 1.),
                            )),
                    )
                    .child(
                        h_flex()
                            .relative()
                            .w_full()
                            .h_full()
                            .px(px(18.))
                            .items_center()
                            .justify_between()
                            .gap(px(14.))
            .child(
                // Left: clickable artwork + title/quality pill + artist + favorite + add-to-playlist
                h_flex()
                    .flex_1()
                    .min_w_0()
                    .max_w(px(if compact { 220. } else { 300. }))
                    .items_center()
                    .gap(px(10.))
                    .child(
                        div()
                            .id("player-bar-cover")
                            .relative()
                            .group("bar-cover")
                            .flex_shrink_0()
                            .cursor_pointer()
                            .rounded(px(12.))
                            .shadow_md()
                            .overflow_hidden()
                            .border_1()
                            .border_color(p.hairline)
                            .hover(move |s| s.border_color(p.accent))
                            .active(move |s| s.opacity(0.85))
                            .tooltip(|window, cx| {
                                Tooltip::new("打开全屏沉浸播放").build(window, cx)
                            })
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.context_menu = None;
                                this.playlist_context_menu = None;
                                this.full_player_open = true;
                                this.full_last_mouse_move = Instant::now();
                                this.full_idle_dimmed = false;
                                this.last_auto_lyric_idx = None;
                                cx.notify();
                            }))
                            .child(render_cover_art(cover.as_deref(), 52., 12.))
                            .child(
                                div()
                                    .absolute()
                                    .top(px(0.))
                                    .left(px(0.))
                                    .right(px(0.))
                                    .bottom(px(0.))
                                    .bg(rgba(0x00000080))
                                    .opacity(0.)
                                    .group_hover("bar-cover", |s| s.opacity(1.))
                                    .flex()
                                    .items_center()
                                    .justify_center()
                                    .child(
                                        Icon::new(IconName::ChevronUp)
                                            .size(px(18.))
                                            .text_color(rgb(0xFFFFFF)),
                                    ),
                            ),
                    )
                    .child(
                        v_flex()
                            .flex_1()
                            .min_w_0()
                            .overflow_hidden()
                            .gap(px(2.))
                            .child(
                                h_flex()
                                    .w_full()
                                    .min_w_0()
                                    .items_center()
                                    .gap(px(6.))
                                    .child(
                                        div()
                                            .flex_1()
                                            .min_w_0()
                                            .overflow_hidden()
                                            .whitespace_nowrap()
                                            .truncate()
                                            .text_size(px(13.))
                                            .font_weight(FontWeight::SEMIBOLD)
                                            .text_color(p.text_primary)
                                            .child(title_str),
                                    )
                                    .when_some(quality_pill, |el, qtext| {
                                        el.child(
                                            div()
                                                .id("player-quality-pill")
                                                .flex_shrink_0()
                                                .cursor_pointer()
                                                .px(px(6.))
                                                .py(px(1.))
                                                .rounded(px(99.))
                                                .bg(if quality_sheet_open {
                                                    p.accent_soft
                                                } else {
                                                    p.surface_elevated
                                                })
                                                .border_1()
                                                .border_color(if quality_sheet_open {
                                                    p.accent_border
                                                } else {
                                                    p.hairline
                                                })
                                                .hover(move |s| s.border_color(p.accent_border))
                                                .active(move |s| s.opacity(0.78))
                                                .tooltip(|window, cx| {
                                                    Tooltip::new("播放音质").build(window, cx)
                                                })
                                                .text_size(px(10.5))
                                                .font_weight(FontWeight::SEMIBOLD)
                                                .text_color(if quality_sheet_open {
                                                    p.accent
                                                } else {
                                                    p.text_secondary
                                                })
                                                .on_click(cx.listener(|this, _, _, cx| {
                                                    this.quality_sheet_open =
                                                        !this.quality_sheet_open;
                                                    this.sleep_timer_open = false;
                                                    this.theme_picker_open = false;
                                                    cx.notify();
                                                }))
                                                .child(qtext),
                                        )
                                    }),
                            )
                            .child(artist_el),
                    )
                    .child(
                        h_flex()
                            .flex_shrink_0()
                            .items_center()
                            .gap(px(2.))
                            .child(
                                div()
                                    .id("player-fav")
                                    .cursor_pointer()
                                    .size(px(30.))
                                    .rounded(px(99.))
                                    .hover(move |s| s.bg(p.surface_hover))
                                    .active(move |s| s.bg(p.surface_elevated))
                                    .tooltip(|window, cx| {
                                        Tooltip::new("收藏 / 取消收藏").build(window, cx)
                                    })
                                    .flex()
                                    .items_center()
                                    .justify_center()
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.toggle_current_favorite(cx);
                                    }))
                                    .child(
                                        Icon::new(IconName::Heart)
                                            .size(px(15.5))
                                            .text_color(if is_fav {
                                                p.danger
                                            } else {
                                                p.text_tertiary
                                            }),
                                    ),
                            )
                            .when_some(track_for_pl, |el, t| {
                                el.child(
                                    div()
                                        .id("player-add-pl")
                                        .cursor_pointer()
                                        .size(px(30.))
                                        .rounded(px(99.))
                                        .hover(move |s| s.bg(p.surface_hover))
                                        .active(move |s| s.bg(p.surface_elevated))
                                        .tooltip(|window, cx| {
                                            Tooltip::new("加入歌单").build(window, cx)
                                        })
                                        .flex()
                                        .items_center()
                                        .justify_center()
                                        .on_click(cx.listener(move |this, _, _, cx| {
                                            this.open_playlist_picker(vec![t.clone()], cx);
                                        }))
                                        .child(
                                            Icon::new(IconName::ListPlus)
                                                .size(px(15.5))
                                                .text_color(p.text_secondary),
                                        ),
                                )
                            }),
                    ),
            )
            .child(
                // Center: transport controls + draggable Slider scrub bar
                v_flex()
                    .flex_1()
                    .min_w_0()
                    .max_w(px(460.))
                    .items_center()
                    .gap(px(4.))
                    .child(
                        h_flex()
                            .items_center()
                            .gap(px(12.))
                            .child(
                                div()
                                    .id("player-mode")
                                    .cursor_pointer()
                                    .size(px(28.))
                                    .rounded(px(99.))
                                    .hover(move |s| s.bg(p.surface_hover))
                                    .active(move |s| s.bg(p.surface_elevated))
                                    .tooltip(|window, cx| Tooltip::new("播放模式").build(window, cx))
                                    .flex()
                                    .items_center()
                                    .justify_center()
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.cycle_play_mode(cx);
                                    }))
                                    .child(
                                        Icon::new(play_mode_icon(self.library.play_mode))
                                            .size(px(15.))
                                            .text_color(p.text_secondary),
                                    ),
                            )
                            .child(
                                div()
                                    .id("player-prev")
                                    .cursor_pointer()
                                    .size(px(30.))
                                    .rounded(px(99.))
                                    .hover(move |s| s.bg(p.surface_hover))
                                    .active(move |s| s.bg(p.surface_elevated))
                                    .tooltip(|window, cx| Tooltip::new("上一首").build(window, cx))
                                    .flex()
                                    .items_center()
                                    .justify_center()
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        this.play_prev(window, cx);
                                    }))
                                    .child(
                                        Icon::new(IconName::SkipBack)
                                            .size(px(16.5))
                                            .text_color(p.text_primary),
                                    ),
                            )
                            .child(
                                div()
                                    .id("player-play-pause")
                                    .cursor_pointer()
                                    .size(px(40.))
                                    .rounded(px(99.))
                                    .bg(p.accent)
                                    .hover(|s| s.opacity(0.90))
                                    .active(|s| s.opacity(0.76))
                                    .shadow(vec![
                                        BoxShadow::new(px(0.), px(5.), p.accent.opacity(0.42).into())
                                            .blur_radius(px(18.)),
                                    ])
                                    .tooltip(|window, cx| {
                                        Tooltip::new("播放 / 暂停 (Space)").build(window, cx)
                                    })
                                    .flex()
                                    .items_center()
                                    .justify_center()
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.toggle_play_pause(cx);
                                    }))
                                    .child(
                                        Icon::new(if self.snapshot.is_playing {
                                            IconName::Pause
                                        } else {
                                            IconName::Play
                                        })
                                        .size(px(18.))
                                        .text_color(p.accent_fg),
                                    ),
                            )
                            .child(
                                div()
                                    .id("player-next")
                                    .cursor_pointer()
                                    .size(px(30.))
                                    .rounded(px(99.))
                                    .hover(move |s| s.bg(p.surface_hover))
                                    .active(move |s| s.bg(p.surface_elevated))
                                    .tooltip(|window, cx| Tooltip::new("下一首").build(window, cx))
                                    .flex()
                                    .items_center()
                                    .justify_center()
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        this.play_next(window, cx);
                                    }))
                                    .child(
                                        Icon::new(IconName::SkipForward)
                                            .size(px(16.5))
                                            .text_color(p.text_primary),
                                    ),
                            )
                            .child(
                                div()
                                    .id("player-queue-toggle")
                                    .cursor_pointer()
                                    .size(px(30.))
                                    .rounded(px(99.))
                                    .when(self.queue_drawer_open, |el| el.bg(p.accent_soft))
                                    .hover(move |s| s.bg(p.surface_hover))
                                    .active(move |s| s.bg(p.surface_elevated))
                                    .tooltip(|window, cx| Tooltip::new("播放队列").build(window, cx))
                                    .flex()
                                    .items_center()
                                    .justify_center()
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.toggle_queue_drawer(cx);
                                    }))
                                    .child(
                                        Icon::new(IconName::ListMusic)
                                            .size(px(15.))
                                            .text_color(if self.queue_drawer_open {
                                                p.accent
                                            } else {
                                                p.text_secondary
                                            }),
                                    ),
                            ),
                    )
                    .child(
                        h_flex()
                            .w_full()
                            .items_center()
                            .gap(px(8.))
                            .child(
                                div()
                                    .w(px(42.))
                                    .flex_shrink_0()
                                    .text_right()
                                    .text_size(px(11.))
                                    .text_color(p.text_tertiary)
                                    .child(Track::format_duration(self.snapshot.position_ms)),
                            )
                            .child(div().flex_1().min_w_0().child(Slider::new(&self.seek_slider)))
                            .child(
                                div()
                                    .w(px(42.))
                                    .flex_shrink_0()
                                    .text_size(px(11.))
                                    .text_color(p.text_tertiary)
                                    .child(Track::format_duration(self.snapshot.duration_ms)),
                            ),
                    ),
            )
            .child(
                // Right: karaoke + lyrics toggle + sleep timer + mute + volume + fullscreen
                h_flex()
                    .flex_shrink_0()
                    .items_center()
                    .justify_end()
                    .gap(px(4.))
                    .child(
                        div()
                            .id("player-karaoke-btn")
                            .cursor_pointer()
                            .when(compact, |el| el.size(px(28.)))
                            .when(!compact, |el| el.px(px(9.)).py(px(3.5)))
                            .rounded(px(99.))
                            .bg(p.accent_soft)
                            .border_1()
                            .border_color(p.accent_border)
                            .hover(move |s| s.bg(p.accent_border))
                            .active(move |s| s.opacity(0.78))
                            .tooltip(|window, cx| Tooltip::new("卡拉OK歌单").build(window, cx))
                            .flex()
                            .items_center()
                            .justify_center()
                            .gap(px(4.))
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.destination = Destination::KaraokePlaylist;
                                cx.notify();
                            }))
                            .child(
                                Icon::new(IconName::MicVocal)
                                    .size(px(if compact { 14. } else { 12.5 }))
                                    .text_color(p.accent),
                            )
                            .when(!compact, |el| {
                                el.child(
                                    div()
                                        .text_size(px(11.))
                                        .font_weight(FontWeight::SEMIBOLD)
                                        .text_color(p.accent)
                                        .child("K歌"),
                                )
                            }),
                    )
                    .child(
                        h_flex()
                            .id("player-desktop-lyrics")
                            .cursor_pointer()
                            .h(px(28.))
                            .px(px(8.))
                            .rounded(px(8.))
                            .when(desktop_lyrics_on, |el| {
                                el.bg(p.accent_soft)
                                    .border_1()
                                    .border_color(p.accent_border)
                            })
                            .when(!desktop_lyrics_on, |el| {
                                el.hover(move |s| s.bg(p.surface_hover))
                            })
                            .active(move |s| s.opacity(0.78))
                            .tooltip(|window, cx| {
                                Tooltip::new("桌面歌词（右键锁定）").build(window, cx)
                            })
                            .items_center()
                            .justify_center()
                            .gap(px(3.))
                            .text_size(px(11.5))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(if desktop_lyrics_on {
                                p.accent
                            } else {
                                p.text_secondary
                            })
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.toggle_desktop_lyrics(cx);
                            }))
                            .on_mouse_down(
                                MouseButton::Right,
                                cx.listener(|this, _, _, cx| {
                                    if this.library.desktop_lyrics_enabled {
                                        let next = !this.library.desktop_lyrics_locked;
                                        this.set_desktop_lyrics_locked(next, cx);
                                    }
                                }),
                            )
                            .child("词")
                            .when(desktop_lyrics_on && desktop_lyrics_locked, |el| {
                                el.child(
                                    Icon::new(IconName::Lock)
                                        .size(px(10.))
                                        .text_color(p.accent),
                                )
                            }),
                    )
                    .child(
                        h_flex()
                            .id("player-sleep-timer")
                            .cursor_pointer()
                            .h(px(28.))
                            .px(px(8.))
                            .rounded(px(8.))
                            .when(sleep_active || sleep_timer_open, |el| {
                                el.bg(p.accent_soft)
                                    .border_1()
                                    .border_color(p.accent_border)
                            })
                            .when(!(sleep_active || sleep_timer_open), |el| {
                                el.hover(move |s| s.bg(p.surface_hover))
                            })
                            .active(move |s| s.opacity(0.78))
                            .tooltip(|window, cx| Tooltip::new("定时关闭").build(window, cx))
                            .items_center()
                            .justify_center()
                            .gap(px(4.))
                            .text_size(px(10.5))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(if sleep_active {
                                p.accent
                            } else {
                                p.text_secondary
                            })
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.sleep_timer_open = !this.sleep_timer_open;
                                this.quality_sheet_open = false;
                                this.theme_picker_open = false;
                                cx.notify();
                            }))
                            .child(
                                Icon::new(IconName::Timer)
                                    .size(px(13.5))
                                    .text_color(if sleep_active {
                                        p.accent
                                    } else {
                                        p.text_secondary
                                    }),
                            )
                            .when_some(sleep_badge, |el, badge| el.child(badge)),
                    )
                    .child(
                        div()
                            .id("player-mute")
                            .cursor_pointer()
                            .size(px(28.))
                            .rounded(px(8.))
                            .hover(move |s| s.bg(p.surface_hover))
                            .active(move |s| s.bg(p.surface_elevated))
                            .tooltip(|window, cx| Tooltip::new("静音 / 取消静音").build(window, cx))
                            .flex()
                            .items_center()
                            .justify_center()
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.toggle_mute(window, cx);
                            }))
                            .child(
                                Icon::new(if self.library.volume <= 0.001 {
                                    IconName::VolumeX
                                } else {
                                    IconName::Volume2
                                })
                                .size(px(15.))
                                .text_color(p.text_secondary),
                            ),
                    )
                    .child(
                        div()
                            .w(px(if compact { 64. } else { 86. }))
                            .child(Slider::new(&self.volume_slider)),
                    )
                    .child(
                        div()
                            .id("player-fullscreen")
                            .cursor_pointer()
                            .size(px(30.))
                            .rounded(px(8.))
                            .hover(move |s| s.bg(p.surface_hover))
                            .active(move |s| s.bg(p.surface_elevated))
                            .tooltip(|window, cx| Tooltip::new("全屏沉浸播放").build(window, cx))
                            .flex()
                            .items_center()
                            .justify_center()
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.context_menu = None;
                                this.playlist_context_menu = None;
                                this.full_player_open = true;
                                this.full_last_mouse_move = Instant::now();
                                this.full_idle_dimmed = false;
                                this.last_auto_lyric_idx = None;
                                cx.notify();
                            }))
                            .child(
                                Icon::new(IconName::Maximize2)
                                    .size(px(14.))
                                    .text_color(p.text_secondary),
                            ),
                    ),
                ),
            )
        )
    }

    fn render_context_menu(
        &self,
        p: LxPalette,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let menu = self.context_menu.as_ref()?.clone();
        let vp = window.viewport_size();
        let vp_w = f32::from(vp.width).max(320.0);
        let vp_h = f32::from(vp.height).max(360.0);
        let left = menu.x.min(vp_w - 224.0).max(8.0);
        let top = menu.y.min(vp_h - 330.0).max(40.0);

        let is_fav = self.library.is_favorite(&menu.track.id);
        let in_kpl = self.is_in_karaoke_playlist(&menu.track);
        let is_online = menu.track.source != MusicSource::Local;
        let preferred_dl = self.download_quality;

        let t_play = menu.list.clone();
        let idx_play = menu.index;
        let t_pl = menu.track.clone();
        let t_fav = menu.track.clone();
        let t_dl = menu.track.clone();
        let t_multi_id = menu.track.id.clone();
        let t_k = menu.track.clone();
        let t_kpl = menu.track.clone();
        let t_rm_id = menu.track.id.clone();
        let t_rm_title = menu.track.title.clone();
        let t_dl_del_id = menu.track.id.clone();
        let t_dl_del_title = menu.track.title.clone();

        let item_row = |id: &'static str, icon: IconName, label: String, danger: bool| {
            h_flex()
                .id(id)
                .w_full()
                .px(px(10.))
                .py(px(7.))
                .rounded(px(8.))
                .cursor_pointer()
                .items_center()
                .gap(px(9.))
                .hover(move |s| {
                    s.bg(if danger {
                        rgba(0xE11D481E).into()
                    } else {
                        p.surface_hover
                    })
                })
                .child(Icon::new(icon).size(px(14.)).text_color(if danger {
                    p.danger
                } else {
                    p.text_secondary
                }))
                .child(
                    div()
                        .text_size(px(12.5))
                        .text_color(if danger { p.danger } else { p.text_primary })
                        .child(label),
                )
        };

        Some(
            div()
                .id("ctx-menu-backdrop")
                .absolute()
                .inset_0()
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(|this, _, _, cx| {
                        this.context_menu = None;
                        cx.notify();
                    }),
                )
                .on_mouse_down(
                    MouseButton::Right,
                    cx.listener(|this, _, _, cx| {
                        this.context_menu = None;
                        cx.notify();
                    }),
                )
                .child(
                    v_flex()
                        .id("ctx-menu-panel")
                        .absolute()
                        .left(px(left))
                        .top(px(top))
                        .w(px(210.))
                        .p(px(6.))
                        .rounded(px(12.))
                        .bg(p.surface)
                        .border_1()
                        .border_color(p.hairline_strong)
                        .shadow_lg()
                        .gap(px(2.))
                        .on_mouse_down(MouseButton::Left, |_, _, cx| {
                            cx.stop_propagation();
                        })
                        .child(
                            item_row("ctx-play", IconName::Play, "立即播放".into(), false)
                                .on_click(cx.listener(move |this, _, window, cx| {
                                    this.context_menu = None;
                                    this.play_tracks((*t_play).clone(), idx_play, window, cx);
                                })),
                        )
                        .child(
                            item_row(
                                "ctx-add-pl",
                                IconName::ListPlus,
                                "添加到歌单…".into(),
                                false,
                            )
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.open_playlist_picker(vec![t_pl.clone()], cx);
                            })),
                        )
                        .child(
                            item_row(
                                "ctx-fav",
                                IconName::Heart,
                                if is_fav {
                                    "取消喜欢".into()
                                } else {
                                    "添加到我喜欢的".into()
                                },
                                false,
                            )
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.context_menu = None;
                                this.toggle_track_favorite(&t_fav, cx);
                            })),
                        )
                        .when(is_online && !menu.is_download_item, |el| {
                            el.child(
                                item_row("ctx-dl", IconName::Download, "离线下载".into(), false)
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        this.context_menu = None;
                                        this.enqueue_batch_downloads(
                                            vec![t_dl.clone()],
                                            preferred_dl,
                                            cx,
                                        );
                                    })),
                            )
                        })
                        .child(
                            item_row(
                                "ctx-multi",
                                IconName::ListChecks,
                                "进入多选 / 批量操作".into(),
                                false,
                            )
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.context_menu = None;
                                this.multi_select_mode = true;
                                this.selected_track_ids.insert(t_multi_id.clone());
                                cx.notify();
                            })),
                        )
                        .child(div().h(px(1.)).my(px(3.)).bg(p.hairline))
                        .child(
                            item_row("ctx-karaoke", IconName::MicVocal, "卡拉 OK 演唱".into(), false)
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.context_menu = None;
                                    this.open_karaoke_for_track(t_k.clone(), cx);
                                })),
                        )
                        .child(
                            item_row(
                                "ctx-kpl",
                                IconName::Plus,
                                if in_kpl {
                                    "移出 K 歌歌单".into()
                                } else {
                                    "加入 K 歌歌单".into()
                                },
                                false,
                            )
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.context_menu = None;
                                this.toggle_karaoke_playlist_track(&t_kpl, cx);
                            })),
                        )
                        .when_some(menu.playlist_id, |el, pl_id| {
                            el.child(div().h(px(1.)).my(px(3.)).bg(p.hairline)).child(
                                item_row("ctx-rm-pl", IconName::X, "从当前歌单移出".into(), true)
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        this.request_confirm(
                                            "移出歌单",
                                            format!("确定将「{t_rm_title}」从当前歌单移出吗？"),
                                            "确认移出",
                                            ConfirmAction::RemovePlaylistTracks {
                                                playlist_id: pl_id.clone(),
                                                track_ids: vec![t_rm_id.clone()],
                                            },
                                            cx,
                                        );
                                    })),
                            )
                        })
                        .when(menu.is_download_item, |el| {
                            el.child(div().h(px(1.)).my(px(3.)).bg(p.hairline)).child(
                                item_row("ctx-rm-dl", IconName::X, "删除离线文件".into(), true)
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        this.request_confirm(
                                            "删除离线文件",
                                            format!(
                                                "确定永久删除「{t_dl_del_title}」的本地离线音频文件吗？此操作无法撤销。"
                                            ),
                                            "确认删除",
                                            ConfirmAction::DeleteDownloads {
                                                track_ids: vec![t_dl_del_id.clone()],
                                            },
                                            cx,
                                        );
                                    })),
                            )
                        }),
                )
                .into_any_element(),
        )
    }

    fn render_playlist_picker_modal(
        &self,
        p: LxPalette,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let tracks = self.playlist_picker_tracks.as_ref()?;
        let heading = if tracks.len() == 1 {
            format!("添加到歌单 · {}", tracks[0].title)
        } else {
            format!("批量添加 {} 首歌曲到歌单", tracks.len())
        };

        let mut list = v_flex().gap(px(6.));
        for pl in &self.library.playlists {
            let pl_id = pl.id.clone();
            let pl_name = pl.name.clone();
            let count = pl.tracks.len();
            list = list.child(
                h_flex()
                    .id(SharedString::from(format!("modal-pick-pl-{pl_id}")))
                    .w_full()
                    .px(px(12.))
                    .py(px(10.))
                    .rounded(px(11.))
                    .bg(p.surface_elevated)
                    .border_1()
                    .border_color(p.hairline)
                    .cursor_pointer()
                    .hover(move |s| s.border_color(p.accent_border))
                    .items_center()
                    .justify_between()
                    .gap(px(10.))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.add_picker_tracks_to_playlist(&pl_id, &pl_name, cx);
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
                                    .rounded(px(8.))
                                    .bg(p.accent_soft)
                                    .flex()
                                    .items_center()
                                    .justify_center()
                                    .child(
                                        Icon::new(IconName::ListMusic)
                                            .size(px(14.))
                                            .text_color(p.accent),
                                    ),
                            )
                            .child(
                                v_flex()
                                    .flex_1()
                                    .min_w_0()
                                    .overflow_hidden()
                                    .child(
                                        div()
                                            .w_full()
                                            .overflow_hidden()
                                            .whitespace_nowrap()
                                            .truncate()
                                            .text_size(px(13.))
                                            .font_weight(FontWeight::SEMIBOLD)
                                            .text_color(p.text_primary)
                                            .child(pl.name.clone()),
                                    )
                                    .child(
                                        div()
                                            .text_size(px(11.))
                                            .text_color(p.text_tertiary)
                                            .child(format!("{count} 首歌曲")),
                                    ),
                            ),
                    )
                    .child(Icon::new(IconName::Plus).size(px(14.)).text_color(p.accent)),
            );
        }

        Some(
            div()
                .id("playlist-picker-backdrop")
                .absolute()
                .inset_0()
                .bg(rgba(0x00000078))
                .flex()
                .items_center()
                .justify_center()
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(|this, _, _, cx| {
                        this.playlist_picker_tracks = None;
                        cx.notify();
                    }),
                )
                .child(
                    v_flex()
                        .id("playlist-picker-dialog")
                        .w(px(420.))
                        .max_h(px(520.))
                        .p(px(20.))
                        .rounded(px(18.))
                        .bg(p.surface)
                        .border_1()
                        .border_color(p.hairline_strong)
                        .shadow_lg()
                        .gap(px(14.))
                        .on_mouse_down(MouseButton::Left, |_, _, cx| {
                            cx.stop_propagation();
                        })
                        .child(
                            h_flex()
                                .w_full()
                                .items_center()
                                .justify_between()
                                .gap(px(10.))
                                .child(
                                    div()
                                        .flex_1()
                                        .min_w_0()
                                        .overflow_hidden()
                                        .whitespace_nowrap()
                                        .truncate()
                                        .text_size(px(15.5))
                                        .font_weight(FontWeight::BOLD)
                                        .text_color(p.text_primary)
                                        .child(heading),
                                )
                                .child(
                                    div()
                                        .id("playlist-picker-close")
                                        .cursor_pointer()
                                        .size(px(28.))
                                        .rounded(px(99.))
                                        .hover(move |s| s.bg(p.surface_hover))
                                        .flex()
                                        .items_center()
                                        .justify_center()
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            this.playlist_picker_tracks = None;
                                            cx.notify();
                                        }))
                                        .child(
                                            Icon::new(IconName::X)
                                                .size(px(14.))
                                                .text_color(p.text_secondary),
                                        ),
                                ),
                        )
                        .child(
                            h_flex()
                                .w_full()
                                .items_center()
                                .gap(px(8.))
                                .child(
                                    div()
                                        .flex_1()
                                        .min_w_0()
                                        .child(Input::new(&self.picker_new_playlist_input)),
                                )
                                .child(
                                    div()
                                        .id("picker-create-and-add")
                                        .flex_shrink_0()
                                        .cursor_pointer()
                                        .px(px(12.))
                                        .py(px(7.))
                                        .rounded(px(10.))
                                        .bg(p.accent)
                                        .text_size(px(12.))
                                        .font_weight(FontWeight::SEMIBOLD)
                                        .text_color(p.accent_fg)
                                        .on_click(cx.listener(|this, _, window, cx| {
                                            this.create_playlist_and_add_picker_tracks(window, cx);
                                        }))
                                        .child("新建并加入"),
                                ),
                        )
                        .child(
                            div()
                                .id("playlist-picker-scroll")
                                .flex_1()
                                .min_h_0()
                                .max_h(px(300.))
                                .overflow_y_scroll()
                                .child(if self.library.playlists.is_empty() {
                                    div()
                                        .py(px(24.))
                                        .text_size(px(12.5))
                                        .text_color(p.text_tertiary)
                                        .child("还没有自建歌单，请在上方输入名称直接新建并加入")
                                        .into_any_element()
                                } else {
                                    list.into_any_element()
                                }),
                        ),
                )
                .into_any_element(),
        )
    }

    fn render_confirm_modal(
        &self,
        p: LxPalette,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let dialog = self.confirm_dialog.as_ref()?;
        Some(
            div()
                .id("confirm-modal-backdrop")
                .absolute()
                .inset_0()
                .bg(rgba(0x00000080))
                .flex()
                .items_center()
                .justify_center()
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(|this, _, _, cx| {
                        this.confirm_dialog = None;
                        cx.notify();
                    }),
                )
                .child(
                    v_flex()
                        .id("confirm-modal-card")
                        .w(px(390.))
                        .p(px(22.))
                        .rounded(px(18.))
                        .bg(p.surface)
                        .border_1()
                        .border_color(p.hairline_strong)
                        .shadow_lg()
                        .gap(px(14.))
                        .on_mouse_down(MouseButton::Left, |_, _, cx| {
                            cx.stop_propagation();
                        })
                        .child(
                            h_flex()
                                .items_center()
                                .gap(px(10.))
                                .child(
                                    div()
                                        .size(px(32.))
                                        .rounded(px(99.))
                                        .bg(rgba(0xE11D481F))
                                        .flex()
                                        .items_center()
                                        .justify_center()
                                        .child(
                                            Icon::new(IconName::CircleAlert)
                                                .size(px(17.))
                                                .text_color(p.danger),
                                        ),
                                )
                                .child(
                                    div()
                                        .text_size(px(16.))
                                        .font_weight(FontWeight::BOLD)
                                        .text_color(p.text_primary)
                                        .child(dialog.title.clone()),
                                ),
                        )
                        .child(
                            div()
                                .text_size(px(13.))
                                .text_color(p.text_secondary)
                                .child(dialog.message.clone()),
                        )
                        .child(
                            h_flex()
                                .w_full()
                                .justify_end()
                                .gap(px(8.))
                                .pt(px(4.))
                                .child(
                                    div()
                                        .id("confirm-modal-cancel")
                                        .cursor_pointer()
                                        .px(px(15.))
                                        .py(px(7.))
                                        .rounded(px(99.))
                                        .bg(p.surface_elevated)
                                        .border_1()
                                        .border_color(p.hairline)
                                        .hover(move |s| s.bg(p.surface_hover))
                                        .text_size(px(12.5))
                                        .text_color(p.text_primary)
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            this.confirm_dialog = None;
                                            cx.notify();
                                        }))
                                        .child("取消"),
                                )
                                .child(
                                    div()
                                        .id("confirm-modal-ok")
                                        .cursor_pointer()
                                        .px(px(16.))
                                        .py(px(7.))
                                        .rounded(px(99.))
                                        .bg(p.danger)
                                        .text_size(px(12.5))
                                        .font_weight(FontWeight::SEMIBOLD)
                                        .text_color(rgb(0xFFFFFF))
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            this.execute_confirm_action(cx);
                                        }))
                                        .child(dialog.confirm_label.clone()),
                                ),
                        ),
                )
                .into_any_element(),
        )
    }

    fn render_playlist_context_menu(
        &self,
        p: LxPalette,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let menu = self.playlist_context_menu.as_ref()?.clone();
        let vp = window.viewport_size();
        let vp_w = f32::from(vp.width).max(320.0);
        let vp_h = f32::from(vp.height).max(360.0);
        let left = menu.x.min(vp_w - 224.0).max(8.0);
        let top = menu.y.min(vp_h - 230.0).max(40.0);

        let tracks = self
            .library
            .playlists
            .iter()
            .find(|pl| pl.id == menu.id)
            .map(|pl| pl.tracks.clone())
            .unwrap_or_default();
        let play_tracks = tracks.clone();
        let shuffle_tracks = tracks;
        let pl_id_rename = menu.id.clone();
        let pl_name_rename = menu.name.clone();
        let pl_id_del = menu.id.clone();
        let pl_name_del = menu.name.clone();
        let pl_count = menu.track_count;

        let item_row = |id: &'static str, icon: IconName, label: String| {
            h_flex()
                .id(id)
                .w_full()
                .px(px(10.))
                .py(px(7.))
                .rounded(px(8.))
                .cursor_pointer()
                .items_center()
                .gap(px(9.))
                .hover(move |s| s.bg(p.surface_hover))
                .child(Icon::new(icon).size(px(14.)).text_color(p.text_secondary))
                .child(
                    div()
                        .text_size(px(12.5))
                        .text_color(p.text_primary)
                        .child(label),
                )
        };

        Some(
            div()
                .id("playlist-ctx-backdrop")
                .absolute()
                .inset_0()
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(|this, _, _, cx| {
                        this.playlist_context_menu = None;
                        cx.notify();
                    }),
                )
                .on_mouse_down(
                    MouseButton::Right,
                    cx.listener(|this, _, _, cx| {
                        this.playlist_context_menu = None;
                        cx.notify();
                    }),
                )
                .child(
                    v_flex()
                        .id("playlist-ctx-panel")
                        .absolute()
                        .left(px(left))
                        .top(px(top))
                        .w(px(210.))
                        .p(px(6.))
                        .rounded(px(12.))
                        .bg(p.surface)
                        .border_1()
                        .border_color(p.hairline_strong)
                        .shadow_lg()
                        .gap(px(2.))
                        .on_mouse_down(MouseButton::Left, |_, _, cx| {
                            cx.stop_propagation();
                        })
                        .child(
                            h_flex()
                                .w_full()
                                .items_center()
                                .justify_between()
                                .gap(px(8.))
                                .px(px(10.))
                                .pt(px(4.))
                                .pb(px(5.))
                                .child(
                                    div()
                                        .min_w_0()
                                        .overflow_hidden()
                                        .whitespace_nowrap()
                                        .truncate()
                                        .text_size(px(11.))
                                        .font_weight(FontWeight::SEMIBOLD)
                                        .text_color(p.text_tertiary)
                                        .child(menu.name.clone()),
                                )
                                .child(
                                    div()
                                        .flex_shrink_0()
                                        .text_size(px(10.5))
                                        .text_color(p.text_tertiary)
                                        .child(format!("{} 首", menu.track_count)),
                                ),
                        )
                        .child(
                            item_row("pl-ctx-play", IconName::Play, "立即播放歌单".into())
                                .on_click(cx.listener(move |this, _, window, cx| {
                                    this.playlist_context_menu = None;
                                    if !play_tracks.is_empty() {
                                        this.play_tracks(play_tracks.clone(), 0, window, cx);
                                    }
                                })),
                        )
                        .child(
                            item_row(
                                "pl-ctx-shuffle",
                                IconName::Shuffle,
                                "随机播放歌单".into(),
                            )
                            .on_click(cx.listener(move |this, _, window, cx| {
                                this.playlist_context_menu = None;
                                this.shuffle_play_tracks(shuffle_tracks.clone(), window, cx);
                            })),
                        )
                        .child(div().h(px(1.)).my(px(3.)).bg(p.hairline))
                        .child(
                            item_row("pl-ctx-rename", IconName::Pencil, "重命名歌单".into())
                                .on_click(cx.listener(move |this, _, window, cx| {
                                    this.open_rename_playlist(
                                        pl_id_rename.clone(),
                                        pl_name_rename.clone(),
                                        window,
                                        cx,
                                    );
                                })),
                        )
                        .child(
                            h_flex()
                                .id("pl-ctx-delete")
                                .w_full()
                                .px(px(10.))
                                .py(px(7.))
                                .rounded(px(8.))
                                .cursor_pointer()
                                .items_center()
                                .gap(px(9.))
                                .hover(move |s| s.bg(rgba(0xE11D481E)))
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.playlist_context_menu = None;
                                    this.request_confirm(
                                        "删除歌单",
                                        format!(
                                            "确定删除歌单「{pl_name_del}」吗？歌单内的 {pl_count} 首曲目记录将被移除，此操作无法撤销。"
                                        ),
                                        "确认删除",
                                        ConfirmAction::DeletePlaylist {
                                            id: pl_id_del.clone(),
                                            name: pl_name_del.clone(),
                                        },
                                        cx,
                                    );
                                }))
                                .child(
                                    Icon::new(IconName::Trash)
                                        .size(px(14.))
                                        .text_color(p.danger),
                                )
                                .child(
                                    div()
                                        .text_size(px(12.5))
                                        .text_color(p.danger)
                                        .child("删除歌单"),
                                ),
                        ),
                )
                .into_any_element(),
        )
    }

    fn render_rename_playlist_modal(
        &self,
        p: LxPalette,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let target = self.renaming_playlist.as_ref()?;
        let current_name = target.current_name.clone();
        Some(
            div()
                .id("rename-playlist-backdrop")
                .absolute()
                .inset_0()
                .bg(rgba(0x00000080))
                .flex()
                .items_center()
                .justify_center()
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(|this, _, _, cx| {
                        this.renaming_playlist = None;
                        cx.notify();
                    }),
                )
                .child(
                    v_flex()
                        .id("rename-playlist-card")
                        .w(px(400.))
                        .p(px(22.))
                        .rounded(px(18.))
                        .bg(p.surface)
                        .border_1()
                        .border_color(p.hairline_strong)
                        .shadow_lg()
                        .gap(px(14.))
                        .on_mouse_down(MouseButton::Left, |_, _, cx| {
                            cx.stop_propagation();
                        })
                        .child(
                            h_flex()
                                .items_center()
                                .gap(px(10.))
                                .child(
                                    div()
                                        .size(px(32.))
                                        .rounded(px(99.))
                                        .bg(p.accent_soft)
                                        .flex()
                                        .items_center()
                                        .justify_center()
                                        .child(
                                            Icon::new(IconName::Pencil)
                                                .size(px(15.))
                                                .text_color(p.accent),
                                        ),
                                )
                                .child(
                                    v_flex()
                                        .gap(px(2.))
                                        .child(
                                            div()
                                                .text_size(px(16.))
                                                .font_weight(FontWeight::BOLD)
                                                .text_color(p.text_primary)
                                                .child("重命名歌单"),
                                        )
                                        .child(
                                            div()
                                                .text_size(px(11.5))
                                                .text_color(p.text_tertiary)
                                                .child(format!("当前名称：{current_name}")),
                                        ),
                                ),
                        )
                        .child(Input::new(&self.rename_playlist_input))
                        .child(
                            h_flex()
                                .w_full()
                                .justify_end()
                                .gap(px(8.))
                                .pt(px(2.))
                                .child(
                                    div()
                                        .id("rename-playlist-cancel")
                                        .cursor_pointer()
                                        .px(px(15.))
                                        .py(px(7.))
                                        .rounded(px(99.))
                                        .bg(p.surface_elevated)
                                        .border_1()
                                        .border_color(p.hairline)
                                        .hover(move |s| s.bg(p.surface_hover))
                                        .text_size(px(12.5))
                                        .text_color(p.text_primary)
                                        .on_click(cx.listener(|this, _, window, cx| {
                                            this.renaming_playlist = None;
                                            this.rename_playlist_input.update(
                                                cx,
                                                |input, cx| input.set_value("", window, cx),
                                            );
                                            cx.notify();
                                        }))
                                        .child("取消"),
                                )
                                .child(
                                    div()
                                        .id("rename-playlist-save")
                                        .cursor_pointer()
                                        .px(px(16.))
                                        .py(px(7.))
                                        .rounded(px(99.))
                                        .bg(p.accent)
                                        .text_size(px(12.5))
                                        .font_weight(FontWeight::SEMIBOLD)
                                        .text_color(p.accent_fg)
                                        .on_click(cx.listener(|this, _, window, cx| {
                                            this.confirm_rename_playlist(window, cx);
                                        }))
                                        .child("保存名称"),
                                ),
                        ),
                )
                .into_any_element(),
        )
    }

    fn render_artist_picker_modal(
        &self,
        p: LxPalette,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let artists = self.artist_picker.as_ref()?.clone();
        let mut list = v_flex().w_full().gap(px(6.));
        for (idx, artist) in artists.iter().enumerate() {
            let artist_for_click = artist.clone();
            list = list.child(
                h_flex()
                    .id(SharedString::from(format!("artist-pick-{idx}")))
                    .w_full()
                    .px(px(12.))
                    .py(px(10.))
                    .rounded(px(11.))
                    .bg(p.surface_elevated)
                    .border_1()
                    .border_color(p.hairline)
                    .cursor_pointer()
                    .hover(move |s| s.border_color(p.accent_border))
                    .items_center()
                    .justify_between()
                    .gap(px(10.))
                    .on_click(cx.listener(move |this, _, window, cx| {
                        this.search_for_artist(artist_for_click.clone(), window, cx);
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
                                    .bg(p.accent_soft)
                                    .flex()
                                    .items_center()
                                    .justify_center()
                                    .child(
                                        Icon::new(IconName::MicVocal)
                                            .size(px(14.))
                                            .text_color(p.accent),
                                    ),
                            )
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .overflow_hidden()
                                    .whitespace_nowrap()
                                    .truncate()
                                    .text_size(px(13.))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(p.text_primary)
                                    .child(artist.clone()),
                            ),
                    )
                    .child(
                        Icon::new(IconName::Search)
                            .size(px(14.))
                            .text_color(p.accent),
                    ),
            );
        }

        Some(
            div()
                .id("artist-picker-backdrop")
                .absolute()
                .inset_0()
                .bg(rgba(0x00000080))
                .flex()
                .items_center()
                .justify_center()
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(|this, _, _, cx| {
                        this.artist_picker = None;
                        cx.notify();
                    }),
                )
                .child(
                    v_flex()
                        .id("artist-picker-card")
                        .w(px(400.))
                        .p(px(22.))
                        .rounded(px(18.))
                        .bg(p.surface)
                        .border_1()
                        .border_color(p.hairline_strong)
                        .shadow_lg()
                        .gap(px(14.))
                        .on_mouse_down(MouseButton::Left, |_, _, cx| {
                            cx.stop_propagation();
                        })
                        .child(
                            h_flex()
                                .w_full()
                                .items_center()
                                .justify_between()
                                .gap(px(10.))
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
                                                .bg(p.accent_soft)
                                                .flex()
                                                .items_center()
                                                .justify_center()
                                                .child(
                                                    Icon::new(IconName::Users)
                                                        .size(px(15.))
                                                        .text_color(p.accent),
                                                ),
                                        )
                                        .child(
                                            v_flex()
                                                .flex_1()
                                                .min_w_0()
                                                .gap(px(2.))
                                                .child(
                                                    div()
                                                        .text_size(px(15.5))
                                                        .font_weight(FontWeight::BOLD)
                                                        .text_color(p.text_primary)
                                                        .child("选择要搜索的歌手"),
                                                )
                                                .child(
                                                    div()
                                                        .text_size(px(11.5))
                                                        .text_color(p.text_tertiary)
                                                        .child("该曲目包含多位歌手，点击任意一位在全网搜索"),
                                                ),
                                        ),
                                )
                                .child(
                                    div()
                                        .id("artist-picker-close")
                                        .flex_shrink_0()
                                        .cursor_pointer()
                                        .size(px(28.))
                                        .rounded(px(99.))
                                        .hover(move |s| s.bg(p.surface_hover))
                                        .flex()
                                        .items_center()
                                        .justify_center()
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            this.artist_picker = None;
                                            cx.notify();
                                        }))
                                        .child(
                                            Icon::new(IconName::X)
                                                .size(px(14.))
                                                .text_color(p.text_secondary),
                                        ),
                                ),
                        )
                        .child(
                            div()
                                .id("artist-picker-scroll")
                                .w_full()
                                .max_h(px(340.))
                                .overflow_y_scroll()
                                .child(list),
                        ),
                )
                .into_any_element(),
        )
    }

    fn render_quality_popover(&self, p: LxPalette, cx: &mut Context<Self>) -> AnyElement {
        let active_q = self.library.preferred_quality;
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
                        "bar-quality-opt-{}",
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
                        p.accent_border
                    } else {
                        p.hairline
                    })
                    .bg(if active {
                        p.accent_soft
                    } else {
                        p.surface_elevated
                    })
                    .when(!active, |el| {
                        el.hover(move |s| s.border_color(p.accent_border))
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
                                    .bg(if active { p.accent_soft } else { p.surface })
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
                                            p.accent
                                        } else {
                                            p.text_secondary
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
                                            .text_color(p.text_primary)
                                            .child(q.label()),
                                    )
                                    .child(
                                        div()
                                            .text_size(px(11.))
                                            .text_color(p.text_tertiary)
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
                                .bg(p.accent_soft)
                                .text_size(px(10.5))
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(p.accent)
                                .child("当前"),
                        )
                    }),
            );
        }

        let enabled_sources: Vec<(String, String, bool)> = self
            .sources
            .iter()
            .filter(|s| s.enabled)
            .map(|s| {
                let is_cur = self
                    .active_provider_name
                    .as_deref()
                    .is_some_and(|n| n == s.name);
                (s.id.clone(), s.name.clone(), is_cur)
            })
            .collect();
        let mut source_rows = v_flex().w_full().gap(px(6.));
        for (sid, sname, is_cur) in &enabled_sources {
            let sid_click = sid.clone();
            let sname_label = sname.clone();
            let cur = *is_cur;
            source_rows = source_rows.child(
                h_flex()
                    .id(SharedString::from(format!("bar-source-opt-{sid}")))
                    .w_full()
                    .cursor_pointer()
                    .items_center()
                    .justify_between()
                    .gap(px(10.))
                    .px(px(12.))
                    .py(px(9.))
                    .rounded(px(12.))
                    .border_1()
                    .border_color(if cur { p.accent_border } else { p.hairline })
                    .bg(if cur { p.accent_soft } else { p.surface_elevated })
                    .when(!cur, |el| el.hover(move |s| s.border_color(p.accent_border)))
                    .on_click(cx.listener(move |this, _, window, cx| {
                        this.switch_current_track_source(sid_click.clone(), window, cx);
                    }))
                    .child(
                        h_flex()
                            .flex_1()
                            .min_w_0()
                            .items_center()
                            .gap(px(8.))
                            .child(
                                Icon::new(IconName::Zap)
                                    .size(px(14.))
                                    .text_color(if cur { p.accent } else { p.text_secondary }),
                            )
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .overflow_hidden()
                                    .whitespace_nowrap()
                                    .truncate()
                                    .text_size(px(12.5))
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(p.text_primary)
                                    .child(sname_label),
                            ),
                    )
                    .when(cur, |el| {
                        el.child(
                            div()
                                .flex_shrink_0()
                                .px(px(8.))
                                .py(px(2.))
                                .rounded(px(99.))
                                .bg(p.accent_soft)
                                .text_size(px(10.5))
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(p.accent)
                                .child("当前"),
                        )
                    }),
            );
        }

        let card = v_flex()
            .id("bar-quality-sheet")
            .w(px(420.))
            .max_h(px(620.))
            .p(px(20.))
            .rounded(px(20.))
            .bg(p.surface)
            .border_1()
            .border_color(p.hairline_strong)
            .shadow_lg()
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
                                            .text_color(p.accent),
                                    )
                                    .child(
                                        div()
                                            .text_size(px(16.))
                                            .font_weight(FontWeight::BOLD)
                                            .text_color(p.text_primary)
                                            .child("音质与音源"),
                                    ),
                            )
                            .child(
                                div()
                                    .text_size(px(11.5))
                                    .text_color(p.text_tertiary)
                                    .child("切换当前曲目的音质偏好，或直接指定自定义音源重新解析"),
                            ),
                    )
                    .child(
                        div()
                            .id("bar-quality-sheet-close")
                            .flex_shrink_0()
                            .cursor_pointer()
                            .size(px(28.))
                            .rounded(px(99.))
                            .hover(move |s| s.bg(p.surface_hover))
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
                                    .text_color(p.text_secondary),
                            ),
                    ),
            )
            .child(options)
            .when(!enabled_sources.is_empty(), |el| {
                el.child(div().w_full().h(px(1.)).bg(p.hairline))
                    .child(
                        div()
                            .text_size(px(11.5))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(p.text_tertiary)
                            .child("切换音源（已启用）"),
                    )
                    .child(
                        div()
                            .id("bar-source-list-scroll")
                            .w_full()
                            .max_h(px(160.))
                            .overflow_y_scroll()
                            .child(source_rows),
                    )
            })
            .child(div().w_full().h(px(1.)).bg(p.hairline))
            .child(
                h_flex()
                    .id("bar-quality-retry")
                    .w_full()
                    .cursor_pointer()
                    .items_center()
                    .justify_between()
                    .gap(px(10.))
                    .px(px(13.))
                    .py(px(11.))
                    .rounded(px(14.))
                    .bg(p.surface_elevated)
                    .border_1()
                    .border_color(p.hairline)
                    .hover(move |s| s.border_color(p.accent_border))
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
                                    .bg(p.surface)
                                    .flex()
                                    .items_center()
                                    .justify_center()
                                    .child(
                                        Icon::new(IconName::RefreshCw)
                                            .size(px(14.))
                                            .text_color(p.text_primary),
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
                                            .text_color(p.text_primary)
                                            .child("自动换源重试（切换备选平台/音源）"),
                                    )
                                    .child(
                                        div()
                                            .text_size(px(10.5))
                                            .text_color(p.text_tertiary)
                                            .child("当前音源失效或音质不理想时，自动尝试备选平台"),
                                    ),
                            ),
                    )
                    .child(
                        Icon::new(IconName::ChevronRight)
                            .size(px(14.))
                            .text_color(p.text_tertiary),
                    ),
            );

        div()
            .id("bar-quality-backdrop")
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

    fn render_sleep_timer_row(
        p: LxPalette,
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
            .border_color(if active { p.accent_border } else { p.hairline })
            .bg(if active {
                p.accent_soft
            } else {
                p.surface_elevated
            })
            .when(!active, |el| {
                el.hover(move |s| s.border_color(p.accent_border))
            })
            .on_click(cx.listener(on_click))
            .child(
                h_flex()
                    .flex_1()
                    .min_w_0()
                    .items_center()
                    .gap(px(10.))
                    .child(
                        Icon::new(icon)
                            .size(px(15.))
                            .text_color(if active {
                                p.accent
                            } else {
                                p.text_secondary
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
                                    .text_color(p.text_primary)
                                    .child(label),
                            )
                            .when_some(hint, |el, hint| {
                                el.child(
                                    div()
                                        .text_size(px(10.5))
                                        .text_color(p.text_tertiary)
                                        .child(hint),
                                )
                            }),
                    ),
            )
            .when(active, |el| {
                el.child(
                    Icon::new(IconName::Check)
                        .size(px(15.))
                        .text_color(p.accent),
                )
            })
    }

    fn render_sleep_timer_popover(&self, p: LxPalette, cx: &mut Context<Self>) -> AnyElement {
        let timer = self.sleep_timer;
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
        let badge = self.sleep_timer_badge_text();

        let mut options = v_flex().w_full().gap(px(6.));
        options = options.child(Self::render_sleep_timer_row(
            p,
            SharedString::from("bar-sleep-off"),
            IconName::TimerOff,
            "关闭定时".to_string(),
            None,
            off_active,
            |this, _, _, cx| this.set_sleep_timer_minutes(None, cx),
            cx,
        ));
        options = options.child(Self::render_sleep_timer_row(
            p,
            SharedString::from("bar-sleep-after-track"),
            IconName::ListEnd,
            "播完当前曲目后暂停".to_string(),
            Some("当前歌曲播放结束后自动暂停，不再继续下一首".to_string()),
            after_active,
            |this, _, _, cx| this.set_sleep_timer_after_track(cx),
            cx,
        ));
        for m in [15u64, 30, 45, 60] {
            options = options.child(Self::render_sleep_timer_row(
                p,
                SharedString::from(format!("bar-sleep-{m}")),
                IconName::Timer,
                format!("{m} 分钟后暂停"),
                None,
                selected_minutes == Some(m),
                move |this, _, _, cx| this.set_sleep_timer_minutes(Some(m), cx),
                cx,
            ));
        }

        let card = v_flex()
            .id("bar-sleep-sheet")
            .w(px(380.))
            .p(px(20.))
            .rounded(px(20.))
            .bg(p.surface)
            .border_1()
            .border_color(p.hairline_strong)
            .shadow_lg()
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
                                            .text_color(p.accent),
                                    )
                                    .child(
                                        div()
                                            .text_size(px(16.))
                                            .font_weight(FontWeight::BOLD)
                                            .text_color(p.text_primary)
                                            .child("睡眠定时"),
                                    )
                                    .when_some(badge, |el, badge| {
                                        el.child(
                                            div()
                                                .px(px(8.))
                                                .py(px(2.))
                                                .rounded(px(99.))
                                                .bg(p.accent_soft)
                                                .border_1()
                                                .border_color(p.accent_border)
                                                .text_size(px(10.5))
                                                .font_weight(FontWeight::SEMIBOLD)
                                                .text_color(p.accent)
                                                .child(badge),
                                        )
                                    }),
                            )
                            .child(
                                div()
                                    .text_size(px(11.5))
                                    .text_color(p.text_tertiary)
                                    .child("到点自动暂停播放，适合睡前或离场聆听"),
                            ),
                    )
                    .child(
                        div()
                            .id("bar-sleep-sheet-close")
                            .flex_shrink_0()
                            .cursor_pointer()
                            .size(px(28.))
                            .rounded(px(99.))
                            .hover(move |s| s.bg(p.surface_hover))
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
                                    .text_color(p.text_secondary),
                            ),
                    ),
            )
            .child(div().w_full().h(px(1.)).bg(p.hairline))
            .child(options);

        div()
            .id("bar-sleep-backdrop")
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

    fn render_floating_toast(&self, p: LxPalette, cx: &mut Context<Self>) -> Option<AnyElement> {
        let msg = self.status_toast.as_ref()?;
        let is_error = ["失败", "错误", "无法", "未找到", "异常", "超时", "不存在"]
            .iter()
            .any(|hint| msg.contains(hint));
        let is_success = !is_error
            && [
                "成功", "已保存", "已加入", "已收藏", "已复制", "已切换", "已删除", "已移出",
                "已更新", "已启用", "已开启", "已完成",
            ]
            .iter()
            .any(|hint| msg.contains(hint));
        let (icon, tint, border) = if is_error {
            (IconName::CircleAlert, p.danger, p.danger.opacity(0.6))
        } else if is_success {
            (IconName::CircleCheck, p.success, p.success.opacity(0.6))
        } else {
            (IconName::Info, p.accent, p.accent_border)
        };
        Some(
            h_flex()
                .absolute()
                .right(px(if self.queue_drawer_open { 344. } else { 24. }))
                .bottom(px(104.))
                .max_w(px(420.))
                .px(px(14.))
                .py(px(8.))
                .rounded(px(12.))
                .bg(p.surface_elevated)
                .border_1()
                .border_color(border)
                .shadow_md()
                .items_center()
                .gap(px(8.))
                .child(Icon::new(icon).size(px(15.)).text_color(tint))
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .text_size(px(12.))
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(p.text_primary)
                        .child(msg.clone()),
                )
                .child(
                    div()
                        .id("toast-close-btn")
                        .cursor_pointer()
                        .flex_shrink_0()
                        .size(px(20.))
                        .rounded(px(6.))
                        .hover(move |s| s.bg(p.surface_hover))
                        .active(|s| s.opacity(0.7))
                        .flex()
                        .items_center()
                        .justify_center()
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.status_toast = None;
                            cx.notify();
                        }))
                        .child(
                            Icon::new(IconName::X)
                                .size(px(11.))
                                .text_color(p.text_secondary),
                        ),
                )
                .into_any_element(),
        )
    }
}

impl Render for LxPureApp {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        if self.full_player_open || self.karaoke_room.open {
            self.theme_picker_open = false;
        }
        let p = self.palette();
        let show_standard_titlebar = !self.full_player_open;
        let root = v_flex()
            .relative()
            .track_focus(&self.hotkey_focus)
            .on_key_down(cx.listener(Self::on_window_key_down))
            .size_full()
            .bg(p.canvas_bg)
            .text_color(p.text_primary)
            .font_family("Microsoft YaHei UI")
            .when(show_standard_titlebar, |el| {
                el.child(self.render_title_bar(p, window, cx))
            })
            .child(if self.karaoke_room.open {
                self.schedule_karaoke_frame(window, cx);
                self.render_karaoke_room(p, cx)
            } else if self.full_player_open {
                div()
                    .relative()
                    .flex_1()
                    .w_full()
                    .min_h_0()
                    .flex()
                    .child(render_full_player(self, window, cx))
                    .when(self.queue_drawer_open, |el| {
                        el.child(
                            div()
                                .id("fp-queue-overlay-backdrop")
                                .absolute()
                                .top(px(54.))
                                .bottom_0()
                                .left_0()
                                .right_0()
                                .bg(rgba(0x00000048))
                                .p(px(10.))
                                .flex()
                                .justify_end()
                                .on_mouse_down(
                                    MouseButton::Left,
                                    cx.listener(|this, _, _, cx| {
                                        this.queue_drawer_open = false;
                                        cx.notify();
                                    }),
                                )
                                .child(
                                    div()
                                        .h_full()
                                        .on_mouse_down(MouseButton::Left, |_, _, cx| {
                                            cx.stop_propagation();
                                        })
                                        .child(self.render_queue_drawer(p, cx)),
                                ),
                        )
                    })
                    .into_any_element()
            } else {
                v_flex()
                    .flex_1()
                    .w_full()
                    .min_h_0()
                    .child(
                        h_flex()
                            .flex_1()
                            .w_full()
                            .min_h_0()
                            .px(px(10.))
                            .gap(px(10.))
                            .child(self.render_sidebar(p, cx))
                            .child(self.render_content(p, window, cx))
                            .when(self.queue_drawer_open, |el| {
                                el.child(self.render_queue_drawer(p, cx))
                            }),
                    )
                    .child(self.render_player_bar(p, window, cx))
                    .into_any_element()
            })
            .when_some(self.render_floating_toast(p, cx), |el, toast| el.child(toast))
            .when_some(self.render_context_menu(p, window, cx), |el, menu| {
                el.child(menu)
            })
            .when_some(self.render_playlist_context_menu(p, window, cx), |el, menu| {
                el.child(menu)
            })
            .when(
                !self.full_player_open && !self.karaoke_room.open && self.theme_picker_open,
                |el| el.child(self.render_theme_picker_popover(p, cx)),
            )
            .when(
                !self.full_player_open && !self.karaoke_room.open && self.quality_sheet_open,
                |el| el.child(self.render_quality_popover(p, cx)),
            )
            .when(
                !self.full_player_open && !self.karaoke_room.open && self.sleep_timer_open,
                |el| el.child(self.render_sleep_timer_popover(p, cx)),
            )
            .when_some(self.render_playlist_picker_modal(p, cx), |el, modal| {
                el.child(modal)
            })
            .when_some(self.render_rename_playlist_modal(p, cx), |el, modal| {
                el.child(modal)
            })
            .when_some(self.render_artist_picker_modal(p, cx), |el, modal| {
                el.child(modal)
            })
            .when_some(self.render_confirm_modal(p, cx), |el, modal| {
                el.child(modal)
            });

        image_cache(self.cover_image_cache.clone())
            .size_full()
            .child(root)
    }
}
