use gpui::{
    AnyElement, Context, FontWeight, InteractiveElement, IntoElement, KeyDownEvent, ParentElement,
    SharedString, StatefulInteractiveElement, Styled, Window, div, prelude::FluentBuilder as _, px,
    rgb,
};
use gpui_component::{Icon, h_flex, input::Input, v_flex};
use gpui_kit_assets::IconName;
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use crate::core::karaoke_models::KaraokePymssModel;
use crate::core::karaoke_server::KaraokeServerClient;
use crate::core::models::AudioQuality;
use crate::core::sync::{
    SyncState, merge_snapshot_into_library, pair_device, pull_cloud_snapshot,
};
use crate::core::updater::{
    APP_VERSION, ReleaseInstaller, UpdateCheckResult, check_latest_release,
    download_and_verify_installer, launch_installer, open_release_page,
};
use crate::native::media::NativeMediaApi;
use crate::native::win_host::{HotkeyAction, parse_chord};
use crate::ui::shell::{ConfirmAction, Destination, LxPureApp};
use crate::ui::theme::LxPalette;

fn dir_size_bytes(dir: &Path) -> u64 {
    let mut total = 0u64;
    if let Ok(entries) = std::fs::read_dir(dir) {
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_file() {
                total += std::fs::metadata(&path).map(|m| m.len()).unwrap_or(0);
            } else if path.is_dir() {
                total += dir_size_bytes(&path);
            }
        }
    }
    total
}

fn format_bytes_mb(bytes: u64) -> String {
    if bytes == 0 {
        return "0 MB".to_string();
    }
    let mb = bytes as f64 / (1024.0 * 1024.0);
    if mb < 0.1 {
        format!("{:.0} KB", (bytes as f64 / 1024.0).max(1.0))
    } else {
        format!("{mb:.1} MB")
    }
}

fn gpui_key_to_token(key: &str) -> Option<String> {
    let lower = key.trim().to_ascii_lowercase();
    if lower.len() == 1 {
        let ch = lower.chars().next()?;
        if ch.is_ascii_alphabetic() || ch.is_ascii_digit() {
            return Some(ch.to_ascii_uppercase().to_string());
        }
    }
    let mapped = match lower.as_str() {
        " " | "space" => "Space",
        "left" | "arrowleft" => "Left",
        "up" | "arrowup" => "Up",
        "right" | "arrowright" => "Right",
        "down" | "arrowdown" => "Down",
        "home" => "Home",
        "end" => "End",
        "pageup" => "PageUp",
        "pagedown" => "PageDown",
        "insert" => "Insert",
        "delete" => "Delete",
        "f1" => "F1",
        "f2" => "F2",
        "f3" => "F3",
        "f4" => "F4",
        "f5" => "F5",
        "f6" => "F6",
        "f7" => "F7",
        "f8" => "F8",
        "f9" => "F9",
        "f10" => "F10",
        "f11" => "F11",
        "f12" => "F12",
        _ => return None,
    };
    Some(mapped.to_string())
}

impl LxPureApp {
    // -----------------------------------------------------------------------
    // Click-to-record Global Hotkey capture
    // -----------------------------------------------------------------------

    pub(crate) fn on_window_key_down(
        &mut self,
        event: &KeyDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let key_lower = event.keystroke.key.to_ascii_lowercase();
        if let Some(action) = self.recording_hotkey {
            if key_lower == "escape" {
                self.recording_hotkey = None;
                self.hotkey_error = None;
                cx.notify();
                return;
            }
            if key_lower == "backspace" {
                self.recording_hotkey = None;
                self.apply_hotkey_change(action, String::new(), cx);
                return;
            }
            if matches!(
                key_lower.as_str(),
                "control" | "alt" | "shift" | "meta" | "super" | "command"
            ) {
                return;
            }
            let mods = &event.keystroke.modifiers;
            if mods.platform {
                self.hotkey_error =
                    Some("不支持使用 Win 键，请使用 Ctrl 或 Alt 组合键".to_string());
                cx.notify();
                return;
            }
            if !mods.control && !mods.alt {
                self.hotkey_error =
                    Some("全局快捷键必须包含 Ctrl 或 Alt 修饰键".to_string());
                cx.notify();
                return;
            }
            let Some(token) = gpui_key_to_token(&event.keystroke.key) else {
                self.hotkey_error = Some(
                    "暂不支持该按键，请使用字母、数字、方向键、空格或 F1–F12".to_string(),
                );
                cx.notify();
                return;
            };

            let mut parts = Vec::new();
            if mods.control {
                parts.push("Ctrl");
            }
            if mods.alt {
                parts.push("Alt");
            }
            if mods.shift {
                parts.push("Shift");
            }
            parts.push(token.as_str());
            let chord = parts.join("+");
            match parse_chord(&chord) {
                Ok(parsed) => {
                    self.recording_hotkey = None;
                    self.apply_hotkey_change(action, parsed.canonical, cx);
                }
                Err(err) => {
                    self.hotkey_error = Some(format!("{err:#}"));
                    cx.notify();
                }
            }
            return;
        }

        if key_lower == "escape" {
            let mut dismissed = false;
            if self.confirm_dialog.take().is_some() {
                dismissed = true;
            } else if self.karaoke_room.open {
                if self.karaoke_room.show_device_picker {
                    self.karaoke_room.show_device_picker = false;
                    dismissed = true;
                }
            } else if self.artist_picker.take().is_some() {
                dismissed = true;
            } else if self.renaming_playlist.take().is_some() {
                dismissed = true;
            } else if self.playlist_picker_tracks.take().is_some() {
                dismissed = true;
            } else if self.quality_sheet_open || self.sleep_timer_open {
                self.quality_sheet_open = false;
                self.sleep_timer_open = false;
                dismissed = true;
            } else if self.playlist_context_menu.take().is_some() {
                dismissed = true;
            } else if self.context_menu.take().is_some() {
                dismissed = true;
            } else if self.queue_drawer_open {
                self.queue_drawer_open = false;
                dismissed = true;
            } else if self.multi_select_mode {
                self.multi_select_mode = false;
                self.selected_track_ids.clear();
                dismissed = true;
            } else if self.full_player_open {
                self.full_player_open = false;
                dismissed = true;
            }
            if dismissed {
                cx.notify();
            }
            return;
        }

        // Do not let main-player shortcuts hijack playback or navigation while inside Karaoke Room
        if self.karaoke_room.open {
            return;
        }

        let modal_open = self.confirm_dialog.is_some()
            || self.artist_picker.is_some()
            || self.renaming_playlist.is_some()
            || self.playlist_picker_tracks.is_some();
        if modal_open || self.any_input_focused(window, cx) {
            return;
        }

        let mods = event.keystroke.modifiers;
        if mods.secondary(cx) && !mods.alt && key_lower == "f" {
            match &self.destination {
                Destination::Playlist(_)
                | Destination::Favorites
                | Destination::LocalMusic
                | Destination::Recent => {
                    self.full_player_open = false;
                    self.collection_search_active = true;
                    self.focus_collection_search_input(window, cx);
                    cx.notify();
                }
                _ => {
                    self.full_player_open = false;
                    self.destination = Destination::Search;
                    self.focus_global_search_input(window, cx);
                    cx.notify();
                }
            }
            return;
        }
        if mods.secondary(cx) && !mods.alt && key_lower == "l" {
            self.full_player_open = !self.full_player_open;
            if self.full_player_open {
                self.last_auto_lyric_idx = None;
            }
            self.context_menu = None;
            self.playlist_context_menu = None;
            cx.notify();
            return;
        }
        if mods.control || mods.alt || mods.platform || mods.shift {
            return;
        }

        match key_lower.as_str() {
            " " | "space" => {
                self.toggle_play_pause(cx);
            }
            "left" | "arrowleft" => {
                let pos = self.snapshot.position_ms;
                self.seek_to_ms(pos.saturating_sub(5_000), window, cx);
            }
            "right" | "arrowright" => {
                let pos = self.snapshot.position_ms;
                let dur = self.snapshot.duration_ms;
                let target = if dur > 0 {
                    (pos + 5_000).min(dur)
                } else {
                    pos + 5_000
                };
                self.seek_to_ms(target, window, cx);
            }
            "up" | "arrowup" => {
                self.adjust_volume_by(0.05, window, cx);
            }
            "down" | "arrowdown" => {
                self.adjust_volume_by(-0.05, window, cx);
            }
            "m" => {
                self.toggle_mute(window, cx);
            }
            _ => {}
        }
    }

