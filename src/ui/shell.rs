use gpui::{
    AnyElement, App, AppContext, Context, Entity, FocusHandle, FontWeight, ImageCache,
    ImageCacheError, ImageCacheItem, InteractiveElement, IntoElement, MouseButton, MouseDownEvent,
    ParentElement, Render, RenderImage, Resource, SharedString, StatefulInteractiveElement,
    Subscription, Styled, UniformListScrollHandle, Window, div, image_cache, linear_color_stop,
    linear_gradient, prelude::FluentBuilder as _, px, rgb, rgba, uniform_list,
};
use gpui_component::{
    Icon, Theme, ThemeMode, TitleBar, h_flex,
    input::{Input, InputEvent, InputState},
    slider::{Slider, SliderEvent, SliderState},
    v_flex,
};
use gpui_kit_assets::IconName;
use std::collections::{HashMap, HashSet};
use std::hash::{Hash, Hasher};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::mpsc::Receiver;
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
use crate::core::sources::{SourceStore, StoredSource, resolve_playable_url};
use crate::core::store::{LibraryData, LibraryStore};
use crate::core::sync::{LxSyncDevice, SyncDeviceStore, SyncState, push_favorite_delta};
use crate::core::updater::UpdateCheckResult;
use crate::native::audio::{AudioCapabilities, NativeAudioApi};
use crate::native::karaoke::NativeKaraokeApi;
use crate::native::media::{NativeMediaApi, SmtcStatus};
use crate::native::win_host::{
    HotkeyAction, HotkeyBindings, HotkeyStore, MediaMetaUpdate, SystemCommand, WinSystemHost,
    find_window_by_title, hide_window, is_window_minimized, restore_window,
};
use crate::ui::karaoke_ui::KaraokeRoomState;
use crate::ui::online_pages::SearchScope;
use crate::ui::player_full::{play_mode_icon, render_cover_art, render_full_player};
use crate::ui::theme::LxPalette;

