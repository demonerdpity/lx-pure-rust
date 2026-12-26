// Custom LX JS source management, health checks, and playable URL resolution.

use anyhow::{Context, Result, anyhow, bail, ensure};
use regex::Regex;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::io::Read;
use std::path::PathBuf;
use std::sync::LazyLock;
use std::time::{SystemTime, UNIX_EPOCH};

use super::models::{AudioQuality, Track};
use super::store::data_root;
use crate::native::sandbox::{SandboxSession, SourceInitInfo, md5_hex, parse_http_url};

const MAX_SCRIPT_BYTES: usize = 4 * 1024 * 1024;
const MAX_STORED_SOURCES: usize = 30;
const DEFAULT_SOURCE_NAME: &str = "自定义音源";

static HEADER_BLOCK_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"/\*[*!]([\s\S]*?)\*/").unwrap());
static TAG_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"@([a-zA-Z_]+)\s+(.+)").unwrap());
static GITHUB_SEGMENT_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^[A-Za-z0-9_.@-]+$").unwrap());

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct StoredSource {
    pub id: String,
    pub name: String,
    pub description: String,
    pub version: String,
    pub author: String,
    pub homepage: String,
    pub script: String,
    pub source_url: Option<String>,
    pub enabled: bool,
    pub added_at_ms: u64,
    pub supported_platforms: HashMap<String, Vec<String>>,
    pub last_status: String,
}

impl StoredSource {
    fn meta(&self) -> [&str; 6] {
        [
            self.id.as_str(),
            self.name.as_str(),
            self.description.as_str(),
            self.version.as_str(),
            self.author.as_str(),
            self.homepage.as_str(),
        ]
    }
}

pub fn parse_script_metadata(raw_script: &str, fallback_name: &str) -> Result<StoredSource> {
    let script = normalize_script(raw_script);
    if script.trim().is_empty() {
        bail!("脚本内容为空");
    }
    if script.contains('\0') {
        bail!("脚本包含非法空字符");
    }
    if script.len() > MAX_SCRIPT_BYTES {
        bail!("脚本体积超过 4 MB 上限");
    }

    let tags = parse_header_tags(&script);
    let has_declared_meta = tags.contains_key("name")
        || tags.contains_key("author")
        || tags.contains_key("homepage");
    let fallback = fallback_name.trim();
    let fallback = if fallback.is_empty() {
        DEFAULT_SOURCE_NAME
    } else {
        fallback
    };
    let name = match tags.get("name") {
        Some(value) => truncate_chars(value, 60),
        None => fallback.to_string(),
    };
    let description = tags
        .get("description")
        .map(|value| truncate_chars(value, 200))
        .unwrap_or_default();
    let version = tags
        .get("version")
        .map(|value| truncate_chars(value, 32))
        .unwrap_or_else(|| "1.0.0".to_string());
    let author = tags
        .get("author")
        .map(|value| truncate_chars(value, 60))
        .unwrap_or_else(|| "未知作者".to_string());
    let homepage = tags
        .get("homepage")
        .map(|value| truncate_chars(value, 200))
        .unwrap_or_default();
    let id_seed = if has_declared_meta {
        format!(
            "{name}_{}_{}",
            tags.get("author").map(String::as_str).unwrap_or(""),
            tags.get("homepage").map(String::as_str).unwrap_or("")
        )
    } else {
        format!("{name}_{}", &md5_hex(script.trim().as_bytes())[..16])
    };
    let id = format!("user_api_{}", &md5_hex(id_seed.as_bytes())[..12]);

    Ok(StoredSource {
        id,
        name,
        description,
        version,
        author,
        homepage,
        script,
        source_url: None,
        enabled: false,
        added_at_ms: now_ms(),
        supported_platforms: HashMap::new(),
        last_status: "未验证".to_string(),
    })
}

fn normalize_script(raw: &str) -> String {
    let without_bom = raw.strip_prefix('\u{FEFF}').unwrap_or(raw);
    if without_bom.contains('\r') {
        without_bom.replace("\r\n", "\n").replace('\r', "\n")
    } else {
        without_bom.to_string()
    }
}

