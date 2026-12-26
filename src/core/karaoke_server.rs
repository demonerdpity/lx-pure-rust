// Karaoke cloud server HTTP client (stems, staging upload, records, latency, playlist sync).

#![allow(dead_code)]

use anyhow::{Context, Result, anyhow, bail, ensure};
use reqwest::Method;
use reqwest::blocking::multipart::{Form, Part};
use reqwest::blocking::{Client, RequestBuilder, Response};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::fs::{self, File};
use std::io::{self, BufWriter, Read, Write};
use std::path::Path;
use std::time::Duration;

use super::karaoke_models::{
    KaraokePlaylistItem, KaraokeRecord, KaraokeServerConfig, LatencyProfile,
};

const SAMPLE_RATE: u32 = 44_100;
const CHANNELS: u16 = 2;
const WAV_CHUNK_FRAMES: usize = 4096;
const DEFAULT_TIMEOUT: Duration = Duration::from_secs(120);
const UPLOAD_TIMEOUT: Duration = Duration::from_secs(300);

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct KaraokeServerHealth {
    pub ok: bool,
    pub version: String,
    pub model: String,
    pub cache_used_bytes: u64,
    pub max_cache_bytes: u64,
    pub record_count: u64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct StemCheckResult {
    pub ready: bool,
    pub stem_key: String,
    pub assets: Vec<String>,
    pub model: String,
    pub size_bytes: u64,
    pub updated_at: u64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct StemJobStatus {
    pub job_id: String,
    pub status: String,
    pub progress: f32,
    pub error: Option<String>,
    pub stem_key: String,
}

#[derive(Debug, Default, Deserialize)]
struct RecordPushResponse {
    #[serde(default)]
    record: Option<KaraokeRecord>,
}

#[derive(Debug, Serialize)]
struct StagingCommitRequest<'a> {
    song_key: &'a str,
    duration_sec: u64,
    model: &'a str,
}

/// Stateless client for `lx-pure-karaoke-server` (Bearer token auth, JSON over HTTP).
pub struct KaraokeServerClient;

impl KaraokeServerClient {
    pub fn check_health(config: &KaraokeServerConfig) -> Result<KaraokeServerHealth> {
        let client = http_client(DEFAULT_TIMEOUT)?;
        let url = api_url(config, &["health"])?;
        send_json(&client, config, Method::GET, &url)
    }

    pub fn check_stem(config: &KaraokeServerConfig, stem_key: &str) -> Result<StemCheckResult> {
        let client = http_client(DEFAULT_TIMEOUT)?;
        let url = api_url(config, &["stems", "check"])?;
        let response = request_builder(&client, config, Method::POST, &url)
            .json(&serde_json::json!({ "stem_key": stem_key }))
            .send()
            .with_context(|| format!("无法连接 Karaoke 服务：{url}"))?;
        if response.status().as_u16() == 404 {
            return Ok(StemCheckResult {
                ready: false,
                stem_key: stem_key.to_string(),
                ..Default::default()
            });
        }
        let body = read_success_body(response)?;
        parse_json(&body)
    }

    pub fn prepare_stem(
        config: &KaraokeServerConfig,
        stem_key: &str,
        song_key: &str,
        duration_sec: u64,
        audio_file: &Path,
        force: bool,
    ) -> Result<StemJobStatus> {
        ensure!(audio_file.is_file(), "音频文件不存在：{}", audio_file.display());
        let client = http_client(UPLOAD_TIMEOUT)?;
        let url = api_url(config, &["stems", "prepare"])?;
        let file_name = audio_file
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_else(|| "audio.bin".to_string());
        let bytes = fs::read(audio_file)
            .with_context(|| format!("无法读取音频文件：{}", audio_file.display()))?;
        let part = Part::bytes(bytes)
            .file_name(file_name)
            .mime_str("application/octet-stream")
            .context("无法构建上传表单")?;
        let mut form = Form::new()
            .text("stem_key", stem_key.to_string())
            .text("song_key", song_key.to_string())
            .text("duration_sec", duration_sec.to_string())
            .part("file", part);
        if force {
            form = form.text("force", "true");
        }
        let response = request_builder(&client, config, Method::POST, &url)
            .multipart(form)
            .send()
            .with_context(|| format!("无法连接 Karaoke 服务：{url}"))?;
        let body = read_success_body(response)?;
        parse_json(&body)
    }

    pub fn poll_job(config: &KaraokeServerConfig, job_id: &str) -> Result<StemJobStatus> {
        let client = http_client(DEFAULT_TIMEOUT)?;
        let url = api_url(config, &["stems", "jobs", job_id])?;
        send_json(&client, config, Method::GET, &url)
    }

    pub fn download_asset(
        config: &KaraokeServerConfig,
        stem_key: &str,
        asset_name: &str,
        dest: &Path,
    ) -> Result<()> {
        validate_asset_name(asset_name)?;
        let client = http_client(UPLOAD_TIMEOUT)?;
        let url = api_url(config, &["stems", stem_key, asset_name])?;
        if let Some(parent) = dest.parent() {
            if !parent.as_os_str().is_empty() {
                fs::create_dir_all(parent)
                    .with_context(|| format!("无法创建目录：{}", parent.display()))?;
            }
        }
        let file_name = dest
            .file_name()
            .and_then(|name| name.to_str())
            .context("目标文件路径无效")?;
        let part = dest.with_file_name(format!("{file_name}.part"));

        let mut last_error: Option<anyhow::Error> = None;
        for attempt in 1..=3u64 {
            let _ = fs::remove_file(&part);
            let mut retryable = true;
            let error = match download_into_file(&client, config, &url, &part) {
                Ok(()) => match fs::rename(&part, dest) {
                    Ok(()) => return Ok(()),
                    Err(err) => {
                        anyhow!(err).context(format!("保存伴奏资源失败：{}", dest.display()))
                    }
                },
                Err((err, can_retry)) => {
                    retryable = can_retry;
                    err
                }
            };
            let _ = fs::remove_file(&part);
            if !retryable {
                return Err(error);
            }
            last_error = Some(error);
            if attempt < 3 {
                std::thread::sleep(Duration::from_secs(attempt));
            }
        }
        Err(last_error.unwrap_or_else(|| anyhow!("下载伴奏资源失败：{asset_name}")))
    }

    /// Encodes stereo f32 PCMs to temp 44.1 kHz 16-bit WAV files, PUTs them to the server
    /// staging endpoints, commits the staging batch, and always removes the temp WAVs.
    #[allow(clippy::too_many_arguments)]
    pub fn upload_stems_to_server<F>(
        config: &KaraokeServerConfig,
        stem_key: &str,
        song_key: &str,
        duration_sec: u64,
        acc_pcm: &Path,
        voc_pcm: &Path,
        pitch_json: &Path,
        model_tag: &str,
        mut on_progress: F,
    ) -> Result<()>
    where
        F: FnMut(f32, &str),
    {
        ensure!(config.is_configured(), "Karaoke 服务未配置");
        ensure!(acc_pcm.is_file(), "伴奏 PCM 不存在：{}", acc_pcm.display());
        ensure!(voc_pcm.is_file(), "人声 PCM 不存在：{}", voc_pcm.display());
        ensure!(pitch_json.is_file(), "音高轨文件不存在：{}", pitch_json.display());
        let client = http_client(UPLOAD_TIMEOUT)?;
        let temp_dir = std::env::temp_dir().join(format!("karaoke-upload-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&temp_dir)
            .with_context(|| format!("无法创建临时目录：{}", temp_dir.display()))?;
        let acc_wav = temp_dir.join("accompaniment.wav");
        let voc_wav = temp_dir.join("vocals.wav");

        let result = (|| -> Result<()> {
            on_progress(0.04, "编码伴奏轨…");
            encode_stereo_f32_to_wav(acc_pcm, &acc_wav)?;
            on_progress(0.10, "编码人声轨…");
            encode_stereo_f32_to_wav(voc_pcm, &voc_wav)?;
            on_progress(0.16, "上传伴奏轨…");
            put_staging_file(
                &client,
                config,
                stem_key,
                "accompaniment",
                &acc_wav,
                "application/octet-stream",
            )?;
            on_progress(0.42, "上传人声轨…");
            put_staging_file(
                &client,
                config,
                stem_key,
                "vocals",
                &voc_wav,
                "application/octet-stream",
            )?;
            on_progress(0.68, "上传音高轨…");
            put_staging_file(&client, config, stem_key, "pitch", pitch_json, "application/json")?;
            on_progress(0.82, "云端缓存转码发布中…");
            let commit_url = api_url(config, &["stems", "staging", stem_key, "commit"])?;
            let payload = StagingCommitRequest { song_key, duration_sec, model: model_tag };
            let response = request_builder(&client, config, Method::POST, &commit_url)
                .json(&payload)
                .send()
                .with_context(|| format!("无法连接 Karaoke 服务：{commit_url}"))?;
            ensure_ok(response)?;
            on_progress(1.0, "云端缓存就绪");
            Ok(())
        })();
        let _ = fs::remove_dir_all(&temp_dir);
        result
    }

    pub fn pull_records(config: &KaraokeServerConfig, since_ms: u64) -> Result<Vec<KaraokeRecord>> {
        let client = http_client(DEFAULT_TIMEOUT)?;
        let url = format!("{}?since={since_ms}&limit=1000", api_url(config, &["records"])?);
        let response = request_builder(&client, config, Method::GET, &url)
            .send()
            .with_context(|| format!("无法连接 Karaoke 服务：{url}"))?;
        let body = read_success_body(response)?;
        let value: Value = parse_json(&body)?;
        match value {
            Value::Array(items) => items
                .into_iter()
                .map(|item| serde_json::from_value(item).context("无法解析成绩记录"))
                .collect(),
            Value::Object(map) => {
                let records = map.get("records").cloned().unwrap_or(Value::Array(Vec::new()));
                serde_json::from_value(records).context("无法解析成绩记录")
            }
            _ => Ok(Vec::new()),
        }
    }

    pub fn push_record(
        config: &KaraokeServerConfig,
        record: &KaraokeRecord,
    ) -> Result<KaraokeRecord> {
        let client = http_client(DEFAULT_TIMEOUT)?;
        let url = api_url(config, &["records"])?;
        let response = request_builder(&client, config, Method::POST, &url)
            .json(record)
            .send()
            .with_context(|| format!("无法连接 Karaoke 服务：{url}"))?;
        let body = read_success_body(response)?;
        let parsed: RecordPushResponse = parse_json(&body)?;
        parsed.record.ok_or_else(|| anyhow!("Karaoke 服务未返回成绩记录"))
    }

    pub fn delete_record(config: &KaraokeServerConfig, record_id: &str) -> Result<()> {
        let client = http_client(DEFAULT_TIMEOUT)?;
        let url = api_url(config, &["records", record_id])?;
        let response = request_builder(&client, config, Method::DELETE, &url)
            .send()
            .with_context(|| format!("无法连接 Karaoke 服务：{url}"))?;
        ensure_ok(response)
    }

    pub fn pull_latency_profiles(config: &KaraokeServerConfig) -> Result<Vec<LatencyProfile>> {
        let client = http_client(DEFAULT_TIMEOUT)?;
        let url = api_url(config, &["latency-profiles"])?;
        let response = request_builder(&client, config, Method::GET, &url)
            .send()
            .with_context(|| format!("无法连接 Karaoke 服务：{url}"))?;
        let body = read_success_body(response)?;
        let value: Value = parse_json(&body)?;
        match value {
            Value::Array(items) => items
                .into_iter()
                .map(|item| serde_json::from_value(item).context("无法解析延迟档案"))
                .collect(),
            Value::Object(map) => {
                let profiles = map.get("profiles").cloned().unwrap_or(Value::Array(Vec::new()));
                serde_json::from_value(profiles).context("无法解析延迟档案")
            }
            _ => Ok(Vec::new()),
        }
    }

    pub fn push_latency_profile(
        config: &KaraokeServerConfig,
        profile: &LatencyProfile,
    ) -> Result<()> {
        let client = http_client(DEFAULT_TIMEOUT)?;
        let url = api_url(config, &["latency-profiles", &profile.profile_key])?;
        let response = request_builder(&client, config, Method::PUT, &url)
            .json(profile)
            .send()
            .with_context(|| format!("无法连接 Karaoke 服务：{url}"))?;
        ensure_ok(response)
    }

    pub fn pull_playlist(
        config: &KaraokeServerConfig,
        since_ms: u64,
    ) -> Result<Vec<KaraokePlaylistItem>> {
        let client = http_client(DEFAULT_TIMEOUT)?;
        let url = format!("{}?since={since_ms}", api_url(config, &["playlist"])?);
        let response = request_builder(&client, config, Method::GET, &url)
            .send()
            .with_context(|| format!("无法连接 Karaoke 服务：{url}"))?;
        let body = read_success_body(response)?;
        let value: Value = parse_json(&body)?;
        let items = match value {
            Value::Array(items) => items,
            Value::Object(map) => ["items", "playlist", "songs"]
                .iter()
                .find_map(|key| map.get(*key).and_then(Value::as_array).cloned())
                .unwrap_or_default(),
            _ => Vec::new(),
        };
        items
            .into_iter()
            .map(|item| serde_json::from_value(item).context("无法解析歌单条目"))
            .collect()
    }

    pub fn push_playlist_item(
        config: &KaraokeServerConfig,
        item: &KaraokePlaylistItem,
    ) -> Result<()> {
        let client = http_client(DEFAULT_TIMEOUT)?;
        let url = api_url(config, &["playlist"])?;
        let response = request_builder(&client, config, Method::POST, &url)
            .json(item)
            .send()
            .with_context(|| format!("无法连接 Karaoke 服务：{url}"))?;
        ensure_ok(response)
    }

    pub fn delete_playlist_item(config: &KaraokeServerConfig, song_key: &str) -> Result<()> {
        let client = http_client(DEFAULT_TIMEOUT)?;
        let url = api_url(config, &["playlist", song_key])?;
        let response = request_builder(&client, config, Method::DELETE, &url)
            .send()
            .with_context(|| format!("无法连接 Karaoke 服务：{url}"))?;
        ensure_ok(response)
    }
}

// ---------------------------------------------------------------------------
// HTTP helpers
// ---------------------------------------------------------------------------

fn http_client(timeout: Duration) -> Result<Client> {
    Client::builder()
        .connect_timeout(Duration::from_secs(15))
        .timeout(timeout)
        .build()
        .map_err(|err| anyhow!("无法创建 Karaoke HTTP 客户端：{err}"))
}

fn api_url(config: &KaraokeServerConfig, segments: &[&str]) -> Result<String> {
    let base = config.server_url.trim().trim_end_matches('/');
    let mut url = url::Url::parse(base).map_err(|_| anyhow!("Karaoke 服务地址无效"))?;
    ensure!(matches!(url.scheme(), "http" | "https"), "Karaoke 服务地址无效");
    {
        let mut path = url
            .path_segments_mut()
            .map_err(|_| anyhow!("Karaoke 服务地址无效"))?;
        path.pop_if_empty();
        path.push("api");
        path.push("v1");
        for segment in segments {
            path.push(segment);
        }
    }
    Ok(url.to_string())
}

fn request_builder(
    client: &Client,
    config: &KaraokeServerConfig,
    method: Method,
    url: &str,
) -> RequestBuilder {
    client
        .request(method, url)
        .header("Authorization", format!("Bearer {}", config.api_token.trim()))
        .header("Accept", "application/json")
}

fn snippet(text: &str, max_chars: usize) -> String {
    text.chars().take(max_chars).collect()
}

fn read_success_body(response: Response) -> Result<String> {
    let status = response.status();
    let body = response.text().unwrap_or_default();
    if !status.is_success() {
        bail!(
            "Karaoke 服务请求失败（HTTP {}）：{}",
            status.as_u16(),
            snippet(&body, 300)
        );
    }
    Ok(body)
}

fn ensure_ok(response: Response) -> Result<()> {
    let _ = read_success_body(response)?;
    Ok(())
}

fn parse_json<T: DeserializeOwned>(body: &str) -> Result<T> {
    serde_json::from_str(body)
        .with_context(|| format!("无法解析 Karaoke 服务响应：{}", snippet(body, 200)))
}

fn send_json<T: DeserializeOwned>(
    client: &Client,
    config: &KaraokeServerConfig,
    method: Method,
    url: &str,
) -> Result<T> {
    let response = request_builder(client, config, method, url)
        .send()
        .with_context(|| format!("无法连接 Karaoke 服务：{url}"))?;
    let body = read_success_body(response)?;
    parse_json(&body)
}

fn validate_asset_name(asset_name: &str) -> Result<()> {
    ensure!(
        !asset_name.trim().is_empty()
            && !asset_name.contains('/')
            && !asset_name.contains('\\')
            && asset_name != ".."
            && asset_name != ".",
        "非法资源名：{asset_name}"
    );
    Ok(())
}

fn download_into_file(
    client: &Client,
    config: &KaraokeServerConfig,
    url: &str,
    part: &Path,
) -> std::result::Result<(), (anyhow::Error, bool)> {
    let mut response = request_builder(client, config, Method::GET, url)
        .send()
        .map_err(|err| (anyhow!(err).context("无法连接 Karaoke 服务"), true))?;
    let status = response.status();
    if !status.is_success() {
        let body = response.text().unwrap_or_default();
        return Err((
            anyhow!(
                "Karaoke 服务请求失败（HTTP {}）：{}",
                status.as_u16(),
                snippet(&body, 300)
            ),
            false,
        ));
    }
    let mut file = File::create(part).map_err(|err| {
        (
            anyhow!(err).context(format!("无法写入临时文件：{}", part.display())),
            true,
        )
    })?;
    io::copy(&mut response, &mut file)
        .map_err(|err| (anyhow!(err).context("下载伴奏资源中断"), true))?;
    file.flush()
        .map_err(|err| (anyhow!(err).context("写入伴奏资源失败"), true))?;
    Ok(())
}

fn put_staging_file(
    client: &Client,
    config: &KaraokeServerConfig,
    stem_key: &str,
    asset: &str,
    file: &Path,
    content_type: &str,
) -> Result<()> {
    let url = api_url(config, &["stems", "staging", stem_key, asset])?;
    let bytes = fs::read(file).with_context(|| format!("无法读取文件：{}", file.display()))?;
    let response = request_builder(client, config, Method::PUT, &url)
        .header("Content-Type", content_type)
        .body(bytes)
        .send()
        .with_context(|| format!("无法连接 Karaoke 服务：{url}"))?;
    ensure_ok(response)
}

/// Streams stereo f32 PCM into a 44.1 kHz 16-bit stereo WAV file.
fn encode_stereo_f32_to_wav(source: &Path, target: &Path) -> Result<()> {
    let total_frames = fs::metadata(source)
        .with_context(|| format!("无法读取 PCM：{}", source.display()))?
        .len()
        / 8;
    let data_bytes = total_frames.saturating_mul(4).min(u32::MAX as u64);
    if let Some(parent) = target.parent() {
        fs::create_dir_all(parent)?;
    }
    let mut input = io::BufReader::new(
        super::karaoke_models::retry_sharing(|| File::open(source)).with_context(|| format!("无法打开 PCM：{}", source.display()))?,
    );
    let mut output = BufWriter::new(
        super::karaoke_models::retry_sharing(|| File::create(target)).with_context(|| format!("无法创建 WAV：{}", target.display()))?,
    );
    let mut header = Vec::with_capacity(44);
    header.extend_from_slice(b"RIFF");
    header.extend_from_slice(&((36u64 + data_bytes).min(u32::MAX as u64) as u32).to_le_bytes());
    header.extend_from_slice(b"WAVE");
    header.extend_from_slice(b"fmt ");
    header.extend_from_slice(&16u32.to_le_bytes());
    header.extend_from_slice(&1u16.to_le_bytes());
    header.extend_from_slice(&CHANNELS.to_le_bytes());
    header.extend_from_slice(&SAMPLE_RATE.to_le_bytes());
    header.extend_from_slice(&(SAMPLE_RATE * 4).to_le_bytes());
    header.extend_from_slice(&4u16.to_le_bytes());
    header.extend_from_slice(&16u16.to_le_bytes());
    header.extend_from_slice(b"data");
    header.extend_from_slice(&(data_bytes as u32).to_le_bytes());
    output.write_all(&header)?;

    let mut remaining_bytes = total_frames.saturating_mul(8);
    let mut in_bytes = vec![0u8; WAV_CHUNK_FRAMES * 8];
    let mut out_bytes = vec![0u8; WAV_CHUNK_FRAMES * 4];
    while remaining_bytes > 0 {
        let want = remaining_bytes.min(in_bytes.len() as u64) as usize;
        let got = read_up_to(&mut input, &mut in_bytes[..want])?;
        if got < 8 {
            break;
        }
        let frames = got / 8;
        for i in 0..frames {
            let base = i * 8;
            let left = f32::from_le_bytes([
                in_bytes[base],
                in_bytes[base + 1],
                in_bytes[base + 2],
                in_bytes[base + 3],
            ]);
            let right = f32::from_le_bytes([
                in_bytes[base + 4],
                in_bytes[base + 5],
                in_bytes[base + 6],
                in_bytes[base + 7],
            ]);
            let left_sample = (left.clamp(-1.0, 1.0) * 32767.0).round() as i16;
            let right_sample = (right.clamp(-1.0, 1.0) * 32767.0).round() as i16;
            out_bytes[i * 4..i * 4 + 2].copy_from_slice(&left_sample.to_le_bytes());
            out_bytes[i * 4 + 2..i * 4 + 4].copy_from_slice(&right_sample.to_le_bytes());
        }
        output.write_all(&out_bytes[..frames * 4])?;
        remaining_bytes -= got as u64;
        if got < want {
            break;
        }
    }
    output.flush()?;
    Ok(())
}

fn read_up_to<R: Read>(reader: &mut R, buf: &mut [u8]) -> io::Result<usize> {
    let mut total = 0;
    while total < buf.len() {
        match reader.read(&mut buf[total..])? {
            0 => break,
            n => total += n,
        }
    }
    Ok(total)
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::collections::VecDeque;
    use std::net::{TcpListener, TcpStream};
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::sync::{Arc, Mutex};
    use std::thread;
    use std::time::Instant;

    static NEXT_ID: AtomicU64 = AtomicU64::new(0);

    #[derive(Debug, Clone)]
    struct CapturedRequest {
        method: String,
        target: String,
        headers: Vec<(String, String)>,
        body: Vec<u8>,
    }

    impl CapturedRequest {
        fn header(&self, name: &str) -> Option<&str> {
            self.headers
                .iter()
                .find(|(key, _)| key.eq_ignore_ascii_case(name))
                .map(|(_, value)| value.as_str())
        }

        fn body_text(&self) -> String {
            String::from_utf8_lossy(&self.body).into_owned()
        }
    }

    struct Fixture {
        base_url: String,
        captured: Arc<Mutex<Vec<CapturedRequest>>>,
    }

    impl Fixture {
        fn start(responses: Vec<Vec<u8>>) -> Self {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            listener.set_nonblocking(true).unwrap();
            let port = listener.local_addr().unwrap().port();
            let captured = Arc::new(Mutex::new(Vec::new()));
            let captured_thread = captured.clone();
            thread::spawn(move || {
                let mut responses = VecDeque::from(responses);
                let deadline = Instant::now() + Duration::from_secs(20);
                while let Some(response) = responses.pop_front() {
                    loop {
                        match listener.accept() {
                            Ok((mut stream, _)) => {
                                stream.set_nonblocking(false).unwrap();
                                let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
                                let _ = stream.set_write_timeout(Some(Duration::from_secs(5)));
                                let request = read_request(&mut stream);
                                captured_thread.lock().unwrap().push(request);
                                let _ = stream.write_all(&response);
                                let _ = stream.flush();
                                break;
                            }
                            Err(err) if err.kind() == io::ErrorKind::WouldBlock => {
                                if Instant::now() >= deadline {
                                    return;
                                }
                                thread::sleep(Duration::from_millis(5));
                            }
                            Err(_) => return,
                        }
                    }
                }
            });
            Self { base_url: format!("http://127.0.0.1:{port}"), captured }
        }

        fn requests(&self) -> Vec<CapturedRequest> {
            self.captured.lock().unwrap().clone()
        }
    }

    fn read_request(stream: &mut TcpStream) -> CapturedRequest {
        let mut buf = Vec::new();
        let mut chunk = [0u8; 8192];
        let header_end = loop {
            let read = stream.read(&mut chunk).expect("read request headers");
            assert!(
                read > 0,
                "connection closed before headers: {:?}",
                String::from_utf8_lossy(&buf)
            );
            buf.extend_from_slice(&chunk[..read]);
            if let Some(pos) = buf.windows(4).position(|window| window == b"\r\n\r\n") {
                break pos + 4;
            }
        };
        let header_text = String::from_utf8_lossy(&buf[..header_end - 4]).into_owned();
        let mut lines = header_text.split("\r\n");
        let request_line = lines.next().unwrap_or_default();
        let mut parts = request_line.split_whitespace();
        let method = parts.next().unwrap_or_default().to_string();
        let target = parts.next().unwrap_or_default().to_string();
        let mut headers = Vec::new();
        let mut content_length = 0usize;
        for line in lines {
            if let Some((name, value)) = line.split_once(':') {
                let name = name.trim().to_string();
                let value = value.trim().to_string();
                if name.eq_ignore_ascii_case("content-length") {
                    content_length = value.parse().unwrap_or(0);
                }
                headers.push((name, value));
            }
        }
        let mut body = buf[header_end..].to_vec();
        while body.len() < content_length {
            let read = stream.read(&mut chunk).expect("read request body");
            if read == 0 {
                break;
            }
            body.extend_from_slice(&chunk[..read]);
        }
        body.truncate(content_length);
        CapturedRequest { method, target, headers, body }
    }

    fn json_response(status: u16, body: &str) -> Vec<u8> {
        let reason = match status {
            200 => "OK",
            401 => "Unauthorized",
            404 => "Not Found",
            _ => "Error",
        };
        let mut bytes = format!(
            "HTTP/1.1 {status} {reason}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            body.len()
        )
        .into_bytes();
        bytes.extend_from_slice(body.as_bytes());
        bytes
    }

    fn binary_response(status: u16, content_type: &str, body: &[u8]) -> Vec<u8> {
        let mut bytes = format!(
            "HTTP/1.1 {status} OK\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            body.len()
        )
        .into_bytes();
        bytes.extend_from_slice(body);
        bytes
    }

    fn config_for(base_url: &str) -> KaraokeServerConfig {
        KaraokeServerConfig {
            server_url: base_url.to_string(),
            api_token: "secret".to_string(),
            ..Default::default()
        }
    }

    fn temp_dir(label: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "lx_karaoke_server_{label}_{}_{}",
            std::process::id(),
            NEXT_ID.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn check_health_parses_fields_and_sends_bearer_headers() {
        let fixture = Fixture::start(vec![json_response(
            200,
            &json!({
                "ok": true,
                "version": "0.1.0",
                "model": "uvr_mdx_inst",
                "cache_used_bytes": 1234,
                "max_cache_bytes": 5_000_000,
                "record_count": 7,
                "cpu_count": 8,
                "load_1m": 0.4
            })
            .to_string(),
        )]);
        let config = config_for(&format!("{}/", fixture.base_url));
        let health = KaraokeServerClient::check_health(&config).unwrap();
        assert!(health.ok);
        assert_eq!(health.version, "0.1.0");
        assert_eq!(health.model, "uvr_mdx_inst");
        assert_eq!(health.cache_used_bytes, 1234);
        assert_eq!(health.max_cache_bytes, 5_000_000);
        assert_eq!(health.record_count, 7);

        let requests = fixture.requests();
        assert_eq!(requests.len(), 1);
        assert_eq!(requests[0].method, "GET");
        assert_eq!(requests[0].target, "/api/v1/health");
        assert_eq!(requests[0].header("authorization"), Some("Bearer secret"));
        assert_eq!(requests[0].header("accept"), Some("application/json"));
    }

    #[test]
    fn check_stem_handles_ready_fields_and_404_not_ready() {
        let fixture = Fixture::start(vec![
            json_response(
                200,
                &json!({
                    "ready": true,
                    "urls": { "vocals": "/api/v1/stems/song_268/vocals.m4a" },
                    "stem_key": "song_268",
                    "assets": ["accompaniment.m4a", "vocals.m4a", "pitch.json"],
                    "model": "uvr_mdx_inst",
                    "size_bytes": 4096,
                    "updated_at": 123456
                })
                .to_string(),
            ),
            json_response(200, r#"{"ready":false}"#),
            json_response(404, r#"{"detail":"stem asset not found"}"#),
        ]);
        let config = config_for(&fixture.base_url);

        let ready = KaraokeServerClient::check_stem(&config, "song_268").unwrap();
        assert!(ready.ready);
        assert_eq!(ready.stem_key, "song_268");
        assert_eq!(ready.assets, vec!["accompaniment.m4a", "vocals.m4a", "pitch.json"]);
        assert_eq!(ready.model, "uvr_mdx_inst");
        assert_eq!(ready.size_bytes, 4096);
        assert_eq!(ready.updated_at, 123456);

        let missing = KaraokeServerClient::check_stem(&config, "song_269").unwrap();
        assert!(!missing.ready);
        assert!(missing.assets.is_empty());

        let not_found = KaraokeServerClient::check_stem(&config, "song_404").unwrap();
        assert!(!not_found.ready);
        assert_eq!(not_found.stem_key, "song_404");

        let requests = fixture.requests();
        assert_eq!(requests.len(), 3);
        for (request, expected_key) in requests.iter().zip(["song_268", "song_269", "song_404"]) {
            assert_eq!(request.method, "POST");
            assert_eq!(request.target, "/api/v1/stems/check");
            let payload: Value = serde_json::from_slice(&request.body).unwrap();
            assert_eq!(payload["stem_key"], expected_key);
        }
    }

    #[test]
    fn prepare_stem_uploads_multipart_with_optional_force_and_poll_job_parses_status() {
        let fixture = Fixture::start(vec![
            json_response(
                200,
                r#"{"job_id":"job-1","status":"queued","progress":0,"error":null,"stem_key":"song_268"}"#,
            ),
            json_response(
                200,
                r#"{"job_id":"job-2","status":"queued","progress":0,"error":null,"stem_key":"song_268"}"#,
            ),
            json_response(
                200,
                r#"{"job_id":"job-2","status":"processing","progress":42,"error":null,"stem_key":"song_268"}"#,
            ),
            json_response(
                200,
                r#"{"job_id":"job-2","status":"failed","progress":100,"error":"CUDA out of memory","stem_key":"song_268"}"#,
            ),
        ]);
        let config = config_for(&fixture.base_url);
        let dir = temp_dir("prepare");
        let audio = dir.join("tone.wav");
        fs::write(&audio, b"RIFFfake-audio-bytes").unwrap();

        let queued = KaraokeServerClient::prepare_stem(&config, "song_268", "songKey", 268, &audio, false)
            .unwrap();
        assert_eq!(queued.job_id, "job-1");
        assert_eq!(queued.status, "queued");
        assert_eq!(queued.progress, 0.0);
        assert_eq!(queued.error, None);
        assert_eq!(queued.stem_key, "song_268");

        let forced = KaraokeServerClient::prepare_stem(&config, "song_268", "songKey", 268, &audio, true)
            .unwrap();
        assert_eq!(forced.job_id, "job-2");

        let processing = KaraokeServerClient::poll_job(&config, "job-2").unwrap();
        assert_eq!(processing.status, "processing");
        assert_eq!(processing.progress, 42.0);
        assert_eq!(processing.error, None);

        let failed = KaraokeServerClient::poll_job(&config, "job-2").unwrap();
        assert_eq!(failed.status, "failed");
        assert_eq!(failed.error.as_deref(), Some("CUDA out of memory"));

        let requests = fixture.requests();
        assert_eq!(requests.len(), 4);
        assert_eq!(requests[0].method, "POST");
        assert_eq!(requests[0].target, "/api/v1/stems/prepare");
        let content_type = requests[0].header("content-type").unwrap_or_default();
        assert!(content_type.starts_with("multipart/form-data; boundary="), "ct={content_type}");
        let plain_body = requests[0].body_text();
        for expected in [
            "name=\"stem_key\"",
            "song_268",
            "name=\"song_key\"",
            "songKey",
            "name=\"duration_sec\"",
            "268",
            "filename=\"tone.wav\"",
            "RIFFfake-audio-bytes",
        ] {
            assert!(plain_body.contains(expected), "missing {expected} in {plain_body}");
        }
        assert!(!plain_body.contains("name=\"force\""), "force=false should omit field");

        let forced_body = requests[1].body_text();
        assert!(forced_body.contains("name=\"force\""));
        assert!(forced_body.contains("\r\n\r\ntrue"), "force value should be true: {forced_body}");

        assert_eq!(requests[2].method, "GET");
        assert_eq!(requests[2].target, "/api/v1/stems/jobs/job-2");
        assert_eq!(requests[3].target, "/api/v1/stems/jobs/job-2");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn download_asset_writes_via_part_file_and_rejects_invalid_names() {
        let asset_bytes = b"\x00\x01asset-payload".to_vec();
        let fixture = Fixture::start(vec![
            binary_response(200, "application/json", &asset_bytes),
            json_response(404, r#"{"detail":"stem asset not found"}"#),
        ]);
        let config = config_for(&fixture.base_url);
        let dir = temp_dir("download");
        let dest = dir.join("nested").join("pitch.json");

        KaraokeServerClient::download_asset(&config, "stem_1", "pitch.json", &dest).unwrap();
        assert_eq!(fs::read(&dest).unwrap(), asset_bytes);
        assert!(!dest.with_file_name("pitch.json.part").exists());

        let missing_dest = dir.join("vocals.m4a");
        let error =
            KaraokeServerClient::download_asset(&config, "stem_1", "vocals.m4a", &missing_dest)
                .unwrap_err();
        let message = format!("{error:#}");
        assert!(message.contains("HTTP 404"), "message={message}");
        assert!(!missing_dest.exists());
        assert!(!missing_dest.with_file_name("vocals.m4a.part").exists());

        for invalid in ["", "  ", "a/b", "a\\b", "..", "."] {
            let error = KaraokeServerClient::download_asset(
                &config,
                "stem_1",
                invalid,
                &dir.join("bad.bin"),
            )
            .unwrap_err();
            assert!(format!("{error:#}").contains("非法资源名"), "invalid={invalid}");
        }

        let requests = fixture.requests();
        assert_eq!(requests.len(), 2, "invalid asset names must not hit the network");
        assert_eq!(requests[0].method, "GET");
        assert_eq!(requests[0].target, "/api/v1/stems/stem_1/pitch.json");
        assert_eq!(requests[0].header("authorization"), Some("Bearer secret"));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn upload_stems_encodes_wav_streams_staging_and_commits() {
        let fixture = Fixture::start(vec![
            json_response(200, r#"{"ok":true}"#),
            json_response(200, r#"{"ok":true}"#),
            json_response(200, r#"{"ok":true}"#),
            json_response(200, r#"{"ready":true,"stem_key":"stem_1","urls":{}}"#),
        ]);
        let config = config_for(&fixture.base_url);
        let dir = temp_dir("upload");

        let mut acc_bytes = Vec::new();
        for sample in [0.5f32, -0.75, 0.0, 1.0] {
            acc_bytes.extend_from_slice(&sample.to_le_bytes());
        }
        let mut voc_bytes = Vec::new();
        for sample in [-1.0f32, 0.25, 0.5, 0.5] {
            voc_bytes.extend_from_slice(&sample.to_le_bytes());
        }
        let acc_pcm = dir.join("acc.pcm");
        let voc_pcm = dir.join("voc.pcm");
        crate::core::karaoke_models::retry_sharing(|| fs::write(&acc_pcm, &acc_bytes)).unwrap();
        crate::core::karaoke_models::retry_sharing(|| fs::write(&voc_pcm, &voc_bytes)).unwrap();
        let pitch_json = dir.join("pitch.json");
        let pitch_text = r#"{"version":4,"sample_rate":44100,"hop_ms":20,"bars":[]}"#;
        fs::write(&pitch_json, pitch_text).unwrap();

        let mut progress: Vec<(f32, String)> = Vec::new();
        KaraokeServerClient::upload_stems_to_server(
            &config,
            "stem_1",
            "songKey",
            180,
            &acc_pcm,
            &voc_pcm,
            &pitch_json,
            "pc_model_tag",
            |fraction, message| progress.push((fraction, message.to_string())),
        )
        .unwrap();

        assert_eq!(progress.last().unwrap().0, 1.0);
        assert_eq!(progress.last().unwrap().1, "云端缓存就绪");
        for pair in progress.windows(2) {
            assert!(pair[1].0 >= pair[0].0, "progress must not go backwards: {progress:?}");
        }
        let messages: Vec<&str> = progress.iter().map(|(_, message)| message.as_str()).collect();
        for expected in ["编码伴奏轨…", "编码人声轨…", "上传伴奏轨…", "上传人声轨…", "上传音高轨…", "云端缓存转码发布中…"] {
            assert!(messages.contains(&expected), "missing progress message {expected}: {messages:?}");
        }

        let requests = fixture.requests();
        assert_eq!(requests.len(), 4);
        assert_eq!(requests[0].method, "PUT");
        assert_eq!(requests[0].target, "/api/v1/stems/staging/stem_1/accompaniment");
        let acc_wav = &requests[0].body;
        assert_eq!(&acc_wav[0..4], b"RIFF");
        assert_eq!(&acc_wav[8..12], b"WAVE");
        assert_eq!(u16::from_le_bytes([acc_wav[22], acc_wav[23]]), 2);
        assert_eq!(u32::from_le_bytes(acc_wav[24..28].try_into().unwrap()), 44_100);
        assert_eq!(u16::from_le_bytes([acc_wav[34], acc_wav[35]]), 16);
        assert_eq!(u32::from_le_bytes(acc_wav[40..44].try_into().unwrap()), 8);
        assert_eq!(acc_wav.len(), 44 + 8);
        let acc_samples: Vec<i16> = acc_wav[44..]
            .chunks_exact(2)
            .map(|chunk| i16::from_le_bytes([chunk[0], chunk[1]]))
            .collect();
        assert_eq!(acc_samples, vec![16384, -24575, 0, 32767]);

        assert_eq!(requests[1].method, "PUT");
        assert_eq!(requests[1].target, "/api/v1/stems/staging/stem_1/vocals");
        let voc_wav = &requests[1].body;
        assert_eq!(&voc_wav[0..4], b"RIFF");
        assert_eq!(voc_wav.len(), 44 + 8);
        let voc_samples: Vec<i16> = voc_wav[44..]
            .chunks_exact(2)
            .map(|chunk| i16::from_le_bytes([chunk[0], chunk[1]]))
            .collect();
        assert_eq!(voc_samples, vec![-32767, 8192, 16384, 16384]);

        assert_eq!(requests[2].method, "PUT");
        assert_eq!(requests[2].target, "/api/v1/stems/staging/stem_1/pitch");
        assert_eq!(requests[2].header("content-type"), Some("application/json"));
        assert_eq!(requests[2].body, pitch_text.as_bytes());

        assert_eq!(requests[3].method, "POST");
        assert_eq!(requests[3].target, "/api/v1/stems/staging/stem_1/commit");
        let commit: Value = serde_json::from_slice(&requests[3].body).unwrap();
        assert_eq!(commit["song_key"], "songKey");
        assert_eq!(commit["duration_sec"], 180);
        assert_eq!(commit["model"], "pc_model_tag");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn pull_playlist_accepts_raw_array_and_object_wrappers() {
        let item = |song: &str| {
            json!({
                "song_key": song,
                "stem_key": format!("{song}_268"),
                "title": "晴天",
                "artist": "周杰伦",
                "duration_ms": 268000,
                "deleted": false,
                "stem_ready": true
            })
        };
        let fixture = Fixture::start(vec![
            json_response(200, &format!("[{}]", item("songA"))),
            json_response(200, &json!({ "items": [item("songB"), item("songC")], "server_time": 1 }).to_string()),
            json_response(200, &json!({ "playlist": [item("songD")] }).to_string()),
            json_response(200, &json!({ "songs": [item("songE")] }).to_string()),
            json_response(200, r#"{"ok":true}"#),
            json_response(200, r#"{"ok":true,"song_key":"songA"}"#),
        ]);
        let config = config_for(&fixture.base_url);

        let raw = KaraokeServerClient::pull_playlist(&config, 0).unwrap();
        assert_eq!(raw.len(), 1);
        assert_eq!(raw[0].song_key, "songA");
        assert_eq!(raw[0].stem_key, "songA_268");
        assert!(raw[0].stem_ready);

        let items = KaraokeServerClient::pull_playlist(&config, 100).unwrap();
        assert_eq!(items.iter().map(|i| i.song_key.as_str()).collect::<Vec<_>>(), vec!["songB", "songC"]);

        let playlist = KaraokeServerClient::pull_playlist(&config, 200).unwrap();
        assert_eq!(playlist[0].song_key, "songD");

        let songs = KaraokeServerClient::pull_playlist(&config, 300).unwrap();
        assert_eq!(songs[0].song_key, "songE");

        let new_item = KaraokePlaylistItem {
            song_key: "songP".into(),
            stem_key: "songP_268".into(),
            title: "七里香".into(),
            artist: "周杰伦".into(),
            duration_ms: 299_000,
            ..Default::default()
        };
        KaraokeServerClient::push_playlist_item(&config, &new_item).unwrap();
        KaraokeServerClient::delete_playlist_item(&config, "songA").unwrap();

        let requests = fixture.requests();
        assert_eq!(requests.len(), 6);
        assert_eq!(requests[0].target, "/api/v1/playlist?since=0");
        assert_eq!(requests[1].target, "/api/v1/playlist?since=100");
        assert_eq!(requests[2].target, "/api/v1/playlist?since=200");
        assert_eq!(requests[3].target, "/api/v1/playlist?since=300");
        assert_eq!(requests[4].method, "POST");
        assert_eq!(requests[4].target, "/api/v1/playlist");
        let pushed: Value = serde_json::from_slice(&requests[4].body).unwrap();
        assert_eq!(pushed["song_key"], "songP");
        assert_eq!(pushed["title"], "七里香");
        assert_eq!(requests[5].method, "DELETE");
        assert_eq!(requests[5].target, "/api/v1/playlist/songA");
    }

    #[test]
    fn records_and_latency_profiles_push_pull_delete() {
        let record = KaraokeRecord {
            record_id: "rec-1".into(),
            song_key: "songA".into(),
            title: "晴天".into(),
            artist: "周杰伦".into(),
            album: "叶惠美".into(),
            total_score: 95.0,
            pitch_score: 96.0,
            rhythm_score: 93.0,
            grade: "SSS".into(),
            duration_ms: 268_000,
            device_name: "PC".into(),
            device_os: "windows".into(),
            sung_at: 1000,
            updated_at: 1000,
            deleted: false,
            local_audio_path: None,
        };
        let stored = KaraokeRecord { updated_at: 1234, ..record.clone() };
        let profile = LatencyProfile {
            profile_key: "windows-usb".into(),
            device_os: "windows".into(),
            device_name: "USB 声卡".into(),
            transport: "usb".into(),
            latency_ms: 42,
            calibrated_by: "user".into(),
            updated_at: 5,
        };
        let fixture = Fixture::start(vec![
            json_response(200, &json!({ "ok": true, "applied": true, "record": stored }).to_string()),
            json_response(200, &json!({ "server_time": 9999, "records": [record] }).to_string()),
            json_response(200, r#"{"ok":true,"record":null}"#),
            json_response(200, &json!({ "profiles": [profile] }).to_string()),
            json_response(200, &json!({ "ok": true, "profile": profile }).to_string()),
            json_response(200, r#"{"ok":true,"applied":true,"record":null}"#),
        ]);
        let config = config_for(&fixture.base_url);

        let pushed = KaraokeServerClient::push_record(&config, &record).unwrap();
        assert_eq!(pushed.updated_at, 1234);
        assert_eq!(pushed.record_id, "rec-1");

        let pulled = KaraokeServerClient::pull_records(&config, 500).unwrap();
        assert_eq!(pulled.len(), 1);
        assert_eq!(pulled[0].record_id, "rec-1");
        assert_eq!(pulled[0].total_score, 95.0);

        KaraokeServerClient::delete_record(&config, "rec-1").unwrap();

        let profiles = KaraokeServerClient::pull_latency_profiles(&config).unwrap();
        assert_eq!(profiles.len(), 1);
        assert_eq!(profiles[0].profile_key, "windows-usb");
        assert_eq!(profiles[0].latency_ms, 42);

        KaraokeServerClient::push_latency_profile(&config, &profile).unwrap();

        let missing = KaraokeServerClient::push_record(&config, &record).unwrap_err();
        assert!(format!("{missing:#}").contains("未返回成绩记录"));

        let requests = fixture.requests();
        assert_eq!(requests.len(), 6);
        assert_eq!(requests[0].method, "POST");
        assert_eq!(requests[0].target, "/api/v1/records");
        let posted: Value = serde_json::from_slice(&requests[0].body).unwrap();
        assert_eq!(posted["record_id"], "rec-1");
        assert_eq!(posted["title"], "晴天");
        assert_eq!(requests[1].method, "GET");
        assert_eq!(requests[1].target, "/api/v1/records?since=500&limit=1000");
        assert_eq!(requests[2].method, "DELETE");
        assert_eq!(requests[2].target, "/api/v1/records/rec-1");
        assert_eq!(requests[3].method, "GET");
        assert_eq!(requests[3].target, "/api/v1/latency-profiles");
        assert_eq!(requests[4].method, "PUT");
        assert_eq!(requests[4].target, "/api/v1/latency-profiles/windows-usb");
        let put_profile: Value = serde_json::from_slice(&requests[4].body).unwrap();
        assert_eq!(put_profile["latency_ms"], 42);
        assert_eq!(put_profile["profile_key"], "windows-usb");
        assert_eq!(requests[4].header("authorization"), Some("Bearer secret"));
    }

    #[test]
    fn http_error_includes_status_and_body_snippet() {
        let fixture = Fixture::start(vec![json_response(
            401,
            r#"{"detail":"Invalid or missing bearer token"}"#,
        )]);
        let config = config_for(&fixture.base_url);
        let error = KaraokeServerClient::check_health(&config).unwrap_err();
        let message = format!("{error:#}");
        assert!(message.contains("HTTP 401"), "message={message}");
        assert!(message.contains("Invalid or missing bearer token"), "message={message}");
    }
}
