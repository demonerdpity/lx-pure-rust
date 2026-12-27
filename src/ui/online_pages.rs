use gpui::{
    Animation, AnimationExt, AnyElement, Context, FontWeight, InteractiveElement, IntoElement,
    MouseButton, ParentElement, SharedString, StatefulInteractiveElement, Styled, Window, div,
    linear_color_stop, linear_gradient, prelude::FluentBuilder as _, px, relative, rgb, rgba,
    uniform_list,
};
use gpui_component::{Icon, h_flex, input::Input, tooltip::Tooltip, v_flex};
use gpui_kit_assets::IconName;
use std::collections::HashSet;
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use crate::core::catalog::{
    cached_cover_path_if_exists, ensure_cached_cover, get_hot_playlists, get_leaderboard_detail,
    get_playlist_detail, import_shared_playlist, leaderboards, search_aggregated, search_platform,
};
use crate::core::downloads::{DownloadRecord, DownloadStatus, DownloadTaskState, download_track_with_fallback};
use crate::core::models::{AudioQuality, LeaderboardItem, MusicSource, Track};
use crate::core::sources::{
    StoredSource, check_source_health, fetch_script_from_url, parse_script_metadata,
    resolve_playable_url,
};
use crate::native::media::NativeMediaApi;
use crate::ui::player_full::render_cover_art;
use crate::ui::shell::{ConfirmAction, Destination, LxPureApp, render_row_index};
use crate::ui::theme::LxPalette;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SearchScope {
    All,
    Wy,
    Tx,
    Kw,
    Kg,
}

impl SearchScope {
    pub fn all() -> &'static [SearchScope] {
        &[
            SearchScope::All,
            SearchScope::Wy,
            SearchScope::Tx,
            SearchScope::Kw,
            SearchScope::Kg,
        ]
    }

    pub fn label(self) -> &'static str {
        match self {
            SearchScope::All => "聚合",
            SearchScope::Wy => "网易云",
            SearchScope::Tx => "QQ 音乐",
            SearchScope::Kw => "酷我",
            SearchScope::Kg => "酷狗",
        }
    }
}

impl LxPureApp {
    pub(crate) fn downloaded_quality(&self, track_id: &str) -> Option<AudioQuality> {
        self.downloads
            .iter()
            .find(|r| r.track_id == track_id && Path::new(&r.file_path).is_file())
            .map(|r| r.quality)
    }

    pub(crate) fn downloaded_path(&self, track_id: &str) -> Option<String> {
        self.downloads
            .iter()
            .find(|r| r.track_id == track_id && Path::new(&r.file_path).is_file())
            .map(|r| r.file_path.clone())
    }

    pub(crate) fn resolved_cover_for(&self, track: &Track) -> Option<String> {
        if let Some(local) = track.cover_path.as_deref() {
            if Path::new(local).is_file() {
                return Some(local.to_string());
            }
        }
        let url = track.cover_url.as_deref()?.trim();
        if url.is_empty() {
            return None;
        }
        if let Some(cached) = self.cover_cache_map.get(url) {
            return Some(cached.clone());
        }
        cached_cover_path_if_exists(url, &self.store.covers_dir())
    }

    pub(crate) fn ensure_visible_covers(&mut self, tracks: &[Track], cx: &mut Context<Self>) {
        let covers_dir = self.store.covers_dir();
        let mut to_fetch = Vec::new();
        for track in tracks {
            if track
                .cover_path
                .as_deref()
                .is_some_and(|p| Path::new(p).is_file())
            {
                continue;
            }
            let Some(url) = track.cover_url.as_deref().map(str::trim) else {
                continue;
            };
            if url.is_empty() || self.cover_cache_map.contains_key(url) {
                continue;
            }
            if let Some(disk_path) = cached_cover_path_if_exists(url, &covers_dir) {
                self.cover_cache_map.insert(url.to_string(), disk_path);
                continue;
            }
            if !self.cover_inflight.contains(url) && !self.cover_failed.contains(url) {
                to_fetch.push(url.to_string());
            }
        }
        if !to_fetch.is_empty() {
            self.cache_cover_urls_async(to_fetch, cx);
        }
    }

    pub(crate) fn cache_cover_urls_async(&mut self, urls: Vec<String>, cx: &mut Context<Self>) {
        let covers_dir = self.store.covers_dir();
        let mut missing = Vec::new();
        let mut seen = HashSet::new();
        for raw in urls {
            let url = raw.trim().to_string();
            if url.is_empty() || !seen.insert(url.clone()) {
                continue;
            }
            if self.cover_cache_map.contains_key(&url)
                || self.cover_inflight.contains(&url)
                || self.cover_failed.contains(&url)
            {
                continue;
            }
            if let Some(disk_path) = cached_cover_path_if_exists(&url, &covers_dir) {
                self.cover_cache_map.insert(url, disk_path);
                continue;
            }
            self.cover_inflight.insert(url.clone());
            missing.push(url);
            if missing.len() >= 18 {
                break;
            }
        }
        if missing.is_empty() {
            return;
        }
        cx.spawn(async move |weak, cx| {
            let fetched: Vec<(String, Option<String>)> = cx
                .background_executor()
                .spawn(async move {
                    missing
                        .into_iter()
                        .map(|url| {
                            let res = ensure_cached_cover(&url, &covers_dir);
                            (url, res)
                        })
                        .collect()
                })
                .await;
            let _ = weak.update(cx, |this, cx| {
                let mut any_hit = false;
                for (url, path_opt) in fetched {
                    this.cover_inflight.remove(&url);
                    if let Some(path) = path_opt {
                        this.cover_cache_map.insert(url, path);
                        any_hit = true;
                    } else {
                        this.cover_failed.insert(url);
                    }
                }
                if any_hit {
                    cx.notify();
                }
            });
        })
        .detach();
    }

    // -----------------------------------------------------------------------
    // Custom Sources actions
    // -----------------------------------------------------------------------

    pub(crate) fn save_sources(&self) {
        if let Err(err) = self.source_store.save(&self.sources) {
            tracing::warn!("Failed to persist sources.json: {err:#}");
        }
    }

    pub(crate) fn save_downloads(&self) {
        if let Err(err) = self.download_store.save(&self.downloads) {
            tracing::warn!("Failed to persist downloads.json: {err:#}");
        }
    }