fn parse_header_tags(script: &str) -> HashMap<String, String> {
    let mut tags: HashMap<String, String> = HashMap::new();
    for capture in HEADER_BLOCK_RE.captures_iter(script) {
        let header = &capture[1];
        let mut block_tags: HashMap<String, String> = HashMap::new();
        for raw_line in header.lines() {
            let trimmed = raw_line.trim();
            let line = trimmed.strip_prefix('*').unwrap_or(trimmed).trim();
            if let Some(tag) = TAG_RE.captures(line) {
                let key = tag[1].to_ascii_lowercase();
                let value = tag[2].trim();
                if !value.is_empty() && !block_tags.contains_key(&key) {
                    block_tags.insert(key, value.to_string());
                }
            }
        }
        if block_tags.contains_key("name") {
            tags.extend(block_tags);
            break;
        }
        if tags.is_empty() && !block_tags.is_empty() {
            tags = block_tags;
        }
    }
    tags
}

fn truncate_chars(value: &str, max_chars: usize) -> String {
    value.chars().take(max_chars).collect()
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |duration| duration.as_millis() as u64)
}

pub fn normalize_script_import_url(raw: &str) -> Result<String> {
    let parsed = parse_http_url(raw.trim())
        .ok_or_else(|| anyhow!("请输入有效的 HTTP/HTTPS 脚本链接。"))?;
    let host = parsed.host_str().unwrap_or("").to_ascii_lowercase();
    if host != "github.com" {
        return Ok(parsed.to_string());
    }
    let segments: Vec<&str> = parsed.path().split('/').skip(1).collect();
    if segments.len() < 5 || segments[2] != "blob" {
        return Ok(parsed.to_string());
    }
    let invalid = segments
        .iter()
        .any(|segment| !GITHUB_SEGMENT_RE.is_match(segment) || *segment == "." || *segment == "..");
    if invalid {
        bail!("此 GitHub 路径无法转换，请点击 Raw 后复制完整链接。");
    }
    let mut target_segments = Vec::with_capacity(segments.len() - 1);
    target_segments.extend_from_slice(&segments[..2]);
    target_segments.extend_from_slice(&segments[3..]);
    let rewritten = format!(
        "https://raw.githubusercontent.com/{}",
        target_segments.join("/")
    );
    let normalized = parse_http_url(&rewritten)
        .ok_or_else(|| anyhow!("此 GitHub 路径无法转换，请点击 Raw 后复制完整链接。"))?;
    Ok(normalized.to_string())
}

pub fn fetch_script_from_url(raw_url: &str) -> Result<(String, String)> {
    let normalized_url = normalize_script_import_url(raw_url)?;
    let client = reqwest::blocking::Client::builder()
        .timeout(std::time::Duration::from_secs(25))
        .redirect(reqwest::redirect::Policy::limited(8))
        .build()
        .context("无法初始化网络客户端")?;
    let response = client
        .get(&normalized_url)
        .header(reqwest::header::USER_AGENT, "LXPure/1.1")
        .header(
            reqwest::header::ACCEPT,
            "text/plain, application/javascript, application/json, application/octet-stream;q=0.8",
        )
        .send()
        .map_err(|error| {
            if error.is_timeout() {
                anyhow!("读取音源超时。请检查网络后重试。")
            } else {
                anyhow!("无法连接音源网站。请检查网络后重试。")
            }
        })?;
    let status = response.status();
    if matches!(status.as_u16(), 401 | 403 | 429) {
        bail!(
            "网站拒绝了请求（HTTP {}）。应用不会代登录、绕过限制或自动重试。",
            status.as_u16()
        );
    }
    if !status.is_success() {
        bail!("网站未返回完整脚本（HTTP {}）。", status.as_u16());
    }
    let content_type = response
        .headers()
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .map(str::to_ascii_lowercase)
        .unwrap_or_default();
    if content_type.starts_with("text/html") || content_type.starts_with("application/xhtml") {
        bail!("此地址返回网页，不是脚本。请输入原始脚本链接。");
    }
    let mut reader = response.take((MAX_SCRIPT_BYTES + 1) as u64);
    let mut bytes = Vec::new();
    reader
        .read_to_end(&mut bytes)
        .map_err(|_| anyhow!("读取音源超时。请检查网络后重试。"))?;
    if bytes.is_empty() {
        bail!("链接没有返回内容。");
    }
    if bytes.len() > MAX_SCRIPT_BYTES {
        bail!("音源文件超过 4 MB 上限。");
    }
    let text = String::from_utf8(bytes).map_err(|_| anyhow!("脚本不是有效的 UTF-8 编码。"))?;
    let text = match text.strip_prefix('\u{FEFF}') {
        Some(stripped) => stripped.to_string(),
        None => text,
    };
    if text.contains('\0') || text.trim_start().starts_with('<') {
        bail!("链接返回了网页或其他非脚本文档。请使用 .js 原始链接。");
    }
    Ok((normalized_url, text))
}