const MAX_GPU_CACHED_IMAGES: usize = 72;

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
    full_player_open: bool,
    queue_drawer_open: bool,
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
    _subscriptions: Vec<Subscription>,

    // Batch 4 system, hotkeys, sync & updater state
    pub(crate) win_host: Option<WinSystemHost>,
    sys_rx: Option<Receiver<SystemCommand>>,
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
        if let (Some(hwnd), Ok(api)) = (find_window_by_title("轻雪音乐"), NativeMediaApi::global()) {
            api.set_window_chrome(hwnd, library.is_dark, true);
        }

        let playback = PlaybackController::new(false, library.volume, library.play_mode);
        let snapshot = playback.snapshot();

        let filter_input = cx.new(|cx| InputState::new(window, cx).placeholder("筛选曲名、歌手或专辑…"));
        let new_playlist_input = cx.new(|cx| InputState::new(window, cx).placeholder("输入歌单名称，回车创建"));
        let picker_new_playlist_input =
            cx.new(|cx| InputState::new(window, cx).placeholder("新建歌单名称，回车并直接加入…"));
        let cover_image_cache = BoundedImageCache::new(cx);
        let cached_hwnd = find_window_by_title("轻雪音乐");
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
                    this.win_host = None;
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
            full_player_open: false,
            queue_drawer_open: false,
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
            _subscriptions: subscriptions,
            win_host,
            sys_rx,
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
            let found = find_window_by_title("轻雪音乐");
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
            .or_else(|| find_window_by_title("轻雪音乐"))
        {
            self.cached_hwnd = Some(hwnd);
            restore_window(hwnd);
        }
        self.window_hidden = false;
        self.window_minimized = false;
        if self.sync_device.is_some() && self.sync_state == SyncState::PausedBackground {
            self.sync_state = SyncState::Connected;
        }
        cx.notify();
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
        self.full_player_open = open;
        cx.notify();
    }

    pub fn toggle_queue_drawer(&mut self, cx: &mut Context<Self>) {
        self.queue_drawer_open = !self.queue_drawer_open;
        cx.notify();
    }

    fn palette(&self) -> LxPalette {
        if self.library.is_dark {
            LxPalette::dark()
        } else {
            LxPalette::light()
        }
    }

    pub(crate) fn save_library(&self) {
        if let Err(err) = self.store.save(&self.library) {
            tracing::warn!("Failed to persist library.json: {err:#}");
        }
    }

    fn on_track_started(&mut self, track: &Track, window: &mut Window, cx: &mut Context<Self>) {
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
        self.seek_slider.update(cx, |s, cx| s.set_value(0.0, window, cx));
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
            }
        }

        // 2. Detect minimized state so minimized taskbar playback also trims RAM & skips UI repaints
        if !self.window_hidden {
            let hwnd = self.cached_hwnd.or_else(|| {
                let h = find_window_by_title("轻雪音乐");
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

        // 4. Poll native gapless playback engine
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
        } else if let Some((idx, track)) = pending_online {
            self.resolve_and_play_online_at(idx, track, window, cx);
        }
        self.push_smtc_update();

        let ui_visible = !self.window_hidden && !self.window_minimized;
        if !ui_visible {
            return;
        }
        let step_ms = if self.full_player_open { 100 } else { 500 };
        let pos_bucket = self.snapshot.position_ms / step_ms;
        let bucket_changed = pos_changed && pos_bucket != self.last_ui_pos_bucket;
        if state_changed || bucket_changed {
            self.last_ui_pos_bucket = pos_bucket;
            if !self.is_scrubbing && self.snapshot.duration_ms > 0 {
                let frac = (self.snapshot.position_ms as f32 / self.snapshot.duration_ms as f32)
                    .clamp(0.0, 1.0);
                self.seek_slider
                    .update(cx, |s, cx| s.set_value(frac, window, cx));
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
        let covers_dir = self.store.covers_dir();
        self.status_toast = Some(format!("正在解析并完整缓存「{}」…", track.title));
        cx.notify();

        let win_handle = window.window_handle();
        cx.spawn(async move |weak, cx| {
            let res = cx
                .background_executor()
                .spawn(async move {
                    let resolved = resolve_playable_url(&sources, &track, preferred, auto_fallback)?;
                    let local_file = stage_stream_file(&track.id, &resolved.url, &cache_dir)?;
                    let cover_path = track
                        .cover_path
                        .clone()
                        .or_else(|| {
                            track
                                .cover_url
                                .as_deref()
                                .and_then(|u| ensure_cached_cover(u, &covers_dir))
                        });
                    let mut ready = track;
                    if ready.id != resolved.resolved_track.id
                        && !ready
                            .alternates
                            .iter()
                            .any(|a| a.id == resolved.resolved_track.id)
                    {
                        ready.alternates.insert(0, resolved.resolved_track);
                    }
                    ready.local_path = Some(local_file.to_string_lossy().into_owned());
                    ready.cover_path = cover_path;
                    ready.format_badge = Some(resolved.quality.downloaded_label().to_string());
                    anyhow::Ok((ready, resolved.source_name, resolved.quality))
                })
                .await;

            let _ = cx.update_window(win_handle, |_, window, cx| {
                let _ = weak.update(cx, |this, cx| {
                    if this.resolve_generation != seq {
                        return;
                    }
                    match res {
                        Ok((ready_track, src_name, q)) => {
                            if let (Some(url), Some(cp)) =
                                (ready_track.cover_url.clone(), ready_track.cover_path.clone())
                            {
                                this.cover_cache_map.insert(url, cp);
                            }
                            if let Some(started) = this.playback.play_resolved_at(index, ready_track)
                            {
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
            self.seek_slider.update(cx, |s, cx| s.set_value(frac, window, cx));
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
        if let (Some(hwnd), Ok(api)) = (find_window_by_title("轻雪音乐"), NativeMediaApi::global()) {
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
                                    .size(px(21.))
                                    .rounded(px(6.))
                                    .bg(linear_gradient(
                                        135.,
                                        linear_color_stop(rgb(0x38BDF8), 0.),
                                        linear_color_stop(rgb(0x6366F1), 1.),
                                    ))
                                    .flex()
                                    .items_center()
                                    .justify_center()
                                    .child(
                                        Icon::new(IconName::Music2)
                                            .size(px(12.))
                                            .text_color(rgb(0xFFFFFF)),
                                    ),
                            )
                            .child(
                                div()
                                    .text_size(px(13.))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(p.text_primary)
                                    .child("轻雪音乐"),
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
                                    .size(px(26.))
                                    .rounded(px(7.))
                                    .hover(move |s| s.bg(p.surface_hover))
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
                                        .size(px(13.5))
                                        .text_color(p.text_secondary),
                                    ),
                            ),
                    ),
            )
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
                this.destination = dest.clone();
                this.playlist_picker_tracks = None;
                this.context_menu = None;
                this.multi_select_mode = false;
                this.selected_track_ids.clear();
                this.recording_hotkey = None;
                this.track_list_scroll
                    .scroll_to_item(0, gpui::ScrollStrategy::Top);
                if matches!(this.destination, Destination::Settings) {
                    this.refresh_storage_stats();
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

    fn render_sidebar(&self, p: LxPalette, cx: &mut Context<Self>) -> impl IntoElement {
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
            let pl_count = pl.tracks.len();
            playlist_rows = playlist_rows.child(
                h_flex()
                    .id(SharedString::from(format!("nav-pl-{}", pl.id)))
                    .w_full()
                    .h(px(34.))
                    .px(px(10.))
                    .rounded(px(10.))
                    .cursor_pointer()
                    .items_center()
                    .gap(px(8.))
                    .when(selected, |el| {
                        el.bg(p.accent_soft)
                            .border_1()
                            .border_color(p.accent_border)
                    })
                    .when(!selected, |el| el.hover(move |s| s.bg(p.surface_hover)))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.destination = Destination::Playlist(pl_id_nav.clone());
                        this.playlist_picker_tracks = None;
                        this.context_menu = None;
                        this.multi_select_mode = false;
                        this.selected_track_ids.clear();
                        this.track_list_scroll
                            .scroll_to_item(0, gpui::ScrollStrategy::Top);
                        cx.notify();
                    }))
                    .child(
                        Icon::new(IconName::ListMusic)
                            .size(px(14.5))
                            .text_color(if selected { p.accent } else { p.text_secondary }),
                    )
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
                            .hover(move |s| s.bg(rgba(0xE11D4822)))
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

        v_flex()
            .w(px(228.))
            .h_full()
            .flex_shrink_0()
            .bg(p.sidebar)
            .border_r_1()
            .border_color(p.hairline)
            .p(px(10.))
            .justify_between()
            .child(
                v_flex()
                    .flex_1()
                    .min_h_0()
                    .gap(px(2.))
                    .child(Self::render_group_label(p, "浏览"))
                    .child(self.render_sidebar_item(p, Destination::Library, IconName::Disc3, "音乐库".into(), None, cx))
                    .child(self.render_sidebar_item(p, Destination::Discover, IconName::Compass, "发现".into(), None, cx))
                    .child(self.render_sidebar_item(p, Destination::Search, IconName::Search, "搜索".into(), None, cx))
                    .child(Self::render_group_label(p, "我的音乐"))
                    .child(self.render_sidebar_item(p, Destination::Favorites, IconName::Heart, "我喜欢的".into(), fav_badge, cx))
                    .child(self.render_sidebar_item(p, Destination::LocalMusic, IconName::FolderOpen, "本地音乐".into(), local_badge, cx))
                    .child(self.render_sidebar_item(p, Destination::Downloads, IconName::Download, "离线下载".into(), dl_badge, cx))
                    .child(self.render_sidebar_item(p, Destination::Recent, IconName::AudioLines, "最近播放".into(), recent_badge, cx))
                    .child(self.render_sidebar_item(p, Destination::KaraokePlaylist, IconName::MicVocal, "卡拉OK歌单".into(), karaoke_badge, cx))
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
                                                .text_color(rgb(0x04141F))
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
                    ),
            )
            .child(
                v_flex()
                    .gap(px(2.))
                    .pt(px(8.))
                    .border_t_1()
                    .border_color(p.hairline)
                    .child(self.render_sidebar_item(p, Destination::Sources, IconName::Zap, "音源".into(), sources_badge, cx))
                    .child(self.render_sidebar_item(p, Destination::Settings, IconName::Settings, "设置".into(), None, cx))
                    .when(!engine_ok, |el| {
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

    fn render_stat_card(
        p: LxPalette,
        icon: IconName,
        title: &'static str,
        value: String,
        detail: String,
        dest: Option<Destination>,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let id = SharedString::from(format!("stat-{title}"));
        v_flex()
            .id(id)
            .flex_1()
            .p(px(16.))
            .rounded(px(16.))
            .bg(p.surface)
            .border_1()
            .border_color(p.hairline)
            .when(dest.is_some(), |el| {
                el.cursor_pointer().hover(move |s| s.border_color(p.accent_border))
            })
            .when_some(dest, |el, target| {
                el.on_click(cx.listener(move |this, _, _, cx| {
                    this.destination = target.clone();
                    cx.notify();
                }))
            })
            .gap(px(10.))
            .child(
                h_flex()
                    .items_center()
                    .justify_between()
                    .child(
                        div()
                            .text_size(px(12.))
                            .font_weight(FontWeight::MEDIUM)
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
                    .text_size(px(22.))
                    .font_weight(FontWeight::BOLD)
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
                                    .text_color(rgb(0x04141F))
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
                                            .text_color(rgb(0x04141F)),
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
        tracks: Vec<Track>,
        playlist_id_for_remove: Option<String>,
        empty_title: &'static str,
        empty_hint: &'static str,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        if tracks.is_empty() {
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
                        .child(empty_title),
                )
                .child(
                    div()
                        .text_size(px(12.5))
                        .text_color(p.text_secondary)
                        .child(empty_hint),
                )
                .into_any_element();
        }

        let show_album = f32::from(window.viewport_size().width) >= 1080.0;
        let tracks_arc = Arc::new(tracks);
        let item_count = tracks_arc.len();
        let list_id = SharedString::from(format!("{prefix}-uniform-list"));
        let scroll_handle = self.track_list_scroll.clone();

        v_flex()
            .flex_1()
            .min_h_0()
            .w_full()
            .gap(px(10.))
            .child(self.render_list_batch_bar(
                p,
                prefix,
                tracks_arc.as_slice(),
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
                    .p(px(8.))
                    .child(
                        uniform_list(
                            list_id,
                            item_count,
                            cx.processor(move |this, range: std::ops::Range<usize>, _window, cx| {
                                let end = range.end.min(tracks_arc.len());
                                let start = range.start.min(end);
                                this.ensure_visible_covers(&tracks_arc[start..end], cx);

                                let playing_id = this
                                    .snapshot
                                    .current_track
                                    .as_ref()
                                    .map(|t| t.id.as_str());
                                let multi_mode = this.multi_select_mode;
                                let mut out = Vec::with_capacity(end - start);

                                for idx in start..end {
                                    let track = &tracks_arc[idx];
                                    let is_current = playing_id == Some(track.id.as_str());
                                    let is_fav = this.library.is_favorite(&track.id);
                                    let is_selected = this.selected_track_ids.contains(&track.id);
                                    let cover_local = this.resolved_cover_for(track);
                                    let list_play = Arc::clone(&tracks_arc);
                                    let list_ctx = Arc::clone(&tracks_arc);
                                    let list_more = Arc::clone(&tracks_arc);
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

                                    out.push(
                                        h_flex()
                                            .id(SharedString::from(format!(
                                                "{prefix}-row-{idx}"
                                            )))
                                            .w_full()
                                            .h(px(60.))
                                            .px(px(10.))
                                            .py(px(4.))
                                            .rounded(px(11.))
                                            .cursor_pointer()
                                            .items_center()
                                            .gap(px(10.))
                                            .when(is_current || is_selected, |el| {
                                                el.bg(p.accent_soft)
                                                    .border_1()
                                                    .border_color(p.accent_border)
                                            })
                                            .when(!is_current && !is_selected, |el| {
                                                el.hover(move |s| s.bg(p.surface_hover))
                                            })
                                            .on_mouse_down(
                                                MouseButton::Right,
                                                cx.listener(move |this, ev, _, cx| {
                                                    this.open_track_context_menu(
                                                        ev,
                                                        track_for_ctx.clone(),
                                                        Arc::clone(&list_ctx),
                                                        idx,
                                                        ctx_pl_id.clone(),
                                                        false,
                                                        cx,
                                                    );
                                                }),
                                            )
                                            .on_click(cx.listener(move |this, _, window, cx| {
                                                this.context_menu = None;
                                                if multi_mode {
                                                    if !this.selected_track_ids.remove(&tid_toggle)
                                                    {
                                                        this.selected_track_ids
                                                            .insert(tid_toggle.clone());
                                                    }
                                                    cx.notify();
                                                } else {
                                                    this.play_tracks(
                                                        (*list_play).clone(),
                                                        idx,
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
                                                                    .text_color(rgb(0x04141F)),
                                                            )
                                                        }),
                                                )
                                            })
                                            .child(
                                                div()
                                                    .w(px(26.))
                                                    .flex_shrink_0()
                                                    .text_size(px(11.5))
                                                    .font_weight(if is_current {
                                                        FontWeight::BOLD
                                                    } else {
                                                        FontWeight::NORMAL
                                                    })
                                                    .text_color(if is_current {
                                                        p.accent
                                                    } else {
                                                        p.text_tertiary
                                                    })
                                                    .child(format!("{:02}", idx + 1)),
                                            )
                                            .child(render_cover_art(
                                                cover_local.as_deref(),
                                                42.,
                                                8.,
                                            ))
                                            .child(
                                                v_flex()
                                                    .flex_1()
                                                    .min_w_0()
                                                    .overflow_hidden()
                                                    .gap(px(2.))
                                                    .child(
                                                        div()
                                                            .w_full()
                                                            .overflow_hidden()
                                                            .whitespace_nowrap()
                                                            .truncate()
                                                            .text_size(px(13.5))
                                                            .font_weight(FontWeight::SEMIBOLD)
                                                            .text_color(if is_current {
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
                                                    .when_some(
                                                        this.render_downloaded_badge(p, &track.id),
                                                        |el, badge| el.child(badge),
                                                    )
                                                    .when(
                                                        this.downloaded_quality(&track.id)
                                                            .is_none(),
                                                        |el| {
                                                            el.when_some(
                                                                track.format_badge.clone(),
                                                                |el, badge| {
                                                                    el.child(
                                                                        div()
                                                                            .px(px(6.))
                                                                            .py(px(2.))
                                                                            .rounded(px(5.))
                                                                            .bg(p.surface_elevated)
                                                                            .text_size(px(10.))
                                                                            .font_weight(
                                                                                FontWeight::SEMIBOLD,
                                                                            )
                                                                            .text_color(
                                                                                p.text_secondary,
                                                                            )
                                                                            .child(badge),
                                                                    )
                                                                },
                                                            )
                                                        },
                                                    )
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
                                                            .hover(move |s| {
                                                                s.bg(p.surface_elevated)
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
                                                            .hover(move |s| {
                                                                s.bg(p.surface_elevated)
                                                            })
                                                            .flex()
                                                            .items_center()
                                                            .justify_center()
                                                            .on_click(cx.listener(
                                                                move |this, _, _, cx| {
                                                                    cx.stop_propagation();
                                                                    this.open_playlist_picker(
                                                                        vec![track_for_pl.clone()],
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
                                                                .id(SharedString::from(format!(
                                                                    "{prefix}-rm-{idx}"
                                                                )))
                                                                .cursor_pointer()
                                                                .size(px(28.))
                                                                .rounded(px(99.))
                                                                .hover(move |s| {
                                                                    s.bg(rgba(0xE11D4822))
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
                                                            .hover(move |s| {
                                                                s.bg(p.surface_elevated)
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
                                                                            idx,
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
            )
            .into_any_element()
    }

    fn render_content(
        &self,
        p: LxPalette,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let title = self.destination.title(&self.library);
        let subtitle = self.destination.subtitle();

        let mut container = v_flex()
            .flex_1()
            .min_w_0()
            .h_full()
            .min_h_0()
            .bg(p.background)
            .px(px(24.))
            .py(px(18.))
            .gap(px(14.))
            .child(
                v_flex()
                    .gap(px(3.))
                    .child(
                        div()
                            .text_size(px(24.))
                            .font_weight(FontWeight::BOLD)
                            .text_color(p.text_primary)
                            .child(title),
                    )
                    .child(
                        div()
                            .text_size(px(12.5))
                            .text_color(p.text_secondary)
                            .child(subtitle),
                    ),
            );

        match &self.destination {
            Destination::Library => {
                container = container
                    .child(
                        h_flex()
                            .w_full()
                            .gap(px(12.))
                            .child(Self::render_stat_card(
                                p,
                                IconName::FolderOpen,
                                "本地音乐",
                                format!("{} 首", self.library.local_tracks.len()),
                                format!("{} 个已导入文件夹", self.library.local_folders.len()),
                                Some(Destination::LocalMusic),
                                cx,
                            ))
                            .child(Self::render_stat_card(
                                p,
                                IconName::Heart,
                                "我喜欢的",
                                format!("{} 首", self.library.favorites.len()),
                                "点击进入红心收藏列表".to_string(),
                                Some(Destination::Favorites),
                                cx,
                            ))
                            .child(Self::render_stat_card(
                                p,
                                IconName::ListMusic,
                                "自建歌单",
                                format!("{} 个", self.library.playlists.len()),
                                format!("最近播放 {} 首", self.library.recent.len()),
                                Some(Destination::Recent),
                                cx,
                            )),
                    )
                    .child(
                        h_flex()
                            .items_center()
                            .justify_between()
                            .child(
                                div()
                                    .text_size(px(15.))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(p.text_primary)
                                    .child(if self.library.recent.is_empty() {
                                        "本地曲库精选"
                                    } else {
                                        "最近播放"
                                    }),
                            )
                            .child(
                                div()
                                    .id("lib-quick-import")
                                    .cursor_pointer()
                                    .px(px(12.))
                                    .py(px(6.))
                                    .rounded(px(99.))
                                    .bg(p.accent_soft)
                                    .border_1()
                                    .border_color(p.accent_border)
                                    .flex()
                                    .items_center()
                                    .gap(px(6.))
                                    .text_size(px(12.))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(p.accent)
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.pick_and_add_local_folder(cx);
                                    }))
                                    .child(
                                        Icon::new(IconName::FolderPlus)
                                            .size(px(14.))
                                            .text_color(p.accent),
                                    )
                                    .child("添加本地文件夹"),
                            ),
                    )
                    .child(self.render_track_table(
                        p,
                        "lib",
                        if self.library.recent.is_empty() {
                            self.library.local_tracks.iter().take(100).cloned().collect()
                        } else {
                            self.library.recent.iter().take(100).cloned().collect()
                        },
                        None,
                        "还没有导入本地曲库",
                        "点击右上角「添加本地文件夹」或前往「搜索 / 发现」开始聆听",
                        window,
                        cx,
                    ));
            }
            Destination::LocalMusic => {
                let query = self.filter_input.read(cx).value().trim().to_lowercase();
                let filtered: Vec<Track> = if query.is_empty() {
                    self.library.local_tracks.clone()
                } else {
                    self.library
                        .local_tracks
                        .iter()
                        .filter(|t| {
                            t.title.to_lowercase().contains(&query)
                                || t.artist.to_lowercase().contains(&query)
                                || t.album.to_lowercase().contains(&query)
                        })
                        .cloned()
                        .collect()
                };
                let play_all_tracks = filtered.clone();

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
                    .child(
                        h_flex()
                            .w_full()
                            .flex_wrap()
                            .items_center()
                            .justify_between()
                            .gap(px(10.))
                            .child(
                                h_flex()
                                    .flex_wrap()
                                    .items_center()
                                    .gap(px(8.))
                                    .child(
                                        div()
                                            .id("local-play-all")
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
                                            .text_color(rgb(0x04141F))
                                            .on_click(cx.listener(move |this, _, window, cx| {
                                                if !play_all_tracks.is_empty() {
                                                    this.play_tracks(
                                                        play_all_tracks.clone(),
                                                        0,
                                                        window,
                                                        cx,
                                                    );
                                                }
                                            }))
                                            .child(
                                                Icon::new(IconName::Play)
                                                    .size(px(13.))
                                                    .text_color(rgb(0x04141F)),
                                            )
                                            .child(format!("播放全部 ({})", filtered.len())),
                                    )
                                    .child(
                                        div()
                                            .id("local-add-folder")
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
                                            .gap(px(6.))
                                            .text_size(px(12.5))
                                            .text_color(p.text_primary)
                                            .on_click(cx.listener(|this, _, _, cx| {
                                                this.pick_and_add_local_folder(cx);
                                            }))
                                            .child(
                                                Icon::new(IconName::FolderPlus)
                                                    .size(px(14.))
                                                    .text_color(p.accent),
                                            )
                                            .child("添加文件夹"),
                                    )
                                    .child(
                                        div()
                                            .id("local-rescan")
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
                                    ),
                            )
                            .child(div().w(px(220.)).child(Input::new(&self.filter_input))),
                    )
                    .when(!self.library.local_folders.is_empty(), |el| {
                        el.child(folder_chips)
                    })
                    .child(self.render_track_table(
                        p,
                        "local",
                        filtered,
                        None,
                        "本地音乐列表为空",
                        "点击「添加文件夹」导入 FLAC / WAV / MP3 / M4A / OGG / OPUS 音频",
                        window,
                        cx,
                    ));
            }
            Destination::Favorites => {
                let tracks = self.library.favorites.clone();
                let play_all = tracks.clone();
                container = container
                    .when(!tracks.is_empty(), |el| {
                        el.child(
                            h_flex().child(
                                div()
                                    .id("fav-play-all")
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
                                    .text_color(rgb(0x04141F))
                                    .on_click(cx.listener(move |this, _, window, cx| {
                                        this.play_tracks(play_all.clone(), 0, window, cx);
                                    }))
                                    .child(
                                        Icon::new(IconName::Play)
                                            .size(px(13.))
                                            .text_color(rgb(0x04141F)),
                                    )
                                    .child(format!("播放全部 ({})", tracks.len())),
                            ),
                        )
                    })
                    .child(self.render_track_table(
                        p,
                        "fav",
                        tracks,
                        None,
                        "还没有喜欢的歌曲",
                        "点击任意曲目右侧的红心即可收藏到这里",
                        window,
                        cx,
                    ));
            }
            Destination::Recent => {
                let tracks = self.library.recent.clone();
                container = container.child(self.render_track_table(
                    p,
                    "recent",
                    tracks,
                    None,
                    "还没有最近播放记录",
                    "播放任意歌曲后会自动记录在这里",
                    window,
                    cx,
                ));
            }
            Destination::Playlist(pl_id) => {
                let pl_id_owned = pl_id.clone();
                let (pl_name, tracks) = self
                    .library
                    .playlists
                    .iter()
                    .find(|pl| pl.id == pl_id_owned)
                    .map(|pl| (pl.name.clone(), pl.tracks.clone()))
                    .unwrap_or_else(|| ("歌单".to_string(), Vec::new()));
                let play_all = tracks.clone();
                let del_id = pl_id_owned.clone();
                let del_name = pl_name.clone();
                let track_count = tracks.len();
                container = container
                    .child(
                        h_flex()
                            .items_center()
                            .justify_between()
                            .child(
                                div()
                                    .id("pl-play-all")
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
                                    .text_color(rgb(0x04141F))
                                    .on_click(cx.listener(move |this, _, window, cx| {
                                        if !play_all.is_empty() {
                                            this.play_tracks(play_all.clone(), 0, window, cx);
                                        }
                                    }))
                                    .child(
                                        Icon::new(IconName::Play)
                                            .size(px(13.))
                                            .text_color(rgb(0x04141F)),
                                    )
                                    .child(format!("播放全部 ({track_count})")),
                            )
                            .child(
                                div()
                                    .id("pl-delete")
                                    .cursor_pointer()
                                    .px(px(12.))
                                    .py(px(6.))
                                    .rounded(px(99.))
                                    .bg(p.surface)
                                    .border_1()
                                    .border_color(p.hairline)
                                    .hover(move |s| s.border_color(p.danger))
                                    .text_size(px(12.))
                                    .text_color(p.danger)
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        this.request_confirm(
                                            "删除歌单",
                                            format!(
                                                "确定删除歌单「{del_name}」吗？歌单内的 {track_count} 首曲目记录将被移除，此操作无法撤销。"
                                            ),
                                            "确认删除",
                                            ConfirmAction::DeletePlaylist {
                                                id: del_id.clone(),
                                                name: del_name.clone(),
                                            },
                                            cx,
                                        );
                                    }))
                                    .child("删除歌单"),
                            ),
                    )
                    .child(self.render_track_table(
                        p,
                        "pl",
                        tracks,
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
            .w(px(300.))
            .h_full()
            .flex_shrink_0()
            .bg(p.sidebar)
            .border_l_1()
            .border_color(p.hairline_strong)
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

    fn render_player_bar(&self, p: LxPalette, cx: &mut Context<Self>) -> impl IntoElement {
        let track = self.snapshot.current_track.as_ref();
        let is_fav = track.is_some_and(|t| self.library.is_favorite(&t.id));
        let vol_pct = format!("{}%", (self.library.volume * 100.0).round() as i32);
        let title_str = track
            .map(|t| t.title.clone())
            .unwrap_or_else(|| "轻雪音乐 · 就绪".to_string());
        let artist_str = track
            .map(|t| t.artist.clone())
            .unwrap_or_else(|| "点击任意歌曲开始无隙播放".to_string());
        let cover = track.and_then(|t| self.resolved_cover_for(t));
        let track_for_pl = track.cloned();

        h_flex()
            .w_full()
            .h(px(76.))
            .flex_shrink_0()
            .px(px(18.))
            .bg(p.player_bar)
            .border_t_1()
            .border_color(p.hairline_strong)
            .items_center()
            .justify_between()
            .gap(px(14.))
            .child(
                // Left: clickable artwork + title/artist + favorite + add-to-playlist
                h_flex()
                    .flex_1()
                    .min_w_0()
                    .max_w(px(300.))
                    .items_center()
                    .gap(px(10.))
                    .child(
                        div()
                            .id("player-bar-cover")
                            .flex_shrink_0()
                            .cursor_pointer()
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.context_menu = None;
                                this.full_player_open = true;
                                cx.notify();
                            }))
                            .child(render_cover_art(cover.as_deref(), 48., 10.)),
                    )
                    .child(
                        v_flex()
                            .flex_1()
                            .min_w_0()
                            .overflow_hidden()
                            .gap(px(2.))
                            .child(
                                div()
                                    .w_full()
                                    .overflow_hidden()
                                    .whitespace_nowrap()
                                    .truncate()
                                    .text_size(px(13.))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(p.text_primary)
                                    .child(title_str),
                            )
                            .child(
                                div()
                                    .w_full()
                                    .overflow_hidden()
                                    .whitespace_nowrap()
                                    .truncate()
                                    .text_size(px(11.5))
                                    .text_color(p.text_secondary)
                                    .child(artist_str),
                            ),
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
                                    .size(px(36.))
                                    .rounded(px(99.))
                                    .bg(p.text_primary)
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
                                        .size(px(16.5))
                                        .text_color(p.background),
                                    ),
                            )
                            .child(
                                div()
                                    .id("player-next")
                                    .cursor_pointer()
                                    .size(px(30.))
                                    .rounded(px(99.))
                                    .hover(move |s| s.bg(p.surface_hover))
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
                                    .id("player-karaoke-btn")
                                    .cursor_pointer()
                                    .px(px(9.))
                                    .py(px(3.5))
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
                                    .child(
                                        Icon::new(IconName::MicVocal)
                                            .size(px(12.5))
                                            .text_color(p.accent),
                                    )
                                    .child(
                                        div()
                                            .text_size(px(11.))
                                            .font_weight(FontWeight::SEMIBOLD)
                                            .text_color(p.accent)
                                            .child("K歌"),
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
                                    .w(px(34.))
                                    .flex_shrink_0()
                                    .text_size(px(11.))
                                    .text_color(p.text_tertiary)
                                    .child(Track::format_duration(self.snapshot.position_ms)),
                            )
                            .child(div().flex_1().min_w_0().child(Slider::new(&self.seek_slider)))
                            .child(
                                div()
                                    .w(px(34.))
                                    .flex_shrink_0()
                                    .text_size(px(11.))
                                    .text_color(p.text_tertiary)
                                    .child(Track::format_duration(self.snapshot.duration_ms)),
                            ),
                    ),
            )
            .child(
                // Right: queue drawer + mute + volume slider + fullscreen player
                h_flex()
                    .flex_shrink_0()
                    .items_center()
                    .justify_end()
                    .gap(px(6.))
                    .child(
                        div()
                            .id("player-queue-toggle")
                            .cursor_pointer()
                            .size(px(30.))
                            .rounded(px(8.))
                            .when(self.queue_drawer_open, |el| el.bg(p.accent_soft))
                            .hover(move |s| s.bg(p.surface_hover))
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
                    )
                    .child(
                        div()
                            .id("player-mute")
                            .cursor_pointer()
                            .size(px(28.))
                            .rounded(px(8.))
                            .hover(move |s| s.bg(p.surface_hover))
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
                    .child(div().w(px(74.)).child(Slider::new(&self.volume_slider)))
                    .child(
                        div()
                            .w(px(30.))
                            .text_size(px(11.))
                            .text_color(p.text_tertiary)
                            .child(vol_pct),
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
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.context_menu = None;
                                this.full_player_open = true;
                                cx.notify();
                            }))
                            .child(
                                Icon::new(IconName::Maximize2)
                                    .size(px(14.))
                                    .text_color(p.text_secondary),
                            ),
                    ),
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
                                        .text_color(rgb(0x04141F))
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

    fn render_floating_toast(&self, p: LxPalette) -> Option<AnyElement> {
        let msg = self.status_toast.as_ref()?;
        Some(
            div()
                .absolute()
                .right(px(20.))
                .bottom(px(90.))
                .max_w(px(420.))
                .px(px(14.))
                .py(px(8.))
                .rounded(px(12.))
                .bg(p.surface_elevated)
                .border_1()
                .border_color(p.accent_border)
                .shadow_md()
                .text_size(px(12.))
                .font_weight(FontWeight::MEDIUM)
                .text_color(p.text_primary)
                .child(msg.clone())
                .into_any_element(),
        )
    }
}

impl Render for LxPureApp {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let p = self.palette();
        let show_standard_titlebar = !self.full_player_open;
        let root = v_flex()
            .relative()
            .track_focus(&self.hotkey_focus)
            .on_key_down(cx.listener(Self::on_window_key_down))
            .size_full()
            .bg(p.background)
            .text_color(p.text_primary)
            .font_family("Microsoft YaHei UI")
            .when(show_standard_titlebar, |el| {
                el.child(self.render_title_bar(p, cx))
            })
            .child(if self.karaoke_room.open {
                self.schedule_karaoke_frame(window, cx);
                self.render_karaoke_room(p, cx)
            } else if self.full_player_open {
                h_flex()
                    .flex_1()
                    .w_full()
                    .min_h_0()
                    .child(render_full_player(self, window, cx))
                    .when(self.queue_drawer_open, |el| {
                        el.child(self.render_queue_drawer(p, cx))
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
                            .child(self.render_sidebar(p, cx))
                            .child(self.render_content(p, window, cx))
                            .when(self.queue_drawer_open, |el| {
                                el.child(self.render_queue_drawer(p, cx))
                            }),
                    )
                    .child(self.render_player_bar(p, cx))
                    .into_any_element()
            })
            .when_some(self.render_floating_toast(p), |el, toast| el.child(toast))
            .when_some(self.render_context_menu(p, window, cx), |el, menu| {
                el.child(menu)
            })
            .when_some(self.render_playlist_picker_modal(p, cx), |el, modal| {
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