    pub(crate) fn apply_hotkey_change(
        &mut self,
        action: HotkeyAction,
        chord: String,
        cx: &mut Context<Self>,
    ) {
        let mut next = self.hotkey_bindings.clone();
        next.set(action, chord);
        if let Some(host) = self.win_host.as_ref() {
            if let Err(err) = host.update_hotkeys(next.clone()) {
                self.hotkey_error = Some(format!("{err:#}"));
                cx.notify();
                return;
            }
        }
        if let Err(err) = self.hotkey_store.save(&next) {
            self.hotkey_error = Some(format!("保存快捷键失败：{err:#}"));
            cx.notify();
            return;
        }
        self.hotkey_bindings = next;
        self.hotkey_error = None;
        self.status_toast = Some(format!("已更新「{}」全局快捷键", action.label()));
        cx.notify();
    }

    pub(crate) fn clear_all_hotkeys(&mut self, cx: &mut Context<Self>) {
        let empty = Default::default();
        if let Some(host) = self.win_host.as_ref() {
            if let Err(err) = host.update_hotkeys(empty) {
                self.hotkey_error = Some(format!("{err:#}"));
                cx.notify();
                return;
            }
        }
        let empty = Default::default();
        let _ = self.hotkey_store.save(&empty);
        self.hotkey_bindings = empty;
        self.recording_hotkey = None;
        self.hotkey_error = None;
        self.status_toast = Some("已清空全部全局快捷键".to_string());
        cx.notify();
    }

    // -----------------------------------------------------------------------
    // Storage & Cache Management
    // -----------------------------------------------------------------------

    pub(crate) fn refresh_storage_stats(&mut self) {
        self.storage_downloads_bytes = dir_size_bytes(&self.download_store.downloads_dir());
        self.storage_cache_bytes = dir_size_bytes(&self.download_store.stream_cache_dir())
            + dir_size_bytes(&self.store.covers_dir());
    }

    pub(crate) fn clear_app_caches(&mut self, cx: &mut Context<Self>) {
        let stream_dir = self.download_store.stream_cache_dir();
        let covers_dir = self.store.covers_dir();
        if let Ok(entries) = std::fs::read_dir(&stream_dir) {
            for e in entries.flatten() {
                let path = e.path();
                if path.is_dir() {
                    let _ = std::fs::remove_dir_all(&path);
                } else {
                    let _ = std::fs::remove_file(&path);
                }
            }
        }
        if let Ok(entries) = std::fs::read_dir(&covers_dir) {
            for e in entries.flatten() {
                let path = e.path();
                if path.is_dir() {
                    let _ = std::fs::remove_dir_all(&path);
                } else {
                    let _ = std::fs::remove_file(&path);
                }
            }
        }
        self.cover_cache_map.clear();
        self.cover_inflight.clear();
        self.cover_failed.clear();
        self.refresh_storage_stats();
        if let Ok(api) = NativeMediaApi::global() {
            api.trim_working_set();
        }
        self.status_toast = Some("已清理边听边存与封面缓存并释放内存".to_string());
        cx.notify();
    }

    // -----------------------------------------------------------------------
    // LX Sync v4 Actions
    // -----------------------------------------------------------------------