pub struct SourceStore {
    root_dir: PathBuf,
}

impl SourceStore {
    pub fn new(root_dir: PathBuf) -> Self {
        Self { root_dir }
    }

    #[allow(dead_code)]
    pub fn default_store() -> Self {
        Self::new(data_root())
    }

    pub fn load(&self) -> Vec<StoredSource> {
        let path = self.root_dir.join("sources.json");
        let mut sources: Vec<StoredSource> = std::fs::read(&path)
            .ok()
            .and_then(|bytes| serde_json::from_slice(&bytes).ok())
            .unwrap_or_default();
        sources.truncate(MAX_STORED_SOURCES);
        sources
    }

    /// Atomically writes `sources.json` via a temp file + rename.
    pub fn save(&self, sources: &[StoredSource]) -> Result<()> {
        ensure!(
            sources.len() <= MAX_STORED_SOURCES,
            "最多保存 {MAX_STORED_SOURCES} 个音源。"
        );
        std::fs::create_dir_all(&self.root_dir)
            .with_context(|| format!("create data dir {}", self.root_dir.display()))?;
        let path = self.root_dir.join("sources.json");
        let tmp_path = self.root_dir.join("sources.json.tmp");
        let json = serde_json::to_vec_pretty(sources).context("serialize sources")?;
        std::fs::write(&tmp_path, json)
            .with_context(|| format!("write {}", tmp_path.display()))?;
        std::fs::rename(&tmp_path, &path)
            .with_context(|| format!("replace {}", path.display()))?;
        Ok(())
    }
}

pub fn check_source_health(source: &StoredSource) -> Result<SourceInitInfo> {
    let (_session, info) = SandboxSession::open(source.meta(), &source.script)?;
    if info.sources.is_empty() {
        bail!("音源未声明可用音乐平台。");
    }
    Ok(info)
}

#[derive(Debug, Clone)]
pub struct ResolvedAudioUrl {
    pub url: String,
    pub quality: AudioQuality,
    pub source_name: String,
    pub resolved_track: Track,
}

