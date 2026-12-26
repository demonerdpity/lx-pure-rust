// Offline batch download manager with downward quality fallback & stream cache staging.
use anyhow::{Context, Result, anyhow, bail, ensure};
use reqwest::blocking::Client;
use serde::{Deserialize, Serialize};
use std::fs::File;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use super::models::{AudioQuality, Track};
use super::store::data_root;
use crate::native::audio::NativeAudioPlayer;

const MAX_STREAM_CACHE_FILES: usize = 30;
const STREAM_AUDIO_EXTENSIONS: &[&str] = &["mp3", "flac", "wav", "ogg", "oga", "m4a", "aac", "opus"];

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DownloadRecord {
    pub track_id: String,
    pub track: Track,
    pub quality: AudioQuality,
    pub file_path: String,
    pub file_size: u64,
    pub completed_at_ms: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DownloadStatus {
    Queued,
    Resolving,
    Downloading,
    Completed,
    Failed,
}

#[derive(Debug, Clone)]
pub struct DownloadTaskState {
    pub track_id: String,
    pub title: String,
    pub artist: String,
    pub target_quality: AudioQuality,
    pub resolved_quality: Option<AudioQuality>,
    pub status: DownloadStatus,
    pub progress: f32,
    pub error: Option<String>,
}

pub struct DownloadStore {
    root_dir: PathBuf,
}

impl DownloadStore {
    pub fn default_store() -> Self {
        Self::new(data_root())
    }

    pub fn new(root_dir: PathBuf) -> Self {
        Self { root_dir }
    }

    pub fn downloads_dir(&self) -> PathBuf {
        self.root_dir.join("downloads")
    }

    pub fn stream_cache_dir(&self) -> PathBuf {
        self.root_dir.join("stream_cache")
    }

    pub fn load(&self) -> Vec<DownloadRecord> {
        let path = self.root_dir.join("downloads.json");
        std::fs::read(&path)
            .ok()
            .and_then(|bytes| serde_json::from_slice::<Vec<DownloadRecord>>(&bytes).ok())
            .unwrap_or_default()
    }

    /// Atomically writes `downloads.json` via a temp file + rename.
    pub fn save(&self, records: &[DownloadRecord]) -> Result<()> {
        std::fs::create_dir_all(&self.root_dir)
            .with_context(|| format!("create data dir {}", self.root_dir.display()))?;
        let path = self.root_dir.join("downloads.json");
        let tmp_path = self.root_dir.join("downloads.json.tmp");
        let json = serde_json::to_vec_pretty(records).context("serialize download records")?;
        std::fs::write(&tmp_path, json)
            .with_context(|| format!("write {}", tmp_path.display()))?;
        std::fs::rename(&tmp_path, &path)
            .with_context(|| format!("replace {}", path.display()))?;
        Ok(())
    }

    /// Removes records whose audio file no longer exists on disk; returns how many were dropped.
    pub fn prune_missing(&self, records: &mut Vec<DownloadRecord>) -> usize {
        let before = records.len();
        records.retain(|record| Path::new(&record.file_path).is_file());
        before - records.len()
    }

    #[allow(dead_code)]
    pub fn completed_quality(&self, track_id: &str) -> Option<AudioQuality> {
        self.load()
            .into_iter()
            .find(|record| {
                record.track_id == track_id && Path::new(&record.file_path).is_file()
            })
            .map(|record| record.quality)
    }
}

/// Picks a file extension from magic bytes, then Content-Type, then the URL path.
pub fn detect_audio_extension(
    url: &str,
    content_type: Option<&str>,
    magic: &[u8],
) -> &'static str {
    if magic.starts_with(b"fLaC") {
        return "flac";
    }
    if magic.starts_with(b"RIFF") {
        return "wav";
    }
    if magic.starts_with(b"OggS") {
        return "ogg";
    }
    if magic.len() >= 8 && &magic[4..8] == b"ftyp" {
        return "m4a";
    }
    if magic.starts_with(b"ID3") {
        return "mp3";
    }
    if magic.len() >= 2 && magic[0] == 0xFF && (magic[1] & 0xE0) == 0xE0 {
        return "mp3";
    }

    if let Some(content_type) = content_type {
        let lowered = content_type.to_ascii_lowercase();
        if lowered.contains("flac") {
            return "flac";
        }
        if lowered.contains("wav") || lowered.contains("wave") {
            return "wav";
        }
        if lowered.contains("ogg") || lowered.contains("vorbis") {
            return "ogg";
        }
        if lowered.contains("m4a") || lowered.contains("mp4") {
            return "m4a";
        }
        if lowered.contains("mpeg") || lowered.contains("mp3") {
            return "mp3";
        }
        if lowered.contains("aac") {
            return "aac";
        }
    }

    let without_fragment = url.split('#').next().unwrap_or(url);
    let without_query = without_fragment.split('?').next().unwrap_or(without_fragment);
    let file_name = without_query.rsplit('/').next().unwrap_or(without_query);
    if let Some((_, extension)) = file_name.rsplit_once('.') {
        match extension.to_ascii_lowercase().as_str() {
            "flac" => return "flac",
            "wav" => return "wav",
            "ogg" | "oga" => return "ogg",
            "m4a" | "mp4" => return "m4a",
            "mp3" => return "mp3",
            "aac" => return "aac",
            _ => {}
        }
    }
    "mp3"
}

