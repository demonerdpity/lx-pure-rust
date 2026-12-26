use gpui::{
    AnyElement, Bounds, Context, FontWeight, InteractiveElement, IntoElement, ParentElement,
    Pixels, SharedString, StatefulInteractiveElement, Styled, canvas, div, fill,
    linear_color_stop, linear_gradient, point, prelude::FluentBuilder as _, px, rgb, rgba, size,
};
use gpui_component::{Icon, h_flex, v_flex};
use gpui_kit_assets::IconName;
use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use crate::core::catalog::fetch_lyrics;
use crate::core::downloads::stage_stream_file;
use crate::core::karaoke_models::{
    KaraokeMode, KaraokePlaylistItem, KaraokePymssModel, KaraokeQueueItemStatus, KaraokeRecord,
    KaraokeScoreSummary, KaraokeScorer, LatencyProfile, MonitorPreset, PitchBar, PitchVerdict,
    ReverbPreset, YinPitchDetector, is_bluetooth_output, is_likely_speaker_output,
    karaoke_song_key, karaoke_stem_key, mix_karaoke_to_wav, monitor_gain_to_slider,
    monitor_slider_to_gain, profile_key_for_device,
};
use crate::core::karaoke_prep::{
    PreparedKaraokeStems, PymssAddonStatus, prepare_ai_stems, prepare_local_fast,
    probe_pymss_status,
};
use crate::core::karaoke_server::KaraokeServerClient;
use crate::core::local_music::extract_ambient_colors;
use crate::core::lyrics::load_sidecar_lrc;
use crate::core::models::{AmbientColors, ParsedLyrics, Track};
use crate::core::sources::resolve_playable_url;
use crate::native::karaoke::{
    KaraokeAudioDevice, NativeKaraokeApi, NativeKaraokeReviewSession, NativeKaraokeSession,
};
use crate::native::media::NativeMediaApi;
use crate::ui::player_full::render_cover_art;
use crate::ui::shell::{ConfirmAction, LxPureApp};
use crate::ui::theme::LxPalette;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum KaraokeStage {
    Prepare,
    Singing,
    Review,
}

#[derive(Clone, Debug)]
pub struct PitchTrailSample {
    pub position_ms: u64,
    pub midi: f32,
    pub verdict: PitchVerdict,
}

struct Recording(PathBuf);
impl Drop for Recording {
    fn drop(&mut self) { let _ = std::fs::remove_file(&self.0); }
}

pub struct KaraokeRoomState {
    room_id: uuid::Uuid,
    take_id: uuid::Uuid,
    frame_pending: bool,
    pub open: bool,
    pub stage: KaraokeStage,
    pub track: Option<Track>,
    pub lyrics: ParsedLyrics,
    pub ambient: AmbientColors,
    pub mode: KaraokeMode,
    pub use_local_ai: bool,
    pub pymss_model: KaraokePymssModel,
    pub auto_upload: bool,

    // Prep state
    pub preparing: bool,
    pub prep_progress: f32,
    pub prep_message: String,
    pub prep_error: Option<String>,
    pub stems: Option<PreparedKaraokeStems>,

    // Audio devices
    pub show_device_picker: bool,
    pub playback_devices: Vec<KaraokeAudioDevice>,
    pub capture_devices: Vec<KaraokeAudioDevice>,
    pub selected_playback_index: i32,
    pub selected_capture_index: i32,
    pub default_output_name: String,

    // Singing session state
    pub session: Option<NativeKaraokeSession>,
    rec_pcm_path: Option<Arc<Recording>>,
    pub sing_position_ms: u64,
    pub sing_duration_ms: u64,
    pub sing_is_playing: bool,
    pub acc_gain: f32,
    pub voc_gain: f32,
    pub pitch_semitones: i32,
    pub lyric_offset_ms: i64,
    pub monitor_enabled: bool,
    pub monitor_gain: f32,
    pub monitor_preset: MonitorPreset,
    pub monitor_exclusive: bool,
    pub monitor_latency_ms: i32,
    pub monitor_hint: Option<String>,

    // Live YIN pitch + scorer + frame-driven trail
    pub yin: YinPitchDetector,
    pub mic_ring: VecDeque<f32>,
    pub midi_window: VecDeque<f32>,
    pub scorer: Option<KaraokeScorer>,
    pub last_score_eval_ms: u64,
    pub last_scored_line_idx: Option<usize>,
    pub latest_line_grade: Option<String>,
    pub current_combo: u32,
    pub current_score: f32,
    pub current_grade: String,
    pub pitch_trail: VecDeque<PitchTrailSample>,

    // Review & Export state
    pub review: Option<NativeKaraokeReviewSession>,
    pub review_position_ms: u64,
    pub review_duration_ms: u64,
    pub review_is_playing: bool,
    pub review_acc_gain: f32,
    pub review_rec_gain: f32,
    pub review_offset_ms: i32,
    pub review_reverb: ReverbPreset,
    pub summary: KaraokeScoreSummary,
    pub saving_work: bool,
    pub work_saved: bool,

    // History for current song
    pub song_records: Vec<KaraokeRecord>,
}

impl Default for KaraokeRoomState {
    fn default() -> Self {
        Self {
            room_id: uuid::Uuid::new_v4(),
            take_id: uuid::Uuid::new_v4(),
            frame_pending: false,
            open: false,
            stage: KaraokeStage::Prepare,
            track: None,
            lyrics: ParsedLyrics::default(),
            ambient: AmbientColors::default(),
            mode: KaraokeMode::AiFull,
            use_local_ai: true,
            pymss_model: KaraokePymssModel::BsRoformerHyperAceV2,
            auto_upload: false,
            preparing: false,
            prep_progress: 0.0,
            prep_message: String::new(),
            prep_error: None,
            stems: None,
            show_device_picker: false,
            playback_devices: Vec::new(),
            capture_devices: Vec::new(),
            selected_playback_index: -1,
            selected_capture_index: -1,
            default_output_name: "系统默认输出".to_string(),
            session: None,
            rec_pcm_path: None,
            sing_position_ms: 0,
            sing_duration_ms: 0,
            sing_is_playing: false,
            acc_gain: 0.80,
            voc_gain: 0.25,
            pitch_semitones: 0,
            lyric_offset_ms: 0,
            monitor_enabled: false,
            monitor_gain: 0.75,
            monitor_preset: MonitorPreset::Dry,
            monitor_exclusive: false,
            monitor_latency_ms: 0,
            monitor_hint: None,
            yin: YinPitchDetector::default(),
            mic_ring: VecDeque::with_capacity(4096),
            midi_window: VecDeque::with_capacity(3),
            scorer: None,
            last_score_eval_ms: 0,
            last_scored_line_idx: None,
            latest_line_grade: None,
            current_combo: 0,
            current_score: 0.0,
            current_grade: "B".to_string(),
            pitch_trail: VecDeque::with_capacity(400),
            review: None,
            review_position_ms: 0,
            review_duration_ms: 0,
            review_is_playing: false,
            review_acc_gain: 0.85,
            review_rec_gain: 1.0,
            review_offset_ms: 0,
            review_reverb: ReverbPreset::Ktv,
            summary: KaraokeScoreSummary::default(),
            saving_work: false,
            work_saved: false,
            song_records: Vec::new(),
        }
    }
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as u64)
}

impl LxPureApp {
    // -----------------------------------------------------------------------
    // Karaoke Playlist & Queue Management
    // -----------------------------------------------------------------------

    pub(crate) fn refresh_pymss_status_async(&mut self, cx: &mut Context<Self>) {
        let store = self.karaoke_store.clone();
        cx.spawn(async move |weak, cx| {
            let status: PymssAddonStatus = cx
                .background_executor()
                .spawn(async move { probe_pymss_status(&store) })
                .await;
            let _ = weak.update(cx, |this, cx| {
                this.pymss_status = Some(status);
                cx.notify();
            });
        })
        .detach();
    }

    pub(crate) fn build_karaoke_audio_resolver(
        &self,
    ) -> Arc<dyn Fn(&Track) -> anyhow::Result<PathBuf> + Send + Sync> {
        let sources = self.sources.clone();
        let downloads = self.downloads.clone();
        let preferred = self.library.preferred_quality;
        let auto_fallback = self.library.auto_fallback_source;
        let cache_dir = self.download_store.stream_cache_dir();
        Arc::new(move |track: &Track| {
            if let Some(local) = track.local_path.as_deref() {
                let p = PathBuf::from(local);
                if p.is_file() && (!p.starts_with(&cache_dir) || crate::core::downloads::valid_cached_audio(&p)) {
                    return Ok(p);
                }
            }
            if let Some(rec) = downloads
                .iter()
                .find(|r| r.track_id == track.id && Path::new(&r.file_path).is_file())
            {
                return Ok(PathBuf::from(&rec.file_path));
            }
            let resolved = resolve_playable_url(&sources, track, preferred, auto_fallback)?;
            stage_stream_file(&track.id, &resolved.url, &cache_dir)
        })
    }

    pub(crate) fn is_in_karaoke_playlist(&self, track: &Track) -> bool {
        let key = karaoke_song_key(&track.title, &track.artist);
        self.karaoke_playlist.iter().any(|i| i.song_key == key)
    }

    pub(crate) fn toggle_karaoke_playlist_track(&mut self, track: &Track, cx: &mut Context<Self>) {
        let song_key = karaoke_song_key(&track.title, &track.artist);
        if self.karaoke_playlist.iter().any(|i| i.song_key == song_key) {
            self.remove_from_karaoke_playlist(&song_key, cx);
            return;
        }
        let stem_key = karaoke_stem_key(&song_key, track.duration_ms);
        let now = now_ms();
        let item = KaraokePlaylistItem {
            song_key: song_key.clone(),
            stem_key: stem_key.clone(),
            title: track.title.clone(),
            artist: track.artist.clone(),
            album: track.album.clone(),
            cover_url: track.cover_url.clone().unwrap_or_default(),
            duration_ms: track.duration_ms,
            track_json: serde_json::to_string(track).unwrap_or_default(),
            added_at: now,
            updated_at: now,
            deleted: false,
            stem_ready: self.karaoke_store.is_valid_ai_stem_cache(&stem_key),
        };
        let _ = self.karaoke_store.add_to_playlist(item.clone());
        self.karaoke_playlist = self.karaoke_store.list_playlist();
        let resolver = self.build_karaoke_audio_resolver();
        self.karaoke_queue.enqueue_item(item.clone(), resolver);
        let cfg = self.karaoke_config.clone();
        if cfg.cloud_allowed() {
            cx.background_executor()
                .spawn(async move {
                    let _ = KaraokeServerClient::push_playlist_item(&cfg, &item);
                })
                .detach();
        }
        self.status_toast = Some(format!("已加入卡拉OK歌单「{}」，正在后台排队解析", track.title));
        cx.notify();
    }

    pub(crate) fn remove_from_karaoke_playlist(&mut self, song_key: &str, cx: &mut Context<Self>) {
        let removed_stem = self
            .karaoke_playlist
            .iter()
            .find(|i| i.song_key == song_key)
            .map(|i| karaoke_stem_key(&i.song_key, i.duration_ms));
        let _ = self.karaoke_store.remove_from_playlist(song_key);
        self.karaoke_playlist = self.karaoke_store.list_playlist();
        if let Some(stem_key) = removed_stem {
            self.karaoke_queue.remove_item_status(&stem_key);
        }
        let cfg = self.karaoke_config.clone();
        let key_owned = song_key.to_string();
        if cfg.cloud_allowed() {
            cx.background_executor()
                .spawn(async move {
                    let _ = KaraokeServerClient::delete_playlist_item(&cfg, &key_owned);
                })
                .detach();
        }
        self.status_toast = Some("已从卡拉OK歌单移出".to_string());
        cx.notify();
    }

    pub(crate) fn sync_and_retry_karaoke_playlist(&mut self, cx: &mut Context<Self>) {
        let store = self.karaoke_store.clone();
        let cfg = self.karaoke_config.clone();
        let resolver = self.build_karaoke_audio_resolver();
        self.status_toast = Some("正在同步卡拉OK歌单并检查未就绪伴奏…".to_string());
        cx.notify();

        cx.spawn(async move |weak, cx| {
            let merged: Vec<KaraokePlaylistItem> = cx
                .background_executor()
                .spawn(async move {
                    if cfg.cloud_allowed() {
                        if let Ok(remote) = KaraokeServerClient::pull_playlist(&cfg, 0) {
                            if !remote.is_empty() {
                                return store.merge_remote_playlist(remote);
                            }
                        }
                    }
                    store.list_playlist()
                })
                .await;

            let _ = weak.update(cx, |this, cx| {
                this.karaoke_playlist = merged.clone();
                this.karaoke_queue.refresh_statuses(&merged);
                let statuses = this.karaoke_queue.statuses_snapshot();
                let mut queued = 0usize;
                for item in merged {
                    let sk = karaoke_stem_key(&item.song_key, item.duration_ms);
                    let ready = matches!(
                        statuses.get(&sk).map(|s| s.status),
                        Some(
                            KaraokeQueueItemStatus::ReadyLocal
                                | KaraokeQueueItemStatus::ReadyCloud
                                | KaraokeQueueItemStatus::Queued
                                | KaraokeQueueItemStatus::Preparing
                        )
                    );
                    if !ready {
                        this.karaoke_queue.enqueue_item(item, resolver.clone());
                        queued += 1;
                    }
                }
                this.status_toast = Some(if queued > 0 {
                    format!("已同步卡拉OK歌单，{queued} 首未就绪歌曲已加入后台队列")
                } else {
                    "卡拉OK歌单已全部同步且伴奏就绪".to_string()
                });
                cx.notify();
            });
        })
        .detach();
    }

    // -----------------------------------------------------------------------
    // Opening & Closing the Full-Screen Karaoke Room
    // -----------------------------------------------------------------------