    pub(crate) fn pair_and_sync_lx(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let raw_addr = self.sync_address_input.read(cx).value().trim().to_string();
        let code = self.sync_code_input.read(cx).value().trim().to_string();
        let existing = self.sync_device.clone();

        let address = if !raw_addr.is_empty() {
            raw_addr
        } else if let Some(dev) = existing.as_ref() {
            dev.address.clone()
        } else {
            self.status_toast = Some("请输入洛雪同步服务 HTTPS 地址".to_string());
            cx.notify();
            return;
        };

        self.sync_code_input
            .update(cx, |input, cx| input.set_value("", window, cx));
        self.sync_state = SyncState::Connecting;
        self.status_toast = Some("正在连接并同步洛雪云端歌单…".to_string());
        cx.notify();

        cx.spawn(async move |weak, cx| {
            let result = cx
                .background_executor()
                .spawn(async move {
                    let device = pair_device(&address, &code, existing.as_ref(), false)?;
                    let snapshot = pull_cloud_snapshot(&device)?;
                    anyhow::Ok((device, snapshot))
                })
                .await;

            let _ = weak.update(cx, |this, cx| {
                match result {
                    Ok((device, snapshot)) => {
                        if let Err(err) = this.sync_store.save(&device) {
                            tracing::warn!("DPAPI save sync device failed: {err:#}");
                        }
                        let (fav_added, pl_merged) = merge_snapshot_into_library(
                            &snapshot,
                            &mut this.library.favorites,
                            &mut this.library.playlists,
                        );
                        this.save_library();
                        let label = if device.server_name.is_empty() {
                            device.address.clone()
                        } else {
                            device.server_name.clone()
                        };
                        this.sync_device = Some(device);
                        this.sync_state = SyncState::Connected;
                        this.status_toast = Some(format!(
                            "已连接「{label}」· 同步新增 {fav_added} 首红心、合并 {pl_merged} 个歌单"
                        ));
                    }
                    Err(err) => {
                        this.sync_state = SyncState::Error(format!("{err:#}"));
                        this.status_toast = Some(format!("云同步失败：{err:#}"));
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    pub(crate) fn pull_lx_sync_now(&mut self, cx: &mut Context<Self>) {
        let Some(device) = self.sync_device.clone() else {
            return;
        };
        self.sync_state = SyncState::Connecting;
        self.status_toast = Some("正在从洛雪云端拉取歌单…".to_string());
        cx.notify();

        cx.spawn(async move |weak, cx| {
            let res = cx
                .background_executor()
                .spawn(async move { pull_cloud_snapshot(&device) })
                .await;
            let _ = weak.update(cx, |this, cx| {
                match res {
                    Ok(snapshot) => {
                        let (fav_added, pl_merged) = merge_snapshot_into_library(
                            &snapshot,
                            &mut this.library.favorites,
                            &mut this.library.playlists,
                        );
                        this.save_library();
                        this.sync_state = SyncState::Connected;
                        this.status_toast = Some(format!(
                            "同步完成：新增 {fav_added} 首红心，合并 {pl_merged} 个歌单"
                        ));
                    }
                    Err(err) => {
                        this.sync_state = SyncState::Error(format!("{err:#}"));
                        this.status_toast = Some(format!("同步失败：{err:#}"));
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    pub(crate) fn disconnect_lx_sync(&mut self, cx: &mut Context<Self>) {
        let _ = self.sync_store.clear();
        self.sync_device = None;
        self.sync_state = SyncState::Disconnected;
        self.status_toast = Some("已断开洛雪同步并清除本机凭据".to_string());
        cx.notify();
    }

    // -----------------------------------------------------------------------
    // GitHub Auto-Updater Actions
    // -----------------------------------------------------------------------

    pub(crate) fn check_for_updates(&mut self, manual: bool, cx: &mut Context<Self>) {
        if self.update_checking {
            return;
        }
        self.update_checking = true;
        if manual {
            self.status_toast = Some("正在连接 GitHub 查询最新版本…".to_string());
        }
        cx.notify();

        cx.spawn(async move |weak, cx| {
            let result = cx
                .background_executor()
                .spawn(async move { check_latest_release(APP_VERSION) })
                .await;
            let _ = weak.update(cx, |this, cx| {
                this.update_checking = false;
                if manual {
                    match &result {
                        UpdateCheckResult::Current { current } => {
                            this.status_toast = Some(format!("当前已是最新正式版本 v{current}"));
                        }
                        UpdateCheckResult::Available { tag, .. } => {
                            this.status_toast = Some(format!("发现新版本 {tag}，可在设置页下载校验"));
                        }
                        UpdateCheckResult::AssetsPending { tag, .. } => {
                            this.status_toast = Some(format!("发现新版本 {tag}（安装包准备中）"));
                        }
                        UpdateCheckResult::Unavailable(msg) => {
                            this.status_toast = Some(msg.clone());
                        }
                    }
                } else if let UpdateCheckResult::Available { tag, .. } = &result {
                    this.status_toast = Some(format!("发现新版本 {tag} · 前往「设置」即可更新"));
                }
                this.update_result = Some(result);
                cx.notify();
            });
        })
        .detach();
    }

    pub(crate) fn start_update_download(
        &mut self,
        installer: ReleaseInstaller,
        cx: &mut Context<Self>,
    ) {
        if self.update_downloading {
            return;
        }
        self.update_downloading = true;
        self.update_download_progress = 0.0;
        self.update_downloaded_path = None;
        self.status_toast = Some(format!("正在下载 {} 并校验 SHA-256…", installer.name));
        cx.notify();

        let target_dir = crate::core::store::data_root().join("updates");
        let progress = Arc::new(Mutex::new((0u64, installer.size.max(1))));
        let done_result: Arc<Mutex<Option<anyhow::Result<std::path::PathBuf>>>> =
            Arc::new(Mutex::new(None));
        let p_worker = Arc::clone(&progress);
        let r_worker = Arc::clone(&done_result);

        std::thread::spawn(move || {
            let res = download_and_verify_installer(&installer, &target_dir, |done, total| {
                if let Ok(mut g) = p_worker.lock() {
                    *g = (done, total.max(1));
                }
            });
            if let Ok(mut g) = r_worker.lock() {
                *g = Some(res);
            }
        });

        cx.spawn(async move |weak, cx| loop {
            cx.background_executor().timer(Duration::from_millis(160)).await;
            let (done, total) = progress.lock().map(|g| *g).unwrap_or((0, 1));
            let finished = done_result.lock().ok().and_then(|mut g| g.take());
            let is_done = finished.is_some();
            let keep = weak
                .update(cx, |this, cx| {
                    this.update_download_progress = (done as f32 / total as f32).clamp(0.0, 1.0);
                    if let Some(res) = finished {
                        this.update_downloading = false;
                        match res {
                            Ok(path) => {
                                this.update_download_progress = 1.0;
                                this.update_downloaded_path = Some(path);
                                this.status_toast =
                                    Some("安装包下载完成且 SHA-256 校验通过".to_string());
                            }
                            Err(err) => {
                                this.status_toast = Some(format!("更新下载失败：{err:#}"));
                            }
                        }
                    }
                    cx.notify();
                })
                .is_ok();
            if !keep || is_done {
                break;
            }
        })
        .detach();
    }

    // -----------------------------------------------------------------------
    // Karaoke Server & GPU Settings Actions
    // -----------------------------------------------------------------------

    pub(crate) fn save_karaoke_server_settings(&mut self, cx: &mut Context<Self>) {
        let url = self.karaoke_url_input.read(cx).value().trim().to_string();
        let token = self.karaoke_token_input.read(cx).value().trim().to_string();
        self.karaoke_config.server_url = url;
        self.karaoke_config.api_token = token;
        self.karaoke_config.cloud_ai_explicit = !self.karaoke_config.use_local_ai_compute;
        let _ = self.karaoke_store.save_config(&self.karaoke_config);
        self.status_toast = Some("已保存 K 歌服务与算力配置".to_string());
        cx.notify();
    }

    pub(crate) fn test_karaoke_server_health(&mut self, cx: &mut Context<Self>) {
        let mut cfg = self.karaoke_config.clone();
        cfg.server_url = self.karaoke_url_input.read(cx).value().trim().to_string();
        cfg.api_token = self.karaoke_token_input.read(cx).value().trim().to_string();
        if !cfg.is_configured() {
            self.karaoke_health_text = Some("请先填写服务地址与访问密钥 Token".to_string());
            cx.notify();
            return;
        }
        self.karaoke_health_text = Some("正在测试 K 歌服务端连接…".to_string());
        cx.notify();

        cx.spawn(async move |weak, cx| {
            let res = cx
                .background_executor()
                .spawn(async move { KaraokeServerClient::check_health(&cfg) })
                .await;
            let _ = weak.update(cx, |this, cx| {
                match res {
                    Ok(h) => {
                        this.karaoke_health_text = Some(format!(
                            "连接成功 · v{} · 模型 {} · 缓存 {} / {} · {} 条记录",
                            h.version,
                            h.model,
                            format_bytes_mb(h.cache_used_bytes),
                            format_bytes_mb(h.max_cache_bytes),
                            h.record_count
                        ));
                    }
                    Err(err) => {
                        this.karaoke_health_text = Some(format!("连接失败：{err:#}"));
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    // -----------------------------------------------------------------------
    // Settings Page Renderer
    // -----------------------------------------------------------------------

    fn render_switch_pill(p: LxPalette, checked: bool) -> impl IntoElement {
        div()
            .w(px(40.))
            .h(px(22.))
            .rounded(px(99.))
            .p(px(2.))
            .bg(if checked { p.accent } else { p.surface_elevated })
            .border_1()
            .border_color(if checked { p.accent } else { p.hairline_strong })
            .flex()
            .items_center()
            .justify_end()
            .when(!checked, |el| el.justify_start())
            .child(
                div()
                    .size(px(16.))
                    .rounded(px(99.))
                    .bg(rgb(0xFFFFFF)),
            )
    }

    fn render_settings_group(
        p: LxPalette,
        title: &'static str,
        body: AnyElement,
    ) -> impl IntoElement {
        v_flex()
            .w_full()
            .gap(px(8.))
            .child(
                div()
                    .px(px(4.))
                    .text_size(px(12.))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(p.text_tertiary)
                    .child(title),
            )
            .child(
                v_flex()
                    .w_full()
                    .p(px(16.))
                    .rounded(px(16.))
                    .bg(p.surface)
                    .border_1()
                    .border_color(p.hairline)
                    .gap(px(14.))
                    .child(body),
            )
    }

    pub(crate) fn render_settings_page(
        &self,
        p: LxPalette,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let enabled_sources = self.sources.iter().filter(|s| s.enabled).count();
        let total_sources = self.sources.len();

        // 1. Quality chips
        let mut quality_chips = h_flex().items_center().gap(px(6.));
        for q in AudioQuality::all().iter().copied() {
            let active = self.library.preferred_quality == q;
            quality_chips = quality_chips.child(
                div()
                    .id(SharedString::from(format!("set-q-{}", q.lx_type())))
                    .cursor_pointer()
                    .px(px(11.))
                    .py(px(5.))
                    .rounded(px(99.))
                    .bg(if active { p.accent } else { p.surface_elevated })
                    .border_1()
                    .border_color(if active { p.accent } else { p.hairline })
                    .text_size(px(11.5))
                    .font_weight(if active {
                        FontWeight::SEMIBOLD
                    } else {
                        FontWeight::MEDIUM
                    })
                    .text_color(if active {
                        p.accent_fg
                    } else {
                        p.text_secondary
                    })
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.library.preferred_quality = q;
                        this.save_library();
                        cx.notify();
                    }))
                    .child(q.label()),
            );
        }

        // 2. Hotkey rows
        let mut hotkey_rows = v_flex().gap(px(10.));
        for action in HotkeyAction::ALL {
            let recording_this = self.recording_hotkey == Some(action);
            let current_chord = self.hotkey_bindings.get(action).to_string();
            let has_binding = !current_chord.is_empty();
            let pill_text = if recording_this {
                "请按下组合键（需含 Ctrl 或 Alt，Esc 取消）…".to_string()
            } else if has_binding {
                current_chord
            } else {
                "未绑定 · 点击录制".to_string()
            };

            hotkey_rows = hotkey_rows.child(
                h_flex()
                    .w_full()
                    .items_center()
                    .gap(px(12.))
                    .child(
                        div()
                            .w(px(96.))
                            .text_size(px(13.))
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(p.text_primary)
                            .child(action.label()),
                    )
                    .child(
                        div()
                            .id(SharedString::from(format!("hk-rec-{action:?}")))
                            .flex_1()
                            .h(px(36.))
                            .px(px(14.))
                            .rounded(px(99.))
                            .cursor_pointer()
                            .bg(if recording_this {
                                p.accent_soft
                            } else {
                                p.surface_elevated
                            })
                            .border_1()
                            .border_color(if recording_this {
                                p.accent
                            } else {
                                p.hairline_strong
                            })
                            .flex()
                            .items_center()
                            .text_size(px(12.5))
                            .font_weight(if recording_this || has_binding {
                                FontWeight::SEMIBOLD
                            } else {
                                FontWeight::NORMAL
                            })
                            .text_color(if recording_this {
                                p.accent
                            } else if has_binding {
                                p.text_primary
                            } else {
                                p.text_tertiary
                            })
                            .on_click(cx.listener(move |this, _, window, cx| {
                                if this.recording_hotkey == Some(action) {
                                    this.recording_hotkey = None;
                                } else {
                                    this.recording_hotkey = Some(action);
                                    this.hotkey_error = None;
                                    window.focus(&this.hotkey_focus, cx);
                                }
                                cx.notify();
                            }))
                            .child(pill_text),
                    )
                    .child(
                        div()
                            .id(SharedString::from(format!("hk-clear-{action:?}")))
                            .cursor_pointer()
                            .size(px(30.))
                            .rounded(px(99.))
                            .hover(move |s| s.bg(p.surface_elevated))
                            .flex()
                            .items_center()
                            .justify_center()
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.recording_hotkey = None;
                                this.apply_hotkey_change(action, String::new(), cx);
                            }))
                            .child(Icon::new(IconName::X).size(px(13.)).text_color(p.text_tertiary)),
                    ),
            );
        }

        // 3. LX Sync status badge & body
        let (sync_badge, sync_color) = match &self.sync_state {
            SyncState::Connected => ("已连接", p.success),
            SyncState::Connecting => ("连接中…", p.accent),
            SyncState::PausedBackground => ("后台暂停", p.text_tertiary),
            SyncState::Error(_) => ("连接异常", p.danger),
            SyncState::Disconnected => ("未配对", p.text_tertiary),
        };
        let paired_device = self.sync_device.clone();

        // 4. Updater status UI
        let update_detail_el: Option<AnyElement> = self.update_result.as_ref().map(|res| match res {
            UpdateCheckResult::Current { current } => div()
                .text_size(px(12.))
                .text_color(p.success)
                .child(format!("当前已是最新正式版本（v{current}）"))
                .into_any_element(),
            UpdateCheckResult::Unavailable(msg) => div()
                .text_size(px(12.))
                .text_color(p.text_secondary)
                .child(msg.clone())
                .into_any_element(),
            UpdateCheckResult::AssetsPending { tag, page_url, detail } => {
                let page = page_url.clone();
                h_flex()
                    .w_full()
                    .items_center()
                    .justify_between()
                    .gap(px(10.))
                    .child(
                        div()
                            .text_size(px(12.))
                            .text_color(p.warning)
                            .child(format!("发现 {tag}：{detail}")),
                    )
                    .child(
                        div()
                            .id("upd-open-pending")
                            .cursor_pointer()
                            .px(px(11.))
                            .py(px(5.))
                            .rounded(px(99.))
                            .bg(p.surface_elevated)
                            .border_1()
                            .border_color(p.hairline_strong)
                            .text_size(px(11.5))
                            .text_color(p.text_primary)
                            .on_click(cx.listener(move |this, _, _, cx| {
                                if let Err(err) = open_release_page(&page) {
                                    this.status_toast = Some(format!("打开网页失败：{err:#}"));
                                    cx.notify();
                                }
                            }))
                            .child("打开发布页"),
                    )
                    .into_any_element()
            }
            UpdateCheckResult::Available {
                tag,
                page_url,
                installer,
            } => {
                let inst_dl = installer.clone();
                let page = page_url.clone();
                let ready_path = self.update_downloaded_path.clone();
                let pct = (self.update_download_progress * 100.0).round() as u32;
                v_flex()
                    .w_full()
                    .p(px(12.))
                    .rounded(px(12.))
                    .bg(p.surface_elevated)
                    .border_1()
                    .border_color(p.accent_border)
                    .gap(px(8.))
                    .child(
                        h_flex()
                            .items_center()
                            .justify_between()
                            .child(
                                div()
                                    .text_size(px(13.))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(p.accent)
                                    .child(format!(
                                        "发现新版本 {tag} · {} ({})",
                                        installer.name,
                                        format_bytes_mb(installer.size)
                                    )),
                            )
                            .child(
                                h_flex()
                                    .items_center()
                                    .gap(px(6.))
                                    .when_some(ready_path, |el, path| {
                                        el.child(
                                            div()
                                                .id("upd-launch-exe")
                                                .cursor_pointer()
                                                .px(px(12.))
                                                .py(px(5.))
                                                .rounded(px(99.))
                                                .bg(p.success)
                                                .text_size(px(11.5))
                                                .font_weight(FontWeight::SEMIBOLD)
                                                .text_color(p.accent_fg)
                                                .on_click(cx.listener(move |this, _, _, cx| {
                                                    match launch_installer(&path) {
                                                        Ok(()) => {
                                                            // Exit immediately so Setup can replace binaries without file locks.
                                                            this.allow_quit = true;
                                                            this.close_karaoke_sessions();
                                                            this.close_desktop_lyrics();
                                                            this.win_host = None;
                                                            this.save_library();
                                                            cx.quit();
                                                            return;
                                                        }
                                                        Err(err) => {
                                                            this.status_toast = Some(format!(
                                                                "启动安装程序失败：{err:#}"
                                                            ));
                                                        }
                                                    }
                                                    cx.notify();
                                                }))
                                                .child("运行安装程序"),
                                        )
                                    })
                                    .when(self.update_downloaded_path.is_none(), |el| {
                                        el.child(
                                            div()
                                                .id("upd-download-btn")
                                                .cursor_pointer()
                                                .px(px(12.))
                                                .py(px(5.))
                                                .rounded(px(99.))
                                                .bg(p.accent)
                                                .text_size(px(11.5))
                                                .font_weight(FontWeight::SEMIBOLD)
                                                .text_color(p.accent_fg)
                                                .on_click(cx.listener(move |this, _, _, cx| {
                                                    this.start_update_download(inst_dl.clone(), cx);
                                                }))
                                                .child(if self.update_downloading {
                                                    format!("下载中 {pct}%")
                                                } else {
                                                    "下载并校验 SHA-256".to_string()
                                                }),
                                        )
                                    })
                                    .child(
                                        div()
                                            .id("upd-open-page")
                                            .cursor_pointer()
                                            .px(px(10.))
                                            .py(px(5.))
                                            .rounded(px(99.))
                                            .bg(p.surface)
                                            .border_1()
                                            .border_color(p.hairline)
                                            .text_size(px(11.5))
                                            .text_color(p.text_secondary)
                                            .on_click(cx.listener(move |this, _, _, cx| {
                                                if let Err(err) = open_release_page(&page) {
                                                    this.status_toast =
                                                        Some(format!("打开网页失败：{err:#}"));
                                                    cx.notify();
                                                }
                                            }))
                                            .child("官方发布页"),
                                    ),
                            ),
                    )
                    .into_any_element()
            }
        });

        let body = v_flex()
            .w_full()
            .max_w(px(920.))
            .mx_auto()
            .pb(px(32.))
            .gap(px(18.))
            // 1. Custom Source quick card
            .child(
                h_flex()
                    .id("set-open-sources")
                    .w_full()
                    .p(px(16.))
                    .rounded(px(16.))
                    .bg(p.surface)
                    .border_1()
                    .border_color(p.hairline)
                    .cursor_pointer()
                    .hover(move |s| s.border_color(p.accent_border))
                    .items_center()
                    .justify_between()
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.destination = Destination::Sources;
                        cx.notify();
                    }))
                    .child(
                        h_flex()
                            .items_center()
                            .gap(px(12.))
                            .child(
                                div()
                                    .size(px(36.))
                                    .rounded(px(10.))
                                    .bg(p.accent_soft)
                                    .flex()
                                    .items_center()
                                    .justify_center()
                                    .child(Icon::new(IconName::Zap).size(px(18.)).text_color(p.accent)),
                            )
                            .child(
                                v_flex()
                                    .gap(px(2.))
                                    .child(
                                        div()
                                            .text_size(px(14.5))
                                            .font_weight(FontWeight::SEMIBOLD)
                                            .text_color(p.text_primary)
                                            .child("自定义音源管理"),
                                    )
                                    .child(
                                        div()
                                            .text_size(px(12.))
                                            .text_color(p.text_secondary)
                                            .child(if total_sources > 0 {
                                                format!("已启用 {enabled_sources} 个音源 · 共导入 {total_sources} 个脚本")
                                            } else {
                                                "点击导入洛雪 .js 音源脚本".to_string()
                                            }),
                                    ),
                            ),
                    )
                    .child(
                        h_flex()
                            .items_center()
                            .gap(px(3.))
                            .text_size(px(12.))
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(p.accent)
                            .child("管理")
                            .child(
                                Icon::new(IconName::ChevronRight)
                                    .size(px(13.))
                                    .text_color(p.accent),
                            ),
                    ),
            )
            // 2. Playback & Quality
            .child(Self::render_settings_group(
                p,
                "播放与音质",
                v_flex()
                    .gap(px(14.))
                    .child(
                        v_flex()
                            .gap(px(8.))
                            .child(
                                div()
                                    .text_size(px(13.))
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(p.text_primary)
                                    .child("偏好音质（自动向下兼容）"),
                            )
                            .child(quality_chips),
                    )
                    .child(
                        h_flex()
                            .id("set-toggle-fallback")
                            .cursor_pointer()
                            .hover(move |s| s.bg(p.surface_hover))
                            .items_center()
                            .justify_between()
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.library.auto_fallback_source =
                                    !this.library.auto_fallback_source;
                                this.save_library();
                                cx.notify();
                            }))
                            .child(
                                v_flex()
                                    .gap(px(2.))
                                    .child(
                                        div()
                                            .text_size(px(13.))
                                            .font_weight(FontWeight::MEDIUM)
                                            .text_color(p.text_primary)
                                            .child("无感自动换源兜底"),
                                    )
                                    .child(
                                        div()
                                            .text_size(px(11.5))
                                            .text_color(p.text_tertiary)
                                            .child("主音源不可用时自动尝试聚合备选平台版本"),
                                    ),
                            )
                            .child(Self::render_switch_pill(p, self.library.auto_fallback_source)),
                    )
                    .child(
                        h_flex()
                            .id("set-toggle-no-autoplay")
                            .cursor_pointer()
                            .hover(move |s| s.bg(p.surface_hover))
                            .items_center()
                            .justify_between()
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.library.disable_auto_play_on_launch =
                                    !this.library.disable_auto_play_on_launch;
                                this.save_library();
                                cx.notify();
                            }))
                            .child(
                                v_flex()
                                    .gap(px(2.))
                                    .child(
                                        div()
                                            .text_size(px(13.))
                                            .font_weight(FontWeight::MEDIUM)
                                            .text_color(p.text_primary)
                                            .child("启动时不自动播放"),
                                    )
                                    .child(
                                        div()
                                            .text_size(px(11.5))
                                            .text_color(p.text_tertiary)
                                            .child("保持应用启动安静，仅在手动点击后开始播放"),
                                    ),
                            )
                            .child(Self::render_switch_pill(
                                p,
                                self.library.disable_auto_play_on_launch,
                            )),
                    )
                    .into_any_element(),
            ))
            // 3. Appearance & Immersion
            .child(Self::render_settings_group(
                p,
                "外观与沉浸视觉",
                v_flex()
                    .gap(px(14.))
                    .child(
                        h_flex()
                            .id("set-toggle-theme")
                            .cursor_pointer()
                            .hover(move |s| s.bg(p.surface_hover))
                            .items_center()
                            .justify_between()
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.toggle_theme(window, cx);
                            }))
                            .child(
                                v_flex()
                                    .gap(px(2.))
                                    .child(
                                        div()
                                            .text_size(px(13.))
                                            .font_weight(FontWeight::MEDIUM)
                                            .text_color(p.text_primary)
                                            .child("深曜暗黑主题"),
                                    )
                                    .child(
                                        div()
                                            .text_size(px(11.5))
                                            .text_color(p.text_tertiary)
                                            .child("在深曜暗黑与纯净瓷白之间实时切换（同步 Win11 边框）"),
                                    ),
                            )
                            .child(Self::render_switch_pill(p, self.library.is_dark)),
                    )
                    .child(
                        h_flex()
                            .id("set-toggle-ambient")
                            .cursor_pointer()
                            .hover(move |s| s.bg(p.surface_hover))
                            .items_center()
                            .justify_between()
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.library.fluid_ambient_bg = !this.library.fluid_ambient_bg;
                                this.save_library();
                                cx.notify();
                            }))
                            .child(
                                v_flex()
                                    .gap(px(2.))
                                    .child(
                                        div()
                                            .text_size(px(13.))
                                            .font_weight(FontWeight::MEDIUM)
                                            .text_color(p.text_primary)
                                            .child("流体光影氛围背景"),
                                    )
                                    .child(
                                        div()
                                            .text_size(px(11.5))
                                            .text_color(p.text_tertiary)
                                            .child("全屏歌词页提取专辑封面主色生成沉浸渐变光影"),
                                    ),
                            )
                            .child(Self::render_switch_pill(p, self.library.fluid_ambient_bg)),
                    )
                    .child(
                        h_flex()
                            .id("set-toggle-trans")
                            .cursor_pointer()
                            .hover(move |s| s.bg(p.surface_hover))
                            .items_center()
                            .justify_between()
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.library.show_translation_lyrics =
                                    !this.library.show_translation_lyrics;
                                this.save_library();
                                cx.notify();
                            }))
                            .child(
                                v_flex()
                                    .gap(px(2.))
                                    .child(
                                        div()
                                            .text_size(px(13.))
                                            .font_weight(FontWeight::MEDIUM)
                                            .text_color(p.text_primary)
                                            .child("默认显示双语翻译歌词"),
                                    )
                                    .child(
                                        div()
                                            .text_size(px(11.5))
                                            .text_color(p.text_tertiary)
                                            .child("全屏播放页同步展示外语歌曲译文行"),
                                    ),
                            )
                            .child(Self::render_switch_pill(
                                p,
                                self.library.show_translation_lyrics,
                            )),
                    )
                    .child(
                        h_flex()
                            .id("set-toggle-desktop-lyrics")
                            .cursor_pointer()
                            .hover(move |s| s.bg(p.surface_hover))
                            .items_center()
                            .justify_between()
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.toggle_desktop_lyrics(cx);
                            }))
                            .child(
                                v_flex()
                                    .gap(px(2.))
                                    .child(
                                        div()
                                            .text_size(px(13.))
                                            .font_weight(FontWeight::MEDIUM)
                                            .text_color(p.text_primary)
                                            .child("桌面悬浮歌词"),
                                    )
                                    .child(
                                        div()
                                            .text_size(px(11.5))
                                            .text_color(p.text_tertiary)
                                            .child("在桌面置顶悬浮显示实时歌词，悬停可拖动或锁定穿透"),
                                    ),
                            )
                            .child(Self::render_switch_pill(
                                p,
                                self.library.desktop_lyrics_enabled,
                            )),
                    )
                    .child(
                        h_flex()
                            .id("set-toggle-desktop-lyrics-lock")
                            .cursor_pointer()
                            .hover(move |s| s.bg(p.surface_hover))
                            .items_center()
                            .justify_between()
                            .on_click(cx.listener(|this, _, _, cx| {
                                if !this.library.desktop_lyrics_enabled {
                                    this.show_toast("请先开启桌面悬浮歌词", cx);
                                    return;
                                }
                                let next = !this.library.desktop_lyrics_locked;
                                this.set_desktop_lyrics_locked(next, cx);
                            }))
                            .child(
                                v_flex()
                                    .gap(px(2.))
                                    .child(
                                        div()
                                            .text_size(px(13.))
                                            .font_weight(FontWeight::MEDIUM)
                                            .text_color(p.text_primary)
                                            .child("锁定桌面歌词穿透"),
                                    )
                                    .child(
                                        div()
                                            .text_size(px(11.5))
                                            .text_color(p.text_tertiary)
                                            .child("锁定后鼠标点击将穿透歌词窗口，避免误触影响桌面操作"),
                                    ),
                            )
                            .child(Self::render_switch_pill(
                                p,
                                self.library.desktop_lyrics_locked,
                            )),
                    )
                    .into_any_element(),
            ))
            // 4. Tray & Low-Memory Background Mode
            .child(Self::render_settings_group(
                p,
                "系统托盘与后台低内存模式",
                v_flex()
                    .gap(px(12.))
                    .child(
                        h_flex()
                            .id("set-toggle-tray")
                            .cursor_pointer()
                            .hover(move |s| s.bg(p.surface_hover))
                            .items_center()
                            .justify_between()
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.library.close_to_tray = !this.library.close_to_tray;
                                this.save_library();
                                cx.notify();
                            }))
                            .child(
                                v_flex()
                                    .gap(px(2.))
                                    .child(
                                        div()
                                            .text_size(px(13.))
                                            .font_weight(FontWeight::MEDIUM)
                                            .text_color(p.text_primary)
                                            .child("关闭窗口时最小化至系统托盘"),
                                    )
                                    .child(
                                        div()
                                            .text_size(px(11.5))
                                            .text_color(p.text_tertiary)
                                            .child("后台保持无隙放歌、SMTC 媒体键与全局热键，并自动裁剪内存占用"),
                                    ),
                            )
                            .child(Self::render_switch_pill(p, self.library.close_to_tray)),
                    )
                    .child(
                        h_flex()
                            .items_center()
                            .gap(px(8.))
                            .child(
                                div()
                                    .id("set-hide-tray-now")
                                    .cursor_pointer()
                                    .px(px(12.))
                                    .py(px(6.))
                                    .rounded(px(99.))
                                    .bg(p.accent_soft)
                                    .border_1()
                                    .border_color(p.accent_border)
                                    .text_size(px(12.))
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(p.accent)
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        this.hide_to_tray_low_memory(window, cx);
                                    }))
                                    .child("隐藏至托盘（低内存放歌）"),
                            )
                            .child(
                                div()
                                    .id("set-trim-mem")
                                    .cursor_pointer()
                                    .px(px(12.))
                                    .py(px(6.))
                                    .rounded(px(99.))
                                    .bg(p.surface_elevated)
                                    .border_1()
                                    .border_color(p.hairline)
                                    .text_size(px(12.))
                                    .text_color(p.text_secondary)
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        if let Ok(api) = NativeMediaApi::global() {
                                            api.trim_working_set();
                                        }
                                        this.status_toast = Some("已触发工作集内存裁剪".to_string());
                                        cx.notify();
                                    }))
                                    .child("立即释放空闲内存"),
                            ),
                    )
                    .into_any_element(),
            ))
            // 5. Global Hotkeys (Click-to-Record)
            .child(Self::render_settings_group(
                p,
                "Windows 自定义全局快捷键（点击录制）",
                v_flex()
                    .gap(px(12.))
                    .child(hotkey_rows)
                    .when_some(self.hotkey_error.as_ref(), |el, err| {
                        el.child(
                            div()
                                .text_size(px(12.))
                                .text_color(p.danger)
                                .child(err.clone()),
                        )
                    })
                    .child(
                        h_flex()
                            .items_center()
                            .justify_between()
                            .child(
                                div()
                                    .text_size(px(11.5))
                                    .text_color(p.text_tertiary)
                                    .child("点击输入框后直接按下组合键即刻生效，Backspace 清空，Esc 取消"),
                            )
                            .child(
                                div()
                                    .id("hk-reset-all")
                                    .cursor_pointer()
                                    .px(px(10.))
                                    .py(px(4.))
                                    .rounded(px(99.))
                                    .bg(p.surface_elevated)
                                    .border_1()
                                    .border_color(p.hairline)
                                    .text_size(px(11.5))
                                    .text_color(p.text_secondary)
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.request_confirm(
                                            "恢复默认快捷键",
                                            "确定清空所有已录制的自定义全局快捷键吗？",
                                            "确认清空",
                                            ConfirmAction::ResetHotkeys,
                                            cx,
                                        );
                                    }))
                                    .child("恢复默认（全部清空）"),
                            ),
                    )
                    .into_any_element(),
            ))
            // 6. Local & Offline Storage
            .child(Self::render_settings_group(
                p,
                "本地与离线存储",
                v_flex()
                    .gap(px(12.))
                    .child(
                        h_flex()
                            .items_center()
                            .justify_between()
                            .child(
                                v_flex()
                                    .gap(px(2.))
                                    .child(
                                        div()
                                            .text_size(px(13.))
                                            .font_weight(FontWeight::MEDIUM)
                                            .text_color(p.text_primary)
                                            .child("离线下载占用"),
                                    )
                                    .child(
                                        div()
                                            .text_size(px(11.5))
                                            .text_color(p.text_tertiary)
                                            .child(format!("已保存 {} 首离线歌曲", self.downloads.len())),
                                    ),
                            )
                            .child(
                                div()
                                    .text_size(px(13.))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(p.accent)
                                    .child(format_bytes_mb(self.storage_downloads_bytes)),
                            ),
                    )
                    .child(
                        h_flex()
                            .items_center()
                            .justify_between()
                            .child(
                                v_flex()
                                    .gap(px(2.))
                                    .child(
                                        div()
                                            .text_size(px(13.))
                                            .font_weight(FontWeight::MEDIUM)
                                            .text_color(p.text_primary)
                                            .child("边听边存与封面缓存"),
                                    )
                                    .child(
                                        div()
                                            .text_size(px(11.5))
                                            .text_color(p.text_tertiary)
                                            .child("清理在线试听临时缓存与封面缩略图，不影响离线下载"),
                                    ),
                            )
                            .child(
                                div()
                                    .id("set-clear-cache")
                                    .cursor_pointer()
                                    .px(px(12.))
                                    .py(px(5.))
                                    .rounded(px(99.))
                                    .bg(p.surface_elevated)
                                    .border_1()
                                    .border_color(p.hairline_strong)
                                    .text_size(px(12.))
                                    .text_color(p.text_primary)
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.request_confirm(
                                            "清理缓存",
                                            "确定清理所有在线试听临时缓存与封面缩略图吗？不会影响已离线下载的歌曲。",
                                            "确认清理",
                                            ConfirmAction::ClearCaches,
                                            cx,
                                        );
                                    }))
                                    .child(format!(
                                        "{} · 清理",
                                        format_bytes_mb(self.storage_cache_bytes)
                                    )),
                            ),
                    )
                    .into_any_element(),
            ))
            // 7. LX Sync v4
            .child(Self::render_settings_group(
                p,
                "云端同步（LX Sync v4）",
                v_flex()
                    .gap(px(12.))
                    .child(
                        h_flex()
                            .items_center()
                            .justify_between()
                            .child(
                                div()
                                    .text_size(px(13.))
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(p.text_primary)
                                    .child(if let Some(dev) = paired_device.as_ref() {
                                        let name = if dev.server_name.is_empty() {
                                            dev.address.as_str()
                                        } else {
                                            dev.server_name.as_str()
                                        };
                                        format!("已配对服务器：{name}")
                                    } else {
                                        "连接自建或兼容的洛雪同步服务端（HTTPS + DPAPI 加密存储）"
                                            .to_string()
                                    }),
                            )
                            .child(
                                div()
                                    .px(px(8.))
                                    .py(px(2.))
                                    .rounded(px(99.))
                                    .bg(p.surface_elevated)
                                    .text_size(px(11.))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(sync_color)
                                    .child(sync_badge),
                            ),
                    )
                    .when(paired_device.is_none(), |el| {
                        el.child(
                            h_flex()
                                .w_full()
                                .gap(px(8.))
                                .child(div().flex_1().child(Input::new(&self.sync_address_input)))
                                .child(div().w(px(180.)).child(Input::new(&self.sync_code_input)))
                                .child(
                                    div()
                                        .id("sync-pair-btn")
                                        .cursor_pointer()
                                        .px(px(14.))
                                        .py(px(7.))
                                        .rounded(px(99.))
                                        .bg(p.accent)
                                        .text_size(px(12.))
                                        .font_weight(FontWeight::SEMIBOLD)
                                        .text_color(p.accent_fg)
                                        .on_click(cx.listener(|this, _, window, cx| {
                                            this.pair_and_sync_lx(window, cx);
                                        }))
                                        .child("配对并同步"),
                                ),
                        )
                    })
                    .when(paired_device.is_some(), |el| {
                        el.child(
                            h_flex()
                                .items_center()
                                .gap(px(8.))
                                .child(
                                    div()
                                        .id("sync-pull-now")
                                        .cursor_pointer()
                                        .px(px(13.))
                                        .py(px(6.))
                                        .rounded(px(99.))
                                        .bg(p.accent)
                                        .text_size(px(12.))
                                        .font_weight(FontWeight::SEMIBOLD)
                                        .text_color(p.accent_fg)
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            this.pull_lx_sync_now(cx);
                                        }))
                                        .child("立即拉取同步"),
                                )
                                .child(
                                    div()
                                        .id("sync-disconnect")
                                        .cursor_pointer()
                                        .px(px(12.))
                                        .py(px(6.))
                                        .rounded(px(99.))
                                        .bg(p.surface_elevated)
                                        .border_1()
                                        .border_color(p.hairline)
                                        .text_size(px(12.))
                                        .text_color(p.danger)
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            this.request_confirm(
                                                "断开洛雪同步",
                                                "确定断开当前设备的洛雪同步并清除本机加密凭据吗？本地歌单数据会保留。",
                                                "确认断开",
                                                ConfirmAction::DisconnectSync,
                                                cx,
                                            );
                                        }))
                                        .child("断开配对"),
                                ),
                        )
                    })
                    .when_some(
                        match &self.sync_state {
                            SyncState::Error(msg) => Some(msg.clone()),
                            _ => None,
                        },
                        |el, err| {
                            el.child(
                                div()
                                    .text_size(px(11.5))
                                    .text_color(p.danger)
                                    .child(err),
                            )
                        },
                    )
                    .into_any_element(),
            ))
            // 8. Karaoke Service & Local GPU Acceleration
            .child(Self::render_settings_group(
                p,
                "K 歌服务与本机 GPU 算力",
                v_flex()
                    .gap(px(12.))
                    .child(
                        h_flex()
                            .items_center()
                            .justify_between()
                            .child(
                                v_flex()
                                    .gap(px(2.))
                                    .child(
                                        div()
                                            .text_size(px(13.))
                                            .font_weight(FontWeight::MEDIUM)
                                            .text_color(p.text_primary)
                                            .child("本机推理环境"),
                                    )
                                    .child(
                                        div()
                                            .text_size(px(11.5))
                                            .text_color(p.text_tertiary)
                                            .child(match self.pymss_status.as_ref() {
                                                Some(st) => format!("GPU {} · Inst_Main / CREPE v5 {}", if st.cuda_ready { "CUDA 可用" } else { "不可用" }, if st.onnx_ready { "已检测" } else { "请检查 Python 和模型目录" }),
                                                None => "正在探测本机环境…".into(),
                                            }),
                                    ),
                            )
                            .child(
                                div()
                                    .id("set-reprobe-pymss")
                                    .cursor_pointer()
                                    .px(px(10.))
                                    .py(px(4.))
                                    .rounded(px(99.))
                                    .bg(p.surface_elevated)
                                    .border_1()
                                    .border_color(p.hairline)
                                    .text_size(px(11.5))
                                    .text_color(p.text_secondary)
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.refresh_pymss_status_async(cx);
                                    }))
                                    .child("重新探测"),
                            ),
                    )
                    .child(
                        h_flex()
                            .id("set-toggle-local-ai")
                            .cursor_pointer()
                            .hover(move |s| s.bg(p.surface_hover))
                            .items_center()
                            .justify_between()
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.karaoke_config.use_local_ai_compute =
                                    !this.karaoke_config.use_local_ai_compute;
                                this.karaoke_config.cloud_ai_explicit =
                                    !this.karaoke_config.use_local_ai_compute;
                                let _ = this.karaoke_store.save_config(&this.karaoke_config);
                                cx.notify();
                            }))
                            .child(
                                v_flex()
                                    .gap(px(2.))
                                    .child(
                                        div()
                                            .text_size(px(13.))
                                            .font_weight(FontWeight::MEDIUM)
                                            .text_color(p.text_primary)
                                            .child("使用本机 AI（GPU / CPU）"),
                                    )
                                    .child(
                                        div()
                                            .text_size(px(11.5))
                                            .text_color(p.text_tertiary)
                                            .child("关闭并保存即授权云端分离、上传原曲与同步。开启时仅在单独授权后上传分轨。"),
                                    ),
                            )
                            .child(Self::render_switch_pill(
                                p,
                                self.karaoke_config.use_local_ai_compute,
                            )),
                    )
                    .child(
                        h_flex()
                            .items_center()
                            .gap(px(8.))
                            .child(
                                div()
                                    .text_size(px(12.))
                                    .text_color(p.text_secondary)
                                    .child("默认分离模型"),
                            )
                            .child(
                                div()
                                    .id("set-kmodel-hyper")
                                    .cursor_pointer()
                                    .px(px(10.))
                                    .py(px(4.))
                                    .rounded(px(99.))
                                    .bg(if self.karaoke_config.resolved_pymss_model()
                                        == KaraokePymssModel::BsRoformerHyperAceV2
                                    {
                                        p.accent
                                    } else {
                                        p.surface_elevated
                                    })
                                    .text_size(px(11.5))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(if self.karaoke_config.resolved_pymss_model()
                                        == KaraokePymssModel::BsRoformerHyperAceV2
                                    {
                                        p.accent_fg
                                    } else {
                                        p.text_secondary
                                    })
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.karaoke_config.pymss_model =
                                            "BS_ROFORMER_HYPERACE_V2".to_string();
                                        let _ = this.karaoke_store.save_config(&this.karaoke_config);
                                        cx.notify();
                                    }))
                                    .child(KaraokePymssModel::BsRoformerHyperAceV2.label()),
                            )
                            .child(
                                div()
                                    .id("set-kmodel-kara2")
                                    .cursor_pointer()
                                    .px(px(10.))
                                    .py(px(4.))
                                    .rounded(px(99.))
                                    .bg(if self.karaoke_config.resolved_pymss_model()
                                        == KaraokePymssModel::DualityKara2
                                    {
                                        p.accent
                                    } else {
                                        p.surface_elevated
                                    })
                                    .text_size(px(11.5))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(if self.karaoke_config.resolved_pymss_model()
                                        == KaraokePymssModel::DualityKara2
                                    {
                                        p.accent_fg
                                    } else {
                                        p.text_secondary
                                    })
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.karaoke_config.pymss_model =
                                            "DUALITY_KARA2".to_string();
                                        let _ = this.karaoke_store.save_config(&this.karaoke_config);
                                        cx.notify();
                                    }))
                                    .child(KaraokePymssModel::DualityKara2.label()),
                            ),
                    )
                    .child(
                        h_flex()
                            .id("set-toggle-gpu")
                            .cursor_pointer()
                            .hover(move |s| s.bg(p.surface_hover))
                            .items_center()
                            .justify_between()
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.karaoke_config.use_pymss_gpu = !this.karaoke_config.use_pymss_gpu;
                                let _ = this.karaoke_store.save_config(&this.karaoke_config);
                                cx.notify();
                            }))
                            .child(
                                v_flex()
                                    .gap(px(2.))
                                    .child(
                                        div()
                                            .text_size(px(13.))
                                            .font_weight(FontWeight::MEDIUM)
                                            .text_color(p.text_primary)
                                            .child("优先使用 pymss GPU 算力"),
                                    )
                                    .child(
                                        div()
                                            .text_size(px(11.5))
                                            .text_color(p.text_tertiary)
                                            .child("关闭或显卡扩展不可用时自动使用本机 CPU Inst_Main 分离模型"),
                                    ),
                            )
                            .child(Self::render_switch_pill(p, self.karaoke_config.use_pymss_gpu)),
                    )
                    .child(
                        h_flex()
                            .id("set-toggle-auto-upload")
                            .cursor_pointer()
                            .hover(move |s| s.bg(p.surface_hover))
                            .items_center()
                            .justify_between()
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.karaoke_config.auto_upload_local_stems =
                                    !this.karaoke_config.auto_upload_local_stems;
                                let _ = this.karaoke_store.save_config(&this.karaoke_config);
                                cx.notify();
                            }))
                            .child(
                                v_flex()
                                    .gap(px(2.))
                                    .child(
                                        div()
                                            .text_size(px(13.))
                                            .font_weight(FontWeight::MEDIUM)
                                            .text_color(p.text_primary)
                                            .child("本机算完自动上传伴奏到云端缓存"),
                                    )
                                    .child(
                                        div()
                                            .text_size(px(11.5))
                                            .text_color(p.text_tertiary)
                                            .child("手机端开唱同一首歌时可直接秒开复用（需配置下方 K 歌服务端）"),
                                    ),
                            )
                            .child(Self::render_switch_pill(
                                p,
                                self.karaoke_config.auto_upload_local_stems,
                            )),
                    )
                    .child(
                        h_flex()
                            .w_full()
                            .gap(px(8.))
                            .child(div().flex_1().child(Input::new(&self.karaoke_url_input)))
                            .child(div().w(px(170.)).child(Input::new(&self.karaoke_token_input)))
                            .child(
                                div()
                                    .id("set-kserver-test")
                                    .cursor_pointer()
                                    .px(px(11.))
                                    .py(px(7.))
                                    .rounded(px(99.))
                                    .bg(p.surface_elevated)
                                    .border_1()
                                    .border_color(p.hairline_strong)
                                    .text_size(px(12.))
                                    .text_color(p.text_primary)
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.test_karaoke_server_health(cx);
                                    }))
                                    .child("测试连接"),
                            )
                            .child(
                                div()
                                    .id("set-kserver-save")
                                    .cursor_pointer()
                                    .px(px(13.))
                                    .py(px(7.))
                                    .rounded(px(99.))
                                    .bg(p.accent)
                                    .text_size(px(12.))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(p.accent_fg)
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.save_karaoke_server_settings(cx);
                                    }))
                                    .child("保存"),
                            ),
                    )
                    .when_some(self.karaoke_health_text.as_ref(), |el, msg| {
                        el.child(
                            div()
                                .text_size(px(11.5))
                                .text_color(p.accent)
                                .child(msg.clone()),
                        )
                    })
                    .into_any_element(),
            ))
            // 9. About & GitHub Auto-Updater
            .child(Self::render_settings_group(
                p,
                "关于与软件更新",
                v_flex()
                    .gap(px(12.))
                    .child(
                        h_flex()
                            .items_center()
                            .justify_between()
                            .child(
                                v_flex()
                                    .gap(px(2.))
                                    .child(
                                        div()
                                            .text_size(px(13.5))
                                            .font_weight(FontWeight::SEMIBOLD)
                                            .text_color(p.text_primary)
                                            .child(format!("轻雪音乐 (LX Pure Rust) v{APP_VERSION}")),
                                    )
                                    .child(
                                        div()
                                            .text_size(px(11.5))
                                            .text_color(p.text_tertiary)
                                            .child(format!(
                                                "输出设备：{} · 原生音频引擎{}",
                                                self.diagnostics.default_output,
                                                if self.diagnostics.audio_caps.is_some() {
                                                    "就绪"
                                                } else {
                                                    "未加载"
                                                }
                                            )),
                                    ),
                            )
                            .child(
                                div()
                                    .id("set-check-update")
                                    .cursor_pointer()
                                    .px(px(13.))
                                    .py(px(6.))
                                    .rounded(px(99.))
                                    .bg(p.accent_soft)
                                    .border_1()
                                    .border_color(p.accent_border)
                                    .text_size(px(12.))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(p.accent)
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.check_for_updates(true, cx);
                                    }))
                                    .child(if self.update_checking {
                                        "检查中…"
                                    } else {
                                        "检查新版本"
                                    }),
                            ),
                    )
                    .when_some(update_detail_el, |el, detail| el.child(detail))
                    .into_any_element(),
            ));

        div()
            .id("settings-scroll")
            .flex_1()
            .min_h_0()
            .w_full()
            .overflow_y_scroll()
            .child(
                v_flex()
                    .w_full()
                    .items_center()
                    .px(px(12.))
                    .child(body),
            )
            .into_any_element()
    }
}