/// Desktop rule: long tracks that come back far shorter than expected are previews.
pub fn is_truncated_preview(expected_duration_ms: u64, actual_duration_ms: u64) -> bool {
    expected_duration_ms >= 90_000
        && actual_duration_ms > 0
        && actual_duration_ms
            < (expected_duration_ms.saturating_mul(45) / 100).min(45_000)
}

fn fnv1a_64(bytes: &[u8]) -> u64 {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for &byte in bytes {
        hash ^= byte as u64;
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    hash
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |duration| duration.as_millis() as u64)
}

fn clean_path(path: &Path) -> PathBuf {
    let text = path.to_string_lossy();
    match text.strip_prefix(r"\\?\") {
        Some(stripped) => PathBuf::from(stripped),
        None => path.to_path_buf(),
    }
}

fn download_client() -> Result<&'static Client> {
    static CLIENT: OnceLock<Client> = OnceLock::new();
    if let Some(client) = CLIENT.get() {
        return Ok(client);
    }
    let built = Client::builder()
        .connect_timeout(Duration::from_secs(15))
        .user_agent(super::catalog::DESKTOP_BROWSER_UA)
        .build()
        .context("build download HTTP client")?;
    Ok(CLIENT.get_or_init(|| built))
}

struct DownloadMeta {
    content_type: Option<String>,
    final_url: String,
    magic: Vec<u8>,
    transferred: u64,
}

fn download_to_file<F: FnMut(f32)>(
    client: &Client,
    url: &str,
    temp_path: &Path,
    mut on_progress: F,
) -> Result<DownloadMeta> {
    let mut response = client
        .get(url)
        .send()
        .with_context(|| format!("request audio {url}"))?;
    let status = response.status();
    ensure!(
        status.is_success(),
        "audio download failed (HTTP {})",
        status.as_u16()
    );
    let content_type = response
        .headers()
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .map(str::to_string);
    let total = response.content_length();
    let final_url = response.url().to_string();
    let mut file = File::create(temp_path)
        .with_context(|| format!("create {}", temp_path.display()))?;
    let mut magic = Vec::with_capacity(12);
    let mut buffer = vec![0u8; 32 * 1024];
    let mut transferred: u64 = 0;
    loop {
        let read = response.read(&mut buffer).context("read audio stream")?;
        if read == 0 {
            break;
        }
        if magic.len() < 12 {
            let take = (12 - magic.len()).min(read);
            magic.extend_from_slice(&buffer[..take]);
        }
        file.write_all(&buffer[..read]).context("write audio file")?;
        transferred += read as u64;
        if let Some(total) = total.filter(|total| *total > 0) {
            let progress = (transferred as f64 / total as f64).clamp(0.0, 1.0) as f32;
            on_progress(progress);
        }
    }
    file.flush().context("flush audio file")?;
    ensure!(total.is_none_or(|len| len == transferred), "音频响应长度不一致");
    ensure!(transferred > 0, "audio response was empty");
    Ok(DownloadMeta {
        content_type,
        final_url,
        magic,
        transferred,
    })
}

struct RemoveOnDrop {
    path: PathBuf,
    armed: bool,
}

impl Drop for RemoveOnDrop {
    fn drop(&mut self) {
        if self.armed {
            let _ = std::fs::remove_file(&self.path);
        }
    }
}

fn probe_audio_duration_ms(path: &Path) -> Option<u64> {
    let mut player = NativeAudioPlayer::new(true).ok()?;
    let duration_ms = player.open(path).ok()?;
    (duration_ms > 0).then_some(duration_ms as u64)
}