    pub(crate) fn open_karaoke_for_track(&mut self, track: Track, cx: &mut Context<Self>) {
        // Pause ordinary music playback cleanly before opening K歌 room
        if self.snapshot.is_playing {
            self.toggle_play_pause(cx);
        }
        self.close_karaoke_sessions();

        let cfg = self.karaoke_store.load_config();
        self.karaoke_config = cfg.clone();

        let mut room = KaraokeRoomState::default();
        room.open = true;
        room.stage = KaraokeStage::Prepare;
        room.use_local_ai = cfg.use_local_ai_compute;
        room.pymss_model = cfg.resolved_pymss_model();
        room.auto_upload = cfg.auto_upload_local_stems;
        room.acc_gain = cfg.singing_acc_gain.clamp(0.1, 1.0);
        // Never auto-enable live ear-monitor on room entry: if the user switched to external
        // speakers (or built-in mic array), auto-routing mic -> speaker causes instant howling.
        room.monitor_enabled = false;
        room.monitor_gain = if !cfg.monitor_gain.is_finite() || cfg.monitor_gain > 2.0 {
            1.0
        } else {
            cfg.monitor_gain.clamp(0.0, 2.0)
        };
        room.monitor_preset = MonitorPreset::from_i32(cfg.monitor_preset);

        let cover_local = self.resolved_cover_for(&track);
        room.ambient = extract_ambient_colors(cover_local.as_deref().map(Path::new));
        let song_key = karaoke_song_key(&track.title, &track.artist);
        room.song_records = self.karaoke_store.list_records(Some(&song_key));

        if let Ok(api) = NativeKaraokeApi::global() {
            room.playback_devices = api.list_devices(false);
            room.capture_devices = api.list_devices(true);
            room.default_output_name = api
                .default_output_device()
                .unwrap_or_else(|| "系统默认输出".to_string());
        }

        // Load sidecar lyrics or reuse active player lyrics immediately; fetch online lyrics if still empty
        let sidecar = track
            .local_path
            .as_deref()
            .and_then(|p| load_sidecar_lrc(Path::new(p)))
            .or_else(|| {
                let same_cur = self
                    .snapshot
                    .current_track
                    .as_ref()
                    .is_some_and(|cur| cur.id == track.id);
                (same_cur && !self.current_lyrics().is_empty())
                    .then(|| self.current_lyrics().clone())
            });
        let need_lyrics = sidecar.is_none();
        room.lyrics = sidecar.unwrap_or_default();
        room.track = Some(track.clone());
        self.karaoke_room = room;
        cx.notify();

        let room_id = self.karaoke_room.room_id;
        if need_lyrics {
            let t_clone = track.clone();
            cx.spawn(async move |weak, cx| {
                let fetched = cx
                    .background_executor()
                    .spawn(async move { fetch_lyrics(&t_clone) })
                    .await;
                if let Some(lyrics) = fetched {
                    let _ = weak.update(cx, |this, cx| {
                        if this.karaoke_room.open && this.karaoke_room.room_id == room_id {
                            this.karaoke_room.lyrics = lyrics;
                            cx.notify();
                        }
                    });
                }
            })
            .detach();
        }

        // Auto-start preparation if AI cache already exists for instant launch!
        let stem_key = karaoke_stem_key(&song_key, track.duration_ms);
        if self.karaoke_store.is_valid_ai_stem_cache(&stem_key) {
            self.start_karaoke_prep(false, cx);
        }
    }

    pub(crate) fn close_karaoke_sessions(&mut self) {
        self.karaoke_room.session = None;
        self.karaoke_room.review = None;
        self.karaoke_room.take_id = uuid::Uuid::new_v4();
        self.karaoke_room.frame_pending = false;
        self.karaoke_room.saving_work = false;
        self.karaoke_room.rec_pcm_path = None;
    }

    pub(crate) fn exit_karaoke_room(&mut self, cx: &mut Context<Self>) {
        self.close_karaoke_sessions();
        self.karaoke_room.stems = None;
        self.karaoke_room.open = false;
        cx.notify();
    }

    // -----------------------------------------------------------------------
    // Stem Preparation (AI_FULL & LOCAL_FAST)
    // -----------------------------------------------------------------------

    pub(crate) fn start_karaoke_prep(&mut self, force_regenerate: bool, cx: &mut Context<Self>) {
        if self.karaoke_room.preparing {
            return;
        }
        let Some(track) = self.karaoke_room.track.clone() else {
            return;
        };
        let room_id = self.karaoke_room.room_id;
        let mode = self.karaoke_room.mode;
        let use_local_ai = self.karaoke_room.use_local_ai;
        let model = self.karaoke_room.pymss_model;
        let auto_upload = self.karaoke_room.auto_upload;

        self.karaoke_room.preparing = true;
        self.karaoke_room.prep_progress = 0.02;
        self.karaoke_room.prep_message = "正在准备源音频…".to_string();
        self.karaoke_room.prep_error = None;
        self.karaoke_room.stems = None;
        cx.notify();

        let store = self.karaoke_store.clone();
        let daemon = self.karaoke_queue.daemon();
        let resolver = self.build_karaoke_audio_resolver();
        let progress_slot: Arc<Mutex<(f32, String)>> =
            Arc::new(Mutex::new((0.02, "正在准备源音频…".to_string())));
        let done_slot: Arc<Mutex<Option<anyhow::Result<PreparedKaraokeStems>>>> =
            Arc::new(Mutex::new(None));
        let p_worker = Arc::clone(&progress_slot);
        let d_worker = Arc::clone(&done_slot);

        std::thread::spawn(move || {
            let res = (|| -> anyhow::Result<PreparedKaraokeStems> {

                let song_key = karaoke_song_key(&track.title, &track.artist);
                let stem_key = karaoke_stem_key(&song_key, track.duration_ms);
                match mode {
                    KaraokeMode::LocalFast => {
                        prepare_local_fast(&resolver(&track)?, &stem_key, |frac, msg| {
                            if let Ok(mut g) = p_worker.lock() {
                                *g = (frac, msg.to_string());
                            }
                        })
                    }
                    KaraokeMode::AiFull => prepare_ai_stems(
                        &store,
                        &daemon,
                        resolver.as_ref(),
                        &track,
                        force_regenerate,
                        Some(use_local_ai),
                        Some(model),
                        Some(auto_upload),
                        |frac, msg| {
                            if let Ok(mut g) = p_worker.lock() {
                                *g = (frac, msg.to_string());
                            }
                        },
                    ),
                }
            })();
            if let Ok(mut g) = d_worker.lock() {
                *g = Some(res);
            }
        });

        cx.spawn(async move |weak, cx| loop {
            cx.background_executor().timer(Duration::from_millis(120)).await;
            let (frac, msg) = progress_slot
                .lock()
                .map(|g| g.clone())
                .unwrap_or((0.0, String::new()));
            let finished = done_slot.lock().ok().and_then(|mut g| g.take());
            let is_done = finished.is_some();
            let keep = weak
                .update(cx, |this, cx| {
                    if !this.karaoke_room.open || this.karaoke_room.room_id != room_id { return false; }
                    this.karaoke_room.prep_progress = frac;
                    this.karaoke_room.prep_message = msg;
                    if let Some(res) = finished {
                        this.karaoke_room.preparing = false;
                        match res {
                            Ok(stems) => {
                                this.karaoke_room.prep_progress = 1.0;
                                this.karaoke_room.prep_message = match stems.origin.as_str() {
                                    "local_fast" => "本地极速伴奏已就绪".to_string(),
                                    "cache" => "已命中本地 AI 伴奏缓存（秒开）".to_string(),
                                    "cpu_ai" => "本机 CPU Inst_Main + CREPE v5 已就绪".into(),
                                    "local_ai" => "本机 GPU / CPU AI 伴奏与音高轨已就绪".to_string(),
                                    _ => "云端 AI 伴奏与音高轨已就绪".to_string(),
                                };
                                this.karaoke_room.stems = Some(stems);
                                this.karaoke_queue.refresh_statuses(&this.karaoke_playlist);
                            }
                            Err(err) => {
                                this.karaoke_room.prep_error = Some(format!("{err:#}"));
                            }
                        }
                    }
                    cx.notify();
                    true
                })
                .unwrap_or(false);
            if !keep || is_done {
                break;
            }
        })
        .detach();
    }

    // -----------------------------------------------------------------------
    // Singing Stage + frame-driven Smooth Poll Loop
    // -----------------------------------------------------------------------

    fn active_output_name(&self) -> String {
        if self.karaoke_room.selected_playback_index >= 0 {
            if let Some(dev) = self
                .karaoke_room
                .playback_devices
                .iter()
                .find(|d| d.index == self.karaoke_room.selected_playback_index)
            {
                return dev.name.clone();
            }
        }
        self.karaoke_room.default_output_name.clone()
    }

    fn apply_karaoke_monitor(&mut self) {
        let out_name = self.active_output_name();
        let is_bt = is_bluetooth_output(&out_name);
        let is_speaker = is_likely_speaker_output(&out_name);
        if is_bt && self.karaoke_room.monitor_enabled {
            self.karaoke_room.monitor_enabled = false;
            self.karaoke_room.monitor_hint =
                Some("检测到蓝牙设备，延迟较高，耳返仅建议有线/USB 耳机使用".to_string());
        } else if is_speaker && self.karaoke_room.monitor_enabled {
            self.karaoke_room.monitor_hint = Some(format!(
                "注意：当前输出「{out_name}」疑似外放音箱，开启耳返易与麦克风产生啸叫与高底噪，建议佩戴有线耳机后再开启"
            ));
        } else {
            self.karaoke_room.monitor_hint = None;
        }
        if let Some(session) = self.karaoke_room.session.as_ref() {
            if self.karaoke_room.monitor_enabled {
                let excl = session.set_exclusive(true);
                session.set_monitor_preset(
                    self.karaoke_room.monitor_gain,
                    self.karaoke_room.monitor_preset.index(),
                );
                self.karaoke_room.monitor_exclusive = excl;
                self.karaoke_room.monitor_latency_ms = session.monitor_latency_ms();
            } else {
                session.set_monitor_preset(0.0, self.karaoke_room.monitor_preset.index());
                let excl = session.set_exclusive(false);
                self.karaoke_room.monitor_exclusive = excl;
                self.karaoke_room.monitor_latency_ms = session.monitor_latency_ms();
            }
        }
        // Never persist monitor_enabled=true across sessions so reopening K歌 on speakers never howls.
        self.karaoke_config.monitor_enabled = false;
        self.karaoke_config.monitor_gain = self.karaoke_room.monitor_gain.clamp(0.0, 2.0);
        self.karaoke_config.monitor_preset = self.karaoke_room.monitor_preset.index();
        self.karaoke_config.singing_acc_gain = self.karaoke_room.acc_gain;
        let _ = self.karaoke_store.save_config(&self.karaoke_config);
    }

    pub(crate) fn begin_singing(&mut self, cx: &mut Context<Self>) {
        let Some(stems) = self.karaoke_room.stems.clone() else {
            return;
        };
        self.close_karaoke_sessions();

        let rec_path = std::env::temp_dir().join(format!("lx_karaoke_rec_{}.pcm", self.karaoke_room.take_id));
        let session = match NativeKaraokeSession::open(
            &stems.acc_pcm,
            Some(&stems.voc_pcm),
            Some(&rec_path),
            true,
            false,
            self.karaoke_room.selected_playback_index,
            self.karaoke_room.selected_capture_index,
        ) {
            Ok(s) => s,
            Err(err) => {
                self.karaoke_room.prep_error = Some(format!("启动原生 K 歌引擎失败：{err:#}"));
                cx.notify();
                return;
            }
        };

        session.set_gains(self.karaoke_room.acc_gain, self.karaoke_room.voc_gain);
        session.set_pitch_shift(self.karaoke_room.pitch_semitones as f32);

        self.karaoke_room.sing_duration_ms = session.duration_ms();
        self.karaoke_room.sing_position_ms = 0;
        self.karaoke_room.rec_pcm_path = Some(Arc::new(Recording(rec_path)));
        self.karaoke_room.session = Some(session);
        self.apply_karaoke_monitor();

        // Filter reference bars before first lyric line (-400 ms)
        let first_line_ms = self
            .karaoke_room
            .lyrics
            .lines
            .first()
            .map(|l| l.time_ms)
            .unwrap_or(0);
        let filtered_bars: Vec<PitchBar> = stems
            .pitch_track
            .bars
            .iter()
            .filter(|b| first_line_ms <= 400 || b.end_ms >= first_line_ms.saturating_sub(400))
            .cloned()
            .collect();
        self.karaoke_room.scorer = if self.karaoke_room.mode == KaraokeMode::AiFull
            && !filtered_bars.is_empty()
        {
            let mut scorer = KaraokeScorer::new(filtered_bars);
            scorer.set_semitone_offset(self.karaoke_room.pitch_semitones);
            Some(scorer)
        } else {
            None
        };
        self.karaoke_room.mic_ring.clear();
        self.karaoke_room.midi_window.clear();
        self.karaoke_room.pitch_trail.clear();
        self.karaoke_room.last_score_eval_ms = 0;
        self.karaoke_room.last_scored_line_idx = None;
        self.karaoke_room.latest_line_grade = None;
        self.karaoke_room.current_combo = 0;
        self.karaoke_room.current_score = 0.0;
        self.karaoke_room.current_grade = "B".to_string();

        if let Some(s) = self.karaoke_room.session.as_ref() {
            let _ = s.play();
            self.karaoke_room.sing_is_playing = s.is_playing();
        }
        self.karaoke_room.stage = KaraokeStage::Singing;
        cx.notify();

    }

    pub(super) fn schedule_karaoke_frame(&mut self, window: &mut gpui::Window, cx: &mut Context<Self>) {
        if self.karaoke_room.stage != KaraokeStage::Singing || self.karaoke_room.frame_pending { return; }
        self.karaoke_room.frame_pending = true;
        let take = self.karaoke_room.take_id;
        let weak = cx.weak_entity();
        window.on_next_frame(move |_, cx| {
            let _ = weak.update(cx, |this, cx| {
                if this.karaoke_room.take_id != take { return; }
                this.karaoke_room.frame_pending = false;
                if this.karaoke_room.open && this.karaoke_room.stage == KaraokeStage::Singing {
                    this.tick_karaoke_singing(cx);
                    cx.notify();
                }
            });
        });
        window.request_animation_frame();
    }