    pub(crate) fn import_source_from_url(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let raw_url = self.source_url_input.read(cx).value().trim().to_string();
        if raw_url.is_empty() {
            self.status_toast = Some("请输入音源脚本的 HTTP/HTTPS 链接".to_string());
            cx.notify();
            return;
        }
        self.source_importing = true;
        self.status_toast = Some("正在下载并解析自定义音源脚本…".to_string());
        self.source_url_input
            .update(cx, |input, cx| input.set_value("", window, cx));
        cx.notify();

        cx.spawn(async move |weak, cx| {
            let result = cx
                .background_executor()
                .spawn(async move {
                    let (normalized_url, text) = fetch_script_from_url(&raw_url)?;
                    let fallback = normalized_url
                        .rsplit('/')
                        .next()
                        .unwrap_or("网络音源")
                        .trim_end_matches(".js");
                    let mut src = parse_script_metadata(&text, fallback)?;
                    src.source_url = Some(normalized_url);
                    match check_source_health(&src) {
                        Ok(info) => {
                            src.supported_platforms = info.sources;
                            src.last_status = "可用".to_string();
                            src.enabled = true;
                        }
                        Err(err) => {
                            src.last_status = format!("验证失败：{err:#}");
                            src.enabled = false;
                        }
                    }
                    anyhow::Ok(src)
                })
                .await;

            let _ = weak.update(cx, |this, cx| {
                this.source_importing = false;
                match result {
                    Ok(source) => {
                        let name = source.name.clone();
                        let status = source.last_status.clone();
                        this.upsert_source(source);
                        this.status_toast = Some(format!("已导入音源「{name}」（{status}）"));
                    }
                    Err(err) => {
                        this.status_toast = Some(format!("导入失败：{err:#}"));
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    pub(crate) fn import_source_from_file(&mut self, cx: &mut Context<Self>) {
        if self.source_importing {
            return;
        }
        self.source_importing = true;
        self.status_toast = Some("正在打开系统文件选择器…".to_string());
        cx.notify();

        cx.spawn(async move |weak, cx| {
            let result = cx
                .background_executor()
                .spawn(async move {
                    let api = NativeMediaApi::global()?;
                    let files = api.open_files(
                        "选择自定义音源脚本 (.js)",
                        "JavaScript 音源脚本",
                        "*.js",
                        false,
                    );
                    let Some(path) = files.into_iter().next() else {
                        return anyhow::Ok(None);
                    };
                    let text = std::fs::read_to_string(&path)?;
                    let fallback = path
                        .file_stem()
                        .and_then(|s| s.to_str())
                        .unwrap_or("本地音源");
                    let mut src = parse_script_metadata(&text, fallback)?;
                    match check_source_health(&src) {
                        Ok(info) => {
                            src.supported_platforms = info.sources;
                            src.last_status = "可用".to_string();
                            src.enabled = true;
                        }
                        Err(err) => {
                            src.last_status = format!("验证失败：{err:#}");
                            src.enabled = false;
                        }
                    }
                    anyhow::Ok(Some(src))
                })
                .await;

            let _ = weak.update(cx, |this, cx| {
                this.source_importing = false;
                match result {
                    Ok(Some(source)) => {
                        let name = source.name.clone();
                        let status = source.last_status.clone();
                        this.upsert_source(source);
                        this.status_toast = Some(format!("已导入本地音源「{name}」（{status}）"));
                    }
                    Ok(None) => {
                        this.status_toast = None;
                    }
                    Err(err) => {
                        this.status_toast = Some(format!("导入失败：{err:#}"));
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn upsert_source(&mut self, source: StoredSource) {
        if let Some(existing) = self.sources.iter_mut().find(|s| s.id == source.id) {
            *existing = source;
        } else {
            self.sources.insert(0, source);
        }
        if self.sources.len() > 30 {
            self.sources.truncate(30);
        }
        self.save_sources();
    }

    pub(crate) fn verify_source_by_id(&mut self, source_id: String, cx: &mut Context<Self>) {
        let Some(source) = self.sources.iter().find(|s| s.id == source_id).cloned() else {
            return;
        };
        self.source_busy_id = Some(source_id.clone());
        self.status_toast = Some(format!("正在沙箱验证音源「{}」…", source.name));
        cx.notify();

        cx.spawn(async move |weak, cx| {
            let res = cx
                .background_executor()
                .spawn(async move { check_source_health(&source) })
                .await;
            let _ = weak.update(cx, |this, cx| {
                if this.source_busy_id.as_deref() == Some(source_id.as_str()) {
                    this.source_busy_id = None;
                }
                if let Some(slot) = this.sources.iter_mut().find(|s| s.id == source_id) {
                    match res {
                        Ok(info) => {
                            let count = info.sources.len();
                            slot.supported_platforms = info.sources;
                            slot.last_status = "可用".to_string();
                            this.status_toast =
                                Some(format!("音源「{}」验证通过，支持 {count} 个平台", slot.name));
                        }
                        Err(err) => {
                            slot.last_status = format!("验证失败：{err:#}");
                            this.status_toast = Some(format!("音源验证失败：{err:#}"));
                        }
                    }
                }
                this.save_sources();
                cx.notify();
            });
        })
        .detach();
    }

    pub(crate) fn refresh_source_by_id(&mut self, source_id: String, cx: &mut Context<Self>) {
        let Some(source) = self.sources.iter().find(|s| s.id == source_id).cloned() else {
            return;
        };
        let Some(url) = source.source_url.clone() else {
            return;
        };
        self.source_busy_id = Some(source_id.clone());
        self.status_toast = Some(format!("正在从链接更新「{}」…", source.name));
        cx.notify();

        cx.spawn(async move |weak, cx| {
            let res = cx
                .background_executor()
                .spawn(async move {
                    let (norm, text) = fetch_script_from_url(&url)?;
                    let mut updated = parse_script_metadata(&text, &source.name)?;
                    updated.id = source.id.clone();
                    updated.source_url = Some(norm);
                    updated.enabled = source.enabled;
                    match check_source_health(&updated) {
                        Ok(info) => {
                            updated.supported_platforms = info.sources;
                            updated.last_status = "可用".to_string();
                        }
                        Err(err) => {
                            updated.last_status = format!("验证失败：{err:#}");
                        }
                    }
                    anyhow::Ok(updated)
                })
                .await;
            let _ = weak.update(cx, |this, cx| {
                if this.source_busy_id.as_deref() == Some(source_id.as_str()) {
                    this.source_busy_id = None;
                }
                match res {
                    Ok(updated) => {
                        let name = updated.name.clone();
                        let ver = updated.version.clone();
                        this.upsert_source(updated);
                        this.status_toast = Some(format!("已更新「{name}」至 v{ver}"));
                    }
                    Err(err) => {
                        this.status_toast = Some(format!("更新音源失败：{err:#}"));
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    // -----------------------------------------------------------------------
    // Online Search actions
    // -----------------------------------------------------------------------

    pub(crate) fn run_online_search(&mut self, cx: &mut Context<Self>) {
        let query = self.search_input.read(cx).value().trim().to_string();
        if query.is_empty() {
            return;
        }
        let scope = self.search_scope;
        self.searching = true;
        self.selected_track_ids.clear();
        self.status_toast = Some(format!("正在搜索「{query}」…"));
        cx.notify();

        cx.spawn(async move |weak, cx| {
            let result = cx
                .background_executor()
                .spawn(async move {
                    match scope {
                        SearchScope::All => Ok(search_aggregated(&query, 15)),
                        SearchScope::Wy => search_platform(MusicSource::Wy, &query, 1, 30),
                        SearchScope::Tx => search_platform(MusicSource::Tx, &query, 1, 30),
                        SearchScope::Kw => search_platform(MusicSource::Kw, &query, 1, 30),
                        SearchScope::Kg => search_platform(MusicSource::Kg, &query, 1, 30),
                    }
                })
                .await;

            let _ = weak.update(cx, |this, cx| {
                this.searching = false;
                match result {
                    Ok(tracks) => {
                        let count = tracks.len();
                        let cover_urls: Vec<String> = tracks
                            .iter()
                            .filter_map(|t| t.cover_url.clone())
                            .collect();
                        this.search_results = tracks;
                        this.status_toast = Some(format!("共找到 {count} 首歌曲"));
                        this.cache_cover_urls_async(cover_urls, cx);
                    }
                    Err(err) => {
                        this.status_toast = Some(format!("搜索失败：{err:#}"));
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    // -----------------------------------------------------------------------
    // Discover & Share Import actions
    // -----------------------------------------------------------------------

    pub(crate) fn load_discover_overview(&mut self, source: MusicSource, cx: &mut Context<Self>) {
        self.discover_source = source;
        self.discover_detail = None;
        self.discover_loading = true;
        self.selected_track_ids.clear();
        self.multi_select_mode = false;
        cx.notify();

        cx.spawn(async move |weak, cx| {
            let res = cx
                .background_executor()
                .spawn(async move { get_hot_playlists(source, 1, 18) })
                .await;
            let _ = weak.update(cx, |this, cx| {
                if this.discover_source != source {
                    return;
                }
                this.discover_loading = false;
                match res {
                    Ok(list) => {
                        let urls: Vec<String> =
                            list.iter().filter_map(|p| p.cover_url.clone()).collect();
                        this.discover_playlists = list;
                        this.cache_cover_urls_async(urls, cx);
                    }
                    Err(err) => {
                        this.status_toast = Some(format!("加载热门歌单失败：{err:#}"));
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    pub(crate) fn open_discover_playlist(
        &mut self,
        source: MusicSource,
        playlist_id: String,
        cx: &mut Context<Self>,
    ) {
        self.discover_loading = true;
        self.selected_track_ids.clear();
        self.multi_select_mode = false;
        self.status_toast = Some("正在加载歌单曲目…".to_string());
        cx.notify();

        cx.spawn(async move |weak, cx| {
            let res = cx
                .background_executor()
                .spawn(async move { get_playlist_detail(source, &playlist_id) })
                .await;
            let _ = weak.update(cx, |this, cx| {
                this.discover_loading = false;
                match res {
                    Ok(detail) => {
                        let mut urls: Vec<String> = detail
                            .tracks
                            .iter()
                            .filter_map(|t| t.cover_url.clone())
                            .collect();
                        if let Some(c) = detail.cover_url.clone() {
                            urls.insert(0, c);
                        }
                        this.status_toast =
                            Some(format!("已加载「{}」（{} 首）", detail.name, detail.tracks.len()));
                        this.discover_detail = Some(detail);
                        this.cache_cover_urls_async(urls, cx);
                    }
                    Err(err) => {
                        this.status_toast = Some(format!("加载歌单失败：{err:#}"));
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    pub(crate) fn open_discover_leaderboard(
        &mut self,
        board: LeaderboardItem,
        cx: &mut Context<Self>,
    ) {
        let name = board.name.clone();
        self.discover_loading = true;
        self.selected_track_ids.clear();
        self.multi_select_mode = false;
        self.status_toast = Some(format!("正在加载「{name}」…"));
        cx.notify();

        cx.spawn(async move |weak, cx| {
            let res = cx
                .background_executor()
                .spawn(async move { get_leaderboard_detail(&board) })
                .await;
            let _ = weak.update(cx, |this, cx| {
                this.discover_loading = false;
                match res {
                    Ok(detail) => {
                        let mut urls: Vec<String> = detail
                            .tracks
                            .iter()
                            .filter_map(|t| t.cover_url.clone())
                            .collect();
                        if let Some(c) = detail.cover_url.clone() {
                            urls.insert(0, c);
                        }
                        this.status_toast =
                            Some(format!("已加载「{}」（{} 首）", detail.name, detail.tracks.len()));
                        this.discover_detail = Some(detail);
                        this.cache_cover_urls_async(urls, cx);
                    }
                    Err(err) => {
                        this.status_toast = Some(format!("加载榜单失败：{err:#}"));
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    pub(crate) fn import_network_playlist_from_input(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let raw = self.share_url_input.read(cx).value().trim().to_string();
        if raw.is_empty() {
            self.status_toast = Some("请粘贴网易云 / QQ / 酷我歌单分享链接或纯数字 ID".to_string());
            cx.notify();
            return;
        }
        self.discover_loading = true;
        self.status_toast = Some("正在解析网络歌单链接…".to_string());
        self.share_url_input
            .update(cx, |input, cx| input.set_value("", window, cx));
        cx.notify();

        cx.spawn(async move |weak, cx| {
            let res = cx
                .background_executor()
                .spawn(async move { import_shared_playlist(&raw) })
                .await;
            let _ = weak.update(cx, |this, cx| {
                this.discover_loading = false;
                match res {
                    Ok(detail) => {
                        let mut urls: Vec<String> = detail
                            .tracks
                            .iter()
                            .filter_map(|t| t.cover_url.clone())
                            .collect();
                        if let Some(c) = detail.cover_url.clone() {
                            urls.insert(0, c);
                        }
                        this.status_toast = Some(format!(
                            "已解析歌单「{}」（{} 首），可试听或一键存入自建歌单",
                            detail.name,
                            detail.tracks.len()
                        ));
                        this.discover_detail = Some(detail);
                        this.cache_cover_urls_async(urls, cx);
                    }
                    Err(err) => {
                        this.status_toast = Some(format!("歌单解析失败：{err:#}"));
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    // -----------------------------------------------------------------------
    // Batch Download actions (with downward quality fallback)
    // -----------------------------------------------------------------------

    pub(crate) fn enqueue_batch_downloads(
        &mut self,
        tracks: Vec<Track>,
        preferred: AudioQuality,
        cx: &mut Context<Self>,
    ) {
        if tracks.is_empty() {
            return;
        }
        if !self.sources.iter().any(|s| s.enabled) {
            self.status_toast = Some("请先在「音源」页导入并启用至少一个自定义音源".to_string());
            cx.notify();
            return;
        }
        let mut to_run = Vec::new();
        for track in tracks {
            if self.downloaded_quality(&track.id).is_some() {
                continue;
            }
            if self
                .download_tasks
                .iter()
                .any(|t| t.track_id == track.id && matches!(t.status, DownloadStatus::Queued | DownloadStatus::Resolving | DownloadStatus::Downloading))
            {
                continue;
            }
            self.download_tasks.insert(
                0,
                DownloadTaskState {
                    track_id: track.id.clone(),
                    title: track.title.clone(),
                    artist: track.artist.clone(),
                    target_quality: preferred,
                    resolved_quality: None,
                    status: DownloadStatus::Queued,
                    progress: 0.0,
                    error: None,
                },
            );
            to_run.push(track);
        }
        if to_run.is_empty() {
            self.status_toast = Some("所选歌曲均已下载或正在队列中".to_string());
            cx.notify();
            return;
        }

        let count = to_run.len();
        self.status_toast = Some(format!(
            "已加入 {count} 首歌曲至下载队列（优先 {}，自动向下兼容）",
            preferred.downloaded_label()
        ));
        self.multi_select_mode = false;
        self.selected_track_ids.clear();
        cx.notify();

        let sources = self.sources.clone();
        let auto_fallback = self.library.auto_fallback_source;
        let downloads_dir = self.download_store.downloads_dir();
        let progress_shared: Arc<Mutex<Vec<(String, DownloadStatus, Option<AudioQuality>, f32, Option<String>)>>> =
            Arc::new(Mutex::new(Vec::new()));
        let completed_shared: Arc<Mutex<Vec<DownloadRecord>>> = Arc::new(Mutex::new(Vec::new()));
        let done_flag = Arc::new(std::sync::atomic::AtomicBool::new(false));

        let prog_worker = Arc::clone(&progress_shared);
        let comp_worker = Arc::clone(&completed_shared);
        let done_worker = Arc::clone(&done_flag);

        std::thread::spawn(move || {
            for track in to_run {
                let tid = track.id.clone();
                let res = download_track_with_fallback(
                    &track,
                    preferred,
                    &downloads_dir,
                    |quality| {
                        resolve_playable_url(&sources, &track, quality, auto_fallback).map(|r| r.url)
                    },
                    |status, resolved_q, frac| {
                        if let Ok(mut guard) = prog_worker.lock() {
                            guard.push((tid.clone(), status, resolved_q, frac, None));
                        }
                    },
                );
                match res {
                    Ok(record) => {
                        if let Ok(mut guard) = comp_worker.lock() {
                            guard.push(record);
                        }
                    }
                    Err(err) => {
                        if let Ok(mut guard) = prog_worker.lock() {
                            guard.push((
                                tid.clone(),
                                DownloadStatus::Failed,
                                None,
                                0.0,
                                Some(format!("{err:#}")),
                            ));
                        }
                    }
                }
            }
            done_worker.store(true, std::sync::atomic::Ordering::Release);
        });

        cx.spawn(async move |weak, cx| loop {
            cx.background_executor().timer(Duration::from_millis(180)).await;
            let updates = progress_shared
                .lock()
                .map(|mut g| std::mem::take(&mut *g))
                .unwrap_or_default();
            let newly_done = completed_shared
                .lock()
                .map(|mut g| std::mem::take(&mut *g))
                .unwrap_or_default();
            let finished = done_flag.load(std::sync::atomic::Ordering::Acquire);

            if !updates.is_empty() || !newly_done.is_empty() || finished {
                let keep = weak
                    .update(cx, |this, cx| {
                        for (tid, status, resolved_q, frac, err) in updates {
                            if let Some(task) =
                                this.download_tasks.iter_mut().find(|t| t.track_id == tid)
                            {
                                task.status = status;
                                if resolved_q.is_some() {
                                    task.resolved_quality = resolved_q;
                                }
                                task.progress = frac;
                                if err.is_some() {
                                    task.error = err;
                                }
                            }
                        }
                        if !newly_done.is_empty() {
                            for rec in newly_done {
                                this.downloads.retain(|r| r.track_id != rec.track_id);
                                this.downloads.insert(0, rec);
                            }
                            this.save_downloads();
                        }
                        if finished {
                            this.status_toast = Some("批量下载队列已处理完毕".to_string());
                        }
                        cx.notify();
                    })
                    .is_ok();
                if !keep || finished {
                    break;
                }
            }
        })
        .detach();
    }

    pub(crate) fn remove_download_by_id_silent(&mut self, track_id: &str) {
        if let Some(pos) = self.downloads.iter().position(|r| r.track_id == track_id) {
            let removed = self.downloads.remove(pos);
            let _ = std::fs::remove_file(&removed.file_path);
        }
    }

    #[allow(dead_code)]
    pub(crate) fn remove_download_by_id(&mut self, track_id: &str, cx: &mut Context<Self>) {
        if let Some(pos) = self.downloads.iter().position(|r| r.track_id == track_id) {
            let removed = self.downloads.remove(pos);
            let _ = std::fs::remove_file(&removed.file_path);
            self.save_downloads();
            self.show_toast(format!("已删除离线文件「{}」", removed.track.title), cx);
        }
    }

    // -----------------------------------------------------------------------
    // Shared UI Helpers: Quality Selector & Online Track Table with Multi-Select
    // -----------------------------------------------------------------------

    fn render_quality_picker(
        &self,
        p: LxPalette,
        prefix: &'static str,
        current: AudioQuality,
        for_playback: bool,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let mut row = h_flex().items_center().gap(px(4.));
        for q in AudioQuality::all().iter().copied() {
            let active = q == current;
            let id = SharedString::from(format!("{prefix}-q-{}", q.lx_type()));
            row = row.child(
                div()
                    .id(id)
                    .cursor_pointer()
                    .px(px(9.))
                    .py(px(4.))
                    .rounded(px(99.))
                    .bg(if active { p.accent } else { p.surface_elevated })
                    .border_1()
                    .border_color(if active { p.accent } else { p.hairline })
                    .text_size(px(11.))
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
                    .when(!active, |el| el.hover(move |s| s.bg(p.surface_hover)))
                    .when(active, |el| el.hover(move |s| s.opacity(0.9)))
                    .active(move |s| s.opacity(0.78))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        if for_playback {
                            this.library.preferred_quality = q;
                            this.save_library();
                        } else {
                            this.download_quality = q;
                        }
                        cx.notify();
                    }))
                    .child(q.downloaded_label()),
            );
        }
        row
    }

    pub(crate) fn render_downloaded_badge(&self, p: LxPalette, track_id: &str) -> Option<AnyElement> {
        let q = self.downloaded_quality(track_id)?;
        Some(
            div()
                .px(px(7.))
                .py(px(2.))
                .rounded(px(6.))
                .bg(rgba(0x10B98126))
                .border_1()
                .border_color(rgba(0x10B98155))
                .text_size(px(10.5))
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(p.success)
                .child(q.downloaded_label())
                .into_any_element(),
        )
    }

    fn render_multi_select_toolbar(
        &self,
        p: LxPalette,
        prefix: &'static str,
        tracks: &[Track],
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let total = tracks.len();
        let selected_count = tracks
            .iter()
            .filter(|t| self.selected_track_ids.contains(&t.id))
            .count();
        let all_ids: HashSet<String> = tracks.iter().map(|t| t.id.clone()).collect();
        let selected_tracks: Vec<Track> = tracks
            .iter()
            .filter(|t| self.selected_track_ids.contains(&t.id))
            .cloned()
            .collect();
        let preferred = self.download_quality;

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
                            .child(if self.multi_select_mode {
                                "退出多选"
                            } else {
                                "多选下载"
                            }),
                    )
                    .when(self.multi_select_mode, |el| {
                        let all_selected = total > 0 && selected_count == total;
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
                                .child(if all_selected { "取消全选" } else { "全选本页" }),
                        )
                        .child(
                            div()
                                .text_size(px(12.))
                                .text_color(p.text_secondary)
                                .child(format!("已选 {selected_count} 首")),
                        )
                    }),
            )
            .child(
                h_flex()
                    .items_center()
                    .gap(px(8.))
                    .child(
                        div()
                            .text_size(px(11.5))
                            .text_color(p.text_tertiary)
                            .child("下载音质"),
                    )
                    .child(self.render_quality_picker(p, prefix, preferred, false, cx))
                    .when(self.multi_select_mode && selected_count > 0, |el| {
                        let sel_pl = selected_tracks.clone();
                        el.child(
                            div()
                                .id(SharedString::from(format!("{prefix}-batch-pl")))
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
                                    this.open_playlist_picker(sel_pl.clone(), cx);
                                }))
                                .child(
                                    Icon::new(IconName::ListPlus)
                                        .size(px(12.5))
                                        .text_color(p.accent),
                                )
                                .child(format!("加到歌单 ({selected_count})")),
                        )
                        .child(
                            div()
                                .id(SharedString::from(format!("{prefix}-batch-dl")))
                                .cursor_pointer()
                                .px(px(13.))
                                .py(px(5.))
                                .rounded(px(99.))
                                .bg(p.accent)
                                .flex()
                                .items_center()
                                .gap(px(5.))
                                .text_size(px(12.))
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(p.accent_fg)
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.enqueue_batch_downloads(
                                        selected_tracks.clone(),
                                        preferred,
                                        cx,
                                    );
                                }))
                                .child(
                                    Icon::new(IconName::Download)
                                        .size(px(13.))
                                        .text_color(p.accent_fg),
                                )
                                .child(format!("批量下载 ({selected_count})")),
                        )
                    }),
            )
    }

    fn render_online_track_list(
        &self,
        p: LxPalette,
        prefix: &'static str,
        tracks: Vec<Track>,
        empty_title: &'static str,
        empty_hint: &'static str,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        if tracks.is_empty() {
            let loading = prefix == "search" && self.searching;
            let icon_el: AnyElement = if loading {
                div()
                    .with_animation(
                        SharedString::from("search-loading-pulse"),
                        Animation::new(Duration::from_millis(900))
                            .repeat()
                            .with_max_fps(20.),
                        |el, progress| {
                            let wave = 0.5 - 0.5 * (progress * std::f32::consts::TAU).cos();
                            el.opacity(0.35 + wave * 0.65)
                        },
                    )
                    .child(Icon::new(IconName::LoaderCircle).size(px(28.)).text_color(p.accent))
                    .into_any_element()
            } else {
                Icon::new(IconName::Search)
                    .size(px(28.))
                    .text_color(p.text_tertiary)
                    .into_any_element()
            };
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
                .child(icon_el)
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
        let list_id = SharedString::from(format!("{prefix}-online-uniform"));
        let scroll_handle = self.online_list_scroll.clone();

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
                        let is_playing = this.snapshot.is_playing;
                        let preferred_dl = this.download_quality;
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
                            let track_for_dl = track.clone();
                            let track_for_ctx = track.clone();
                            let track_for_more = track.clone();
                            let tid_toggle = track.id.clone();
                            let alt_count = track.alternates.len();
                            let row_group = SharedString::from(format!(
                                "{prefix}-online-row-group-{idx}"
                            ));

                            out.push(
                                h_flex()
                                    .id(SharedString::from(format!("{prefix}-row-{idx}")))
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
                                                idx,
                                                None,
                                                false,
                                                cx,
                                            );
                                        }),
                                    )
                                    .on_click(cx.listener(move |this, _, window, cx| {
                                        this.context_menu = None;
                                        if multi_mode {
                                            if !this.selected_track_ids.remove(&tid_toggle) {
                                                this.selected_track_ids.insert(tid_toggle.clone());
                                            }
                                            cx.notify();
                                        } else {
                                            this.play_tracks((*list_play).clone(), idx, window, cx);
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
                                            .w(px(24.))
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
                                                    .group_hover(row_group.clone(), |s| {
                                                        s.opacity(1.)
                                                    })
                                                    .flex()
                                                    .items_center()
                                                    .justify_center()
                                                    .child(
                                                        Icon::new(IconName::Play)
                                                            .size(px(16.))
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
                                                            .text_size(px(14.))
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
                                                            .flex_shrink_0()
                                                            .px(px(5.))
                                                            .py(px(1.))
                                                            .rounded(px(4.))
                                                            .bg(p.surface_elevated)
                                                            .text_size(px(10.))
                                                            .text_color(p.text_tertiary)
                                                            .child(track.source.short_badge()),
                                                    )
                                                    .when(alt_count > 0, |el| {
                                                        el.child(
                                                            div()
                                                                .flex_shrink_0()
                                                                .px(px(5.))
                                                                .py(px(1.))
                                                                .rounded(px(4.))
                                                                .bg(p.accent_soft)
                                                                .text_size(px(10.))
                                                                .text_color(p.accent)
                                                                .child(format!("+{alt_count}")),
                                                        )
                                                    }),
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
                                                .w(px(145.))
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
                                                        "{prefix}-dl-{idx}"
                                                    )))
                                                    .cursor_pointer()
                                                    .size(px(28.))
                                                    .rounded(px(99.))
                                                    .opacity(0.)
                                                    .group_hover(row_group.clone(), |s| s.opacity(1.))
                                                    .hover(move |s| s.bg(p.surface_elevated))
                                                    .active(move |s| s.opacity(0.7))
                                                    .tooltip(|window, cx| {
                                                        Tooltip::new("下载").build(window, cx)
                                                    })
                                                    .flex()
                                                    .items_center()
                                                    .justify_center()
                                                    .on_click(cx.listener(
                                                        move |this, _, _, cx| {
                                                            cx.stop_propagation();
                                                            this.enqueue_batch_downloads(
                                                                vec![track_for_dl.clone()],
                                                                preferred_dl,
                                                                cx,
                                                            );
                                                        },
                                                    ))
                                                    .child(
                                                        Icon::new(IconName::Download)
                                                            .size(px(14.))
                                                            .text_color(
                                                                if this
                                                                    .downloaded_quality(&track.id)
                                                                    .is_some()
                                                                {
                                                                    p.success
                                                                } else {
                                                                    p.text_secondary
                                                                },
                                                            ),
                                                    ),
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
                                                    .hover(move |s| s.bg(p.surface_elevated))
                                                    .active(move |s| s.opacity(0.7))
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
                                                    .group_hover(row_group.clone(), |s| s.opacity(1.))
                                                    .hover(move |s| s.bg(p.surface_elevated))
                                                    .active(move |s| s.opacity(0.7))
                                                    .tooltip(|window, cx| {
                                                        Tooltip::new("加入歌单").build(window, cx)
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
                                            .child(
                                                div()
                                                    .id(SharedString::from(format!(
                                                        "{prefix}-more-{idx}"
                                                    )))
                                                    .cursor_pointer()
                                                    .size(px(28.))
                                                    .rounded(px(99.))
                                                    .opacity(0.)
                                                    .group_hover(row_group, |s| s.opacity(1.))
                                                    .hover(move |s| s.bg(p.surface_elevated))
                                                    .active(move |s| s.opacity(0.7))
                                                    .tooltip(|window, cx| {
                                                        Tooltip::new("更多操作").build(window, cx)
                                                    })
                                                    .flex()
                                                    .items_center()
                                                    .justify_center()
                                                    .on_mouse_down(
                                                        MouseButton::Left,
                                                        cx.listener(move |this, ev, _, cx| {
                                                            cx.stop_propagation();
                                                            this.open_track_context_menu(
                                                                ev,
                                                                track_for_more.clone(),
                                                                Arc::clone(&list_more),
                                                                idx,
                                                                None,
                                                                false,
                                                                cx,
                                                            );
                                                        }),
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
            )
            .into_any_element()
    }

    // -----------------------------------------------------------------------
    // Page 1: Sources (`Destination::Sources`)
    // -----------------------------------------------------------------------

    pub(crate) fn render_sources_page(
        &self,
        p: LxPalette,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let enabled_count = self.sources.iter().filter(|s| s.enabled).count();

        let mut source_cards = v_flex().gap(px(10.));
        for src in &self.sources {
            let sid_toggle = src.id.clone();
            let sid_verify = src.id.clone();
            let sid_refresh = src.id.clone();
            let sid_del = src.id.clone();
            let busy = self.source_busy_id.as_deref() == Some(src.id.as_str());
            let has_url = src.source_url.is_some();
            let ok_status = src.last_status == "可用";
            let fail_status = src.last_status.starts_with("验证失败");

            let mut platform_pills = h_flex().flex_wrap().items_center().gap(px(5.));
            let mut plats: Vec<(&String, &Vec<String>)> =
                src.supported_platforms.iter().collect();
            plats.sort_by_key(|(k, _)| *k);
            for (code, qualities) in plats {
                let label = MusicSource::from_code(code)
                    .map(|m| m.short_badge())
                    .unwrap_or(code.as_str());
                let q_hint = if qualities.is_empty() {
                    label.to_string()
                } else {
                    format!("{label} ({})", qualities.join("/"))
                };
                platform_pills = platform_pills.child(
                    div()
                        .px(px(7.))
                        .py(px(2.))
                        .rounded(px(6.))
                        .bg(p.surface_elevated)
                        .text_size(px(10.5))
                        .text_color(p.text_secondary)
                        .child(q_hint),
                );
            }

            source_cards = source_cards.child(
                v_flex()
                    .w_full()
                    .p(px(16.))
                    .rounded(px(16.))
                    .bg(p.surface)
                    .border_1()
                    .border_color(if src.enabled {
                        p.accent_border
                    } else {
                        p.hairline
                    })
                    .gap(px(10.))
                    .child(
                        h_flex()
                            .w_full()
                            .items_center()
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
                                                div()
                                                    .text_size(px(15.))
                                                    .font_weight(FontWeight::SEMIBOLD)
                                                    .text_color(p.text_primary)
                                                    .child(src.name.clone()),
                                            )
                                            .child(
                                                div()
                                                    .px(px(6.))
                                                    .py(px(1.))
                                                    .rounded(px(99.))
                                                    .bg(p.surface_elevated)
                                                    .text_size(px(10.5))
                                                    .text_color(p.text_secondary)
                                                    .child(format!(
                                                        "v{}",
                                                        src.version.trim_start_matches(['v', 'V'])
                                                    )),
                                            )
                                            .child(
                                                div()
                                                    .px(px(7.))
                                                    .py(px(1.))
                                                    .rounded(px(99.))
                                                    .bg(if ok_status {
                                                        rgba(0x10B98124).into()
                                                    } else if fail_status {
                                                        rgba(0xFB718524).into()
                                                    } else {
                                                        p.surface_elevated
                                                    })
                                                    .text_size(px(10.5))
                                                    .font_weight(FontWeight::MEDIUM)
                                                    .text_color(if ok_status {
                                                        p.success
                                                    } else if fail_status {
                                                        p.danger
                                                    } else {
                                                        p.text_tertiary
                                                    })
                                                    .child(if busy {
                                                        "验证中…".to_string()
                                                    } else {
                                                        src.last_status.clone()
                                                    }),
                                            ),
                                    )
                                    .child(
                                        div()
                                            .text_size(px(12.))
                                            .text_color(p.text_secondary)
                                            .child(if src.description.is_empty() {
                                                format!("作者：{}", src.author)
                                            } else {
                                                format!("{} · {}", src.author, src.description)
                                            }),
                                    ),
                            )
                            .child(
                                h_flex()
                                    .items_center()
                                    .gap(px(6.))
                                    .child(
                                        div()
                                            .id(SharedString::from(format!("src-toggle-{}", src.id)))
                                            .cursor_pointer()
                                            .px(px(11.))
                                            .py(px(5.))
                                            .rounded(px(99.))
                                            .bg(if src.enabled {
                                                p.accent
                                            } else {
                                                p.surface_elevated
                                            })
                                            .text_size(px(11.5))
                                            .font_weight(FontWeight::SEMIBOLD)
                                            .text_color(if src.enabled {
                                                p.accent_fg
                                            } else {
                                                p.text_secondary
                                            })
                                            .hover(move |s| s.opacity(0.88))
                                            .active(move |s| s.opacity(0.75))
                                            .on_click(cx.listener(move |this, _, _, cx| {
                                                if let Some(slot) = this
                                                    .sources
                                                    .iter_mut()
                                                    .find(|s| s.id == sid_toggle)
                                                {
                                                    slot.enabled = !slot.enabled;
                                                }
                                                this.save_sources();
                                                cx.notify();
                                            }))
                                            .child(if src.enabled { "已启用" } else { "启用" }),
                                    )
                                    .child(
                                        div()
                                            .id(SharedString::from(format!("src-verify-{}", src.id)))
                                            .cursor_pointer()
                                            .px(px(10.))
                                            .py(px(5.))
                                            .rounded(px(99.))
                                            .bg(p.surface_elevated)
                                            .border_1()
                                            .border_color(p.hairline)
                                            .text_size(px(11.5))
                                            .text_color(p.text_primary)
                                            .hover(move |s| s.bg(p.surface_hover))
                                            .active(move |s| s.opacity(0.78))
                                            .on_click(cx.listener(move |this, _, _, cx| {
                                                this.verify_source_by_id(sid_verify.clone(), cx);
                                            }))
                                            .child("验证"),
                                    )
                                    .when(has_url, |el| {
                                        el.child(
                                            div()
                                                .id(SharedString::from(format!(
                                                    "src-refresh-{}",
                                                    src.id
                                                )))
                                                .cursor_pointer()
                                                .px(px(10.))
                                                .py(px(5.))
                                                .rounded(px(99.))
                                                .bg(p.surface_elevated)
                                                .border_1()
                                                .border_color(p.hairline)
                                                .text_size(px(11.5))
                                                .text_color(p.text_secondary)
                                                .hover(move |s| s.bg(p.surface_hover))
                                                .active(move |s| s.opacity(0.78))
                                                .on_click(cx.listener(move |this, _, _, cx| {
                                                    this.refresh_source_by_id(
                                                        sid_refresh.clone(),
                                                        cx,
                                                    );
                                                }))
                                                .child("更新"),
                                        )
                                    })
                                    .child(
                                        div()
                                            .id(SharedString::from(format!("src-del-{}", src.id)))
                                            .cursor_pointer()
                                            .size(px(28.))
                                            .rounded(px(99.))
                                            .hover(move |s| s.bg(rgba(0xE11D4822)))
                                            .flex()
                                            .items_center()
                                            .justify_center()
                                            .on_click(cx.listener({
                                                let sname = src.name.clone();
                                                move |this, _, _, cx| {
                                                    this.request_confirm(
                                                        "删除自定义音源",
                                                        format!(
                                                            "确定删除自定义音源「{sname}」吗？删除后需重新导入脚本。"
                                                        ),
                                                        "确认删除",
                                                        ConfirmAction::DeleteSource {
                                                            id: sid_del.clone(),
                                                            name: sname.clone(),
                                                        },
                                                        cx,
                                                    );
                                                }
                                            }))
                                            .child(
                                                Icon::new(IconName::X)
                                                    .size(px(13.))
                                                    .text_color(p.danger),
                                            ),
                                    ),
                            ),
                    )
                    .when(!src.supported_platforms.is_empty(), |el| {
                        el.child(platform_pills)
                    }),
            );
        }

        v_flex()
            .flex_1()
            .min_h_0()
            .gap(px(14.))
            .child(
                v_flex()
                    .w_full()
                    .p(px(16.))
                    .rounded(px(16.))
                    .bg(p.surface)
                    .border_1()
                    .border_color(p.hairline)
                    .gap(px(12.))
                    .child(
                        h_flex()
                            .w_full()
                            .items_center()
                            .gap(px(8.))
                            .child(div().flex_1().child(Input::new(&self.source_url_input)))
                            .child(
                                div()
                                    .id("src-import-url")
                                    .cursor_pointer()
                                    .px(px(14.))
                                    .py(px(7.))
                                    .rounded(px(99.))
                                    .bg(p.accent)
                                    .text_size(px(12.5))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(p.accent_fg)
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        this.import_source_from_url(window, cx);
                                    }))
                                    .child(if self.source_importing {
                                        "导入中…"
                                    } else {
                                        "链接导入"
                                    }),
                            )
                            .child(
                                div()
                                    .id("src-import-file")
                                    .cursor_pointer()
                                    .px(px(12.))
                                    .py(px(7.))
                                    .rounded(px(99.))
                                    .bg(p.surface_elevated)
                                    .border_1()
                                    .border_color(p.hairline_strong)
                                    .flex()
                                    .items_center()
                                    .gap(px(6.))
                                    .text_size(px(12.5))
                                    .text_color(p.text_primary)
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.import_source_from_file(cx);
                                    }))
                                    .child(
                                        Icon::new(IconName::FileCode)
                                            .size(px(14.))
                                            .text_color(p.accent),
                                    )
                                    .child("导入本地 .js"),
                            ),
                    )
                    .child(
                        h_flex()
                            .w_full()
                            .items_center()
                            .justify_between()
                            .child(
                                div()
                                    .text_size(px(12.))
                                    .text_color(p.text_secondary)
                                    .child(format!(
                                        "已导入 {} 个脚本 · 当前启用 {} 个 · 支持 GitHub 链接自动转 Raw",
                                        self.sources.len(),
                                        enabled_count
                                    )),
                            )
                            .child(
                                h_flex()
                                    .items_center()
                                    .gap(px(8.))
                                    .child(
                                        div()
                                            .text_size(px(11.5))
                                            .text_color(p.text_tertiary)
                                            .child("在线播放优先音质"),
                                    )
                                    .child(self.render_quality_picker(
                                        p,
                                        "play-pref",
                                        self.library.preferred_quality,
                                        true,
                                        cx,
                                    )),
                            ),
                    ),
            )
            .child(if self.sources.is_empty() {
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
                    .child(Icon::new(IconName::Zap).size(px(28.)).text_color(p.text_tertiary))
                    .child(
                        div()
                            .text_size(px(15.))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(p.text_primary)
                            .child("尚未导入自定义音源"),
                    )
                    .child(
                        div()
                            .text_size(px(12.5))
                            .text_color(p.text_secondary)
                            .child("在上方粘贴 LX 音源 .js 链接或选择本地脚本文件即可启用在线播放与批量下载"),
                    )
                    .into_any_element()
            } else {
                div()
                    .id("sources-list-scroll")
                    .flex_1()
                    .min_h_0()
                    .overflow_y_scroll()
                    .child(source_cards)
                    .into_any_element()
            })
            .into_any_element()
    }

    // -----------------------------------------------------------------------
    // Page 2: Search (`Destination::Search`)
    // -----------------------------------------------------------------------

    pub(crate) fn render_search_page(
        &self,
        p: LxPalette,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let mut scope_pills = h_flex().items_center().gap(px(6.));
        for scope in SearchScope::all().iter().copied() {
            let active = self.search_scope == scope;
            scope_pills = scope_pills.child(
                div()
                    .id(SharedString::from(format!("search-scope-{scope:?}")))
                    .cursor_pointer()
                    .px(px(12.))
                    .py(px(5.))
                    .rounded(px(99.))
                    .bg(if active { p.accent_soft } else { p.surface })
                    .border_1()
                    .border_color(if active {
                        p.accent_border
                    } else {
                        p.hairline
                    })
                    .text_size(px(12.))
                    .font_weight(if active {
                        FontWeight::SEMIBOLD
                    } else {
                        FontWeight::MEDIUM
                    })
                    .text_color(if active { p.accent } else { p.text_secondary })
                    .when(!active, |el| el.hover(move |s| s.bg(p.surface_hover)))
                    .when(active, |el| el.hover(move |s| s.opacity(0.9)))
                    .active(move |s| s.opacity(0.78))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.search_scope = scope;
                        if !this.search_input.read(cx).value().trim().is_empty() {
                            this.run_online_search(cx);
                        } else {
                            cx.notify();
                        }
                    }))
                    .child(scope.label()),
            );
        }

        v_flex()
            .flex_1()
            .min_h_0()
            .gap(px(12.))
            .child(
                h_flex()
                    .w_full()
                    .items_center()
                    .gap(px(10.))
                    .child(div().flex_1().child(Input::new(&self.search_input)))
                    .child(
                        div()
                            .id("search-submit-btn")
                            .cursor_pointer()
                            .px(px(18.))
                            .py(px(8.))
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
                                this.run_online_search(cx);
                            }))
                            .child(Icon::new(IconName::Search).size(px(14.)).text_color(p.accent_fg))
                            .child(if self.searching { "搜索中…" } else { "搜索" }),
                    ),
            )
            .child(
                h_flex()
                    .w_full()
                    .items_center()
                    .justify_between()
                    .child(scope_pills),
            )
            .when(!self.search_results.is_empty(), |el| {
                el.child(self.render_multi_select_toolbar(
                    p,
                    "search",
                    &self.search_results,
                    cx,
                ))
            })
            .child(self.render_online_track_list(
                p,
                "search",
                self.search_results.clone(),
                if self.searching {
                    "正在跨平台检索歌曲…"
                } else {
                    "输入歌名、歌手或专辑开始搜索"
                },
                "支持聚合（网易云 / QQ / 酷我 / 酷狗）与单平台精准搜索，右键可加入歌单或多选批量下载",
                window,
                cx,
            ))
            .into_any_element()
    }

    // -----------------------------------------------------------------------
    // Page 3: Discover (`Destination::Discover`)
    // -----------------------------------------------------------------------

    fn render_discover_skeleton(p: LxPalette) -> AnyElement {
        let mut grid = h_flex().flex_wrap().gap(px(16.));
        for idx in 0..6u64 {
            grid = grid.child(
                v_flex()
                    .w(px(168.))
                    .gap(px(8.))
                    .with_animation(
                        SharedString::from(format!("disc-skeleton-{idx}")),
                        Animation::new(Duration::from_millis(1200))
                            .repeat()
                            .with_max_fps(18.),
                        move |el, progress| {
                            let wave = 0.5 - 0.5 * (progress * std::f32::consts::TAU).cos();
                            el.opacity(0.45 + wave * 0.45)
                        },
                    )
                    .child(
                        div()
                            .size(px(168.))
                            .rounded(px(14.))
                            .bg(p.surface_elevated),
                    )
                    .child(
                        div()
                            .w(px(128.))
                            .h(px(13.))
                            .rounded(px(6.))
                            .bg(p.surface_elevated),
                    )
                    .child(
                        div()
                            .w(px(72.))
                            .h(px(10.))
                            .rounded(px(5.))
                            .bg(p.surface_elevated),
                    ),
            );
        }
        grid.into_any_element()
    }

    pub(crate) fn render_discover_page(
        &self,
        p: LxPalette,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        if let Some(detail) = self.discover_detail.clone() {
            let play_all = detail.tracks.clone();
            let detail_cover = detail.cover_url.as_deref().and_then(|u| {
                self.cover_cache_map
                    .get(u)
                    .cloned()
                    .or_else(|| cached_cover_path_if_exists(u, &self.store.covers_dir()))
            });
            let detail_for_save = detail.clone();

            return v_flex()
                .flex_1()
                .min_h_0()
                .gap(px(12.))
                .child(
                    h_flex()
                        .w_full()
                        .p(px(20.))
                        .rounded(px(20.))
                        .bg(linear_gradient(
                            135.,
                            linear_color_stop(
                                p.ambient_wash.opacity(if p.is_dark { 0.40 } else { 0.22 }),
                                0.,
                            ),
                            linear_color_stop(p.surface, 1.),
                        ))
                        .items_center()
                        .gap(px(20.))
                        .child(
                            div()
                                .flex_shrink_0()
                                .rounded(px(16.))
                                .shadow_xl()
                                .child(render_cover_art(detail_cover.as_deref(), 144., 16.)),
                        )
                        .child(
                            v_flex()
                                .flex_1()
                                .min_w_0()
                                .gap(px(5.))
                                .child(
                                    h_flex()
                                        .items_center()
                                        .gap(px(8.))
                                        .child(
                                            div()
                                                .id("disc-back")
                                                .cursor_pointer()
                                                .px(px(9.))
                                                .py(px(4.))
                                                .rounded(px(99.))
                                                .bg(p.surface_elevated)
                                                .flex()
                                                .items_center()
                                                .gap(px(4.))
                                                .text_size(px(11.5))
                                                .text_color(p.text_secondary)
                                                .hover(move |s| s.bg(p.surface_hover))
                                                .active(move |s| s.opacity(0.78))
                                                .on_click(cx.listener(|this, _, _, cx| {
                                                    this.discover_detail = None;
                                                    this.multi_select_mode = false;
                                                    this.selected_track_ids.clear();
                                                    cx.notify();
                                                }))
                                                .child(
                                                    Icon::new(IconName::ChevronLeft)
                                                        .size(px(13.))
                                                        .text_color(p.text_secondary),
                                                )
                                                .child("返回发现"),
                                        )
                                        .child(
                                            div()
                                                .px(px(7.))
                                                .py(px(2.))
                                                .rounded(px(6.))
                                                .bg(p.accent_soft)
                                                .text_size(px(10.5))
                                                .text_color(p.accent)
                                                .child(detail.source.display_name()),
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
                                        .child(detail.name.clone()),
                                )
                                .child(
                                    div()
                                        .text_size(px(12.))
                                        .text_color(p.text_secondary)
                                        .child(format!(
                                            "{} · {} 首歌曲",
                                            if detail.creator.is_empty() {
                                                detail.source.display_name()
                                            } else {
                                                detail.creator.as_str()
                                            },
                                            detail.tracks.len()
                                        )),
                                ),
                        )
                        .child(
                            h_flex()
                                .items_center()
                                .gap(px(8.))
                                .child(
                                    div()
                                        .id("disc-detail-play-all")
                                        .cursor_pointer()
                                        .px(px(14.))
                                        .py(px(7.))
                                        .rounded(px(99.))
                                        .bg(p.accent)
                                        .shadow_md()
                                        .flex()
                                        .items_center()
                                        .gap(px(6.))
                                        .text_size(px(12.5))
                                        .font_weight(FontWeight::SEMIBOLD)
                                        .text_color(p.accent_fg)
                                        .hover(|s| s.opacity(0.88))
                                        .active(|s| s.opacity(0.75))
                                        .on_click(cx.listener(move |this, _, window, cx| {
                                            if !play_all.is_empty() {
                                                this.play_tracks(play_all.clone(), 0, window, cx);
                                            }
                                        }))
                                        .child(
                                            Icon::new(IconName::Play)
                                                .size(px(13.))
                                                .text_color(p.accent_fg),
                                        )
                                        .child("播放全部"),
                                )
                                .child(
                                    div()
                                        .id("disc-detail-save-pl")
                                        .cursor_pointer()
                                        .px(px(12.))
                                        .py(px(7.))
                                        .rounded(px(99.))
                                        .bg(p.surface_elevated)
                                        .border_1()
                                        .border_color(p.hairline_strong)
                                        .flex()
                                        .items_center()
                                        .gap(px(5.))
                                        .text_size(px(12.))
                                        .text_color(p.text_primary)
                                        .hover(move |s| s.bg(p.surface_hover).border_color(p.accent_border))
                                        .active(|s| s.opacity(0.8))
                                        .on_click(cx.listener(move |this, _, _, cx| {
                                            let pid = this
                                                .library
                                                .create_playlist(&detail_for_save.name);
                                            for t in &detail_for_save.tracks {
                                                this.library.add_track_to_playlist(&pid, t);
                                            }
                                            this.save_library();
                                            this.destination = Destination::Playlist(pid);
                                            this.status_toast = Some(format!(
                                                "已将「{}」保存至我的歌单（{} 首）",
                                                detail_for_save.name,
                                                detail_for_save.tracks.len()
                                            ));
                                            cx.notify();
                                        }))
                                        .child(
                                            Icon::new(IconName::ListMusic)
                                                .size(px(13.))
                                                .text_color(p.accent),
                                        )
                                        .child("存为我的歌单"),
                                ),
                        ),
                )
                .child(self.render_multi_select_toolbar(p, "discover", &detail.tracks, cx))
                .child(self.render_online_track_list(
                    p,
                    "discover",
                    detail.tracks,
                    "歌单暂无可显示的曲目",
                    "请返回重试或换一个歌单",
                    window,
                    cx,
                ))
                .into_any_element();
        }

        let mut platform_tabs = h_flex().items_center().gap(px(6.));
        for src in [MusicSource::Wy, MusicSource::Tx, MusicSource::Kw] {
            let active = self.discover_source == src;
            platform_tabs = platform_tabs.child(
                div()
                    .id(SharedString::from(format!("disc-src-{}", src.code())))
                    .cursor_pointer()
                    .px(px(12.))
                    .py(px(5.))
                    .rounded(px(99.))
                    .bg(if active { p.accent_soft } else { p.surface })
                    .border_1()
                    .border_color(if active {
                        p.accent_border
                    } else {
                        p.hairline
                    })
                    .text_size(px(12.))
                    .font_weight(if active {
                        FontWeight::SEMIBOLD
                    } else {
                        FontWeight::MEDIUM
                    })
                    .text_color(if active { p.accent } else { p.text_secondary })
                    .when(!active, |el| el.hover(move |s| s.bg(p.surface_hover)))
                    .when(active, |el| el.hover(move |s| s.opacity(0.9)))
                    .active(move |s| s.opacity(0.78))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.load_discover_overview(src, cx);
                    }))
                    .child(src.display_name()),
            );
        }

        let boards = leaderboards(self.discover_source);
        let board_gradients: [(u32, u32); 6] = [
            (0x7C3AED, 0xEC4899),
            (0x0284C7, 0x06B6D4),
            (0xF97316, 0xE11D48),
            (0x059669, 0x14B8A6),
            (0x4F46E5, 0x8B5CF6),
            (0xDB2777, 0xF59E0B),
        ];
        let mut board_strip = h_flex().flex_wrap().gap(px(12.));
        for (idx, board) in boards.into_iter().enumerate() {
            let b_click = board.clone();
            let (c1, c2) = board_gradients[idx % board_gradients.len()];
            let watermark = match idx % 4 {
                0 => IconName::Disc3,
                1 => IconName::Sparkles,
                2 => IconName::AudioLines,
                _ => IconName::Music2,
            };
            let board_group = SharedString::from(format!("board-card-{}", board.id));
            board_strip = board_strip.child(
                div()
                    .id(SharedString::from(format!("board-{}", board.id)))
                    .group(board_group.clone())
                    .relative()
                    .w(px(210.))
                    .h(px(92.))
                    .rounded(px(16.))
                    .overflow_hidden()
                    .shadow_md()
                    .cursor_pointer()
                    .active(|s| s.opacity(0.9))
                    .bg(linear_gradient(
                        135.,
                        linear_color_stop(rgb(c1), 0.),
                        linear_color_stop(rgb(c2), 1.),
                    ))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.open_discover_leaderboard(b_click.clone(), cx);
                    }))
                    .child(
                        div().absolute().right(px(8.)).bottom(px(2.)).child(
                            Icon::new(watermark)
                                .size(px(54.))
                                .text_color(rgba(0xFFFFFF24)),
                        ),
                    )
                    .child(
                        v_flex()
                            .relative()
                            .p(px(14.))
                            .gap(px(3.))
                            .child(
                                div()
                                    .text_size(px(16.))
                                    .font_weight(FontWeight::BOLD)
                                    .text_color(rgb(0xFFFFFF))
                                    .child(board.name),
                            )
                            .child(
                                div()
                                    .text_size(px(11.5))
                                    .text_color(rgba(0xFFFFFFCC))
                                    .child(board.subtitle),
                            ),
                    )
                    .child(
                        div()
                            .absolute()
                            .right(px(10.))
                            .bottom(px(10.))
                            .size(px(32.))
                            .rounded(px(99.))
                            .bg(rgb(0xFFFFFF))
                            .shadow_md()
                            .opacity(0.)
                            .group_hover(board_group, |s| s.opacity(1.))
                            .flex()
                            .items_center()
                            .justify_center()
                            .child(
                                Icon::new(IconName::Play)
                                    .size(px(14.))
                                    .text_color(rgb(0x0F172A)),
                            ),
                    ),
            );
        }

        let mut playlist_grid = h_flex().flex_wrap().gap(px(16.));
        for pl in &self.discover_playlists {
            let pl_src = pl.source;
            let pl_id = pl.id.clone();
            let pl_group = SharedString::from(format!("hot-card-{}-{}", pl.source.code(), pl.id));
            let cover = pl.cover_url.as_deref().and_then(|u| {
                self.cover_cache_map
                    .get(u)
                    .cloned()
                    .or_else(|| cached_cover_path_if_exists(u, &self.store.covers_dir()))
            });
            playlist_grid = playlist_grid.child(
                v_flex()
                    .id(SharedString::from(format!("hot-pl-{}-{}", pl.source.code(), pl.id)))
                    .group(pl_group.clone())
                    .w(px(168.))
                    .cursor_pointer()
                    .active(|s| s.opacity(0.9))
                    .gap(px(8.))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.open_discover_playlist(pl_src, pl_id.clone(), cx);
                    }))
                    .child(
                        div()
                            .relative()
                            .size(px(168.))
                            .rounded(px(14.))
                            .shadow_lg()
                            .overflow_hidden()
                            .child(render_cover_art(cover.as_deref(), 168., 14.))
                            .when(!pl.play_count.is_empty(), |el| {
                                el.child(
                                    h_flex()
                                        .absolute()
                                        .top(px(8.))
                                        .right(px(8.))
                                        .items_center()
                                        .gap(px(3.))
                                        .px(px(7.))
                                        .py(px(3.))
                                        .rounded(px(99.))
                                        .bg(rgba(0x0F172A99))
                                        .border_1()
                                        .border_color(rgba(0xFFFFFF26))
                                        .child(
                                            Icon::new(IconName::Play)
                                                .size(px(10.))
                                                .text_color(rgb(0xFFFFFF)),
                                        )
                                        .child(
                                            div()
                                                .text_size(px(10.5))
                                                .font_weight(FontWeight::MEDIUM)
                                                .text_color(rgb(0xFFFFFF))
                                                .child(pl.play_count.clone()),
                                        ),
                                )
                            })
                            .child(
                                div()
                                    .absolute()
                                    .inset_0()
                                    .bg(linear_gradient(
                                        180.,
                                        linear_color_stop(rgba(0x00000000), 0.),
                                        linear_color_stop(rgba(0x00000099), 1.),
                                    ))
                                    .opacity(0.)
                                    .group_hover(pl_group.clone(), |s| s.opacity(1.)),
                            )
                            .child(
                                div()
                                    .absolute()
                                    .bottom(px(10.))
                                    .right(px(10.))
                                    .size(px(40.))
                                    .rounded(px(99.))
                                    .bg(p.accent)
                                    .shadow_lg()
                                    .opacity(0.)
                                    .group_hover(pl_group, |s| s.opacity(1.))
                                    .flex()
                                    .items_center()
                                    .justify_center()
                                    .child(
                                        Icon::new(IconName::Play)
                                            .size(px(16.))
                                            .text_color(p.accent_fg),
                                    ),
                            ),
                    )
                    .child(
                        div()
                            .w_full()
                            .h(px(36.))
                            .overflow_hidden()
                            .line_height(relative(1.32))
                            .text_size(px(13.))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(p.text_primary)
                            .child(pl.name.clone()),
                    )
                    .child(
                        h_flex()
                            .w_full()
                            .items_center()
                            .justify_between()
                            .gap(px(6.))
                            .text_size(px(11.5))
                            .text_color(p.text_tertiary)
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .overflow_hidden()
                                    .whitespace_nowrap()
                                    .truncate()
                                    .child(pl.creator.clone()),
                            )
                            .when(pl.track_count > 0, |el| {
                                el.child(
                                    div()
                                        .flex_shrink_0()
                                        .child(format!("{} 首", pl.track_count)),
                                )
                            }),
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
                    .gap(px(12.))
                    .child(platform_tabs)
                    .child(
                        h_flex()
                            .items_center()
                            .gap(px(8.))
                            .child(div().w(px(280.)).child(Input::new(&self.share_url_input)))
                            .child(
                                div()
                                    .id("disc-import-share")
                                    .cursor_pointer()
                                    .px(px(12.))
                                    .py(px(7.))
                                    .rounded(px(99.))
                                    .bg(p.accent_soft)
                                    .border_1()
                                    .border_color(p.accent_border)
                                    .text_size(px(12.))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(p.accent)
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        this.import_network_playlist_from_input(window, cx);
                                    }))
                                    .child("导入网络歌单"),
                            ),
                    ),
            )
            .child(
                div()
                    .id("discover-overview-scroll")
                    .flex_1()
                    .min_h_0()
                    .overflow_y_scroll()
                    .child(
                        v_flex()
                            .gap(px(18.))
                            .child(
                                v_flex()
                                    .gap(px(8.))
                                    .child(
                                        div()
                                            .text_size(px(14.5))
                                            .font_weight(FontWeight::SEMIBOLD)
                                            .text_color(p.text_primary)
                                            .child("官方榜单"),
                                    )
                                    .child(board_strip),
                            )
                            .child(
                                v_flex()
                                    .gap(px(10.))
                                    .child(
                                        h_flex()
                                            .items_center()
                                            .justify_between()
                                            .child(
                                                div()
                                                    .text_size(px(14.5))
                                                    .font_weight(FontWeight::SEMIBOLD)
                                                    .text_color(p.text_primary)
                                                    .child("热门精选歌单"),
                                            )
                                            .child(
                                                div()
                                                    .id("disc-refresh-btn")
                                                    .cursor_pointer()
                                                    .px(px(10.))
                                                    .py(px(4.))
                                                    .rounded(px(99.))
                                                    .bg(p.surface)
                                                    .border_1()
                                                    .border_color(p.hairline)
                                                    .hover(move |s| {
                                                        s.bg(p.surface_hover)
                                                            .border_color(p.accent_border)
                                                    })
                                                    .active(|s| s.opacity(0.78))
                                                    .flex()
                                                    .items_center()
                                                    .gap(px(5.))
                                                    .text_size(px(11.5))
                                                    .text_color(p.text_secondary)
                                                    .on_click(cx.listener(|this, _, _, cx| {
                                                        let src = this.discover_source;
                                                        this.load_discover_overview(src, cx);
                                                    }))
                                                    .when(self.discover_loading, |el| {
                                                        el.child(
                                                            Icon::new(IconName::LoaderCircle)
                                                                .size(px(12.))
                                                                .text_color(p.accent),
                                                        )
                                                    })
                                                    .child(if self.discover_loading {
                                                        "加载中…"
                                                    } else {
                                                        "刷新"
                                                    }),
                                            ),
                                    )
                                    .child(if self.discover_playlists.is_empty() {
                                        if self.discover_loading {
                                            Self::render_discover_skeleton(p)
                                        } else {
                                            div()
                                                .p(px(24.))
                                                .rounded(px(16.))
                                                .bg(p.surface)
                                                .border_1()
                                                .border_color(p.hairline)
                                                .text_size(px(12.5))
                                                .text_color(p.text_secondary)
                                                .child("点击「刷新」加载当前平台的热门精选歌单")
                                                .into_any_element()
                                        }
                                    } else {
                                        playlist_grid.into_any_element()
                                    }),
                            ),
                    ),
            )
            .into_any_element()
    }

    // -----------------------------------------------------------------------
    // Page 4: Downloads (`Destination::Downloads`)
    // -----------------------------------------------------------------------

    pub(crate) fn render_downloads_page(
        &self,
        p: LxPalette,
        _window: &Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let valid_records: Vec<DownloadRecord> = self
            .downloads
            .iter()
            .filter(|r| Path::new(&r.file_path).is_file())
            .cloned()
            .collect();
        let offline_tracks: Vec<Track> = valid_records
            .iter()
            .map(|r| {
                let mut t = r.track.clone();
                t.local_path = Some(r.file_path.clone());
                t.format_badge = Some(r.quality.downloaded_label().to_string());
                t
            })
            .collect();
        let play_all = offline_tracks.clone();
        let tracks_arc = Arc::new(offline_tracks);
        let records_arc = Arc::new(valid_records);
        let item_count = records_arc.len();
        let scroll_handle = self.download_list_scroll.clone();

        let mut task_cards = v_flex().gap(px(6.));
        for task in self.download_tasks.iter().take(12) {
            let status_text = match task.status {
                DownloadStatus::Queued => "排队中".to_string(),
                DownloadStatus::Resolving => format!(
                    "解析 {}…",
                    task.resolved_quality
                        .unwrap_or(task.target_quality)
                        .downloaded_label()
                ),
                DownloadStatus::Downloading => format!(
                    "下载 {} · {}%",
                    task.resolved_quality
                        .unwrap_or(task.target_quality)
                        .downloaded_label(),
                    (task.progress * 100.0).round() as u32
                ),
                DownloadStatus::Completed => format!(
                    "已完成 ({})",
                    task.resolved_quality
                        .unwrap_or(task.target_quality)
                        .downloaded_label()
                ),
                DownloadStatus::Failed => task
                    .error
                    .clone()
                    .unwrap_or_else(|| "下载失败".to_string()),
            };
            let status_color = match task.status {
                DownloadStatus::Completed => p.success,
                DownloadStatus::Failed => p.danger,
                _ => p.accent,
            };
            let pct_w = (task.progress.clamp(0.0, 1.0) * 160.0).max(4.0);
            task_cards = task_cards.child(
                h_flex()
                    .w_full()
                    .px(px(12.))
                    .py(px(8.))
                    .rounded(px(10.))
                    .bg(p.surface)
                    .border_1()
                    .border_color(p.hairline)
                    .items_center()
                    .justify_between()
                    .gap(px(12.))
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
                                    .text_size(px(12.5))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(p.text_primary)
                                    .child(format!("{} — {}", task.title, task.artist)),
                            )
                            .child(
                                div()
                                    .text_size(px(11.))
                                    .text_color(status_color)
                                    .child(status_text),
                            ),
                    )
                    .child(
                        div()
                            .flex_shrink_0()
                            .w(px(140.))
                            .h(px(6.))
                            .rounded(px(99.))
                            .bg(p.surface_elevated)
                            .overflow_hidden()
                            .child(
                                div()
                                    .w(px(pct_w.min(140.0)))
                                    .h_full()
                                    .rounded(px(99.))
                                    .bg(status_color),
                            ),
                    ),
            );
        }

        v_flex()
            .flex_1()
            .min_h_0()
            .gap(px(12.))
            .child(
                h_flex()
                    .w_full()
                    .flex_wrap()
                    .items_center()
                    .justify_between()
                    .gap(px(10.))
                    .child(
                        h_flex()
                            .items_center()
                            .gap(px(8.))
                            .child(
                                div()
                                    .id("dl-play-all")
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
                                    .on_click(cx.listener(move |this, _, window, cx| {
                                        if !play_all.is_empty() {
                                            this.play_tracks(play_all.clone(), 0, window, cx);
                                        }
                                    }))
                                    .child(
                                        Icon::new(IconName::Play)
                                            .size(px(13.))
                                            .text_color(p.accent_fg),
                                    )
                                    .child(format!("离线播放全部 ({item_count})")),
                            )
                            .when(!self.download_tasks.is_empty(), |el| {
                                el.child(
                                    div()
                                        .id("dl-clear-tasks")
                                        .cursor_pointer()
                                        .px(px(11.))
                                        .py(px(6.))
                                        .rounded(px(99.))
                                        .bg(p.surface)
                                        .border_1()
                                        .border_color(p.hairline)
                                        .text_size(px(11.5))
                                        .text_color(p.text_secondary)
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            this.download_tasks.retain(|t| {
                                                matches!(
                                                    t.status,
                                                    DownloadStatus::Queued
                                                        | DownloadStatus::Resolving
                                                        | DownloadStatus::Downloading
                                                )
                                            });
                                            cx.notify();
                                        }))
                                        .child("清除历史任务"),
                                )
                            }),
                    )
                    .child(
                        h_flex()
                            .items_center()
                            .gap(px(8.))
                            .child(
                                div()
                                    .text_size(px(11.5))
                                    .text_color(p.text_tertiary)
                                    .child("默认下载音质"),
                            )
                            .child(self.render_quality_picker(
                                p,
                                "dl-page",
                                self.download_quality,
                                false,
                                cx,
                            )),
                    ),
            )
            .when(item_count > 0, |el| {
                el.child(self.render_list_batch_bar(
                    p,
                    "dl",
                    tracks_arc.as_slice(),
                    None,
                    true,
                    cx,
                ))
            })
            .when(!self.download_tasks.is_empty(), |el| el.child(task_cards))
            .child(if item_count == 0 {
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
                    .child(Icon::new(IconName::Download).size(px(28.)).text_color(p.text_tertiary))
                    .child(
                        div()
                            .text_size(px(15.))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(p.text_primary)
                            .child("暂无离线下载歌曲"),
                    )
                    .child(
                        div()
                            .text_size(px(12.5))
                            .text_color(p.text_secondary)
                            .child("在「搜索」或「发现」页面点击单曲下载或开启「多选下载」即可离线保存"),
                    )
                    .into_any_element()
            } else {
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
                            "dl-completed-uniform",
                            item_count,
                            cx.processor(move |this, range: std::ops::Range<usize>, _window, cx| {
                                let end = range.end.min(records_arc.len());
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
                                    let rec = &records_arc[idx];
                                    let is_current = playing_id == Some(rec.track_id.as_str());
                                    let is_fav = this.library.is_favorite(&rec.track_id);
                                    let is_selected =
                                        this.selected_track_ids.contains(&rec.track_id);
                                    let list_play = Arc::clone(&tracks_arc);
                                    let list_ctx = Arc::clone(&tracks_arc);
                                    let track_fav = rec.track.clone();
                                    let track_pl = rec.track.clone();
                                    let track_ctx = tracks_arc[idx].clone();
                                    let tid_toggle = rec.track_id.clone();
                                    let tid_del = rec.track_id.clone();
                                    let title_del = rec.track.title.clone();
                                    let cover = this.resolved_cover_for(&rec.track);
                                    let size_mb = format!(
                                        "{:.1} MB",
                                        rec.file_size as f64 / (1024.0 * 1024.0)
                                    );

                                    out.push(
                                        h_flex()
                                            .id(SharedString::from(format!("dl-done-{idx}")))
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
                                                        track_ctx.clone(),
                                                        Arc::clone(&list_ctx),
                                                        idx,
                                                        None,
                                                        true,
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
                                                                    .text_color(p.accent_fg),
                                                            )
                                                        }),
                                                )
                                            })
                                            .child(
                                                div()
                                                    .w(px(24.))
                                                    .flex_shrink_0()
                                                    .text_size(px(11.5))
                                                    .text_color(if is_current {
                                                        p.accent
                                                    } else {
                                                        p.text_tertiary
                                                    })
                                                    .child(format!("{:02}", idx + 1)),
                                            )
                                            .child(render_cover_art(cover.as_deref(), 42., 8.))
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
                                                            .child(rec.track.title.clone()),
                                                    )
                                                    .child(
                                                        div()
                                                            .w_full()
                                                            .overflow_hidden()
                                                            .whitespace_nowrap()
                                                            .truncate()
                                                            .text_size(px(12.))
                                                            .text_color(p.text_secondary)
                                                            .child(rec.track.artist.clone()),
                                                    ),
                                            )
                                            .child(
                                                h_flex()
                                                    .flex_shrink_0()
                                                    .items_center()
                                                    .gap(px(6.))
                                                    .child(
                                                        div()
                                                            .text_size(px(11.5))
                                                            .text_color(p.text_tertiary)
                                                            .child(size_mb),
                                                    )
                                                    .when_some(
                                                        this.render_downloaded_badge(
                                                            p,
                                                            &rec.track_id,
                                                        ),
                                                        |el, badge| el.child(badge),
                                                    )
                                                    .child(
                                                        div()
                                                            .w(px(42.))
                                                            .text_size(px(11.5))
                                                            .text_color(p.text_tertiary)
                                                            .child(rec.track.formatted_duration()),
                                                    )
                                                    .child(
                                                        div()
                                                            .id(SharedString::from(format!(
                                                                "dl-fav-{idx}"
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
                                                                        &track_fav,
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
                                                                "dl-pl-{idx}"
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
                                                                        vec![track_pl.clone()],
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
                                                    .child(
                                                        div()
                                                            .id(SharedString::from(format!(
                                                                "dl-rm-{idx}"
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
                                                                        "删除离线文件",
                                                                        format!(
                                                                            "确定永久删除「{title_del}」的本地离线音频文件吗？此操作无法撤销。"
                                                                        ),
                                                                        "确认删除",
                                                                        ConfirmAction::DeleteDownloads {
                                                                            track_ids: vec![
                                                                                tid_del.clone(),
                                                                            ],
                                                                        },
                                                                        cx,
                                                                    );
                                                                },
                                                            ))
                                                            .child(
                                                                Icon::new(IconName::X)
                                                                    .size(px(13.))
                                                                    .text_color(p.danger),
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
                    )
                    .into_any_element()
            })
            .into_any_element()
    }
}