fn sanitize_filename_component(raw: &str, fallback: &str) -> String {
    let cleaned: String = raw
        .chars()
        .map(|ch| {
            if ch.is_control() || matches!(ch, '<' | '>' | ':' | '"' | '/' | '\\' | '|' | '?' | '*')
            {
                '_'
            } else {
                ch
            }
        })
        .collect();
    let trimmed = cleaned.trim().trim_end_matches('.').trim();
    let limited: String = trimmed.chars().take(120).collect();
    let limited = limited.trim().trim_end_matches('.').trim();
    if limited.is_empty() {
        fallback.to_string()
    } else {
        limited.to_string()
    }
}

fn unique_download_path(
    downloads_dir: &Path,
    track: &Track,
    quality: AudioQuality,
    extension: &str,
) -> PathBuf {
    let artist = sanitize_filename_component(&track.artist, "未知歌手");
    let title = sanitize_filename_component(&track.title, "未知歌曲");
    let stem = format!(
        "{artist} - {title} [{}]",
        quality.downloaded_label()
    );
    let mut candidate = downloads_dir.join(format!("{stem}.{extension}"));
    let mut suffix = 2u32;
    while candidate.exists() {
        candidate = downloads_dir.join(format!("{stem} ({suffix}).{extension}"));
        suffix += 1;
    }
    candidate
}

fn try_download_quality<P>(
    track: &Track,
    quality: AudioQuality,
    url: &str,
    downloads_dir: &Path,
    on_progress: &mut P,
) -> Result<DownloadRecord>
where
    P: FnMut(DownloadStatus, Option<AudioQuality>, f32),
{
    let client = download_client()?;
    let hash = format!("{:016x}", fnv1a_64(track.id.as_bytes()));
    let part_path = downloads_dir.join(format!(".download-{hash}-{}.part", quality.lx_type()));
    let _ = std::fs::remove_file(&part_path);
    let mut guard = RemoveOnDrop {
        path: part_path.clone(),
        armed: true,
    };
    let meta = download_to_file(client, url, &part_path, |progress| {
        on_progress(DownloadStatus::Downloading, Some(quality), progress);
    })?;
    let extension = detect_audio_extension(
        &meta.final_url,
        meta.content_type.as_deref(),
        &meta.magic,
    );

    // Give the staged file its real extension before probing so container-specific
    // native decoders (e.g. Media Foundation for .m4a) can open it.
    let probe_path = downloads_dir.join(format!(
        ".download-{hash}-{}.{}",
        quality.lx_type(),
        extension
    ));
    let _ = std::fs::remove_file(&probe_path);
    std::fs::rename(&part_path, &probe_path).context("rename downloaded temp file")?;
    guard.path = probe_path.clone();

    let actual_ms = probe_audio_duration_ms(&probe_path).context("无法解码下载的音频文件。")?;
    ensure!(
        !is_truncated_preview(track.duration_ms, actual_ms),
        "下载到的音源为试听片段（{actual_ms} ms / 期望 {} ms）。",
        track.duration_ms
    );

    let final_path = unique_download_path(downloads_dir, track, quality, extension);
    std::fs::rename(&probe_path, &final_path)
        .with_context(|| format!("move download to {}", final_path.display()))?;
    guard.armed = false;

    let file_size = std::fs::metadata(&final_path)
        .map(|meta| meta.len())
        .unwrap_or(meta.transferred);
    Ok(DownloadRecord {
        track_id: track.id.clone(),
        track: track.clone(),
        quality,
        file_path: clean_path(&final_path).to_string_lossy().into_owned(),
        file_size,
        completed_at_ms: now_ms(),
    })
}