    fn tick_karaoke_singing(&mut self, cx: &mut Context<Self>) {
        let Some(session) = self.karaoke_room.session.as_ref() else {
            return;
        };
        let pos = session.position_ms();
        let dur = session.duration_ms();
        let playing = session.is_playing();
        let mut mic_buf = [0f32; 2048];
        let read = session.poll_mic(&mut mic_buf);

        self.karaoke_room.sing_position_ms = pos;
        if dur > 0 {
            self.karaoke_room.sing_duration_ms = dur;
        }
        self.karaoke_room.sing_is_playing = playing;

        for &sample in &mic_buf[..read] {
            if self.karaoke_room.mic_ring.len() >= 2048 {
                self.karaoke_room.mic_ring.pop_front();
            }
            self.karaoke_room.mic_ring.push_back(sample);
        }

        // Evaluate live YIN pitch every ~24 ms when mic ring has 2048 samples
        let first_line_ms = self
            .karaoke_room
            .lyrics
            .lines
            .first()
            .map(|l| l.time_ms)
            .unwrap_or(0);
        if playing
            && self.karaoke_room.mic_ring.len() >= 2048
            && pos.saturating_sub(self.karaoke_room.last_score_eval_ms) >= 24
        {
            self.karaoke_room.last_score_eval_ms = pos;
            let frame: Vec<f32> = self.karaoke_room.mic_ring.iter().copied().collect();
            let raw_midi = self.karaoke_room.yin.detect_midi(&frame);

            let verdict = if pos >= first_line_ms.saturating_sub(300) {
                if let Some(scorer) = self.karaoke_room.scorer.as_mut() {
                    let hit = scorer.evaluate_frame(pos, raw_midi);
                    self.karaoke_room.current_combo = hit.combo.max(0) as u32;
                    let summary = scorer.summary();
                    self.karaoke_room.current_score = summary.total_score;
                    self.karaoke_room.current_grade = summary.grade.to_string();
                    hit.verdict.unwrap_or(PitchVerdict::Good)
                } else {
                    PitchVerdict::Good
                }
            } else {
                PitchVerdict::Good
            };

            if let Some(m) = raw_midi {
                if self.karaoke_room.midi_window.len() >= 3 {
                    self.karaoke_room.midi_window.pop_front();
                }
                self.karaoke_room.midi_window.push_back(m);
                let mut sorted: Vec<f32> = self.karaoke_room.midi_window.iter().copied().collect();
                sorted.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
                let smooth_midi = sorted[sorted.len() / 2];
                if self.karaoke_room.pitch_trail.len() >= 420 {
                    self.karaoke_room.pitch_trail.pop_front();
                }
                self.karaoke_room.pitch_trail.push_back(PitchTrailSample {
                    position_ms: pos,
                    midi: smooth_midi,
                    verdict,
                });
            }

            // Check per-line grade completion
            let display_pos = (pos as i64 - self.karaoke_room.lyric_offset_ms).max(0) as u64;
            if let Some(cur_line) = self.karaoke_room.lyrics.active_index_at(display_pos) {
                if let Some(prev_line) = self.karaoke_room.last_scored_line_idx {
                    if cur_line > prev_line {
                        let start = self.karaoke_room.lyrics.lines[prev_line].time_ms;
                        let end = self.karaoke_room.lyrics.lines[cur_line].time_ms;
                        if let Some(grade) = self
                            .karaoke_room
                            .scorer
                            .as_ref()
                            .and_then(|s| s.finish_line(start, end))
                        {
                            self.karaoke_room.latest_line_grade = Some(grade.to_string());
                        }
                    }
                }
                self.karaoke_room.last_scored_line_idx = Some(cur_line);
            }
        }

        // Auto-enter review when song reaches end
        if dur > 1000 && pos + 150 >= dur && !playing {
            self.finish_singing_to_review(cx);
            return;
        }
        cx.notify();
    }

    pub(crate) fn rerecord_from_lyric_line(&mut self, line_time_ms: u64, cx: &mut Context<Self>) {
        let target_ms = (line_time_ms as i64 + self.karaoke_room.lyric_offset_ms - 1500).max(0) as u64;
        if let Some(session) = self.karaoke_room.session.as_ref() {
            let _ = session.seek_ms(target_ms as i64);
            if !session.is_playing() {
                let _ = session.play();
            }
        }
        if let Some(scorer) = self.karaoke_room.scorer.as_mut() {
            scorer.rewind_to(target_ms);
            let sum = scorer.summary();
            self.karaoke_room.current_score = sum.total_score;
            self.karaoke_room.current_grade = sum.grade.to_string();
        }
        self.karaoke_room
            .pitch_trail
            .retain(|pt| pt.position_ms < target_ms);
        self.karaoke_room.last_score_eval_ms = target_ms;
        self.karaoke_room.sing_position_ms = target_ms;
        self.karaoke_room.sing_is_playing = true;
        self.status_toast = Some("已回退定位到该句前 1.5 秒，继续演唱重录".to_string());
        cx.notify();
    }

    // -----------------------------------------------------------------------
    // Review, Save & WAV Export
    // -----------------------------------------------------------------------

    pub(crate) fn finish_singing_to_review(&mut self, cx: &mut Context<Self>) {
        self.karaoke_room.session = None;
        self.karaoke_room.summary = self
            .karaoke_room
            .scorer
            .as_ref()
            .map(|s| s.summary())
            .unwrap_or_default();

        let out_name = self.active_output_name();
        let prof_key = profile_key_for_device(&out_name);
        let saved_offset = self
            .karaoke_store
            .get_latency(&prof_key)
            .map(|p| p.latency_ms.clamp(-300, 300))
            .unwrap_or(0);
        self.karaoke_room.review_offset_ms = saved_offset;
        self.karaoke_room.review_acc_gain = 0.85;
        self.karaoke_room.review_rec_gain = 1.0;
        self.karaoke_room.review_reverb = ReverbPreset::Ktv;
        self.karaoke_room.work_saved = false;

        if let Some(stems) = self.karaoke_room.stems.as_ref() {
            if let Ok(rev) = NativeKaraokeReviewSession::open(
                &stems.acc_pcm,
                self.karaoke_room.rec_pcm_path.as_ref().map(|r| r.0.as_path()),
                false,
                self.karaoke_room.selected_playback_index,
            ) {
                rev.set_pitch_shift(self.karaoke_room.pitch_semitones as f32);
                rev.set_mix(
                    self.karaoke_room.review_acc_gain,
                    self.karaoke_room.review_rec_gain,
                    self.karaoke_room.review_offset_ms,
                    self.karaoke_room.review_reverb.wet(),
                );
                self.karaoke_room.review_duration_ms = rev.duration_ms();
                self.karaoke_room.review_position_ms = 0;
                self.karaoke_room.review_is_playing = false;
                self.karaoke_room.review = Some(rev);
            }
        }
        self.karaoke_room.stage = KaraokeStage::Review;
        cx.notify();

        let take = self.karaoke_room.take_id;
        cx.spawn(async move |weak, cx| loop {
            cx.background_executor().timer(Duration::from_millis(150)).await;
            let keep = weak
                .update(cx, |this, cx| {
                    if this.karaoke_room.take_id != take || !this.karaoke_room.open || this.karaoke_room.stage != KaraokeStage::Review {
                        return false;
                    }
                    if let Some(rev) = this.karaoke_room.review.as_ref() {
                        let pos = rev.position_ms();
                        let playing = rev.is_playing();
                        if pos != this.karaoke_room.review_position_ms
                            || playing != this.karaoke_room.review_is_playing
                        {
                            this.karaoke_room.review_position_ms = pos;
                            this.karaoke_room.review_is_playing = playing;
                            cx.notify();
                        }
                    }
                    true
                })
                .unwrap_or(false);
            if !keep {
                break;
            }
        })
        .detach();
    }

    fn apply_review_mix(&mut self, save_latency: bool, cx: &mut Context<Self>) {
        if let Some(rev) = self.karaoke_room.review.as_ref() {
            rev.set_mix(
                self.karaoke_room.review_acc_gain,
                self.karaoke_room.review_rec_gain,
                self.karaoke_room.review_offset_ms,
                self.karaoke_room.review_reverb.wet(),
            );
        }
        if save_latency {
            let out_name = self.active_output_name();
            let profile = LatencyProfile {
                profile_key: profile_key_for_device(&out_name),
                device_os: "windows".to_string(),
                device_name: out_name,
                transport: "desktop".to_string(),
                latency_ms: self.karaoke_room.review_offset_ms,
                calibrated_by: "manual".to_string(),
                updated_at: now_ms(),
            };
            let _ = self.karaoke_store.save_latency(profile.clone());
            let cfg = self.karaoke_config.clone();
            if cfg.cloud_allowed() {
                cx.background_executor()
                    .spawn(async move {
                        let _ = KaraokeServerClient::push_latency_profile(&cfg, &profile);
                    })
                    .detach();
            }
        }
    }