pub fn resolve_playable_url(
    sources: &[StoredSource],
    track: &Track,
    preferred: AudioQuality,
    auto_fallback: bool,
) -> Result<ResolvedAudioUrl> {
    let enabled: Vec<&StoredSource> = sources.iter().filter(|source| source.enabled).collect();
    if enabled.is_empty() {
        bail!("未启用可用音源");
    }

    let mut candidates = vec![track.clone()];
    for alternate in track.alternates.iter().filter(|_| auto_fallback) {
        if candidates.len() >= 9 {
            break;
        }
        if candidates.iter().any(|existing| existing.id == alternate.id) {
            continue;
        }
        candidates.push(alternate.clone());
    }

    let enabled: Vec<_> = enabled.into_iter().filter(|s| auto_fallback || s.supported_platforms.is_empty()
        || s.supported_platforms.contains_key(track.source.code())).take(if auto_fallback { usize::MAX } else { 1 }).collect();
    let mut opened: Vec<Option<Result<(SandboxSession, SourceInitInfo), String>>> =
        (0..enabled.len()).map(|_| None).collect();
    let mut tried_any = false;
    let mut last_error: Option<String> = None;

    for candidate in &candidates {
        for quality in AudioQuality::fallback_chain(preferred) {
            for (index, &source) in enabled.iter().enumerate() {
                if !source.supported_platforms.is_empty()
                    && !source.supported_platforms.contains_key(candidate.source.code())
                {
                    continue;
                }
                if opened[index].is_none() {
                    opened[index] = Some(
                        SandboxSession::open(source.meta(), &source.script)
                            .map_err(|error| format!("{error:#}")),
                    );
                }
                let (session, info) = match opened[index].as_mut().expect("opened above") {
                    Ok(value) => value,
                    Err(error) => {
                        last_error = Some(format!("{}: {error}", source.name));
                        continue;
                    }
                };
                let Some(qualities) = info.sources.get(candidate.source.code()) else {
                    continue;
                };
                let quality_supported = if qualities.is_empty() {
                    quality == AudioQuality::Q128k
                } else {
                    qualities.iter().any(|item| item == quality.lx_type())
                };
                if !quality_supported {
                    continue;
                }
                tried_any = true;
                match session.resolve_music_url(candidate, quality) {
                    Ok(url) => {
                        return Ok(ResolvedAudioUrl {
                            url,
                            quality,
                            source_name: source.name.clone(),
                            resolved_track: candidate.clone(),
                        });
                    }
                    Err(error) => last_error = Some(format!("{}: {error:#}", source.name)),
                }
            }
        }
    }

    let reason = last_error.unwrap_or_else(|| {
        if tried_any {
            "音源未返回可用的播放地址".to_string()
        } else {
            "已启用的音源不支持该歌曲平台或音质".to_string()
        }
    });
    bail!("无法解析播放地址：{reason}");
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::models::MusicSource;
    use std::io::{BufRead, BufReader, Write};
    use std::net::TcpListener;
    use std::sync::atomic::{AtomicU64, Ordering};

    static NEXT_ID: AtomicU64 = AtomicU64::new(0);

    fn temp_dir(label: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "lx_pure_rust_sources_{label}_{}_{}",
            std::process::id(),
            NEXT_ID.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn kw_track(songmid: &str) -> Track {
        Track {
            id: format!("track:{songmid}"),
            title: "Test Song".to_string(),
            artist: "Artist".to_string(),
            album: "Album".to_string(),
            source: MusicSource::Kw,
            songmid: songmid.to_string(),
            duration_ms: 180_000,
            ..Track::default()
        }
    }

    #[test]
    fn parse_script_metadata_reads_headers_and_normalizes() {
        let raw = "\u{FEFF}/**\r\n * @name 测试音源\r\n * @description 一段描述\r\n * @version 2.1.0\r\n * @author 测试作者\r\n * @homepage https://example.com/src\r\n */\r\nlx.on('request', () => {});\r\n";
        let source = parse_script_metadata(raw, "fallback.js").unwrap();
        assert_eq!(source.name, "测试音源");
        assert_eq!(source.description, "一段描述");
        assert_eq!(source.version, "2.1.0");
        assert_eq!(source.author, "测试作者");
        assert_eq!(source.homepage, "https://example.com/src");
        assert!(!source.script.contains('\r'));
        assert!(!source.script.starts_with('\u{FEFF}'));
        assert_eq!(source.source_url, None);
        assert!(!source.enabled);
        assert_eq!(source.last_status, "未验证");
        assert!(source.id.starts_with("user_api_"));
        assert_eq!(source.id.len(), "user_api_".len() + 12);
        assert!(source.added_at_ms > 0);

        let again = parse_script_metadata(raw, "other-name.js").unwrap();
        assert_eq!(source.id, again.id);
    }

    #[test]
    fn parse_script_metadata_header_selection_and_fallback() {
        let merged = "/**\n * @description Only desc\n * @author First Author\n */\n/**\n * @name Named\n * @version 2.0.0\n */\nbody";
        let source = parse_script_metadata(merged, "fallback").unwrap();
        assert_eq!(source.name, "Named");
        assert_eq!(source.description, "Only desc");
        assert_eq!(source.author, "First Author");
        assert_eq!(source.version, "2.0.0");

        let first_wins = "/**\n * @name First\n */\n/*! second\n * @name Second\n */\nbody";
        assert_eq!(parse_script_metadata(first_wins, "x").unwrap().name, "First");

        let plain = "console.log('lx')";
        let source = parse_script_metadata(plain, " my.js ").unwrap();
        assert_eq!(source.name, "my.js");
        assert_eq!(source.description, "");
        assert_eq!(source.version, "1.0.0");
        assert_eq!(source.author, "未知作者");
        assert_eq!(source.homepage, "");
        assert_eq!(
            source.id,
            parse_script_metadata(plain, "my.js").unwrap().id
        );

        assert!(parse_script_metadata("   ", "x").is_err());
        assert!(parse_script_metadata("", "x").is_err());
        let huge = "a".repeat(MAX_SCRIPT_BYTES + 1);
        assert!(parse_script_metadata(&huge, "x").is_err());
    }

    #[test]
    fn normalize_script_import_url_rewrites_github_blob() {
        assert_eq!(
            normalize_script_import_url(
                " https://github.com/owner/repo/blob/main/src/source.js "
            )
            .unwrap(),
            "https://raw.githubusercontent.com/owner/repo/main/src/source.js"
        );
        assert_eq!(
            normalize_script_import_url("https://github.com/owner/repo/blob/dev/s.js?raw=1")
                .unwrap(),
            "https://raw.githubusercontent.com/owner/repo/dev/s.js"
        );
        assert_eq!(
            normalize_script_import_url("https://github.com/owner/repo/raw/main/source.js")
                .unwrap(),
            "https://github.com/owner/repo/raw/main/source.js"
        );
        assert_eq!(
            normalize_script_import_url("https://example.com/source.js?v=1").unwrap(),
            "https://example.com/source.js?v=1"
        );
        assert!(normalize_script_import_url("ftp://example.com/a.js").is_err());
        assert!(normalize_script_import_url("not a url").is_err());
        assert!(
            normalize_script_import_url("https://github.com/owner/repo/blob/main/bad%20name.js")
                .is_err()
        );
    }

    #[test]
    fn source_store_round_trip_is_atomic_and_capped() {
        let dir = temp_dir("store");
        let root = dir.join("root");
        let store = SourceStore::new(root.clone());
        assert!(store.load().is_empty());

        let mut first = parse_script_metadata("/** @name One */\nbody", "one.js").unwrap();
        first.enabled = true;
        first.last_status = "可用".to_string();
        first
            .supported_platforms
            .insert("kw".to_string(), vec!["128k".to_string()]);
        let second = parse_script_metadata("/** @name Two */\nbody2", "two.js").unwrap();
        store.save(&[first.clone(), second.clone()]).unwrap();

        assert!(root.join("sources.json").is_file());
        assert!(!root.join("sources.json.tmp").exists());
        assert_eq!(store.load(), vec![first, second]);

        std::fs::write(root.join("sources.json"), b"{bad json").unwrap();
        assert!(store.load().is_empty());

        let too_many: Vec<StoredSource> = (0..MAX_STORED_SOURCES + 1)
            .map(|index| {
                let mut source = parse_script_metadata("/** @name Same */\nbody", "x").unwrap();
                source.id = format!("id_{index}");
                source
            })
            .collect();
        assert!(store.save(&too_many).is_err());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn resolve_playable_url_falls_back_quality_and_uses_alternates() {
        let script = r#"
            lx.on('request', ({ source, action, info }) => {
                if (action !== 'musicUrl') throw new Error('unsupported')
                if (info.type !== '128k') throw new Error('quality not supported')
                return 'https://cdn.example.com/' + source + '/' + info.musicInfo.songmid + '/' + info.type + '.mp3'
            })
            lx.send('inited', { sources: { kw: { type: 'music', actions: ['musicUrl'], qualitys: ['128k'] } } })
        "#;
        let mut source = parse_script_metadata(script, "KW 音源").unwrap();
        source.enabled = true;
        let info = check_source_health(&source).unwrap();
        assert_eq!(
            info.sources.get("kw"),
            Some(&vec!["128k".to_string()])
        );
        source.supported_platforms = info.sources;

        let track = kw_track("42");
        let resolved = resolve_playable_url(&[source.clone()], &track, AudioQuality::Q320k, true).unwrap();
        assert_eq!(resolved.quality, AudioQuality::Q128k);
        assert_eq!(resolved.url, "https://cdn.example.com/kw/42/128k.mp3");
        assert_eq!(resolved.source_name, "KW 音源");
        assert_eq!(resolved.resolved_track, track);

        source.enabled = false;
        let error = resolve_playable_url(&[source.clone()], &track, AudioQuality::Q320k, true).unwrap_err();
        assert!(error.to_string().contains("未启用可用音源"));

        let alternate_script = r#"
            lx.on('request', ({ source, info }) => {
                return 'https://cdn.example.com/' + source + '/' + info.musicInfo.songmid + '/' + info.type + '.mp3'
            })
            lx.send('inited', { sources: { wy: { type: 'music', actions: ['musicUrl'], qualitys: ['320k', 'flac'] } } })
        "#;
        let mut wy_source = parse_script_metadata(alternate_script, "WY 音源").unwrap();
        wy_source.enabled = true;
        let mut alternate = kw_track("999");
        alternate.id = "alt:wy:999".to_string();
        alternate.source = MusicSource::Wy;
        let mut primary = kw_track("42");
        primary.alternates = vec![alternate];
        assert!(resolve_playable_url(&[wy_source.clone()], &primary, AudioQuality::Flac, false).is_err());
        let resolved = resolve_playable_url(&[wy_source], &primary, AudioQuality::Flac, true).unwrap();
        assert_eq!(resolved.quality, AudioQuality::Flac);
        assert_eq!(resolved.url, "https://cdn.example.com/wy/999/flac.mp3");
        assert_eq!(resolved.source_name, "WY 音源");
        assert_eq!(resolved.resolved_track.source, MusicSource::Wy);
        assert_eq!(resolved.resolved_track.id, "alt:wy:999");
    }

    fn serve_once(content_type: &str, body: String) -> (String, std::thread::JoinHandle<()>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let content_type = content_type.to_string();
        let handle = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            stream
                .set_read_timeout(Some(std::time::Duration::from_secs(5)))
                .unwrap();
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            let mut line = String::new();
            while reader.read_line(&mut line).unwrap_or(0) > 0 && line != "\r\n" {
                line.clear();
            }
            let response = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            stream.write_all(response.as_bytes()).unwrap();
            stream.flush().unwrap();
        });
        (format!("http://127.0.0.1:{port}/source.js"), handle)
    }

    #[test]
    fn fetch_script_from_url_accepts_script_and_rejects_html() {
        let script = "/**\n * @name Fetched\n */\nlx.on('request', () => {})";
        let (url, server) = serve_once("application/javascript", script.to_string());
        let (normalized, text) = fetch_script_from_url(&url).unwrap();
        assert_eq!(normalized, url);
        assert_eq!(text, script);
        server.join().unwrap();

        let (html_url, server) = serve_once("text/html; charset=utf-8", "<html></html>".to_string());
        let error = fetch_script_from_url(&html_url).unwrap_err();
        assert!(error.to_string().contains("网页"));
        server.join().unwrap();

        let (page_url, server) = serve_once("application/octet-stream", "  <html></html>".to_string());
        assert!(fetch_script_from_url(&page_url).is_err());
        server.join().unwrap();
    }
}