/// Tries `preferred` and then each lower quality; rejects unplayable or truncated audio.
pub fn download_track_with_fallback<F, P>(
    track: &Track,
    preferred: AudioQuality,
    downloads_dir: &Path,
    mut resolve_url: F,
    mut on_progress: P,
) -> Result<DownloadRecord>
where
    F: FnMut(AudioQuality) -> Result<String>,
    P: FnMut(DownloadStatus, Option<AudioQuality>, f32),
{
    std::fs::create_dir_all(downloads_dir)
        .with_context(|| format!("create downloads dir {}", downloads_dir.display()))?;
    let mut last_error: Option<anyhow::Error> = None;
    for quality in AudioQuality::fallback_chain(preferred) {
        on_progress(DownloadStatus::Resolving, Some(quality), 0.0);
        let url = match resolve_url(quality) {
            Ok(url) if !url.trim().is_empty() => url,
            Ok(_) => {
                last_error = Some(anyhow!("{} 音源地址为空。", quality.label()));
                continue;
            }
            Err(err) => {
                last_error = Some(err.context("解析下载地址失败。"));
                continue;
            }
        };
        on_progress(DownloadStatus::Downloading, Some(quality), 0.0);
        match try_download_quality(track, quality, &url, downloads_dir, &mut on_progress) {
            Ok(record) => {
                on_progress(DownloadStatus::Downloading, Some(quality), 1.0);
                on_progress(DownloadStatus::Completed, Some(quality), 1.0);
                return Ok(record);
            }
            Err(err) => last_error = Some(err),
        }
    }
    let message = last_error
        .map(|err| format!("{err:#}"))
        .unwrap_or_else(|| "没有可保存且可播放的授权音源。".to_string());
    on_progress(DownloadStatus::Failed, None, 0.0);
    bail!("{message}")
}

fn is_audio_cache_file(path: &Path) -> bool {
    path.extension()
        .and_then(|extension| extension.to_str())
        .is_some_and(|extension| {
            STREAM_AUDIO_EXTENSIONS
                .iter()
                .any(|known| extension.eq_ignore_ascii_case(known))
        })
}

fn find_cached_stream_file(cache_dir: &Path, hash: &str) -> Option<PathBuf> {
    let prefix = format!("{hash}.");
    let entries = std::fs::read_dir(cache_dir).ok()?;
    for entry in entries.flatten() {
        let path = entry.path();
        if !path.is_file() || !is_audio_cache_file(&path) {
            continue;
        }
        let Some(name) = path.file_name().and_then(|name| name.to_str()) else {
            continue;
        };
        if !name.starts_with(&prefix) {
            continue;
        }
        if valid_cached_audio(&path) {
            return Some(path);
        }
    }
    None
}

fn evict_stream_cache(cache_dir: &Path, keep_path: &Path, max_files: usize) {
    let Ok(entries) = std::fs::read_dir(cache_dir) else {
        return;
    };
    let mut audio_files: Vec<(SystemTime, PathBuf)> = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        if path == keep_path || !path.is_file() || !is_audio_cache_file(&path) {
            continue;
        }
        let modified = std::fs::metadata(&path)
            .and_then(|meta| meta.modified())
            .unwrap_or(UNIX_EPOCH);
        audio_files.push((modified, path));
    }
    let mut total = audio_files.len() + 1;
    if total <= max_files {
        return;
    }
    audio_files.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
    for (_, path) in audio_files {
        if total <= max_files {
            break;
        }
        if std::fs::remove_file(&path).is_ok() {
            let _ = std::fs::remove_file(path.with_extension("size"));
            total -= 1;
        }
    }
}

pub fn valid_cached_audio(path: &Path) -> bool {
    let expected = std::fs::read_to_string(path.with_extension("size")).ok().and_then(|n| n.parse::<u64>().ok());
    expected.is_some_and(|len| len > 0 && path.metadata().is_ok_and(|m| m.is_file() && m.len() == len))
}

fn cache_hash(track_id: &str, url: &str) -> String {
    format!("{:016x}", fnv1a_64(format!("{track_id}\0{url}").as_bytes()))
}