    pub(crate) fn save_karaoke_work(&mut self, export_to_chosen_path: bool, cx: &mut Context<Self>) {
        if self.karaoke_room.saving_work {
            return;
        }
        let Some(track) = self.karaoke_room.track.clone() else {
            return;
        };
        let Some(stems) = self.karaoke_room.stems.clone() else {
            return;
        };
        let Some(rec_path) = self.karaoke_room.rec_pcm_path.clone() else {
            self.status_toast = Some("没有可导出的录音文件".to_string());
            cx.notify();
            return;
        };
        let take = self.karaoke_room.take_id;
        self.karaoke_room.saving_work = true;
        self.status_toast = Some("正在混音并导出 44.1kHz WAV…".to_string());
        cx.notify();

        let acc_gain = self.karaoke_room.review_acc_gain;
        let rec_gain = self.karaoke_room.review_rec_gain;
        let offset_ms = self.karaoke_room.review_offset_ms;
        let reverb = self.karaoke_room.review_reverb;
        let pitch_st = self.karaoke_room.pitch_semitones;
        let summary = self.karaoke_room.summary.clone();
        let duration_ms = self.karaoke_room.review_duration_ms.max(track.duration_ms);
        let device_name = self.active_output_name();
        let works_dir = self.karaoke_store.works_dir();
        let store = self.karaoke_store.clone();
        let cfg = self.karaoke_config.clone();

        cx.spawn(async move |weak, cx| {
            let res = cx
                .background_executor()
                .spawn(async move {
                    let target_wav = if export_to_chosen_path {
                        let api = NativeMediaApi::global()?;
                        let default_name = format!("{} - {} - K歌混音.wav", track.title, track.artist);
                        let Some(mut chosen) = api.save_file(
                            "导出 K 歌混音作品",
                            &default_name,
                            "WAV 无损音频",
                            "*.wav",
                        ) else {
                            return anyhow::Ok(None);
                        };
                        if chosen.extension().is_none() {
                            chosen.set_extension("wav");
                        }
                        chosen
                    } else {
                        std::fs::create_dir_all(&works_dir)?;
                        let rid = uuid::Uuid::new_v4().simple().to_string();
                        works_dir.join(format!("karaoke_{}_{}.wav", now_ms(), &rid[..8]))
                    };

                    let mut shifted_tmp: Option<PathBuf> = None;
                    let acc_src = if pitch_st != 0 {
                        let shifted = std::env::temp_dir()
                            .join(format!("lx_karaoke_shift_{}.pcm", uuid::Uuid::new_v4()));
                        NativeKaraokeApi::global()?.pitch_shift_pcm(
                            &stems.acc_pcm,
                            &shifted,
                            pitch_st as f32,
                        )?;
                        shifted_tmp = Some(shifted.clone());
                        shifted
                    } else {
                        stems.acc_pcm.clone()
                    };

                    let mix_res = mix_karaoke_to_wav(
                        &acc_src,
                        &rec_path.0,
                        &target_wav,
                        acc_gain,
                        rec_gain,
                        offset_ms,
                        reverb,
                    );
                    if let Some(tmp) = shifted_tmp {
                        let _ = std::fs::remove_file(tmp);
                    }
                    mix_res?;

                    if !export_to_chosen_path {
                        let now = now_ms();
                        let song_key = karaoke_song_key(&track.title, &track.artist);
                        let record = KaraokeRecord {
                            record_id: format!("win-{}", uuid::Uuid::new_v4()),
                            song_key: song_key.clone(),
                            title: track.title.clone(),
                            artist: track.artist.clone(),
                            album: track.album.clone(),
                            total_score: summary.total_score,
                            pitch_score: summary.pitch_score,
                            rhythm_score: summary.rhythm_score,
                            grade: summary.grade.to_string(),
                            duration_ms,
                            device_name,
                            device_os: "windows".to_string(),
                            sung_at: now,
                            updated_at: now,
                            deleted: false,
                            local_audio_path: Some(target_wav.to_string_lossy().into_owned()),
                        };
                        let _ = store.save_record(record.clone());
                        if cfg.cloud_allowed() {
                            let _ = KaraokeServerClient::push_record(&cfg, &record);
                        }
                        return anyhow::Ok(Some((target_wav, Some(store.list_records(Some(&song_key))))));
                    }
                    anyhow::Ok(Some((target_wav, None)))
                })
                .await;

            let _ = weak.update(cx, |this, cx| {
                if this.karaoke_room.take_id != take { return; }
                this.karaoke_room.saving_work = false;
                match res {
                    Ok(Some((path, updated_records))) => {
                        if let Some(recs) = updated_records {
                            this.karaoke_room.song_records = recs;
                            this.karaoke_room.work_saved = true;
                            this.status_toast = Some("K 歌作品已保存至本地记录".to_string());
                        } else {
                            this.status_toast =
                                Some(format!("已导出 WAV：{}", path.display()));
                        }
                    }
                    Ok(None) => {
                        this.status_toast = None;
                    }
                    Err(err) => {
                        this.status_toast = Some(format!("导出失败：{err:#}"));
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    // -----------------------------------------------------------------------
    // Page: Karaoke Playlist (`Destination::KaraokePlaylist`)
    // -----------------------------------------------------------------------

    pub(crate) fn render_karaoke_playlist_page(
        &self,
        p: LxPalette,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let statuses = self.karaoke_queue.statuses_snapshot();
        let ready_count = self
            .karaoke_playlist
            .iter()
            .filter(|item| {
                let sk = karaoke_stem_key(&item.song_key, item.duration_ms);
                matches!(
                    statuses.get(&sk).map(|s| s.status),
                    Some(KaraokeQueueItemStatus::ReadyLocal | KaraokeQueueItemStatus::ReadyCloud)
                ) || item.stem_ready
            })
            .count();

        let mut rows = v_flex().gap(px(6.));
        for item in &self.karaoke_playlist {
            let sk = karaoke_stem_key(&item.song_key, item.duration_ms);
            let prog = statuses.get(&sk).cloned();
            let (badge_text, badge_color, pct_opt) = match prog.as_ref().map(|s| s.status) {
                Some(KaraokeQueueItemStatus::ReadyLocal) => ("本机已就绪".to_string(), p.success, None),
                Some(KaraokeQueueItemStatus::ReadyCloud) => ("云端已就绪（秒开）".to_string(), p.accent, None),
                Some(KaraokeQueueItemStatus::Preparing) => {
                    let pct = prog.as_ref().map_or(0.0, |s| s.progress);
                    let detail = prog.as_ref().map(|s| s.detail.as_str()).unwrap_or("");
                    (
                        format!("解析中 {}% {}", (pct * 100.0).round() as u32, detail),
                        p.accent,
                        Some(pct),
                    )
                }
                Some(KaraokeQueueItemStatus::Queued) => ("排队中".to_string(), p.text_secondary, None),
                Some(KaraokeQueueItemStatus::Failed) => (
                    format!(
                        "失败：{}",
                        prog.as_ref().map(|s| s.detail.as_str()).unwrap_or("重试")
                    ),
                    p.danger,
                    None,
                ),
                _ if item.stem_ready => ("云端已就绪（秒开）".to_string(), p.accent, None),
                _ => ("待解析".to_string(), p.text_tertiary, None),
            };

            let track = serde_json::from_str::<Track>(&item.track_json).unwrap_or_else(|_| Track {
                id: format!("karaoke-{}", item.song_key),
                title: item.title.clone(),
                artist: item.artist.clone(),
                album: item.album.clone(),
                duration_ms: item.duration_ms,
                cover_url: (!item.cover_url.is_empty()).then(|| item.cover_url.clone()),
                ..Track::default()
            });
            let track_sing = track.clone();
            let key_remove = item.song_key.clone();
            let cover = self.resolved_cover_for(&track);

            rows = rows.child(
                h_flex()
                    .id(SharedString::from(format!("kp-row-{}", item.song_key)))
                    .w_full()
                    .p(px(12.))
                    .rounded(px(14.))
                    .bg(p.surface)
                    .border_1()
                    .border_color(p.hairline)
                    .hover(move |s| s.border_color(p.accent_border))
                    .items_center()
                    .gap(px(12.))
                    .child(render_cover_art(cover.as_deref(), 44., 9.))
                    .child(
                        v_flex()
                            .flex_1()
                            .min_w_0()
                            .overflow_hidden()
                            .gap(px(3.))
                            .child(
                                div()
                                    .w_full()
                                    .overflow_hidden()
                                    .whitespace_nowrap()
                                    .truncate()
                                    .text_size(px(14.))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(p.text_primary)
                                    .child(item.title.clone()),
                            )
                            .child(
                                div()
                                    .w_full()
                                    .overflow_hidden()
                                    .whitespace_nowrap()
                                    .truncate()
                                    .text_size(px(12.))
                                    .text_color(p.text_secondary)
                                    .child(if item.album.is_empty() {
                                        item.artist.clone()
                                    } else {
                                        format!("{} · {}", item.artist, item.album)
                                    }),
                            ),
                    )
                    .child(
                        v_flex()
                            .flex_shrink_0()
                            .items_end()
                            .gap(px(4.))
                            .child(
                                div()
                                    .px(px(9.))
                                    .py(px(3.))
                                    .rounded(px(99.))
                                    .bg(p.surface_elevated)
                                    .text_size(px(11.))
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(badge_color)
                                    .child(badge_text),
                            )
                            .when_some(pct_opt, |el, pct| {
                                let w = (pct.clamp(0.0, 1.0) * 110.0).max(4.0);
                                el.child(
                                    div()
                                        .w(px(110.))
                                        .h(px(4.))
                                        .rounded(px(99.))
                                        .bg(p.surface_elevated)
                                        .overflow_hidden()
                                        .child(div().w(px(w)).h_full().bg(p.accent)),
                                )
                            }),
                    )
                    .child(
                        div()
                            .id(SharedString::from(format!("kp-sing-{}", item.song_key)))
                            .flex_shrink_0()
                            .cursor_pointer()
                            .px(px(14.))
                            .py(px(6.))
                            .rounded(px(99.))
                            .bg(p.accent)
                            .flex()
                            .items_center()
                            .gap(px(5.))
                            .text_size(px(12.))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(p.accent_fg)
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.open_karaoke_for_track(track_sing.clone(), cx);
                            }))
                            .child(Icon::new(IconName::MicVocal).size(px(13.)).text_color(p.accent_fg))
                            .child("开唱"),
                    )
                    .child(
                        div()
                            .id(SharedString::from(format!("kp-rm-{}", item.song_key)))
                            .flex_shrink_0()
                            .cursor_pointer()
                            .size(px(28.))
                            .rounded(px(99.))
                            .hover(move |s| s.bg(p.surface_elevated))
                            .flex()
                            .items_center()
                            .justify_center()
                            .on_click(cx.listener({
                                let title_rm = item.title.clone();
                                move |this, _, _, cx| {
                                    this.request_confirm(
                                        "移出 K 歌歌单",
                                        format!("确定将「{title_rm}」从卡拉 OK 歌单移出吗？"),
                                        "确认移出",
                                        ConfirmAction::RemoveKaraokeItem {
                                            song_key: key_remove.clone(),
                                        },
                                        cx,
                                    );
                                }
                            }))
                            .child(Icon::new(IconName::X).size(px(13.)).text_color(p.text_tertiary)),
                    ),
            );
        }

        v_flex()
            .flex_1()
            .min_h_0()
            .gap(px(14.))
            .child(
                h_flex()
                    .w_full()
                    .items_center()
                    .justify_between()
                    .child(
                        div()
                            .text_size(px(13.))
                            .text_color(p.text_secondary)
                            .child(format!(
                                "共 {} 首 · {} 首伴奏已就绪 · 支持本机 RTX GPU 常驻秒速分离与云端缓存同步",
                                self.karaoke_playlist.len(),
                                ready_count
                            )),
                    )
                    .child(
                        div()
                            .id("kp-sync-retry")
                            .cursor_pointer()
                            .px(px(13.))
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
                                this.sync_and_retry_karaoke_playlist(cx);
                            }))
                            .child(Icon::new(IconName::RefreshCw).size(px(13.)).text_color(p.accent))
                            .child("同步 / 解析未就绪"),
                    ),
            )
            .child(if self.karaoke_playlist.is_empty() {
                v_flex()
                    .flex_1()
                    .w_full()
                    .rounded(px(18.))
                    .bg(p.surface)
                    .border_1()
                    .border_color(p.hairline)
                    .items_center()
                    .justify_center()
                    .gap(px(8.))
                    .child(Icon::new(IconName::MicVocal).size(px(30.)).text_color(p.text_tertiary))
                    .child(
                        div()
                            .text_size(px(15.))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(p.text_primary)
                            .child("卡拉OK歌单还是空的"),
                    )
                    .child(
                        div()
                            .text_size(px(12.5))
                            .text_color(p.text_secondary)
                            .child("在任意歌曲右侧点击麦克风图标即可直接开唱或加入卡拉OK歌单后台排队分离"),
                    )
                    .into_any_element()
            } else {
                div()
                    .id("kp-list-scroll")
                    .flex_1()
                    .min_h_0()
                    .overflow_y_scroll()
                    .child(rows)
                    .into_any_element()
            })
            .into_any_element()
    }

    // -----------------------------------------------------------------------
    // Full-Screen Karaoke Room Overlay (Prepare / Singing / Review)
    // -----------------------------------------------------------------------

    pub(crate) fn render_karaoke_room(&self, p: LxPalette, cx: &mut Context<Self>) -> AnyElement {
        let room = &self.karaoke_room;
        let track = room.track.as_ref();
        let title = track.map(|t| t.title.as_str()).unwrap_or("K 歌房");
        let artist = track.map(|t| t.artist.as_str()).unwrap_or("");

        let bg_primary = if self.library.fluid_ambient_bg {
            rgb(room.ambient.primary_rgb)
        } else {
            rgb(0x10131C)
        };
        let bg_secondary = if self.library.fluid_ambient_bg {
            rgb(room.ambient.secondary_rgb)
        } else {
            rgb(0x090B10)
        };

        let header = h_flex()
            .w_full()
            .px(px(24.))
            .py(px(14.))
            .items_center()
            .justify_between()
            .child(
                h_flex()
                    .items_center()
                    .gap(px(12.))
                    .child(
                        div()
                            .id("kr-exit-btn")
                            .cursor_pointer()
                            .px(px(12.))
                            .py(px(6.))
                            .rounded(px(99.))
                            .bg(rgba(0xFFFFFF18))
                            .hover(|s| s.bg(rgba(0xFFFFFF28)))
                            .flex()
                            .items_center()
                            .gap(px(5.))
                            .text_size(px(12.5))
                            .text_color(rgb(0xFFFFFF))
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.exit_karaoke_room(cx);
                            }))
                            .child(Icon::new(IconName::ChevronLeft).size(px(14.)).text_color(rgb(0xFFFFFF)))
                            .child("退出 K 歌"),
                    )
                    .child(
                        v_flex()
                            .child(
                                div()
                                    .text_size(px(16.))
                                    .font_weight(FontWeight::BOLD)
                                    .text_color(rgb(0xFFFFFF))
                                    .child(title.to_string()),
                            )
                            .child(
                                div()
                                    .text_size(px(12.))
                                    .text_color(rgba(0xFFFFFF99))
                                    .child(artist.to_string()),
                            ),
                    ),
            )
            .child(
                h_flex()
                    .items_center()
                    .gap(px(8.))
                    .when(room.stage == KaraokeStage::Prepare, |el| {
                        let out_label = self.active_output_name();
                        el.child(
                            div()
                                .id("kr-device-btn")
                                .cursor_pointer()
                                .px(px(12.))
                                .py(px(6.))
                                .rounded(px(99.))
                                .bg(rgba(0xFFFFFF18))
                                .border_1()
                                .border_color(rgba(0xFFFFFF2A))
                                .text_size(px(11.5))
                                .text_color(rgb(0xFFFFFF))
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.karaoke_room.show_device_picker =
                                        !this.karaoke_room.show_device_picker;
                                    cx.notify();
                                }))
                                .child(format!("🎧 输出：{out_label}")),
                        )
                    })
                    .when(room.stage == KaraokeStage::Singing, |el| {
                        let mode_label = if room.monitor_enabled {
                            if room.monitor_exclusive {
                                format!("独占极速 · ~{}ms", room.monitor_latency_ms)
                            } else {
                                format!("共享模式 · ~{}ms", room.monitor_latency_ms)
                            }
                        } else {
                            "耳返已关".to_string()
                        };
                        el.when(room.scorer.is_some(), |s_el| {
                            s_el.child(
                                h_flex()
                                    .px(px(12.))
                                    .py(px(5.))
                                    .rounded(px(99.))
                                    .bg(rgba(0x38BDF82E))
                                    .border_1()
                                    .border_color(rgba(0x38BDF866))
                                    .items_center()
                                    .gap(px(8.))
                                    .child(
                                        div()
                                            .text_size(px(14.))
                                            .font_weight(FontWeight::BOLD)
                                            .text_color(rgb(0xFFFFFF))
                                            .child(format!("{:.1} 分", room.current_score)),
                                    )
                                    .child(
                                        div()
                                            .text_size(px(12.))
                                            .font_weight(FontWeight::BOLD)
                                            .text_color(rgb(0x38BDF8))
                                            .child(room.current_grade.clone()),
                                    )
                                    .when(room.current_combo >= 2, |c_el| {
                                        c_el.child(
                                            div()
                                                .text_size(px(11.5))
                                                .text_color(rgb(0xFBBF24))
                                                .child(format!("{} 连击", room.current_combo)),
                                        )
                                    }),
                            )
                        })
                        .when_some(room.latest_line_grade.as_ref(), |g_el, grade| {
                            g_el.child(
                                div()
                                    .px(px(9.))
                                    .py(px(4.))
                                    .rounded(px(99.))
                                    .bg(rgba(0x34D39930))
                                    .text_size(px(12.))
                                    .font_weight(FontWeight::BOLD)
                                    .text_color(rgb(0x34D399))
                                    .child(format!("单句 {grade}")),
                            )
                        })
                        .child(
                            div()
                                .px(px(10.))
                                .py(px(5.))
                                .rounded(px(99.))
                                .bg(rgba(0xFFFFFF18))
                                .text_size(px(11.5))
                                .text_color(rgba(0xFFFFFFCC))
                                .child(mode_label),
                        )
                    }),
            );

        let body: AnyElement = match room.stage {
            KaraokeStage::Prepare => self.render_karaoke_prepare_stage(p, cx),
            KaraokeStage::Singing => self.render_karaoke_singing_stage(cx),
            KaraokeStage::Review => self.render_karaoke_review_stage(cx),
        };

        v_flex()
            .size_full()
            .bg(linear_gradient(
                145.,
                linear_color_stop(bg_primary, 0.),
                linear_color_stop(bg_secondary, 1.),
            ))
            .child(header)
            .child(body)
            .into_any_element()
    }

    fn render_karaoke_prepare_stage(&self, _p: LxPalette, cx: &mut Context<Self>) -> AnyElement {
        let room = &self.karaoke_room;
        let stems_ready = room.stems.is_some();
        let pct = (room.prep_progress.clamp(0.0, 1.0) * 100.0).round() as u32;
        let bar_w = (room.prep_progress.clamp(0.0, 1.0) * 520.0).max(6.0);

        let mut device_panel = v_flex()
            .w_full()
            .p(px(14.))
            .rounded(px(14.))
            .bg(rgba(0x0B0E17CC))
            .border_1()
            .border_color(rgba(0xFFFFFF22))
            .gap(px(10.));
        if room.show_device_picker {
            let mut pb_row = h_flex().flex_wrap().gap(px(6.)).child(
                div()
                    .id("kr-pb-def")
                    .cursor_pointer()
                    .px(px(10.))
                    .py(px(4.))
                    .rounded(px(99.))
                    .bg(if room.selected_playback_index < 0 {
                        rgb(0x38BDF8)
                    } else {
                        rgba(0xFFFFFF14).into()
                    })
                    .text_size(px(11.5))
                    .text_color(if room.selected_playback_index < 0 {
                        rgb(0x04141F)
                    } else {
                        rgb(0xFFFFFF)
                    })
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.karaoke_room.selected_playback_index = -1;
                        cx.notify();
                    }))
                    .child("跟随系统默认"),
            );
            for dev in &room.playback_devices {
                let active = room.selected_playback_index == dev.index;
                let idx = dev.index;
                pb_row = pb_row.child(
                    div()
                        .id(SharedString::from(format!("kr-pb-{idx}")))
                        .cursor_pointer()
                        .px(px(10.))
                        .py(px(4.))
                        .rounded(px(99.))
                        .bg(if active {
                            rgb(0x38BDF8)
                        } else {
                            rgba(0xFFFFFF14).into()
                        })
                        .text_size(px(11.5))
                        .text_color(if active {
                            rgb(0x04141F)
                        } else {
                            rgb(0xFFFFFF)
                        })
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.karaoke_room.selected_playback_index = idx;
                            cx.notify();
                        }))
                        .child(dev.name.clone()),
                );
            }

            let mut cap_row = h_flex().flex_wrap().gap(px(6.)).child(
                div()
                    .id("kr-cap-def")
                    .cursor_pointer()
                    .px(px(10.))
                    .py(px(4.))
                    .rounded(px(99.))
                    .bg(if room.selected_capture_index < 0 {
                        rgb(0x38BDF8)
                    } else {
                        rgba(0xFFFFFF14).into()
                    })
                    .text_size(px(11.5))
                    .text_color(if room.selected_capture_index < 0 {
                        rgb(0x04141F)
                    } else {
                        rgb(0xFFFFFF)
                    })
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.karaoke_room.selected_capture_index = -1;
                        cx.notify();
                    }))
                    .child("跟随系统默认"),
            );
            for dev in &room.capture_devices {
                let active = room.selected_capture_index == dev.index;
                let idx = dev.index;
                cap_row = cap_row.child(
                    div()
                        .id(SharedString::from(format!("kr-cap-{idx}")))
                        .cursor_pointer()
                        .px(px(10.))
                        .py(px(4.))
                        .rounded(px(99.))
                        .bg(if active {
                            rgb(0x38BDF8)
                        } else {
                            rgba(0xFFFFFF14).into()
                        })
                        .text_size(px(11.5))
                        .text_color(if active {
                            rgb(0x04141F)
                        } else {
                            rgb(0xFFFFFF)
                        })
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.karaoke_room.selected_capture_index = idx;
                            cx.notify();
                        }))
                        .child(dev.name.clone()),
                );
            }
            device_panel = device_panel
                .child(div().text_size(px(12.)).text_color(rgba(0xFFFFFF99)).child("播放输出设备"))
                .child(pb_row)
                .child(div().text_size(px(12.)).text_color(rgba(0xFFFFFF99)).child("麦克风输入设备"))
                .child(cap_row);
        }

        let mut records_list = v_flex().gap(px(6.));
        for rec in room.song_records.iter().take(6) {
            let rid_del = rec.record_id.clone();
            records_list = records_list.child(
                h_flex()
                    .w_full()
                    .px(px(12.))
                    .py(px(8.))
                    .rounded(px(10.))
                    .bg(rgba(0xFFFFFF10))
                    .items_center()
                    .justify_between()
                    .child(
                        h_flex()
                            .items_center()
                            .gap(px(10.))
                            .child(
                                div()
                                    .px(px(8.))
                                    .py(px(2.))
                                    .rounded(px(6.))
                                    .bg(rgba(0x38BDF833))
                                    .text_size(px(12.))
                                    .font_weight(FontWeight::BOLD)
                                    .text_color(rgb(0x38BDF8))
                                    .child(rec.grade.clone()),
                            )
                            .child(
                                div()
                                    .text_size(px(13.))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(rgb(0xFFFFFF))
                                    .child(format!(
                                        "{:.1} 分（音准 {:.0} · 节奏 {:.0}）",
                                        rec.total_score, rec.pitch_score, rec.rhythm_score
                                    )),
                            ),
                    )
                    .child(
                        div()
                            .id(SharedString::from(format!("kr-del-rec-{}", rec.record_id)))
                            .cursor_pointer()
                            .size(px(24.))
                            .rounded(px(99.))
                            .hover(|s| s.bg(rgba(0xFFFFFF1F)))
                            .flex()
                            .items_center()
                            .justify_center()
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.request_confirm(
                                    "删除录唱记录",
                                    "确定永久删除这条录唱作品记录吗？此操作无法撤销。",
                                    "确认删除",
                                    ConfirmAction::DeleteKaraokeRecord {
                                        record_id: rid_del.clone(),
                                    },
                                    cx,
                                );
                            }))
                            .child(Icon::new(IconName::X).size(px(12.)).text_color(rgba(0xFFFFFF99))),
                    ),
            );
        }

        div()
            .id("kr-prepare-scroll")
            .flex_1()
            .min_h_0()
            .w_full()
            .overflow_y_scroll()
            .p(px(24.))
            .child(
                v_flex()
                    .w_full()
                    .max_w(px(680.))
                    .mx_auto()
                    .gap(px(16.))
                    .when(room.show_device_picker, |el| el.child(device_panel))
                    // Two-mode selector cards
                    .child(
                        h_flex()
                            .w_full()
                            .gap(px(12.))
                            .child(
                                v_flex()
                                    .id("kr-mode-ai")
                                    .flex_1()
                                    .p(px(14.))
                                    .rounded(px(14.))
                                    .cursor_pointer()
                                    .bg(if room.mode == KaraokeMode::AiFull {
                                        rgba(0x38BDF82A)
                                    } else {
                                        rgba(0xFFFFFF10)
                                    })
                                    .border_1()
                                    .border_color(if room.mode == KaraokeMode::AiFull {
                                        rgb(0x38BDF8).into()
                                    } else {
                                        rgba(0xFFFFFF20)
                                    })
                                    .gap(px(4.))
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        if this.karaoke_room.preparing { return; }
                                        this.karaoke_room.stems = None;
                                        this.karaoke_room.mode = KaraokeMode::AiFull;
                                        this.karaoke_room.prep_error = None;
                                        cx.notify();
                                    }))
                                    .child(
                                        div()
                                            .text_size(px(14.))
                                            .font_weight(FontWeight::BOLD)
                                            .text_color(rgb(0xFFFFFF))
                                            .child("✨ AI 完整 K 歌（打分版）"),
                                    )
                                    .child(
                                        div()
                                            .text_size(px(11.5))
                                            .text_color(rgba(0xFFFFFF99))
                                            .child("AI 精准人声分离 · 平稳音高轨 · 实时音准打分"),
                                    ),
                            )
                            .child(
                                v_flex()
                                    .id("kr-mode-fast")
                                    .flex_1()
                                    .p(px(14.))
                                    .rounded(px(14.))
                                    .cursor_pointer()
                                    .bg(if room.mode == KaraokeMode::LocalFast {
                                        rgba(0x38BDF82A)
                                    } else {
                                        rgba(0xFFFFFF10)
                                    })
                                    .border_1()
                                    .border_color(if room.mode == KaraokeMode::LocalFast {
                                        rgb(0x38BDF8).into()
                                    } else {
                                        rgba(0xFFFFFF20)
                                    })
                                    .gap(px(4.))
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        if this.karaoke_room.preparing { return; }
                                        this.karaoke_room.stems = None;
                                        this.karaoke_room.mode = KaraokeMode::LocalFast;
                                        this.karaoke_room.prep_error = None;
                                        cx.notify();
                                    }))
                                    .child(
                                        div()
                                            .text_size(px(14.))
                                            .font_weight(FontWeight::BOLD)
                                            .text_color(rgb(0xFFFFFF))
                                            .child("🎵 本地极速伴奏（清唱版）"),
                                    )
                                    .child(
                                        div()
                                            .text_size(px(11.5))
                                            .text_color(rgba(0xFFFFFF99))
                                            .child("免等待 · 1 秒出声 · 仅伴奏与同步歌词"),
                                    ),
                            ),
                    )
                    // Inline AI engine & dual model picker (when AI_FULL)
                    .when(room.mode == KaraokeMode::AiFull, |el| {
                        el.child(
                            v_flex()
                                .w_full()
                                .p(px(14.))
                                .rounded(px(14.))
                                .bg(rgba(0xFFFFFF10))
                                .border_1()
                                .border_color(rgba(0xFFFFFF1E))
                                .gap(px(10.))
                                .child(
                                    h_flex()
                                        .items_center()
                                        .gap(px(8.))
                                        .child(
                                            div()
                                                .text_size(px(12.))
                                                .text_color(rgba(0xFFFFFF99))
                                                .child("分离引擎"),
                                        )
                                        .child(
                                            div()
                                                .id("kr-eng-local")
                                                .cursor_pointer()
                                                .px(px(10.))
                                                .py(px(4.))
                                                .rounded(px(99.))
                                                .bg(if room.use_local_ai {
                                                    rgb(0x38BDF8)
                                                } else {
                                                    rgba(0xFFFFFF16).into()
                                                })
                                                .text_size(px(11.5))
                                                .font_weight(FontWeight::SEMIBOLD)
                                                .text_color(if room.use_local_ai {
                                                    rgb(0x04141F)
                                                } else {
                                                    rgb(0xFFFFFF)
                                                })
                                                .on_click(cx.listener(|this, _, _, cx| {
                                                    if this.karaoke_room.preparing { return; }
                                                    this.karaoke_room.stems = None;
                                                    this.karaoke_room.use_local_ai = true;
                                                    cx.notify();
                                                }))
                                                .child("🖥️ 本机 GPU AI"),
                                        )
                                        .child(
                                            div()
                                                .id("kr-eng-cloud")
                                                .cursor_pointer()
                                                .px(px(10.))
                                                .py(px(4.))
                                                .rounded(px(99.))
                                                .bg(if !room.use_local_ai {
                                                    rgb(0x38BDF8)
                                                } else {
                                                    rgba(0xFFFFFF16).into()
                                                })
                                                .text_size(px(11.5))
                                                .font_weight(FontWeight::SEMIBOLD)
                                                .text_color(if !room.use_local_ai {
                                                    rgb(0x04141F)
                                                } else {
                                                    rgb(0xFFFFFF)
                                                })
                                                .on_click(cx.listener(|this, _, _, cx| {
                                                    if this.karaoke_room.preparing { return; }
                                                    this.karaoke_room.stems = None;
                                                    this.karaoke_room.use_local_ai = false;
                                                    cx.notify();
                                                }))
                                                .child("☁️ 服务端 AI"),
                                        ),
                                )
                                .when(room.use_local_ai, |m_el| {
                                    m_el.child(
                                        h_flex()
                                            .flex_wrap()
                                            .items_center()
                                            .gap(px(8.))
                                            .child(
                                                div()
                                                    .text_size(px(12.))
                                                    .text_color(rgba(0xFFFFFF99))
                                                    .child("GPU 模型"),
                                            )
                                            .child(
                                                div()
                                                    .id("kr-model-hyper")
                                                    .cursor_pointer()
                                                    .px(px(10.))
                                                    .py(px(4.))
                                                    .rounded(px(99.))
                                                    .bg(if room.pymss_model
                                                        == KaraokePymssModel::BsRoformerHyperAceV2
                                                    {
                                                        rgba(0x38BDF844)
                                                    } else {
                                                        rgba(0xFFFFFF14)
                                                    })
                                                    .text_size(px(11.5))
                                                    .text_color(rgb(0xFFFFFF))
                                                    .on_click(cx.listener(|this, _, _, cx| {
                                                        if this.karaoke_room.preparing { return; }
                                                        this.karaoke_room.stems = None;
                                                        this.karaoke_room.pymss_model =
                                                            KaraokePymssModel::BsRoformerHyperAceV2;
                                                        cx.notify();
                                                    }))
                                                    .child(
                                                        KaraokePymssModel::BsRoformerHyperAceV2
                                                            .label(),
                                                    ),
                                            )
                                            .child(
                                                div()
                                                    .id("kr-model-kara2")
                                                    .cursor_pointer()
                                                    .px(px(10.))
                                                    .py(px(4.))
                                                    .rounded(px(99.))
                                                    .bg(if room.pymss_model
                                                        == KaraokePymssModel::DualityKara2
                                                    {
                                                        rgba(0x38BDF844)
                                                    } else {
                                                        rgba(0xFFFFFF14)
                                                    })
                                                    .text_size(px(11.5))
                                                    .text_color(rgb(0xFFFFFF))
                                                    .on_click(cx.listener(|this, _, _, cx| {
                                                        if this.karaoke_room.preparing { return; }
                                                        this.karaoke_room.stems = None;
                                                        this.karaoke_room.pymss_model =
                                                            KaraokePymssModel::DualityKara2;
                                                        cx.notify();
                                                    }))
                                                    .child(KaraokePymssModel::DualityKara2.label()),
                                            ),
                                    )
                                }),
                        )
                    })
                    // Prep progress & primary CTA card
                    .child(
                        v_flex()
                            .w_full()
                            .p(px(18.))
                            .rounded(px(16.))
                            .bg(rgba(0xFFFFFF12))
                            .border_1()
                            .border_color(rgba(0xFFFFFF24))
                            .gap(px(12.))
                            .child(
                                h_flex()
                                    .justify_between()
                                    .child(
                                        div()
                                            .text_size(px(13.))
                                            .text_color(rgb(0xFFFFFF))
                                            .child(if room.prep_message.is_empty() {
                                                "点击下方按钮准备伴奏并开始演唱".to_string()
                                            } else {
                                                room.prep_message.clone()
                                            }),
                                    )
                                    .when(room.preparing || stems_ready, |el| {
                                        el.child(
                                            div()
                                                .text_size(px(12.5))
                                                .font_weight(FontWeight::BOLD)
                                                .text_color(rgb(0x38BDF8))
                                                .child(format!("{pct}%")),
                                        )
                                    }),
                            )
                            .when(room.preparing || stems_ready, |el| {
                                el.child(
                                    div()
                                        .w(px(520.))
                                        .h(px(6.))
                                        .rounded(px(99.))
                                        .bg(rgba(0xFFFFFF1E))
                                        .overflow_hidden()
                                        .child(
                                            div()
                                                .w(px(bar_w))
                                                .h_full()
                                                .bg(if stems_ready {
                                                    rgb(0x34D399)
                                                } else {
                                                    rgb(0x38BDF8)
                                                }),
                                        ),
                                )
                            })
                            .when_some(room.prep_error.as_ref(), |el, err| {
                                el.child(
                                    div()
                                        .text_size(px(12.))
                                        .text_color(rgb(0xFB7185))
                                        .child(err.clone()),
                                )
                            })
                            .child(
                                h_flex()
                                    .items_center()
                                    .gap(px(10.))
                                    .child(if stems_ready {
                                        div()
                                            .id("kr-start-sing")
                                            .cursor_pointer()
                                            .px(px(24.))
                                            .py(px(10.))
                                            .rounded(px(99.))
                                            .bg(rgb(0x34D399))
                                            .flex()
                                            .items_center()
                                            .gap(px(8.))
                                            .text_size(px(14.))
                                            .font_weight(FontWeight::BOLD)
                                            .text_color(rgb(0x04141F))
                                            .on_click(cx.listener(|this, _, _, cx| {
                                                this.begin_singing(cx);
                                            }))
                                            .child(
                                                Icon::new(IconName::MicVocal)
                                                    .size(px(16.))
                                                    .text_color(rgb(0x04141F)),
                                            )
                                            .child("开始演唱")
                                            .into_any_element()
                                    } else {
                                        div()
                                            .id("kr-start-prep")
                                            .cursor_pointer()
                                            .px(px(22.))
                                            .py(px(10.))
                                            .rounded(px(99.))
                                            .bg(rgb(0x38BDF8))
                                            .text_size(px(13.5))
                                            .font_weight(FontWeight::BOLD)
                                            .text_color(rgb(0x04141F))
                                            .on_click(cx.listener(|this, _, _, cx| {
                                                this.start_karaoke_prep(false, cx);
                                            }))
                                            .child(if room.preparing {
                                                "正在准备伴奏…"
                                            } else {
                                                "准备伴奏"
                                            })
                                            .into_any_element()
                                    })
                                    .when(stems_ready && room.mode == KaraokeMode::AiFull, |el| {
                                        el.child(
                                            div()
                                                .id("kr-force-regen")
                                                .cursor_pointer()
                                                .px(px(14.))
                                                .py(px(9.))
                                                .rounded(px(99.))
                                                .bg(rgba(0xFFFFFF18))
                                                .border_1()
                                                .border_color(rgba(0xFFFFFF2C))
                                                .text_size(px(12.5))
                                                .text_color(rgb(0xFFFFFF))
                                                .on_click(cx.listener(|this, _, _, cx| {
                                                    this.start_karaoke_prep(true, cx);
                                                }))
                                                .child("强制重新分离"),
                                        )
                                    }),
                            ),
                    )
                    // Song history records
                    .child(
                        v_flex()
                            .w_full()
                            .p(px(16.))
                            .rounded(px(16.))
                            .bg(rgba(0xFFFFFF0D))
                            .border_1()
                            .border_color(rgba(0xFFFFFF18))
                            .gap(px(8.))
                            .child(
                                div()
                                    .text_size(px(13.))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(rgb(0xFFFFFF))
                                    .child(format!("本曲 K 歌记录 ({})", room.song_records.len())),
                            )
                            .child(if room.song_records.is_empty() {
                                div()
                                    .text_size(px(12.))
                                    .text_color(rgba(0xFFFFFF77))
                                    .child("还没有演唱记录，唱完保存后将展示在这里")
                                    .into_any_element()
                            } else {
                                records_list.into_any_element()
                            }),
                    ),
            )
            .into_any_element()
    }

    /// frame-driven native GPUI GPU-accelerated vector pitch canvas.
    fn render_pitch_canvas(&self) -> AnyElement {
        let room = &self.karaoke_room;
        let pos_ms = room.sing_position_ms;
        let pitch_shift = room.pitch_semitones as f32;
        let bars: Vec<PitchBar> = room
            .stems
            .as_ref()
            .map(|s| s.pitch_track.bars.clone())
            .unwrap_or_default();
        let trail: Vec<PitchTrailSample> = room.pitch_trail.iter().cloned().collect();

        let win_before_ms = 1800.0f32;
        let win_after_ms = 3600.0f32;
        let win_total_ms = win_before_ms + win_after_ms;

        // Compute dynamic MIDI range around visible bars
        let mut min_midi = 48.0f32;
        let mut max_midi = 76.0f32;
        let visible_midis: Vec<f32> = bars
            .iter()
            .filter(|b| {
                (b.end_ms as f32) >= (pos_ms as f32 - win_before_ms)
                    && (b.start_ms as f32) <= (pos_ms as f32 + win_after_ms)
            })
            .map(|b| b.midi + pitch_shift)
            .collect();
        if !visible_midis.is_empty() {
            let lo = visible_midis.iter().copied().fold(f32::INFINITY, f32::min);
            let hi = visible_midis.iter().copied().fold(f32::NEG_INFINITY, f32::max);
            min_midi = (lo - 5.0).min(hi - 16.0);
            max_midi = (hi + 5.0).max(min_midi + 18.0);
        }

        div()
            .w_full()
            .h(px(148.))
            .rounded(px(16.))
            .bg(rgba(0x06080E99))
            .border_1()
            .border_color(rgba(0xFFFFFF1A))
            .overflow_hidden()
            .child(
                canvas(
                    move |_bounds, _window, _cx| (),
                    move |bounds: Bounds<Pixels>, _, window, _cx| {
                        let w = f32::from(bounds.size.width).max(1.0);
                        let h = f32::from(bounds.size.height).max(1.0);
                        let x0 = f32::from(bounds.origin.x);
                        let y0 = f32::from(bounds.origin.y);
                        let span_midi = (max_midi - min_midi).max(12.0);
                        let time_to_x = |t_ms: f32| -> f32 {
                            x0 + ((t_ms - (pos_ms as f32 - win_before_ms)) / win_total_ms) * w
                        };
                        let midi_to_y = |m: f32| -> f32 {
                            let norm = ((m - min_midi) / span_midi).clamp(0.04, 0.96);
                            y0 + (1.0 - norm) * h
                        };

                        // Horizontal subtle pitch grid lines
                        for step in 1..5 {
                            let gy = y0 + (step as f32 / 5.0) * h;
                            window.paint_quad(fill(
                                Bounds::new(point(px(x0), px(gy)), size(px(w), px(1.0))),
                                rgba(0xFFFFFF0D),
                            ));
                        }

                        // Target musical note bars
                        for bar in &bars {
                            let bx1 = time_to_x(bar.start_ms as f32);
                            let bx2 = time_to_x(bar.end_ms as f32);
                            if bx2 < x0 || bx1 > x0 + w {
                                continue;
                            }
                            let clamped_x1 = bx1.max(x0);
                            let clamped_x2 = bx2.min(x0 + w);
                            let bw = (clamped_x2 - clamped_x1).max(3.0);
                            let by = midi_to_y(bar.midi + pitch_shift) - 5.0;
                            let passed = bar.end_ms <= pos_ms;
                            let active = bar.start_ms <= pos_ms && bar.end_ms >= pos_ms;
                            let color = if active {
                                rgba(0x38BDF8EE)
                            } else if passed {
                                rgba(0x34D39988)
                            } else {
                                rgba(0xFFFFFF44)
                            };
                            window.paint_quad(
                                fill(
                                    Bounds::new(point(px(clamped_x1), px(by)), size(px(bw), px(10.0))),
                                    color,
                                )
                                .corner_radii(px(5.0)),
                            );
                        }

                        // User live pitch trail dots
                        for pt in &trail {
                            let px_x = time_to_x(pt.position_ms as f32);
                            if px_x < x0 || px_x > x0 + w {
                                continue;
                            }
                            let px_y = midi_to_y(pt.midi) - 3.5;
                            let color = match pt.verdict {
                                PitchVerdict::Perfect => rgb(0x34D399),
                                PitchVerdict::Good => rgb(0xFBBF24),
                                PitchVerdict::Miss => rgb(0xFB7185),
                            };
                            window.paint_quad(
                                fill(
                                    Bounds::new(point(px(px_x - 3.0), px(px_y)), size(px(6.0), px(7.0))),
                                    color,
                                )
                                .corner_radii(px(3.5)),
                            );
                        }

                        // Playhead vertical cursor at current playback time
                        let cursor_x = time_to_x(pos_ms as f32);
                        window.paint_quad(fill(
                            Bounds::new(point(px(cursor_x - 1.0), px(y0)), size(px(2.0), px(h))),
                            rgba(0x38BDF8DD),
                        ));
                    },
                )
                .size_full(),
            )
            .into_any_element()
    }

    fn render_karaoke_singing_stage(&self, cx: &mut Context<Self>) -> AnyElement {
        let room = &self.karaoke_room;
        let display_pos = (room.sing_position_ms as i64 - room.lyric_offset_ms).max(0) as u64;
        let first_line_ms = room.lyrics.lines.first().map(|l| l.time_ms).unwrap_or(0);
        let until_first = first_line_ms.saturating_sub(display_pos);

        // Sliding lyric lines (clickable to rewind & re-record!)
        let active_idx = room.lyrics.active_index_at(display_pos);
        let mut lyrics_col = v_flex()
            .flex_1()
            .w_full()
            .items_center()
            .justify_center()
            .gap(px(14.));
        if room.lyrics.lines.is_empty() {
            lyrics_col = lyrics_col.child(
                div()
                    .text_size(px(17.))
                    .text_color(rgba(0xFFFFFF99))
                    .child("暂无同步歌词 · 请跟随伴奏自由演唱"),
            );
        } else {
            let center = active_idx.unwrap_or(0);
            let start = center.saturating_sub(2);
            let end = (start + 6).min(room.lyrics.lines.len());
            let start = end.saturating_sub(6);
            for idx in start..end {
                let line = &room.lyrics.lines[idx];
                let is_active = active_idx == Some(idx);
                let time_ms = line.time_ms;
                let line_el: AnyElement = if is_active && !line.words.is_empty() {
                    let mut w_row = h_flex().flex_wrap().justify_center().items_baseline();
                    for w in &line.words {
                        let lit = display_pos >= w.start_ms;
                        w_row = w_row.child(
                            div()
                                .text_size(px(27.))
                                .font_weight(FontWeight::BOLD)
                                .text_color(if lit { rgb(0x38BDF8) } else { rgba(0xFFFFFF77) })
                                .child(w.text.clone()),
                        );
                    }
                    w_row.into_any_element()
                } else {
                    div()
                        .text_size(if is_active { px(27.) } else { px(18.) })
                        .font_weight(if is_active {
                            FontWeight::BOLD
                        } else {
                            FontWeight::MEDIUM
                        })
                        .text_color(if is_active {
                            rgb(0xFFFFFF)
                        } else {
                            rgba(0xFFFFFF66)
                        })
                        .child(line.text.clone())
                        .into_any_element()
                };

                lyrics_col = lyrics_col.child(
                    v_flex()
                        .id(SharedString::from(format!("kr-lrc-{idx}")))
                        .cursor_pointer()
                        .px(px(16.))
                        .py(px(5.))
                        .rounded(px(12.))
                        .hover(|s| s.bg(rgba(0xFFFFFF12)))
                        .items_center()
                        .gap(px(3.))
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.rerecord_from_lyric_line(time_ms, cx);
                        }))
                        .child(line_el)
                        .when(self.library.show_translation_lyrics, |el| {
                            el.when_some(line.translation.as_ref(), |el, tr| {
                                el.child(
                                    div()
                                        .text_size(px(13.))
                                        .text_color(rgba(0xFFFFFF88))
                                        .child(tr.clone()),
                                )
                            })
                        }),
                );
            }
        }

        // Ear-monitor preset pills
        let mut mon_presets = h_flex().items_center().gap(px(4.));
        for preset in [
            MonitorPreset::Dry,
            MonitorPreset::Ktv,
            MonitorPreset::Studio,
            MonitorPreset::Hall,
        ] {
            let active = room.monitor_preset == preset;
            mon_presets = mon_presets.child(
                div()
                    .id(SharedString::from(format!("kr-mp-{preset:?}")))
                    .cursor_pointer()
                    .px(px(9.))
                    .py(px(4.))
                    .rounded(px(99.))
                    .bg(if active {
                        rgb(0x38BDF8)
                    } else {
                        rgba(0xFFFFFF16).into()
                    })
                    .text_size(px(11.))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(if active {
                        rgb(0x04141F)
                    } else {
                        rgb(0xFFFFFF)
                    })
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.karaoke_room.monitor_preset = preset;
                        this.apply_karaoke_monitor();
                        cx.notify();
                    }))
                    .child(preset.label()),
            );
        }

        let mon_pct = (room.monitor_gain * 100.0).round() as u32;
        let pitch_label = if room.pitch_semitones == 0 {
            "原调".to_string()
        } else if room.pitch_semitones > 0 {
            format!("+{} 半音", room.pitch_semitones)
        } else {
            format!("{} 半音", room.pitch_semitones)
        };

        v_flex()
            .flex_1()
            .min_h_0()
            .w_full()
            .px(px(28.))
            .pb(px(20.))
            .gap(px(14.))
            .when(room.scorer.is_some(), |el| el.child(self.render_pitch_canvas()))
            // Intro countdown / skip intro button
            .when(until_first > 0 && until_first <= 3000, |el| {
                let sec = ((until_first + 999) / 1000).clamp(1, 3);
                el.child(
                    h_flex().w_full().justify_center().child(
                        div()
                            .px(px(16.))
                            .py(px(5.))
                            .rounded(px(99.))
                            .bg(rgba(0x38BDF833))
                            .text_size(px(15.))
                            .font_weight(FontWeight::BOLD)
                            .text_color(rgb(0x38BDF8))
                            .child(format!("准备开唱 · {sec}")),
                    ),
                )
            })
            .when(until_first > 5000, |el| {
                el.child(
                    h_flex().w_full().justify_center().child(
                        div()
                            .id("kr-skip-intro")
                            .cursor_pointer()
                            .px(px(14.))
                            .py(px(5.))
                            .rounded(px(99.))
                            .bg(rgba(0xFFFFFF1C))
                            .hover(|s| s.bg(rgba(0xFFFFFF2E)))
                            .text_size(px(12.))
                            .text_color(rgb(0xFFFFFF))
                            .on_click(cx.listener(move |this, _, _, cx| {
                                let target =
                                    (first_line_ms as i64 + this.karaoke_room.lyric_offset_ms - 1200)
                                        .max(0) as u64;
                                if let Some(s) = this.karaoke_room.session.as_ref() {
                                    let _ = s.seek_ms(target as i64);
                                }
                                cx.notify();
                            }))
                            .child("跳过前奏 →"),
                    ),
                )
            })
            .child(lyrics_col)
            // Pro Mixer & Ear-Monitor Dock
            .child(
                v_flex()
                    .w_full()
                    .p(px(14.))
                    .rounded(px(16.))
                    .bg(rgba(0x0B0E17CC))
                    .border_1()
                    .border_color(rgba(0xFFFFFF1E))
                    .gap(px(10.))
                    .child(
                        h_flex()
                            .w_full()
                            .items_center()
                            .justify_between()
                            .gap(px(10.))
                            // Guide / Accompaniment quick toggles
                            .child(
                                h_flex()
                                    .items_center()
                                    .gap(px(6.))
                                    .child(
                                        div()
                                            .text_size(px(11.5))
                                            .text_color(rgba(0xFFFFFF88))
                                            .child("导唱"),
                                    )
                                    .child(
                                        div()
                                            .id("kr-voc-0")
                                            .cursor_pointer()
                                            .px(px(9.))
                                            .py(px(4.))
                                            .rounded(px(99.))
                                            .bg(if room.voc_gain < 0.05 {
                                                rgb(0x38BDF8)
                                            } else {
                                                rgba(0xFFFFFF16).into()
                                            })
                                            .text_size(px(11.))
                                            .text_color(if room.voc_gain < 0.05 {
                                                rgb(0x04141F)
                                            } else {
                                                rgb(0xFFFFFF)
                                            })
                                            .on_click(cx.listener(|this, _, _, cx| {
                                                this.karaoke_room.voc_gain = 0.0;
                                                if let Some(s) = this.karaoke_room.session.as_ref() {
                                                    s.set_gains(this.karaoke_room.acc_gain, 0.0);
                                                }
                                                cx.notify();
                                            }))
                                            .child("纯伴奏"),
                                    )
                                    .child(
                                        div()
                                            .id("kr-voc-25")
                                            .cursor_pointer()
                                            .px(px(9.))
                                            .py(px(4.))
                                            .rounded(px(99.))
                                            .bg(if (room.voc_gain - 0.25).abs() < 0.1 {
                                                rgb(0x38BDF8)
                                            } else {
                                                rgba(0xFFFFFF16).into()
                                            })
                                            .text_size(px(11.))
                                            .text_color(if (room.voc_gain - 0.25).abs() < 0.1 {
                                                rgb(0x04141F)
                                            } else {
                                                rgb(0xFFFFFF)
                                            })
                                            .on_click(cx.listener(|this, _, _, cx| {
                                                this.karaoke_room.voc_gain = 0.25;
                                                if let Some(s) = this.karaoke_room.session.as_ref() {
                                                    s.set_gains(this.karaoke_room.acc_gain, 0.25);
                                                }
                                                cx.notify();
                                            }))
                                            .child("导唱 25%"),
                                    )
                                    .child(
                                        div()
                                            .id("kr-voc-100")
                                            .cursor_pointer()
                                            .px(px(9.))
                                            .py(px(4.))
                                            .rounded(px(99.))
                                            .bg(if room.voc_gain > 0.8 {
                                                rgb(0x38BDF8)
                                            } else {
                                                rgba(0xFFFFFF16).into()
                                            })
                                            .text_size(px(11.))
                                            .text_color(if room.voc_gain > 0.8 {
                                                rgb(0x04141F)
                                            } else {
                                                rgb(0xFFFFFF)
                                            })
                                            .on_click(cx.listener(|this, _, _, cx| {
                                                this.karaoke_room.voc_gain = 1.0;
                                                if let Some(s) = this.karaoke_room.session.as_ref() {
                                                    s.set_gains(this.karaoke_room.acc_gain, 1.0);
                                                }
                                                cx.notify();
                                            }))
                                            .child("原唱"),
                                    ),
                            )
                            // Real-time ±6 semitone pitch shift
                            .child(
                                h_flex()
                                    .items_center()
                                    .gap(px(5.))
                                    .child(
                                        div()
                                            .text_size(px(11.5))
                                            .text_color(rgba(0xFFFFFF88))
                                            .child("升降调"),
                                    )
                                    .child(
                                        div()
                                            .id("kr-key-down")
                                            .cursor_pointer()
                                            .size(px(26.))
                                            .rounded(px(99.))
                                            .bg(rgba(0xFFFFFF18))
                                            .flex()
                                            .items_center()
                                            .justify_center()
                                            .text_size(px(13.))
                                            .text_color(rgb(0xFFFFFF))
                                            .on_click(cx.listener(|this, _, _, cx| {
                                                let next = (this.karaoke_room.pitch_semitones - 1).clamp(-6, 6);
                                                this.karaoke_room.pitch_semitones = next;
                                                if let Some(s) = this.karaoke_room.session.as_ref() {
                                                    s.set_pitch_shift(next as f32);
                                                }
                                                if let Some(sc) = this.karaoke_room.scorer.as_mut() {
                                                    sc.set_semitone_offset(next);
                                                }
                                                cx.notify();
                                            }))
                                            .child("−"),
                                    )
                                    .child(
                                        div()
                                            .id("kr-key-reset")
                                            .cursor_pointer()
                                            .px(px(9.))
                                            .py(px(3.))
                                            .rounded(px(99.))
                                            .bg(rgba(0x38BDF824))
                                            .text_size(px(11.5))
                                            .font_weight(FontWeight::SEMIBOLD)
                                            .text_color(rgb(0x38BDF8))
                                            .on_click(cx.listener(|this, _, _, cx| {
                                                this.karaoke_room.pitch_semitones = 0;
                                                if let Some(s) = this.karaoke_room.session.as_ref() {
                                                    s.set_pitch_shift(0.0);
                                                }
                                                if let Some(sc) = this.karaoke_room.scorer.as_mut() {
                                                    sc.set_semitone_offset(0);
                                                }
                                                cx.notify();
                                            }))
                                            .child(pitch_label),
                                    )
                                    .child(
                                        div()
                                            .id("kr-key-up")
                                            .cursor_pointer()
                                            .size(px(26.))
                                            .rounded(px(99.))
                                            .bg(rgba(0xFFFFFF18))
                                            .flex()
                                            .items_center()
                                            .justify_center()
                                            .text_size(px(13.))
                                            .text_color(rgb(0xFFFFFF))
                                            .on_click(cx.listener(|this, _, _, cx| {
                                                let next = (this.karaoke_room.pitch_semitones + 1).clamp(-6, 6);
                                                this.karaoke_room.pitch_semitones = next;
                                                if let Some(s) = this.karaoke_room.session.as_ref() {
                                                    s.set_pitch_shift(next as f32);
                                                }
                                                if let Some(sc) = this.karaoke_room.scorer.as_mut() {
                                                    sc.set_semitone_offset(next);
                                                }
                                                cx.notify();
                                            }))
                                            .child("+"),
                                    ),
                            )
                            // Transport: Play/Pause, Restart, Finish to Review
                            .child(
                                h_flex()
                                    .items_center()
                                    .gap(px(8.))
                                    .child(
                                        div()
                                            .text_size(px(11.5))
                                            .text_color(rgba(0xFFFFFF88))
                                            .child(format!(
                                                "{} / {}",
                                                Track::format_duration(room.sing_position_ms),
                                                Track::format_duration(room.sing_duration_ms)
                                            )),
                                    )
                                    .child(
                                        div()
                                            .id("kr-sing-toggle")
                                            .cursor_pointer()
                                            .px(px(12.))
                                            .py(px(6.))
                                            .rounded(px(99.))
                                            .bg(rgba(0xFFFFFF20))
                                            .text_size(px(12.))
                                            .text_color(rgb(0xFFFFFF))
                                            .on_click(cx.listener(|this, _, _, cx| {
                                                if let Some(s) = this.karaoke_room.session.as_ref() {
                                                    if s.is_playing() {
                                                        s.pause();
                                                    } else {
                                                        let _ = s.play();
                                                    }
                                                    this.karaoke_room.sing_is_playing = s.is_playing();
                                                }
                                                cx.notify();
                                            }))
                                            .child(if room.sing_is_playing { "暂停" } else { "继续" }),
                                    )
                                    .child(
                                        div()
                                            .id("kr-sing-restart")
                                            .cursor_pointer()
                                            .px(px(11.))
                                            .py(px(6.))
                                            .rounded(px(99.))
                                            .bg(rgba(0xFFFFFF14))
                                            .text_size(px(12.))
                                            .text_color(rgba(0xFFFFFFCC))
                                            .on_click(cx.listener(|this, _, _, cx| {
                                                this.begin_singing(cx);
                                            }))
                                            .child("重唱"),
                                    )
                                    .child(
                                        div()
                                            .id("kr-sing-finish")
                                            .cursor_pointer()
                                            .px(px(14.))
                                            .py(px(6.))
                                            .rounded(px(99.))
                                            .bg(rgb(0x34D399))
                                            .text_size(px(12.))
                                            .font_weight(FontWeight::BOLD)
                                            .text_color(rgb(0x04141F))
                                            .on_click(cx.listener(|this, _, _, cx| {
                                                this.finish_singing_to_review(cx);
                                            }))
                                            .child("完成并试听"),
                                    ),
                            ),
                    )
                    // Second row: Ear-monitor toggle, Dattorro presets & gain
                    .child(
                        h_flex()
                            .w_full()
                            .items_center()
                            .justify_between()
                            .gap(px(10.))
                            .child(
                                h_flex()
                                    .items_center()
                                    .gap(px(8.))
                                    .child(
                                        div()
                                            .id("kr-mon-toggle")
                                            .cursor_pointer()
                                            .px(px(11.))
                                            .py(px(4.))
                                            .rounded(px(99.))
                                            .bg(if room.monitor_enabled {
                                                rgb(0x34D399)
                                            } else {
                                                rgba(0xFFFFFF18).into()
                                            })
                                            .text_size(px(11.5))
                                            .font_weight(FontWeight::SEMIBOLD)
                                            .text_color(if room.monitor_enabled {
                                                rgb(0x04141F)
                                            } else {
                                                rgb(0xFFFFFF)
                                            })
                                            .on_click(cx.listener(|this, _, _, cx| {
                                                this.karaoke_room.monitor_enabled =
                                                    !this.karaoke_room.monitor_enabled;
                                                this.apply_karaoke_monitor();
                                                cx.notify();
                                            }))
                                            .child(if room.monitor_enabled {
                                                "🎧 耳返已开"
                                            } else {
                                                "🎧 开启耳返"
                                            }),
                                    )
                                    .child(mon_presets)
                                    .child(
                                        h_flex()
                                            .items_center()
                                            .gap(px(4.))
                                            .child(
                                                div()
                                                    .id("kr-mon-down")
                                                    .cursor_pointer()
                                                    .px(px(7.))
                                                    .py(px(2.))
                                                    .rounded(px(6.))
                                                    .bg(rgba(0xFFFFFF18))
                                                    .text_size(px(11.5))
                                                    .text_color(rgb(0xFFFFFF))
                                                    .on_click(cx.listener(|this, _, _, cx| {
                                                        let pos = (monitor_gain_to_slider(
                                                            this.karaoke_room.monitor_gain,
                                                        ) - 0.35)
                                                            .clamp(0.0, 6.0);
                                                        this.karaoke_room.monitor_gain =
                                                            monitor_slider_to_gain(pos);
                                                        this.apply_karaoke_monitor();
                                                        cx.notify();
                                                    }))
                                                    .child("−"),
                                            )
                                            .child(
                                                div()
                                                    .text_size(px(11.5))
                                                    .text_color(rgba(0xFFFFFFCC))
                                                    .child(format!("耳返 {mon_pct}%")),
                                            )
                                            .child(
                                                div()
                                                    .id("kr-mon-up")
                                                    .cursor_pointer()
                                                    .px(px(7.))
                                                    .py(px(2.))
                                                    .rounded(px(6.))
                                                    .bg(rgba(0xFFFFFF18))
                                                    .text_size(px(11.5))
                                                    .text_color(rgb(0xFFFFFF))
                                                    .on_click(cx.listener(|this, _, _, cx| {
                                                        let pos = (monitor_gain_to_slider(
                                                            this.karaoke_room.monitor_gain,
                                                        ) + 0.35)
                                                            .clamp(0.0, 6.0);
                                                        this.karaoke_room.monitor_gain =
                                                            monitor_slider_to_gain(pos);
                                                        this.apply_karaoke_monitor();
                                                        cx.notify();
                                                    }))
                                                    .child("+"),
                                            ),
                                    ),
                            )
                            .child(
                                h_flex()
                                    .items_center()
                                    .gap(px(6.))
                                    .child(
                                        div()
                                            .text_size(px(11.))
                                            .text_color(rgba(0xFFFFFF77))
                                            .child("伴奏"),
                                    )
                                    .child(
                                        div()
                                            .id("kr-acc-down")
                                            .cursor_pointer()
                                            .px(px(6.))
                                            .py(px(2.))
                                            .rounded(px(6.))
                                            .bg(rgba(0xFFFFFF16))
                                            .text_size(px(11.))
                                            .text_color(rgb(0xFFFFFF))
                                            .on_click(cx.listener(|this, _, _, cx| {
                                                this.karaoke_room.acc_gain =
                                                    (this.karaoke_room.acc_gain - 0.1).clamp(0.1, 1.0);
                                                if let Some(s) = this.karaoke_room.session.as_ref() {
                                                    s.set_gains(
                                                        this.karaoke_room.acc_gain,
                                                        this.karaoke_room.voc_gain,
                                                    );
                                                }
                                                cx.notify();
                                            }))
                                            .child("−"),
                                    )
                                    .child(
                                        div()
                                            .text_size(px(11.))
                                            .text_color(rgba(0xFFFFFFBB))
                                            .child(format!(
                                                "{}%",
                                                (room.acc_gain * 100.0).round() as u32
                                            )),
                                    )
                                    .child(
                                        div()
                                            .id("kr-acc-up")
                                            .cursor_pointer()
                                            .px(px(6.))
                                            .py(px(2.))
                                            .rounded(px(6.))
                                            .bg(rgba(0xFFFFFF16))
                                            .text_size(px(11.))
                                            .text_color(rgb(0xFFFFFF))
                                            .on_click(cx.listener(|this, _, _, cx| {
                                                this.karaoke_room.acc_gain =
                                                    (this.karaoke_room.acc_gain + 0.1).clamp(0.1, 1.0);
                                                if let Some(s) = this.karaoke_room.session.as_ref() {
                                                    s.set_gains(
                                                        this.karaoke_room.acc_gain,
                                                        this.karaoke_room.voc_gain,
                                                    );
                                                }
                                                cx.notify();
                                            }))
                                            .child("+"),
                                    )
                                    .child(
                                        div()
                                            .id("kr-lrc-minus")
                                            .cursor_pointer()
                                            .px(px(7.))
                                            .py(px(2.))
                                            .rounded(px(6.))
                                            .bg(rgba(0xFFFFFF14))
                                            .text_size(px(11.))
                                            .text_color(rgba(0xFFFFFFBB))
                                            .on_click(cx.listener(|this, _, _, cx| {
                                                this.karaoke_room.lyric_offset_ms =
                                                    (this.karaoke_room.lyric_offset_ms - 500)
                                                        .clamp(-5000, 5000);
                                                cx.notify();
                                            }))
                                            .child("词−0.5s"),
                                    )
                                    .child(
                                        div()
                                            .id("kr-lrc-plus")
                                            .cursor_pointer()
                                            .px(px(7.))
                                            .py(px(2.))
                                            .rounded(px(6.))
                                            .bg(rgba(0xFFFFFF14))
                                            .text_size(px(11.))
                                            .text_color(rgba(0xFFFFFFBB))
                                            .on_click(cx.listener(|this, _, _, cx| {
                                                this.karaoke_room.lyric_offset_ms =
                                                    (this.karaoke_room.lyric_offset_ms + 500)
                                                        .clamp(-5000, 5000);
                                                cx.notify();
                                            }))
                                            .child("词+0.5s"),
                                    ),
                            ),
                    )
                    .when_some(room.monitor_hint.as_ref(), |el, hint| {
                        el.child(
                            div()
                                .text_size(px(11.5))
                                .text_color(rgb(0xFBBF24))
                                .child(hint.clone()),
                        )
                    }),
            )
            .into_any_element()
    }

    fn render_karaoke_review_stage(&self, cx: &mut Context<Self>) -> AnyElement {
        let room = &self.karaoke_room;
        let mut reverb_row = h_flex().items_center().gap(px(6.));
        for rv in [
            ReverbPreset::Original,
            ReverbPreset::Ktv,
            ReverbPreset::Studio,
            ReverbPreset::Concert,
        ] {
            let active = room.review_reverb == rv;
            reverb_row = reverb_row.child(
                div()
                    .id(SharedString::from(format!("kr-rev-{rv:?}")))
                    .cursor_pointer()
                    .px(px(11.))
                    .py(px(5.))
                    .rounded(px(99.))
                    .bg(if active {
                        rgb(0x38BDF8)
                    } else {
                        rgba(0xFFFFFF18).into()
                    })
                    .text_size(px(12.))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(if active {
                        rgb(0x04141F)
                    } else {
                        rgb(0xFFFFFF)
                    })
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.karaoke_room.review_reverb = rv;
                        this.apply_review_mix(false, cx);
                        cx.notify();
                    }))
                    .child(rv.label()),
            );
        }

        div()
            .id("kr-review-scroll")
            .flex_1()
            .min_h_0()
            .w_full()
            .overflow_y_scroll()
            .p(px(24.))
            .child(
                v_flex()
                    .w_full()
                    .max_w(px(660.))
                    .mx_auto()
                    .gap(px(16.))
                    // Score hero card
                    .child(
                        h_flex()
                            .w_full()
                            .p(px(22.))
                            .rounded(px(18.))
                            .bg(rgba(0xFFFFFF14))
                            .border_1()
                            .border_color(rgba(0xFFFFFF26))
                            .items_center()
                            .justify_between()
                            .child(
                                v_flex()
                                    .gap(px(4.))
                                    .child(
                                        div()
                                            .text_size(px(13.))
                                            .text_color(rgba(0xFFFFFF99))
                                            .child(if room.mode == KaraokeMode::AiFull {
                                                "本次 AI 综合评分"
                                            } else {
                                                "自由清唱已完成"
                                            }),
                                    )
                                    .child(
                                        div()
                                            .text_size(px(36.))
                                            .font_weight(FontWeight::BOLD)
                                            .text_color(rgb(0xFFFFFF))
                                            .child(if room.mode == KaraokeMode::AiFull {
                                                format!("{:.1}", room.summary.total_score)
                                            } else {
                                                "试听与调音".to_string()
                                            }),
                                    )
                                    .when(room.mode == KaraokeMode::AiFull, |el| {
                                        el.child(
                                            div()
                                                .text_size(px(12.5))
                                                .text_color(rgba(0xFFFFFFBB))
                                                .child(format!(
                                                    "音准 {:.1} 分 · 节奏 {:.1} 分",
                                                    room.summary.pitch_score,
                                                    room.summary.rhythm_score
                                                )),
                                        )
                                    }),
                            )
                            .when(room.mode == KaraokeMode::AiFull, |el| {
                                el.child(
                                    div()
                                        .px(px(20.))
                                        .py(px(10.))
                                        .rounded(px(16.))
                                        .bg(rgba(0x38BDF833))
                                        .border_1()
                                        .border_color(rgb(0x38BDF8))
                                        .text_size(px(28.))
                                        .font_weight(FontWeight::BOLD)
                                        .text_color(rgb(0x38BDF8))
                                        .child(room.summary.grade.clone()),
                                )
                            }),
                    )
                    // Review playback + Mix tuning card
                    .child(
                        v_flex()
                            .w_full()
                            .p(px(18.))
                            .rounded(px(16.))
                            .bg(rgba(0x0B0E17CC))
                            .border_1()
                            .border_color(rgba(0xFFFFFF1E))
                            .gap(px(14.))
                            .child(
                                h_flex()
                                    .items_center()
                                    .justify_between()
                                    .child(
                                        h_flex()
                                            .items_center()
                                            .gap(px(8.))
                                            .child(
                                                div()
                                                    .id("kr-rev-play")
                                                    .cursor_pointer()
                                                    .px(px(16.))
                                                    .py(px(7.))
                                                    .rounded(px(99.))
                                                    .bg(rgb(0xFFFFFF))
                                                    .text_size(px(12.5))
                                                    .font_weight(FontWeight::BOLD)
                                                    .text_color(rgb(0x0B0C10))
                                                    .on_click(cx.listener(|this, _, _, cx| {
                                                        if let Some(rev) =
                                                            this.karaoke_room.review.as_ref()
                                                        {
                                                            if rev.is_playing() {
                                                                rev.pause();
                                                            } else {
                                                                if rev.position_ms() + 300
                                                                    >= rev.duration_ms()
                                                                {
                                                                    let _ = rev.seek_ms(0);
                                                                }
                                                                let _ = rev.play();
                                                            }
                                                            this.karaoke_room.review_is_playing =
                                                                rev.is_playing();
                                                        }
                                                        cx.notify();
                                                    }))
                                                    .child(if room.review_is_playing {
                                                        "暂停试听"
                                                    } else {
                                                        "播放试听"
                                                    }),
                                            )
                                            .child(
                                                div()
                                                    .text_size(px(12.))
                                                    .text_color(rgba(0xFFFFFFAA))
                                                    .child(format!(
                                                        "{} / {}",
                                                        Track::format_duration(
                                                            room.review_position_ms
                                                        ),
                                                        Track::format_duration(
                                                            room.review_duration_ms
                                                        )
                                                    )),
                                            ),
                                    )
                                    .child(reverb_row),
                            )
                            // Vocal & Accompaniment volumes + Delay alignment
                            .child(
                                h_flex()
                                    .w_full()
                                    .items_center()
                                    .justify_between()
                                    .child(
                                        h_flex()
                                            .items_center()
                                            .gap(px(6.))
                                            .child(
                                                div()
                                                    .text_size(px(12.))
                                                    .text_color(rgba(0xFFFFFFAA))
                                                    .child("人声音量"),
                                            )
                                            .child(
                                                div()
                                                    .id("kr-rev-rec-down")
                                                    .cursor_pointer()
                                                    .px(px(8.))
                                                    .py(px(3.))
                                                    .rounded(px(6.))
                                                    .bg(rgba(0xFFFFFF18))
                                                    .text_color(rgb(0xFFFFFF))
                                                    .on_click(cx.listener(|this, _, _, cx| {
                                                        this.karaoke_room.review_rec_gain =
                                                            (this.karaoke_room.review_rec_gain
                                                                - 0.1)
                                                                .clamp(0.0, 1.5);
                                                        this.apply_review_mix(false, cx);
                                                        cx.notify();
                                                    }))
                                                    .child("−"),
                                            )
                                            .child(
                                                div()
                                                    .text_size(px(12.))
                                                    .text_color(rgb(0xFFFFFF))
                                                    .child(format!(
                                                        "{}%",
                                                        (room.review_rec_gain * 100.0).round()
                                                            as u32
                                                    )),
                                            )
                                            .child(
                                                div()
                                                    .id("kr-rev-rec-up")
                                                    .cursor_pointer()
                                                    .px(px(8.))
                                                    .py(px(3.))
                                                    .rounded(px(6.))
                                                    .bg(rgba(0xFFFFFF18))
                                                    .text_color(rgb(0xFFFFFF))
                                                    .on_click(cx.listener(|this, _, _, cx| {
                                                        this.karaoke_room.review_rec_gain =
                                                            (this.karaoke_room.review_rec_gain
                                                                + 0.1)
                                                                .clamp(0.0, 1.5);
                                                        this.apply_review_mix(false, cx);
                                                        cx.notify();
                                                    }))
                                                    .child("+"),
                                            ),
                                    )
                                    .child(
                                        h_flex()
                                            .items_center()
                                            .gap(px(6.))
                                            .child(
                                                div()
                                                    .text_size(px(12.))
                                                    .text_color(rgba(0xFFFFFFAA))
                                                    .child("伴奏音量"),
                                            )
                                            .child(
                                                div()
                                                    .id("kr-rev-acc-down")
                                                    .cursor_pointer()
                                                    .px(px(8.))
                                                    .py(px(3.))
                                                    .rounded(px(6.))
                                                    .bg(rgba(0xFFFFFF18))
                                                    .text_color(rgb(0xFFFFFF))
                                                    .on_click(cx.listener(|this, _, _, cx| {
                                                        this.karaoke_room.review_acc_gain =
                                                            (this.karaoke_room.review_acc_gain
                                                                - 0.1)
                                                                .clamp(0.0, 1.2);
                                                        this.apply_review_mix(false, cx);
                                                        cx.notify();
                                                    }))
                                                    .child("−"),
                                            )
                                            .child(
                                                div()
                                                    .text_size(px(12.))
                                                    .text_color(rgb(0xFFFFFF))
                                                    .child(format!(
                                                        "{}%",
                                                        (room.review_acc_gain * 100.0).round()
                                                            as u32
                                                    )),
                                            )
                                            .child(
                                                div()
                                                    .id("kr-rev-acc-up")
                                                    .cursor_pointer()
                                                    .px(px(8.))
                                                    .py(px(3.))
                                                    .rounded(px(6.))
                                                    .bg(rgba(0xFFFFFF18))
                                                    .text_color(rgb(0xFFFFFF))
                                                    .on_click(cx.listener(|this, _, _, cx| {
                                                        this.karaoke_room.review_acc_gain =
                                                            (this.karaoke_room.review_acc_gain
                                                                + 0.1)
                                                                .clamp(0.0, 1.2);
                                                        this.apply_review_mix(false, cx);
                                                        cx.notify();
                                                    }))
                                                    .child("+"),
                                            ),
                                    )
                                    .child(
                                        h_flex()
                                            .items_center()
                                            .gap(px(5.))
                                            .child(
                                                div()
                                                    .text_size(px(12.))
                                                    .text_color(rgba(0xFFFFFFAA))
                                                    .child("延迟对齐"),
                                            )
                                            .child(
                                                div()
                                                    .id("kr-off-down")
                                                    .cursor_pointer()
                                                    .px(px(7.))
                                                    .py(px(3.))
                                                    .rounded(px(6.))
                                                    .bg(rgba(0xFFFFFF18))
                                                    .text_size(px(11.5))
                                                    .text_color(rgb(0xFFFFFF))
                                                    .on_click(cx.listener(|this, _, _, cx| {
                                                        this.karaoke_room.review_offset_ms =
                                                            (this.karaoke_room.review_offset_ms
                                                                - 10)
                                                                .clamp(-300, 300);
                                                        this.apply_review_mix(true, cx);
                                                        cx.notify();
                                                    }))
                                                    .child("−10ms"),
                                            )
                                            .child(
                                                div()
                                                    .text_size(px(12.))
                                                    .text_color(rgb(0x38BDF8))
                                                    .child(format!("{}ms", room.review_offset_ms)),
                                            )
                                            .child(
                                                div()
                                                    .id("kr-off-up")
                                                    .cursor_pointer()
                                                    .px(px(7.))
                                                    .py(px(3.))
                                                    .rounded(px(6.))
                                                    .bg(rgba(0xFFFFFF18))
                                                    .text_size(px(11.5))
                                                    .text_color(rgb(0xFFFFFF))
                                                    .on_click(cx.listener(|this, _, _, cx| {
                                                        this.karaoke_room.review_offset_ms =
                                                            (this.karaoke_room.review_offset_ms
                                                                + 10)
                                                                .clamp(-300, 300);
                                                        this.apply_review_mix(true, cx);
                                                        cx.notify();
                                                    }))
                                                    .child("+10ms"),
                                            ),
                                    ),
                            ),
                    )
                    // Save / Export / Sing Again / Back
                    .child(
                        h_flex()
                            .w_full()
                            .items_center()
                            .justify_between()
                            .child(
                                h_flex()
                                    .items_center()
                                    .gap(px(10.))
                                    .child(
                                        div()
                                            .id("kr-save-work")
                                            .cursor_pointer()
                                            .px(px(18.))
                                            .py(px(9.))
                                            .rounded(px(99.))
                                            .bg(if room.work_saved {
                                                rgba(0x34D39944).into()
                                            } else {
                                                rgb(0x34D399)
                                            })
                                            .text_size(px(13.))
                                            .font_weight(FontWeight::BOLD)
                                            .text_color(if room.work_saved {
                                                rgb(0xFFFFFF)
                                            } else {
                                                rgb(0x04141F)
                                            })
                                            .on_click(cx.listener(|this, _, _, cx| {
                                                if !this.karaoke_room.work_saved {
                                                    this.save_karaoke_work(false, cx);
                                                }
                                            }))
                                            .child(if room.saving_work {
                                                "保存中…"
                                            } else if room.work_saved {
                                                "已保存作品"
                                            } else {
                                                "保存作品"
                                            }),
                                    )
                                    .child(
                                        div()
                                            .id("kr-export-wav")
                                            .cursor_pointer()
                                            .px(px(16.))
                                            .py(px(9.))
                                            .rounded(px(99.))
                                            .bg(rgb(0x38BDF8))
                                            .text_size(px(13.))
                                            .font_weight(FontWeight::BOLD)
                                            .text_color(rgb(0x04141F))
                                            .on_click(cx.listener(|this, _, _, cx| {
                                                this.save_karaoke_work(true, cx);
                                            }))
                                            .child("导出 WAV"),
                                    ),
                            )
                            .child(
                                h_flex()
                                    .items_center()
                                    .gap(px(8.))
                                    .child(
                                        div()
                                            .id("kr-sing-again")
                                            .cursor_pointer()
                                            .px(px(14.))
                                            .py(px(8.))
                                            .rounded(px(99.))
                                            .bg(rgba(0xFFFFFF1C))
                                            .text_size(px(12.5))
                                            .text_color(rgb(0xFFFFFF))
                                            .on_click(cx.listener(|this, _, _, cx| {
                                                this.begin_singing(cx);
                                            }))
                                            .child("再唱一遍"),
                                    )
                                    .child(
                                        div()
                                            .id("kr-back-prepare")
                                            .cursor_pointer()
                                            .px(px(14.))
                                            .py(px(8.))
                                            .rounded(px(99.))
                                            .bg(rgba(0xFFFFFF12))
                                            .text_size(px(12.5))
                                            .text_color(rgba(0xFFFFFFBB))
                                            .on_click(cx.listener(|this, _, _, cx| {
                                                this.close_karaoke_sessions();
                                                this.karaoke_room.stage = KaraokeStage::Prepare;
                                                cx.notify();
                                            }))
                                            .child("返回准备页"),
                                    ),
                            ),
                    ),
            )
            .into_any_element()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn reopened_room_and_recording_have_independent_lifetimes() {
        let a = KaraokeRoomState::default();
        let b = KaraokeRoomState::default();
        assert_ne!(a.room_id, b.room_id);
        assert_ne!(a.take_id, b.take_id);
        let path = std::env::temp_dir().join(format!("{}.pcm", a.take_id));
        std::fs::write(&path, b"recording").unwrap();
        let old = Arc::new(Recording(path.clone()));
        let export = old.clone();
        drop(old);
        assert!(path.is_file());
        drop(export);
        assert!(!path.exists());
    }
}