/// Playback begins only after a full download and a successful decoder probe.
pub fn stage_stream_file(track_id: &str, url: &str, cache_dir: &Path) -> Result<PathBuf> {
    static PUBLISH: std::sync::Mutex<()> = std::sync::Mutex::new(());
    let _guard = PUBLISH.lock().unwrap_or_else(|e| e.into_inner());
    std::fs::create_dir_all(cache_dir)?;
    let hash = cache_hash(track_id, url);
    if let Some(existing) = find_cached_stream_file(cache_dir, &hash) {
        if probe_audio_duration_ms(&existing).is_some() {
            evict_stream_cache(cache_dir, &existing, MAX_STREAM_CACHE_FILES);
            return Ok(clean_path(&existing));
        }
    }
    let client = download_client()?;
    let part_path = cache_dir.join(format!("{hash}.part"));
    let _ = std::fs::remove_file(&part_path);
    let meta = match download_to_file(client, url, &part_path, |_| {}) {
        Ok(meta) => meta,
        Err(err) => {
            let _ = std::fs::remove_file(&part_path);
            return Err(err);
        }
    };
    let extension = detect_audio_extension(
        &meta.final_url,
        meta.content_type.as_deref(),
        &meta.magic,
    );
    let final_path = cache_dir.join(format!("{hash}.{extension}"));
    let mut guard = RemoveOnDrop { path: part_path.clone(), armed: true };
    let probe = cache_dir.join(format!("{hash}.check.{extension}"));
    std::fs::rename(part_path, &probe)?;
    guard.path = probe.clone();
    ensure!(probe_audio_duration_ms(&probe).is_some(), "在线缓存无法解码");
    std::fs::rename(probe, &final_path)?;
    guard.path = final_path.clone();
    std::fs::write(final_path.with_extension("size"), meta.transferred.to_string())?;
    guard.armed = false;
    evict_stream_cache(cache_dir, &final_path, MAX_STREAM_CACHE_FILES);
    Ok(clean_path(&final_path))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::local_music::write_test_wav;
    use crate::core::models::MusicSource;
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::sync::atomic::{AtomicU64, Ordering};

    static NEXT_ID: AtomicU64 = AtomicU64::new(0);

    fn temp_dir(label: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "lx_pure_rust_downloads_{label}_{}_{}",
            std::process::id(),
            NEXT_ID.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn online_track(id: &str, artist: &str, title: &str, duration_ms: u64) -> Track {
        Track {
            id: id.to_string(),
            title: title.to_string(),
            artist: artist.to_string(),
            source: MusicSource::Wy,
            songmid: id.trim_start_matches("wy_").to_string(),
            duration_ms,
            ..Track::default()
        }
    }

    fn wav_bytes(dir: &Path, duration_ms: u32) -> Vec<u8> {
        let path = dir.join(format!("fixture-{duration_ms}.wav"));
        write_test_wav(&path, duration_ms);
        std::fs::read(&path).unwrap()
    }

    /// Minimal local HTTP server so download tests run fully offline.
    fn spawn_http_server(routes: Vec<(&'static str, u16, &'static str, Vec<u8>)>) -> String {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        std::thread::spawn(move || {
            for incoming in listener.incoming().take(routes.len()) {
                let Ok(mut stream) = incoming else {
                    continue;
                };
                let mut request = Vec::new();
                let mut chunk = [0u8; 1024];
                loop {
                    let read = stream.read(&mut chunk).unwrap_or(0);
                    if read == 0 {
                        break;
                    }
                    request.extend_from_slice(&chunk[..read]);
                    if request.windows(4).any(|window| window == b"\r\n\r\n") {
                        break;
                    }
                }
                let request_text = String::from_utf8_lossy(&request);
                let path = request_text
                    .lines()
                    .next()
                    .and_then(|line| line.split_whitespace().nth(1))
                    .unwrap_or("/");
                let (status, content_type, body) = routes
                    .iter()
                    .find(|(route, ..)| *route == path)
                    .map(|(_, status, content_type, body)| {
                        (*status, *content_type, body.clone())
                    })
                    .unwrap_or((404, "text/plain", b"not found".to_vec()));
                let header = format!(
                    "HTTP/1.1 {status} OK\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                );
                let _ = stream.write_all(header.as_bytes());
                let _ = stream.write_all(&body);
                let _ = stream.flush();
            }
        });
        format!("http://{addr}")
    }

    #[test]
    fn detects_audio_extension_from_magic_content_type_and_url() {
        assert_eq!(
            detect_audio_extension("https://cdn/x.mp3", Some("audio/flac"), b"fLaCxxxx"),
            "flac"
        );
        assert_eq!(
            detect_audio_extension("https://cdn/x.flac", None, b"RIFFxxxxWAVE"),
            "wav"
        );
        assert_eq!(
            detect_audio_extension("https://cdn/x.wav", None, b"OggSxxxx"),
            "ogg"
        );
        assert_eq!(
            detect_audio_extension(
                "https://cdn/x.mp3",
                None,
                &[0, 0, 0, 0, b'f', b't', b'y', b'p', b'i', b's', b'o', b'm']
            ),
            "m4a"
        );
        assert_eq!(
            detect_audio_extension("https://cdn/x.flac", None, b"ID3\x04\x00"),
            "mp3"
        );
        assert_eq!(
            detect_audio_extension("https://cdn/x.flac", None, &[0xFF, 0xFB, 0x90, 0x00]),
            "mp3"
        );
        // MP3-looking bytes without a valid frame sync fall through to URL detection.
        assert_eq!(
            detect_audio_extension("https://cdn/x.flac", None, &[0xFF, 0x10, 0x00, 0x00]),
            "flac"
        );

        assert_eq!(
            detect_audio_extension("https://cdn/blob.bin", Some("audio/flac"), &[]),
            "flac"
        );
        assert_eq!(
            detect_audio_extension("https://cdn/blob.bin", Some("audio/x-wav"), &[]),
            "wav"
        );
        assert_eq!(
            detect_audio_extension("https://cdn/blob.bin", Some("audio/ogg"), &[]),
            "ogg"
        );
        assert_eq!(
            detect_audio_extension("https://cdn/blob.bin", Some("audio/mp4"), &[]),
            "m4a"
        );
        assert_eq!(
            detect_audio_extension("https://cdn/blob.bin", Some("audio/mpeg"), &[]),
            "mp3"
        );

        assert_eq!(
            detect_audio_extension("https://cdn/x/song.FLAC?token=1#frag", None, &[]),
            "flac"
        );
        assert_eq!(
            detect_audio_extension("https://cdn/x/song.wav", None, &[]),
            "wav"
        );
        assert_eq!(
            detect_audio_extension("https://cdn/x/song.ogg", None, &[]),
            "ogg"
        );
        assert_eq!(
            detect_audio_extension("https://cdn/x/song.m4a", None, &[]),
            "m4a"
        );
        assert_eq!(
            detect_audio_extension("https://cdn/x/song.mp3", None, &[]),
            "mp3"
        );
        assert_eq!(
            detect_audio_extension("https://cdn/x/blob.bin", None, &[]),
            "mp3"
        );
        assert_eq!(detect_audio_extension("", None, &[]), "mp3");
    }

    #[test]
    fn truncated_preview_rule_matches_desktop_thresholds() {
        assert!(is_truncated_preview(180_000, 30_000));
        assert!(is_truncated_preview(180_000, 44_999));
        assert!(!is_truncated_preview(180_000, 45_000));
        assert!(!is_truncated_preview(180_000, 76_000));
        assert!(!is_truncated_preview(70_000, 30_000));
        assert!(!is_truncated_preview(180_000, 0));
        assert!(!is_truncated_preview(90_000, 40_500));
        assert!(is_truncated_preview(90_000, 40_499));
        assert!(is_truncated_preview(400_000, 44_999));
        assert!(!is_truncated_preview(400_000, 45_000));
    }

    #[test]
    fn download_falls_back_downward_and_records_the_resolved_quality() {
        let dir = temp_dir("fallback");
        let wav = wav_bytes(&dir, 2_500);
        let base = spawn_http_server(vec![
            ("/flac24", 500, "text/plain", Vec::new()),
            ("/flac", 200, "audio/flac", b"not audio".to_vec()),
            ("/320k", 200, "audio/wav", wav.clone()),
        ]);
        let downloads = dir.join("downloads");
        let track = online_track("wy_dl1", "Test Artist", "Test Title", 0);
        let mut events: Vec<(DownloadStatus, Option<AudioQuality>, f32)> = Vec::new();
        let record = download_track_with_fallback(
            &track,
            AudioQuality::Flac24,
            &downloads,
            |quality| {
                let path = match quality {
                    AudioQuality::Flac24 => "/flac24",
                    AudioQuality::Flac => "/flac",
                    AudioQuality::Q320k => "/320k",
                    AudioQuality::Q128k => "/128k",
                };
                Ok(format!("{base}{path}"))
            },
            |status, quality, progress| events.push((status, quality, progress)),
        )
        .expect("320k fallback succeeds");

        assert_eq!(record.quality, AudioQuality::Q320k);
        assert_eq!(record.track_id, "wy_dl1");
        assert_eq!(record.track, track);
        assert_eq!(record.file_size, wav.len() as u64);
        assert!(record.completed_at_ms > 0);

        let final_path = Path::new(&record.file_path);
        assert!(final_path.is_file());
        assert_eq!(
            final_path.file_name().and_then(|name| name.to_str()),
            Some("Test Artist - Test Title [320k].wav")
        );
        assert_eq!(std::fs::read(final_path).unwrap(), wav);

        let mut entries: Vec<String> = std::fs::read_dir(&downloads)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        entries.sort();
        assert_eq!(entries, vec!["Test Artist - Test Title [320k].wav"]);

        let attempted: Vec<AudioQuality> = events
            .iter()
            .filter(|(status, _, _)| *status == DownloadStatus::Resolving)
            .filter_map(|(_, quality, _)| *quality)
            .collect();
        assert_eq!(
            attempted,
            vec![
                AudioQuality::Flac24,
                AudioQuality::Flac,
                AudioQuality::Q320k
            ]
        );
        assert!(events
            .iter()
            .all(|(_, _, progress)| (0.0..=1.0).contains(progress)));
        assert_eq!(
            events.last(),
            Some(&(
                DownloadStatus::Completed,
                Some(AudioQuality::Q320k),
                1.0
            ))
        );
        assert_eq!(
            events
                .iter()
                .filter(|(status, _, _)| *status == DownloadStatus::Completed)
                .count(),
            1
        );
        assert!(events.iter().any(|(status, quality, progress)| {
            *status == DownloadStatus::Downloading
                && *quality == Some(AudioQuality::Q320k)
                && *progress > 0.0
                && *progress <= 1.0
        }));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn download_rejects_truncated_preview_and_removes_temp_files() {
        let dir = temp_dir("truncated");
        let wav = wav_bytes(&dir, 3_000);
        let probe_path = dir.join("probe.wav");
        write_test_wav(&probe_path, 3_000);
        let probed =
            probe_audio_duration_ms(&probe_path).expect("native probe reads wav duration");
        assert!((2_800..=3_200).contains(&probed), "probed={probed}");
        assert!(is_truncated_preview(180_000, probed));

        let base = spawn_http_server(vec![
            ("/flac24bit", 200, "audio/wav", wav.clone()),
            ("/flac", 200, "audio/wav", wav.clone()),
            ("/320k", 200, "audio/wav", wav.clone()),
            ("/128k", 200, "audio/wav", wav),
        ]);
        let downloads = dir.join("downloads");
        let track = online_track("wy_dl2", "Artist", "Title", 180_000);
        let mut events: Vec<(DownloadStatus, Option<AudioQuality>, f32)> = Vec::new();
        let result = download_track_with_fallback(
            &track,
            AudioQuality::Flac24,
            &downloads,
            |quality| Ok(format!("{base}/{}", quality.lx_type())),
            |status, quality, progress| events.push((status, quality, progress)),
        );
        let err = result.expect_err("short previews must be rejected");
        assert!(format!("{err:#}").contains("试听片段"), "err={err:#}");
        assert_eq!(
            events.last(),
            Some(&(DownloadStatus::Failed, None, 0.0))
        );
        let entries: Vec<_> = std::fs::read_dir(&downloads).unwrap().collect();
        assert!(entries.is_empty(), "temp files must be cleaned up");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn download_sanitizes_names_and_appends_numeric_suffix_on_collision() {
        let dir = temp_dir("collision");
        let wav = wav_bytes(&dir, 1_000);
        let base = spawn_http_server(vec![("/audio", 200, "audio/wav", wav)]);
        let downloads = dir.join("downloads");
        std::fs::create_dir_all(&downloads).unwrap();
        let existing = downloads.join("A_B - Song_ Part 1_ [320k].wav");
        std::fs::write(&existing, b"existing").unwrap();

        let track = online_track("wy_dl3", "A/B", "Song: Part 1?", 0);
        let record = download_track_with_fallback(
            &track,
            AudioQuality::Q320k,
            &downloads,
            |_| Ok(format!("{base}/audio")),
            |_, _, _| {},
        )
        .expect("download succeeds");

        let expected = downloads.join("A_B - Song_ Part 1_ [320k] (2).wav");
        assert_eq!(Path::new(&record.file_path), expected);
        assert_eq!(std::fs::read(&existing).unwrap(), b"existing");
        assert!(expected.is_file());
        assert_eq!(record.file_size, std::fs::metadata(&expected).unwrap().len());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn download_store_persists_records_atomically_and_checks_files() {
        let dir = temp_dir("store");
        let root = dir.join("root");
        let store = DownloadStore::new(root.clone());
        assert_eq!(store.downloads_dir(), root.join("downloads"));
        assert_eq!(store.stream_cache_dir(), root.join("stream_cache"));

        let downloads_dir = store.downloads_dir();
        std::fs::create_dir_all(&downloads_dir).unwrap();
        let song_path = downloads_dir.join("song.flac");
        std::fs::write(&song_path, b"audio-bytes").unwrap();
        let record = DownloadRecord {
            track_id: "wy_store".to_string(),
            track: online_track("wy_store", "Artist", "Title", 180_000),
            quality: AudioQuality::Flac,
            file_path: song_path.to_string_lossy().into_owned(),
            file_size: 11,
            completed_at_ms: 1_700_000_000_000,
        };
        let missing = DownloadRecord {
            track_id: "wy_missing".to_string(),
            track: online_track("wy_missing", "Artist", "Missing", 180_000),
            quality: AudioQuality::Q320k,
            file_path: downloads_dir
                .join("missing.mp3")
                .to_string_lossy()
                .into_owned(),
            file_size: 5,
            completed_at_ms: 1_700_000_000_001,
        };
        store.save(&[record.clone(), missing.clone()]).unwrap();
        let json_path = root.join("downloads.json");
        assert!(json_path.is_file());
        assert!(!root.join("downloads.json.tmp").exists());

        let mut loaded = store.load();
        assert_eq!(loaded, vec![record.clone(), missing.clone()]);
        assert_eq!(
            store.completed_quality("wy_store"),
            Some(AudioQuality::Flac)
        );
        assert_eq!(store.completed_quality("wy_missing"), None);

        let pruned = store.prune_missing(&mut loaded);
        assert_eq!(pruned, 1);
        assert_eq!(loaded, vec![record.clone()]);
        store.save(&loaded).unwrap();
        assert_eq!(store.load(), vec![record.clone()]);

        std::fs::remove_file(&song_path).unwrap();
        assert_eq!(store.completed_quality("wy_store"), None);

        std::fs::write(&json_path, b"{corrupt").unwrap();
        assert!(store.load().is_empty());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn stage_stream_file_downloads_renames_and_reuses_cache() {
        let dir = temp_dir("stage");
        let cache = dir.join("stream_cache");
        let wav = wav_bytes(&dir, 1_200);
        let base = spawn_http_server(vec![("/song", 200, "audio/wav", wav.clone())]);
        let url = format!("{base}/song");

        let first = stage_stream_file("wy_stream_1", &url, &cache).unwrap();
        let expected_name = format!("{}.wav", cache_hash("wy_stream_1", &url));
        assert_eq!(
            first.file_name().and_then(|name| name.to_str()),
            Some(expected_name.as_str())
        );
        assert!(!first.to_string_lossy().starts_with(r"\\?\"));
        assert_eq!(std::fs::read(&first).unwrap(), wav);
        assert!(std::fs::read_dir(&cache)
            .unwrap()
            .all(|entry| !entry
                .unwrap()
                .file_name()
                .to_string_lossy()
                .ends_with(".part")));

        // The second call reuses the cached file without another request.
        let second = stage_stream_file("wy_stream_1", &url, &cache).unwrap();
        assert_eq!(second, first);
        assert_ne!(cache_hash("wy_stream_1", &url), cache_hash("wy_stream_1", "other"));
        std::fs::write(&first, b"truncated").unwrap();
        assert!(!valid_cached_audio(&first));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn stream_stage_evicts_oldest_audio_files_past_limit() {
        let dir = temp_dir("evict");
        let cache = dir.join("stream_cache");
        std::fs::create_dir_all(&cache).unwrap();
        let base_time = UNIX_EPOCH + Duration::from_secs(1_500_000_000);
        for index in 0..31u64 {
            let path = cache.join(format!("old_{index:02}.mp3"));
            std::fs::write(&path, b"old").unwrap();
            let file = File::options().write(true).open(&path).unwrap();
            file.set_modified(base_time + Duration::from_secs(index * 10))
                .unwrap();
        }
        let notes = cache.join("notes.txt");
        std::fs::write(&notes, b"keep me").unwrap();
        let notes_file = File::options().write(true).open(&notes).unwrap();
        notes_file.set_modified(base_time).unwrap();

        let wav = wav_bytes(&dir, 600);
        let base = spawn_http_server(vec![("/new", 200, "audio/wav", wav)]);
        let staged = stage_stream_file("fresh-track", &format!("{base}/new"), &cache).unwrap();
        assert!(staged.is_file());
        assert!(notes.is_file());

        let remaining: Vec<String> = std::fs::read_dir(&cache)
            .unwrap()
            .filter_map(|entry| {
                let path = entry.ok()?.path();
                if is_audio_cache_file(&path) {
                    Some(path.file_name()?.to_string_lossy().into_owned())
                } else {
                    None
                }
            })
            .collect();
        assert_eq!(remaining.len(), 30);
        assert!(!cache.join("old_00.mp3").exists());
        assert!(!cache.join("old_01.mp3").exists());
        assert!(cache.join("old_02.mp3").exists());
        assert!(cache.join("old_30.mp3").exists());
        assert!(remaining.contains(&staged.file_name().unwrap().to_string_lossy().into_owned()));

        let _ = std::fs::remove_dir_all(&dir);
    }
}
