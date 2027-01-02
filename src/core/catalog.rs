// Public NetEase/QQ/Kuwo/Kugou catalog search, discovery, share import, and online lyrics.
use anyhow::{Context, Result, bail, ensure};
use base64::Engine as _;
use flate2::read::ZlibDecoder;
use image::codecs::jpeg::JpegEncoder;
use image::imageops::FilterType;
use regex::{Captures, Regex};
use serde_json::{Map, Value};
use std::collections::{HashMap, HashSet};
use std::io::Read;
use std::path::Path;
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};
use url::Url;

use super::lyrics::parse_lrc;
use super::models::{
    DiscoveryPlaylist, LeaderboardItem, LyricLine, LyricWord, MusicSource, ParsedLyrics,
    PlaylistDetailResult, QualityInfo, Track,
};

pub(crate) const DESKTOP_BROWSER_UA: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/120.0.0.0 Safari/537.36";

const MAX_RESPONSE_BYTES: usize = 1_500_000;
const MAX_COVER_BYTES: usize = 4 * 1024 * 1024;
const MAX_COVER_DIM: u32 = 384;
const MAX_PLAYLIST_TRACKS: usize = 5_000;
const MAX_KRC_OUTPUT_BYTES: usize = 8 * 1024 * 1024;
const KRC_XOR_KEY: [u8; 16] = [
    64, 71, 97, 119, 94, 50, 116, 71, 81, 54, 49, 45, 206, 210, 110, 105,
];

// ---------------------------------------------------------------------------
// Shared HTTP transport (paced, bounded, desktop UA)
// ---------------------------------------------------------------------------

fn http_client() -> Result<&'static reqwest::blocking::Client> {
    static CLIENT: OnceLock<reqwest::blocking::Client> = OnceLock::new();
    if let Some(client) = CLIENT.get() {
        return Ok(client);
    }
    let built = reqwest::blocking::Client::builder()
        .connect_timeout(Duration::from_secs(8))
        .timeout(Duration::from_secs(15))
        .build()
        .context("build catalog HTTP client")?;
    Ok(CLIENT.get_or_init(|| built))
}

fn share_client() -> Result<&'static reqwest::blocking::Client> {
    static CLIENT: OnceLock<reqwest::blocking::Client> = OnceLock::new();
    if let Some(client) = CLIENT.get() {
        return Ok(client);
    }
    let built = reqwest::blocking::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .connect_timeout(Duration::from_secs(5))
        .timeout(Duration::from_secs(12))
        .build()
        .context("build share HTTP client")?;
    Ok(CLIENT.get_or_init(|| built))
}

fn pace_host_with(host: &str, min_interval: Duration) {
    static HOST_GATES: OnceLock<Mutex<HashMap<String, Instant>>> = OnceLock::new();
    let gates = HOST_GATES.get_or_init(|| Mutex::new(HashMap::new()));
    let now = Instant::now();
    let scheduled = {
        let mut guard = gates.lock().unwrap_or_else(|err| err.into_inner());
        let scheduled = match guard.get(host) {
            Some(last) if now.duration_since(*last) < min_interval => *last + min_interval,
            _ => now,
        };
        guard.insert(host.to_string(), scheduled);
        scheduled
    };
    let wait = scheduled.saturating_duration_since(Instant::now());
    if !wait.is_zero() {
        std::thread::sleep(wait);
    }
}

fn pace_host(host: &str) {
    pace_host_with(host, Duration::from_millis(300));
}

fn pace_media_host(host: &str) {
    pace_host_with(host, Duration::from_millis(45));
}

fn referer_for_host(host: &str) -> Option<&'static str> {
    if host.ends_with("qq.com") || host.ends_with("gtimg.cn") {
        Some("https://y.qq.com/")
    } else if host.ends_with("kuwo.cn") {
        Some("https://www.kuwo.cn/")
    } else if host.ends_with("kugou.com") {
        Some("https://www.kugou.com/")
    } else if host == "music.163.com" || host.ends_with("music.126.net") {
        Some("https://music.163.com/")
    } else {
        None
    }
}

fn url_with_params(base: &str, params: &[(&str, &str)]) -> Result<String> {
    let mut url = Url::parse(base).with_context(|| format!("invalid URL: {base}"))?;
    {
        let mut query = url.query_pairs_mut();
        for (key, value) in params {
            query.append_pair(key, value);
        }
    }
    Ok(url.into())
}

/// GET or POST JSON text with the shared desktop browser transport and a 1.5 MB cap.
fn http_request(url: &str, body: Option<&str>) -> Result<String> {
    let parsed = Url::parse(url).with_context(|| format!("invalid URL: {url}"))?;
    let host = parsed.host_str().context("URL has no host")?.to_string();
    pace_host(&host);

    let client = http_client()?;
    let mut request = client
        .request(
            if body.is_some() {
                reqwest::Method::POST
            } else {
                reqwest::Method::GET
            },
            parsed,
        )
        .header("User-Agent", DESKTOP_BROWSER_UA)
        .header("Accept", "application/json");
    if let Some(referer) = referer_for_host(&host) {
        request = request.header("Referer", referer);
    }
    if let Some(body) = body {
        request = request
            .header("Content-Type", "application/json; charset=utf-8")
            .body(body.to_string());
    }
    let response = request
        .send()
        .with_context(|| format!("request failed: {host}"))?;
    let status = response.status();
    ensure!(
        status.is_success(),
        "request failed (HTTP {})",
        status.as_u16()
    );
    if let Some(content_type) = response
        .headers()
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
    {
        let lowered = content_type.to_ascii_lowercase();
        ensure!(
            !lowered.contains("html"),
            "endpoint returned HTML instead of JSON"
        );
    }
    if let Some(length) = response.content_length() {
        ensure!(length <= MAX_RESPONSE_BYTES as u64, "response too large");
    }
    let mut bytes = Vec::new();
    response
        .take(MAX_RESPONSE_BYTES as u64 + 1)
        .read_to_end(&mut bytes)
        .with_context(|| format!("read response: {host}"))?;
    ensure!(
        !bytes.is_empty() && bytes.len() <= MAX_RESPONSE_BYTES,
        "response empty or too large"
    );
    String::from_utf8(bytes).context("response is not valid UTF-8")
}

fn download_media_bytes(url: &str, max_bytes: usize) -> Result<Vec<u8>> {
    let parsed = Url::parse(url).with_context(|| format!("invalid media URL: {url}"))?;
    ensure!(
        matches!(parsed.scheme(), "http" | "https"),
        "unsupported media URL scheme"
    );
    let host = parsed.host_str().map(str::to_string);
    if let Some(h) = host.as_deref() {
        pace_media_host(h);
    }
    let client = http_client()?;
    let mut req = client
        .get(parsed)
        .header("User-Agent", DESKTOP_BROWSER_UA)
        .header("Accept", "image/*,*/*;q=0.8");
    if let Some(referer) = host.as_deref().and_then(referer_for_host) {
        req = req.header("Referer", referer);
    }
    let response = req.send().context("media request failed")?;
    let status = response.status();
    ensure!(
        status.is_success(),
        "media request failed (HTTP {})",
        status.as_u16()
    );
    if let Some(length) = response.content_length() {
        ensure!(
            length <= max_bytes as u64,
            "media response exceeds size cap"
        );
    }
    let mut bytes = Vec::new();
    response
        .take(max_bytes as u64 + 1)
        .read_to_end(&mut bytes)
        .context("read media response")?;
    ensure!(
        !bytes.is_empty() && bytes.len() <= max_bytes,
        "media response empty or too large"
    );
    Ok(bytes)
}

// ---------------------------------------------------------------------------
// Lenient JSON helpers + HTML entity decoding
// ---------------------------------------------------------------------------

fn json_float_is_int(value: f64) -> bool {
    value.is_finite()
        && value.fract() == 0.0
        && value >= i64::MIN as f64
        && value <= i64::MAX as f64
}

fn json_float_is_uint(value: f64) -> bool {
    value.is_finite() && value.fract() == 0.0 && value >= 0.0 && value <= u64::MAX as f64
}

trait JsonExt {
    fn as_text(&self) -> Option<String>;
    fn as_non_blank_text(&self) -> Option<String>;
    fn as_int(&self) -> Option<i64>;
    fn as_uint(&self) -> Option<u64>;
    fn as_float(&self) -> Option<f64>;
}

impl JsonExt for Option<&Value> {

    fn as_text(&self) -> Option<String> {
        match (*self)? {
            Value::String(text) => Some(text.clone()),
            Value::Number(number) => Some(number.to_string()),
            Value::Bool(flag) => Some(flag.to_string()),
            _ => None,
        }
    }

    fn as_non_blank_text(&self) -> Option<String> {
        self.as_text()
            .map(|text| text.trim().to_string())
            .filter(|text| !text.is_empty())
    }

    fn as_int(&self) -> Option<i64> {
        match (*self)? {
            Value::Number(number) => number.as_i64().or_else(|| {
                let float = number.as_f64()?;
                json_float_is_int(float).then_some(float as i64)
            }),
            Value::String(text) => {
                let trimmed = text.trim();
                trimmed.parse::<i64>().ok().or_else(|| {
                    let float = trimmed.parse::<f64>().ok()?;
                    json_float_is_int(float).then_some(float as i64)
                })
            }
            _ => None,
        }
    }

    fn as_uint(&self) -> Option<u64> {
        match (*self)? {
            Value::Number(number) => number.as_u64().or_else(|| {
                let float = number.as_f64()?;
                json_float_is_uint(float).then_some(float as u64)
            }),
            Value::String(text) => {
                let trimmed = text.trim();
                trimmed.parse::<u64>().ok().or_else(|| {
                    let float = trimmed.parse::<f64>().ok()?;
                    json_float_is_uint(float).then_some(float as u64)
                })
            }
            _ => None,
        }
    }

    fn as_float(&self) -> Option<f64> {
        match (*self)? {
            Value::Number(number) => number.as_f64(),
            Value::String(text) => text.trim().parse::<f64>().ok(),
            _ => None,
        }
    }
}

fn parse_json_object(body: &str) -> Result<Map<String, Value>> {
    match serde_json::from_str::<Value>(body).context("invalid JSON response")? {
        Value::Object(map) => Ok(map),
        _ => bail!("JSON response is not an object"),
    }
}

fn em_tag_regex() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"(?i)</?em>").unwrap())
}

fn br_tag_regex() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"(?i)<br\s*/?>").unwrap())
}

fn numeric_entity_regex() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"&#(?:x([0-9a-fA-F]+)|(\d+));").unwrap())
}

fn decode_html(input: &str) -> String {
    if input.is_empty() {
        return String::new();
    }
    let without_tags = em_tag_regex().replace_all(input, "");
    let with_breaks = br_tag_regex().replace_all(&without_tags, "\n");
    let with_numeric = numeric_entity_regex().replace_all(&with_breaks, |caps: &Captures| {
        let code_point = caps
            .get(1)
            .and_then(|m| u32::from_str_radix(m.as_str(), 16).ok())
            .or_else(|| caps.get(2).and_then(|m| m.as_str().parse::<u32>().ok()));
        code_point
            .filter(|cp| (1..=0x10FFFF).contains(cp) && !(0xD800..=0xDFFF).contains(cp))
            .and_then(char::from_u32)
            .map_or_else(|| caps[0].to_string(), |ch| ch.to_string())
    });
    with_numeric
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&apos;", "'")
        .replace("&nbsp;", " ")
        .replace("&amp;", "&")
        .trim()
        .to_string()
}

fn format_size(bytes: u64) -> String {
    if bytes == 0 {
        return String::new();
    }
    let mb = bytes as f64 / (1024.0 * 1024.0);
    if mb >= 1.0 {
        format!("{mb:.1}MB")
    } else {
        format!("{}KB", (bytes / 1024).max(1))
    }
}

fn format_play_count(count: u64) -> String {
    if count >= 100_000_000 {
        format!("{:.1}亿", count as f64 / 100_000_000.0)
    } else if count >= 10_000 {
        format!("{:.1}万", count as f64 / 10_000.0)
    } else {
        count.to_string()
    }
}

fn take_chars(text: &str, limit: usize) -> String {
    text.chars().take(limit).collect()
}

fn non_empty_opt(value: String) -> Option<String> {
    (!value.trim().is_empty()).then_some(value)
}

fn valid_numeric_id(id: &str) -> bool {
    let bytes = id.as_bytes();
    !bytes.is_empty()
        && bytes.len() <= 19
        && (b'1'..=b'9').contains(&bytes[0])
        && bytes[1..].iter().all(u8::is_ascii_digit)
        && id.parse::<i64>().is_ok()
}

fn valid_search_term(query: &str) -> Option<String> {
    let term = query.trim();
    if term.is_empty() || term.chars().count() > 120 || term.chars().any(char::is_control) {
        return None;
    }
    Some(term.to_string())
}

fn parse_track_list(
    rows: &[Value],
    limit: usize,
    parser: fn(&Map<String, Value>) -> Option<Track>,
) -> Vec<Track> {
    let mut tracks: Vec<Track> = Vec::new();
    for value in rows.iter().take(limit) {
        if let Some(track) = value.as_object().and_then(parser) {
            if !tracks.iter().any(|existing| existing.id == track.id) {
                tracks.push(track);
            }
        }
    }
    tracks
}

// ---------------------------------------------------------------------------
// Track matching + aggregation
// ---------------------------------------------------------------------------

const VARIANT_MARKERS: &[&str] = &[
    "伴奏", "纯音乐", "instrumental", "dj", "remix", "live", "现场", "cover", "翻唱", "ktv",
    "伴唱",
];

fn normalize_text(input: &str) -> String {
    input
        .to_lowercase()
        .chars()
        .filter(|ch| {
            !ch.is_whitespace()
                && !matches!(
                    ch,
                    '\'' | '.' | ',' | '，' | '&' | '"' | '、' | '(' | ')' | '（' | '）' | '`'
                        | '~' | '-' | '<' | '>' | '|' | '/' | '[' | ']' | '!' | '！' | '·'
                )
        })
        .collect()
}

fn artist_tokens(artist: &str) -> Vec<String> {
    let mut tokens: Vec<String> = artist
        .split(['/', '、', ',', '，', '&'])
        .map(normalize_text)
        .filter(|token| !token.is_empty() && token != "未知歌手" && token != "unknown")
        .collect();
    tokens.sort();
    tokens.dedup();
    tokens
}

fn normalize_key(title: &str, artist: &str) -> String {
    format!("{}_{}", normalize_text(title), artist_tokens(artist).join("_"))
}

fn has_variant_mismatch(title_a: &str, title_b: &str) -> bool {
    let a = title_a.to_lowercase();
    let b = title_b.to_lowercase();
    VARIANT_MARKERS
        .iter()
        .any(|marker| a.contains(marker) != b.contains(marker))
}

fn is_track_match(
    source: &Track,
    candidate: &Track,
    max_duration_diff_ms: u64,
) -> bool {
    let f_title = normalize_text(&source.title);
    let c_title = normalize_text(&candidate.title);
    if f_title.is_empty() || c_title.is_empty() {
        return false;
    }
    if has_variant_mismatch(&source.title, &candidate.title) {
        return false;
    }
    let title_match = if f_title.chars().count() <= 1 || c_title.chars().count() <= 1 {
        f_title == c_title
    } else {
        c_title == f_title || c_title.contains(&f_title) || f_title.contains(&c_title)
    };
    if !title_match {
        return false;
    }
    let f_tokens = artist_tokens(&source.artist);
    let c_tokens = artist_tokens(&candidate.artist);
    let artist_match = if f_tokens.is_empty() || c_tokens.is_empty() {
        true
    } else {
        f_tokens.iter().any(|ft| {
            c_tokens
                .iter()
                .any(|ct| ct == ft || ct.contains(ft.as_str()) || ft.contains(ct.as_str()))
        })
    };
    if !artist_match {
        return false;
    }
    source.duration_ms == 0
        || candidate.duration_ms == 0
        || source.duration_ms.abs_diff(candidate.duration_ms) <= max_duration_diff_ms
}

fn track_has_cover(track: &Track) -> bool {
    track
        .cover_url
        .as_deref()
        .is_some_and(|url| !url.trim().is_empty())
}

fn select_primary_and_alternates(group: Vec<Track>) -> Track {
    // Keep the best-ranked result per platform (first occurrence preserves search rank).
    let mut best_per_platform: Vec<Track> = Vec::new();
    for track in group {
        if !best_per_platform
            .iter()
            .any(|existing| existing.source == track.source)
        {
            best_per_platform.push(track);
        }
    }
    best_per_platform.sort_by(|a, b| {
        b.source
            .platform_priority()
            .cmp(&a.source.platform_priority())
            .then_with(|| track_has_cover(b).cmp(&track_has_cover(a)))
            .then_with(|| b.qualities.len().cmp(&a.qualities.len()))
    });
    let mut iter = best_per_platform.into_iter();
    let mut primary = iter.next().expect("track group is never empty");
    let alternates: Vec<Track> = iter.collect();
    if !track_has_cover(&primary) {
        if let Some(cover) = alternates.iter().find_map(|track| {
            track
                .cover_url
                .clone()
                .filter(|url| !url.trim().is_empty())
        }) {
            primary.cover_url = Some(cover);
        }
    }
    primary.alternates = alternates;
    primary
}

fn aggregate_search_batches(batches: Vec<Vec<Track>>) -> Vec<Track> {
    // Interleave by rank so top matches from all platforms surface fairly.
    let max_len = batches.iter().map(Vec::len).max().unwrap_or(0);
    let mut interleaved: Vec<Track> = Vec::new();
    for index in 0..max_len {
        for batch in &batches {
            if let Some(track) = batch.get(index) {
                interleaved.push(track.clone());
            }
        }
    }

    // Group only truly equivalent cross-platform tracks.
    let mut groups: Vec<Vec<Track>> = Vec::new();
    let mut buckets: HashMap<String, Vec<usize>> = HashMap::new();
    for track in interleaved {
        let key = normalize_key(&track.title, &track.artist);
        let bucket = buckets.entry(key).or_default();
        let matched_group = bucket.iter().copied().find(|&group_index| {
            let group = &groups[group_index];
            let head = &group[0];
            group.iter().all(|member| member.source != track.source)
                && !has_variant_mismatch(&head.title, &track.title)
                && (head.duration_ms == 0
                    || track.duration_ms == 0
                    || head.duration_ms.abs_diff(track.duration_ms) <= 12_000)
        });
        match matched_group {
            Some(group_index) => groups[group_index].push(track),
            None => {
                let group_index = groups.len();
                groups.push(vec![track]);
                bucket.push(group_index);
            }
        }
    }
    groups.into_iter().map(select_primary_and_alternates).collect()
}

pub fn search_aggregated(query: &str, limit_per_platform: u32) -> Vec<Track> {
    let platforms = [
        MusicSource::Wy,
        MusicSource::Tx,
        MusicSource::Kw,
        MusicSource::Kg,
    ];
    let batches: Vec<Vec<Track>> = std::thread::scope(|scope| {
        let handles: Vec<_> = platforms
            .iter()
            .map(|&source| {
                scope.spawn(move || {
                    search_platform(source, query, 1, limit_per_platform).unwrap_or_default()
                })
            })
            .collect();
        handles
            .into_iter()
            .map(|handle| handle.join().unwrap_or_default())
            .collect()
    });
    aggregate_search_batches(batches)
}

// ---------------------------------------------------------------------------
// NetEase (Wy)
// ---------------------------------------------------------------------------

fn parse_netease_response(body: &str) -> Result<Map<String, Value>> {
    let root = parse_json_object(body).context("网易云未返回可读取的数据。")?;
    ensure!(
        root.get("code").as_int() == Some(200),
        "网易云没有开放这项内容。"
    );
    Ok(root)
}

fn netease_read(path: &str, params: &[(&str, &str)]) -> Result<Map<String, Value>> {
    let url = url_with_params(&format!("https://music.163.com{path}"), params)?;
    let body = http_request(&url, None).context("网易云未返回公开音乐数据。")?;
    parse_netease_response(&body)
}

fn song_field<'a>(
    item: &'a Map<String, Value>,
    primary: &str,
    fallback: &str,
) -> Option<&'a Value> {
    item.get(primary).or_else(|| item.get(fallback))
}

fn nested_size(item: &Map<String, Value>, primary: &str, fallback: &str) -> u64 {
    song_field(item, primary, fallback)
        .and_then(|value| value.get("size"))
        .as_uint()
        .unwrap_or(0)
}

fn parse_netease_song(item: &Map<String, Value>) -> Option<Track> {
    let id = item.get("id").as_text()?;
    if !valid_numeric_id(&id) {
        return None;
    }
    let name = item
        .get("name")
        .as_text()
        .filter(|value| !value.trim().is_empty())?;
    let artists: Vec<String> = song_field(item, "ar", "artists")
        .and_then(|value| value.as_array())
        .map(|rows| {
            rows.iter()
                .filter_map(|artist| artist.get("name").as_non_blank_text())
                .collect()
        })
        .unwrap_or_default();
    let artist = if artists.is_empty() {
        "未知歌手".to_string()
    } else {
        artists.join(" / ")
    };
    let album_obj = song_field(item, "al", "album").and_then(|value| value.as_object());
    let album_name = album_obj
        .and_then(|album| album.get("name"))
        .as_text()
        .unwrap_or_default();
    let album_id = album_obj.and_then(|album| album.get("id")).as_text();
    let cover_url = album_obj
        .and_then(|album| album.get("picUrl"))
        .as_text()
        .filter(|url| !url.trim().is_empty())
        .map(|url| url.replace("http://", "https://"));
    let duration_ms = song_field(item, "dt", "duration").as_uint().unwrap_or(0);

    let privilege = item.get("privilege").and_then(|value| value.as_object());
    let max_br_level = privilege.and_then(|p| p.get("maxBrLevel")).as_text();
    let max_br = privilege
        .and_then(|p| p.get("maxbr"))
        .as_int()
        .unwrap_or(320_000);

    let mut qualities = vec![QualityInfo {
        kind: "128k".to_string(),
        size: format_size(nested_size(item, "l", "lMusic")),
        hash: None,
    }];
    if max_br >= 320_000 {
        qualities.push(QualityInfo {
            kind: "320k".to_string(),
            size: format_size(nested_size(item, "h", "hMusic")),
            hash: None,
        });
    }
    if max_br >= 999_000 {
        qualities.push(QualityInfo {
            kind: "flac".to_string(),
            size: format_size(
                item.get("sq")
                    .and_then(|value| value.get("size"))
                    .as_uint()
                    .unwrap_or(0),
            ),
            hash: None,
        });
    }
    if max_br_level.as_deref() == Some("hires") {
        qualities.push(QualityInfo {
            kind: "flac24bit".to_string(),
            size: format_size(
                item.get("hr")
                    .and_then(|value| value.get("size"))
                    .as_uint()
                    .unwrap_or(0),
            ),
            hash: None,
        });
    }

    Some(Track {
        id: format!("wy_{id}"),
        title: name,
        artist,
        album: album_name,
        source: MusicSource::Wy,
        songmid: id,
        duration_ms,
        cover_url,
        album_id,
        qualities,
        ..Track::default()
    })
}

fn parse_netease_search_root(root: &Map<String, Value>, limit: usize) -> Vec<Track> {
    let rows = root
        .get("result")
        .and_then(|result| result.get("songs"))
        .and_then(|value| value.as_array())
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    parse_track_list(rows, limit, parse_netease_song)
}

fn parse_netease_playlist(item: &Map<String, Value>) -> Option<DiscoveryPlaylist> {
    let id = item.get("id").as_text()?;
    if !valid_numeric_id(&id) {
        return None;
    }
    let cover = item
        .get("coverImgUrl")
        .as_text()
        .unwrap_or_default()
        .replace("http://", "https://");
    let creator = item
        .get("creator")
        .and_then(|value| value.get("nickname"))
        .as_text()
        .unwrap_or_default();
    let track_count = item.get("trackCount").as_int().unwrap_or(0).max(0) as usize;
    Some(DiscoveryPlaylist {
        id,
        source: MusicSource::Wy,
        name: item.get("name").as_text().unwrap_or_default(),
        cover_url: non_empty_opt(cover),
        creator,
        play_count: format_play_count(item.get("playCount").as_uint().unwrap_or(0)),
        description: item.get("description").as_text().unwrap_or_default(),
        track_count,
    })
}

fn parse_netease_playlists_root(root: &Map<String, Value>, limit: usize) -> Vec<DiscoveryPlaylist> {
    let rows = root
        .get("playlists")
        .and_then(|value| value.as_array())
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let mut playlists: Vec<DiscoveryPlaylist> = Vec::new();
    for value in rows.iter().take(limit) {
        if let Some(playlist) = value.as_object().and_then(parse_netease_playlist) {
            if !playlists.iter().any(|existing| existing.id == playlist.id) {
                playlists.push(playlist);
            }
        }
    }
    playlists
}

fn parse_netease_playlist_detail(body: &str) -> Result<PlaylistDetailResult> {
    let root = parse_netease_response(body)?;
    let result = root
        .get("playlist")
        .or_else(|| root.get("result"))
        .and_then(|value| value.as_object())
        .context("网易云没有返回公开歌单。")?;
    let playlist = parse_netease_playlist(result).context("无法读取网易云歌单。")?;
    let raw = result
        .get("tracks")
        .and_then(|value| value.as_array())
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    ensure!(raw.len() <= MAX_PLAYLIST_TRACKS, "歌单曲目超过允许的上限。");
    let tracks = parse_track_list(raw, raw.len(), parse_netease_song);
    ensure!(
        playlist.track_count <= raw.len() && !tracks.is_empty(),
        "网易云没有返回完整曲目，未导入任何内容。"
    );
    Ok(PlaylistDetailResult {
        id: playlist.id,
        source: MusicSource::Wy,
        name: playlist.name,
        cover_url: playlist.cover_url,
        creator: playlist.creator,
        description: playlist.description,
        tracks,
    })
}

fn search_netease(query: &str, page: u32, limit: u32) -> Result<Vec<Track>> {
    let Some(term) = valid_search_term(query) else {
        return Ok(Vec::new());
    };
    ensure!(
        (1..=50).contains(&page) && (1..=35).contains(&limit),
        "invalid NetEase search paging"
    );
    let limit_s = limit.to_string();
    let offset_s = ((page - 1) * limit).to_string();
    let root = netease_read(
        "/api/search/get",
        &[
            ("s", &term),
            ("type", "1"),
            ("limit", &limit_s),
            ("offset", &offset_s),
            ("total", "true"),
        ],
    )?;
    Ok(parse_netease_search_root(&root, limit as usize))
}

fn get_netease_hot_playlists(page: u32, limit: u32) -> Result<Vec<DiscoveryPlaylist>> {
    ensure!(
        (1..=50).contains(&page) && (1..=25).contains(&limit),
        "invalid NetEase playlist paging"
    );
    let limit_s = limit.to_string();
    let offset_s = ((page - 1) * limit).to_string();
    let root = netease_read(
        "/api/playlist/list",
        &[
            ("cat", "全部"),
            ("order", "hot"),
            ("limit", &limit_s),
            ("offset", &offset_s),
            ("total", "true"),
        ],
    )?;
    Ok(parse_netease_playlists_root(&root, limit as usize))
}

fn get_netease_playlist_detail(id: &str) -> Result<PlaylistDetailResult> {
    ensure!(valid_numeric_id(id), "无法识别网易云歌单 ID。");
    let url = url_with_params("https://music.163.com/api/playlist/detail", &[("id", id)])?;
    let body = http_request(&url, None).context("网易云未返回公开音乐数据。")?;
    parse_netease_playlist_detail(&body)
}

fn fetch_netease_lyrics(songmid: &str) -> Option<ParsedLyrics> {
    if !valid_numeric_id(songmid) {
        return None;
    }
    let url = url_with_params(
        "https://music.163.com/api/song/lyric",
        &[
            ("id", songmid),
            ("lv", "-1"),
            ("kv", "-1"),
            ("tv", "-1"),
            ("yv", "1"),
            ("ytv", "1"),
        ],
    )
    .ok()?;
    let body = http_request(&url, None).ok()?;
    parse_netease_lyric_response(&body)
}

fn parse_netease_lyric_response(body: &str) -> Option<ParsedLyrics> {
    let root = parse_json_object(body).ok()?;
    if let Some(code) = root.get("code").as_int() {
        if code != 200 {
            return None;
        }
    }
    let yrc = root.get("yrc").and_then(|value| value.get("lyric")).as_non_blank_text();
    let lrc = root.get("lrc").and_then(|value| value.get("lyric")).as_non_blank_text();
    let ytlrc = root.get("ytlrc").and_then(|value| value.get("lyric")).as_non_blank_text();
    let tlyric = root.get("tlyric").and_then(|value| value.get("lyric")).as_non_blank_text();

    if let Some(yrc_text) = yrc {
        let parsed = parse_lrc(&yrc_text, ytlrc.as_deref().or(tlyric.as_deref()));
        if !parsed.is_empty() {
            return Some(parsed);
        }
    }
    let parsed = parse_lrc(
        lrc.as_deref().unwrap_or(""),
        tlyric.as_deref().or(ytlrc.as_deref()),
    );
    (!parsed.is_empty()).then_some(parsed)
}

// ---------------------------------------------------------------------------
// QQ (Tx)
// ---------------------------------------------------------------------------

fn parse_qq_operation(body: &str, key: &str) -> Result<Map<String, Value>> {
    let root = parse_json_object(body).context("QQ 音乐没有返回可读取的数据。")?;
    let operation = root.get(key).and_then(|value| value.as_object());
    ensure!(
        root.get("code").as_int() == Some(0)
            && operation.and_then(|op| op.get("code")).as_int() == Some(0),
        "QQ 音乐没有返回这项公开内容。"
    );
    operation
        .and_then(|op| op.get("data"))
        .and_then(|value| value.as_object())
        .cloned()
        .context("QQ 音乐没有返回可读取的数据。")
}

fn qq_read(key: &str, module: &str, method: &str, params: Value) -> Result<Map<String, Value>> {
    let mut operation = Map::new();
    operation.insert("module".to_string(), Value::String(module.to_string()));
    operation.insert("method".to_string(), Value::String(method.to_string()));
    operation.insert("param".to_string(), params);
    let mut payload = Map::new();
    payload.insert("comm".to_string(), serde_json::json!({ "format": "json" }));
    payload.insert(key.to_string(), Value::Object(operation));
    let body = http_request(
        "https://u.y.qq.com/cgi-bin/musicu.fcg",
        Some(&Value::Object(payload).to_string()),
    )
    .context("QQ 音乐没有返回这项公开内容。")?;
    parse_qq_operation(&body, key)
}

fn is_qq_songmid(mid: &str) -> bool {
    !mid.is_empty() && mid.len() <= 32 && mid.bytes().all(|byte| byte.is_ascii_alphanumeric())
}

fn parse_qq_song(item: &Map<String, Value>) -> Option<Track> {
    let mid = item.get("mid").as_non_blank_text()?;
    let file = item.get("file").and_then(|value| value.as_object());
    let media_mid = file
        .and_then(|data| data.get("media_mid"))
        .as_non_blank_text()
        .unwrap_or_else(|| mid.clone());
    let title_raw = item
        .get("title")
        .as_non_blank_text()
        .or_else(|| item.get("name").as_non_blank_text());
    let title = decode_html(title_raw.as_deref().unwrap_or(""));
    if title.is_empty() {
        return None;
    }
    let singers = item.get("singer").and_then(|value| value.as_array());
    let artist_list: Vec<String> = singers
        .map(|rows| {
            rows.iter()
                .filter_map(|singer| singer.as_object()?.get("name").as_non_blank_text())
                .map(|name| decode_html(&name).trim().to_string())
                .filter(|name| !name.is_empty())
                .collect()
        })
        .unwrap_or_default();
    let artist = if artist_list.is_empty() {
        "未知歌手".to_string()
    } else {
        artist_list.join(" / ")
    };
    let album_obj = item.get("album").and_then(|value| value.as_object());
    let album_name = decode_html(
        album_obj
            .and_then(|album| album.get("name"))
            .as_text()
            .as_deref()
            .unwrap_or(""),
    );
    let album_mid = album_obj
        .and_then(|album| album.get("mid"))
        .as_text()
        .unwrap_or_default();
    let first_singer_mid = singers
        .and_then(|rows| rows.first())
        .and_then(|value| value.as_object())
        .and_then(|singer| singer.get("mid"))
        .as_text()
        .unwrap_or_default();
    let cover_url = if !album_mid.trim().is_empty() && album_mid != "空" {
        Some(format!(
            "https://y.gtimg.cn/music/photo_new/T002R500x500M000{album_mid}.jpg"
        ))
    } else if !first_singer_mid.trim().is_empty() {
        Some(format!(
            "https://y.gtimg.cn/music/photo_new/T001R500x500M000{first_singer_mid}.jpg"
        ))
    } else {
        None
    };

    let mut qualities: Vec<QualityInfo> = Vec::new();
    let s128 = file
        .and_then(|data| data.get("size_128mp3"))
        .as_uint()
        .unwrap_or(0);
    let s320 = file
        .and_then(|data| data.get("size_320mp3"))
        .as_uint()
        .unwrap_or(0);
    let s_flac = file
        .and_then(|data| data.get("size_flac"))
        .as_uint()
        .unwrap_or(0);
    let s_hires = file
        .and_then(|data| data.get("size_hires"))
        .as_uint()
        .unwrap_or(0);
    if s128 > 0 {
        qualities.push(QualityInfo {
            kind: "128k".to_string(),
            size: format_size(s128),
            hash: None,
        });
    }
    if s320 > 0 {
        qualities.push(QualityInfo {
            kind: "320k".to_string(),
            size: format_size(s320),
            hash: None,
        });
    }
    if s_flac > 0 {
        qualities.push(QualityInfo {
            kind: "flac".to_string(),
            size: format_size(s_flac),
            hash: None,
        });
    }
    if s_hires > 0 {
        qualities.push(QualityInfo {
            kind: "flac24bit".to_string(),
            size: format_size(s_hires),
            hash: None,
        });
    }
    if qualities.is_empty() {
        qualities.push(QualityInfo {
            kind: "128k".to_string(),
            size: String::new(),
            hash: None,
        });
    }

    let album_id = non_empty_opt(album_mid.clone());
    Some(Track {
        id: format!("tx_{mid}"),
        title,
        artist,
        album: album_name,
        source: MusicSource::Tx,
        songmid: mid,
        duration_ms: item
            .get("interval")
            .as_uint()
            .unwrap_or(0)
            .saturating_mul(1000),
        cover_url,
        album_id: album_id.clone(),
        album_mid: album_id,
        str_media_mid: Some(media_mid),
        song_id: item.get("id").as_text(),
        qualities,
        ..Track::default()
    })
}

fn parse_qq_song_checked(item: &Map<String, Value>) -> Option<Track> {
    let track = parse_qq_song(item)?;
    (is_qq_songmid(&track.songmid) && track.title.chars().count() <= 512).then_some(track)
}

fn parse_qq_public_song(item: &Map<String, Value>) -> Option<Track> {
    if item.get("mid").as_non_blank_text().is_some() {
        return parse_qq_song_checked(item);
    }
    let public_id = item.get("songmid").as_non_blank_text()?;
    let mut normalized = item.clone();
    normalized.insert("mid".to_string(), Value::String(public_id));
    if let Some(value) = item.get("songid") {
        normalized.insert("id".to_string(), value.clone());
    }
    if let Some(value) = item.get("songname") {
        normalized.insert("title".to_string(), value.clone());
    }
    if item.get("album").and_then(|value| value.as_object()).is_none() {
        let mut album = Map::new();
        if let Some(value) = item.get("albummid") {
            album.insert("mid".to_string(), value.clone());
        }
        if let Some(value) = item.get("albumname") {
            album.insert("name".to_string(), value.clone());
        }
        normalized.insert("album".to_string(), Value::Object(album));
    }
    if item.get("file").and_then(|value| value.as_object()).is_none() {
        let mut file = Map::new();
        if let Some(value) = item
            .get("strMediaMid")
            .or_else(|| item.get("strmediamid"))
        {
            file.insert("media_mid".to_string(), value.clone());
        }
        if let Some(value) = item.get("size128") {
            file.insert("size_128mp3".to_string(), value.clone());
        }
        if let Some(value) = item.get("size320") {
            file.insert("size_320mp3".to_string(), value.clone());
        }
        if let Some(value) = item.get("sizeflac") {
            file.insert("size_flac".to_string(), value.clone());
        }
        normalized.insert("file".to_string(), Value::Object(file));
    }
    parse_qq_song_checked(&normalized)
}

fn parse_qq_search_body(body: &str, limit: usize) -> Result<Vec<Track>> {
    let root = parse_json_object(body).context("QQ 音乐没有返回可读取的数据。")?;
    ensure!(
        root.get("code").as_int() == Some(0),
        "QQ 音乐没有开放这项内容。"
    );
    let rows = root
        .get("data")
        .and_then(|data| data.get("song"))
        .and_then(|song| song.get("list"))
        .and_then(|value| value.as_array())
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    Ok(parse_track_list(rows, limit, parse_qq_public_song))
}

fn search_qq(query: &str, page: u32, limit: u32) -> Result<Vec<Track>> {
    let Some(term) = valid_search_term(query) else {
        return Ok(Vec::new());
    };
    ensure!(
        (1..=50).contains(&page) && (1..=35).contains(&limit),
        "invalid QQ search paging"
    );
    let page_s = page.to_string();
    let limit_s = limit.to_string();
    let url = url_with_params(
        "https://c.y.qq.com/soso/fcgi-bin/client_search_cp",
        &[
            ("w", &term),
            ("format", "json"),
            ("p", &page_s),
            ("n", &limit_s),
        ],
    )?;
    let body = http_request(&url, None).context("QQ 音乐未返回公开搜索结果。")?;
    parse_qq_search_body(&body, limit as usize)
}

fn parse_qq_hot_playlists(data: &Map<String, Value>, limit: usize) -> Vec<DiscoveryPlaylist> {
    let rows = data
        .get("v_playlist")
        .and_then(|value| value.as_array())
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let mut playlists: Vec<DiscoveryPlaylist> = Vec::new();
    for value in rows.iter().take(limit) {
        let Some(obj) = value.as_object() else {
            continue;
        };
        let Some(id) = obj
            .get("tid")
            .as_non_blank_text()
            .filter(|id| valid_numeric_id(id))
        else {
            continue;
        };
        let cover = obj
            .get("cover_url_medium")
            .as_text()
            .unwrap_or_default()
            .replace("http://", "https://");
        let creator = obj
            .get("creator_info")
            .and_then(|value| value.get("nick"))
            .as_text()
            .unwrap_or_default();
        let track_count = obj
            .get("song_ids")
            .and_then(|value| value.as_array())
            .map(Vec::len)
            .unwrap_or(0);
        let playlist = DiscoveryPlaylist {
            id: id.clone(),
            source: MusicSource::Tx,
            name: take_chars(
                &decode_html(obj.get("title").as_text().as_deref().unwrap_or("")),
                180,
            ),
            cover_url: non_empty_opt(cover),
            creator,
            play_count: format_play_count(obj.get("access_num").as_uint().unwrap_or(0)),
            description: decode_html(obj.get("desc").as_text().as_deref().unwrap_or("")),
            track_count,
        };
        if !playlists.iter().any(|existing| existing.id == id) {
            playlists.push(playlist);
        }
    }
    playlists
}

fn get_qq_hot_playlists(page: u32, limit: u32) -> Result<Vec<DiscoveryPlaylist>> {
    ensure!(
        (1..=50).contains(&page) && (1..=25).contains(&limit),
        "invalid QQ playlist paging"
    );
    let data = qq_read(
        "playlist",
        "playlist.PlayListPlazaServer",
        "get_playlist_by_tag",
        serde_json::json!({
            "id": 10_000_000,
            "sin": (page - 1) * limit,
            "size": limit,
            "order": 5,
            "cur_page": page,
        }),
    )?;
    Ok(parse_qq_hot_playlists(&data, limit as usize))
}

struct QqPlaylistPage {
    name: String,
    cover_url: Option<String>,
    creator: String,
    description: String,
    tracks: Vec<Track>,
    has_more: bool,
    raw_count: usize,
}

fn parse_qq_playlist_page(
    offset: usize,
    limit: usize,
    data: &Map<String, Value>,
) -> Result<QqPlaylistPage> {
    let first = data.get("dirinfo").and_then(|value| value.as_object());
    let rows = data
        .get("songlist")
        .and_then(|value| value.as_array())
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let tracks = parse_track_list(rows, limit, parse_qq_song_checked);
    let total = data
        .get("total_song_num")
        .as_int()
        .or_else(|| first.and_then(|info| info.get("songnum")).as_int())
        .unwrap_or(0)
        .max(0) as usize;
    let dir_title = first
        .and_then(|info| info.get("title"))
        .as_non_blank_text();
    ensure!(
        offset != 0 || !tracks.is_empty() || dir_title.is_some(),
        "该 QQ 歌单没有可公开读取的内容。"
    );
    let name = decode_html(dir_title.as_deref().unwrap_or("QQ 音乐歌单"));
    let cover = first
        .and_then(|info| info.get("picurl"))
        .as_text()
        .unwrap_or_default()
        .replace("http://", "https://");
    let creator = first
        .and_then(|info| info.get("host_nick"))
        .as_text()
        .unwrap_or_default();
    let description = decode_html(
        first
            .and_then(|info| info.get("desc"))
            .as_text()
            .as_deref()
            .unwrap_or(""),
    );
    let has_more = !rows.is_empty()
        && if total > 0 {
            offset + rows.len() < total
        } else {
            rows.len() >= limit
        };
    Ok(QqPlaylistPage {
        name,
        cover_url: non_empty_opt(cover),
        creator,
        description,
        tracks,
        has_more,
        raw_count: rows.len().min(limit),
    })
}

fn fetch_qq_playlist_data(id: &str, offset: usize) -> Result<Map<String, Value>> {
    ensure!(valid_numeric_id(id), "无法识别 QQ 音乐歌单 ID。");
    ensure!(offset < MAX_PLAYLIST_TRACKS, "invalid QQ playlist paging");
    let disstid: i64 = id.parse().context("无法识别 QQ 音乐歌单 ID。")?;
    qq_read(
        "req_1",
        "music.srfDissInfo.aiDissInfo",
        "uniform_get_Dissinfo",
        serde_json::json!({
            "disstid": disstid,
            "orderlist": 1,
            "song_begin": offset,
            "song_num": 100,
            "onlysonglist": if offset == 0 { 0 } else { 1 },
        }),
    )
}

fn collect_qq_playlist<F>(id: &str, mut fetch_data: F) -> Result<PlaylistDetailResult>
where
    F: FnMut(usize) -> Result<Map<String, Value>>,
{
    let first = parse_qq_playlist_page(0, 100, &fetch_data(0)?)?;
    let mut tracks: Vec<Track> = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();
    for track in &first.tracks {
        if seen.insert(track.id.clone()) {
            tracks.push(track.clone());
        }
    }
    let mut offset = first.raw_count;
    let mut has_more = first.has_more;
    while has_more && offset < MAX_PLAYLIST_TRACKS {
        let page = parse_qq_playlist_page(offset, 100, &fetch_data(offset)?)?;
        has_more = page.has_more;
        let before = tracks.len();
        for track in &page.tracks {
            if seen.insert(track.id.clone()) {
                tracks.push(track.clone());
            }
        }
        if page.raw_count == 0 || tracks.len() == before {
            break;
        }
        offset += page.raw_count;
    }
    ensure!(
        !has_more,
        "这份歌单超出支持范围，或服务器没有返回剩余曲目，未导入任何内容。"
    );
    tracks.truncate(MAX_PLAYLIST_TRACKS);
    Ok(PlaylistDetailResult {
        id: id.to_string(),
        source: MusicSource::Tx,
        name: first.name,
        cover_url: first.cover_url,
        creator: first.creator,
        description: first.description,
        tracks,
    })
}

fn get_qq_playlist_detail(id: &str) -> Result<PlaylistDetailResult> {
    ensure!(valid_numeric_id(id), "无法识别 QQ 音乐歌单 ID。");
    collect_qq_playlist(id, |offset| fetch_qq_playlist_data(id, offset))
}

fn parse_qq_leaderboard_detail(
    board: &LeaderboardItem,
    data: &Map<String, Value>,
) -> Result<PlaylistDetailResult> {
    let info = data.get("data").and_then(|value| value.as_object());
    let rows = data
        .get("songInfoList")
        .and_then(|value| value.as_array())
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let tracks = parse_track_list(rows, 100, parse_qq_song_checked);
    let name = info
        .and_then(|info| info.get("title"))
        .as_non_blank_text()
        .unwrap_or_else(|| board.name.clone());
    let cover = info
        .and_then(|info| info.get("frontPicUrl"))
        .as_text()
        .unwrap_or_default()
        .replace("http://", "https://");
    let description = decode_html(
        info.and_then(|info| info.get("intro"))
            .as_text()
            .as_deref()
            .unwrap_or(""),
    );
    Ok(PlaylistDetailResult {
        id: board.bang_id.clone(),
        source: MusicSource::Tx,
        name,
        cover_url: non_empty_opt(cover),
        creator: "QQ 音乐官方榜".to_string(),
        description,
        tracks,
    })
}

fn get_qq_leaderboard_detail(board: &LeaderboardItem) -> Result<PlaylistDetailResult> {
    ensure!(
        board.source == MusicSource::Tx
            && leaderboards(MusicSource::Tx)
                .iter()
                .any(|candidate| candidate.bang_id == board.bang_id),
        "无法识别 QQ 榜单。"
    );
    let topid: i64 = board.bang_id.parse().context("无法识别 QQ 榜单 ID。")?;
    let data = qq_read(
        "toplist",
        "musicToplist.ToplistInfoServer",
        "GetDetail",
        serde_json::json!({ "topid": topid, "num": 100, "period": "" }),
    )?;
    parse_qq_leaderboard_detail(board, &data)
}

fn decode_qq_lyric_text(encoded: Option<&str>) -> Option<String> {
    let encoded = encoded?;
    let bytes = decode_base64_flexible(encoded)?;
    let decoded = String::from_utf8(bytes).ok()?;
    Some(decode_html(&decoded.replace("&#10;", "\n")))
}

fn parse_qq_lyric_json(body: &str) -> Option<ParsedLyrics> {
    if body.trim().is_empty() {
        return None;
    }
    let root = parse_json_object(body).ok()?;
    let raw_lrc = decode_qq_lyric_text(root.get("lyric").as_non_blank_text().as_deref())?;
    let raw_trans = decode_qq_lyric_text(root.get("trans").as_non_blank_text().as_deref());
    let parsed = parse_lrc(&raw_lrc, raw_trans.as_deref());
    (!parsed.is_empty()).then_some(parsed)
}

fn fetch_qq_lyrics(songmid: &str) -> Option<ParsedLyrics> {
    let mid = songmid.trim();
    if mid.is_empty() || mid.chars().any(char::is_control) {
        return None;
    }
    let url = url_with_params(
        "https://c.y.qq.com/lyric/fcgi-bin/fcg_query_lyric_new.fcg",
        &[("songmid", mid), ("format", "json"), ("nobase64", "0")],
    )
    .ok()?;
    let body = http_request(&url, None).ok()?;
    parse_qq_lyric_json(&body)
}

// ---------------------------------------------------------------------------
// Kuwo (Kw)
// ---------------------------------------------------------------------------

fn minfo_regex() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"level:(\w+),bitrate:(\d+),format:(\w+),size:([\w.]+)").unwrap())
}

fn feat_tag_regex() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"(?i)[(\[（【]\s*(?:feat\.?|ft\.?|featuring)\s*[:：.]?\s*([^)\]）】]*?)\s*[)\]）】]")
            .unwrap()
    })
}

fn feat_inline_regex() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"(?i)\s+(?:feat\.?|ft\.?|featuring)\s+").unwrap())
}

fn collapse_whitespace(raw: &str) -> String {
    raw.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn is_unknown_placeholder(raw: &str) -> bool {
    let cleaned = collapse_whitespace(raw).to_lowercase();
    if cleaned.is_empty() {
        return true;
    }
    if matches!(
        cleaned.as_str(),
        "未知歌手"
            | "未知"
            | "未知艺术家"
            | "未知艺人"
            | "未知音乐人"
            | "佚名"
            | "本地音频"
            | "本地音乐"
            | "unknown"
            | "unknown artist"
            | "<unknown>"
            | "(unknown)"
            | "[unknown]"
            | "various artists"
            | "v.a."
            | "null"
            | "nil"
            | "none"
            | "n/a"
            | "-"
            | "--"
            | "---"
            | "?"
            | "??"
            | "???"
    ) {
        return true;
    }
    cleaned
        .chars()
        .all(|ch| matches!(ch, '-' | '—' | '–' | '?' | '？' | '.' | '_' | '·' | '…'))
}

fn fallback_display_name(raw: &str) -> String {
    let cleaned = collapse_whitespace(raw);
    if cleaned.is_empty() {
        return "未知歌手".to_string();
    }
    let lower = cleaned.to_lowercase();
    if lower == "本地音频" || lower == "本地音乐" {
        return cleaned;
    }
    let stripped: String = cleaned
        .chars()
        .filter(|ch| {
            !matches!(
                ch,
                '/' | '／' | '、' | '，' | ',' | ';' | '；' | '&' | '＆' | '|' | '｜'
            )
        })
        .collect();
    let stripped = stripped.trim();
    if stripped.is_empty() || is_unknown_placeholder(stripped) {
        "未知歌手".to_string()
    } else {
        cleaned
    }
}

fn split_artists(raw: &str) -> Vec<String> {
    let without_feat_tags = feat_tag_regex()
        .replace_all(raw, |caps: &Captures| {
            let inner = caps.get(1).map_or("", |m| m.as_str()).trim();
            if inner.is_empty() {
                " / ".to_string()
            } else {
                format!(" / {inner} / ")
            }
        })
        .into_owned();
    let with_inline_feat = feat_inline_regex()
        .replace_all(&without_feat_tags, " / ")
        .into_owned();
    let mut result: Vec<String> = Vec::new();
    for part in with_inline_feat.split(['/', '／', '、', '，', ',', ';', '；', '&', '＆', '|', '｜']) {
        let token = collapse_whitespace(part);
        if token.is_empty() || is_unknown_placeholder(&token) {
            continue;
        }
        let lower = token.to_lowercase();
        if result.iter().any(|existing| existing.to_lowercase() == lower) {
            continue;
        }
        result.push(token);
    }
    result
}

fn parse_kuwo_artist(raw: Option<&str>) -> String {
    let decoded = decode_html(raw.unwrap_or(""));
    let artists = split_artists(&decoded);
    if !artists.is_empty() {
        return artists.join(" / ");
    }
    fallback_display_name(&decoded)
}

fn primary_artist(track: &Track) -> String {
    split_artists(&track.artist)
        .into_iter()
        .next()
        .unwrap_or_default()
}

fn normalize_cover(raw: Option<&str>) -> Option<String> {
    let value = raw?.trim();
    if value.is_empty() {
        return None;
    }
    let normalized = if let Some(rest) = value.strip_prefix("//") {
        format!("https://{rest}")
    } else if let Some(rest) = value.strip_prefix("120/") {
        format!("https://img1.kuwo.cn/star/albumcover/500/{rest}")
    } else if value
        .get(..7)
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case("http://"))
    {
        format!("https://{}", &value[7..])
    } else if !value.contains("://") {
        format!(
            "https://img1.kuwo.cn/star/albumcover/{}",
            value.trim_start_matches('/')
        )
    } else {
        value.to_string()
    };
    let url = Url::parse(&normalized).ok()?;
    if !matches!(url.scheme(), "http" | "https") {
        return None;
    }
    Some(url.to_string())
}

fn parse_minfo_qualities(minfo: Option<&str>) -> Vec<QualityInfo> {
    let Some(minfo) = minfo.filter(|value| !value.trim().is_empty()) else {
        return vec![
            QualityInfo {
                kind: "128k".to_string(),
                size: String::new(),
                hash: None,
            },
            QualityInfo {
                kind: "320k".to_string(),
                size: String::new(),
                hash: None,
            },
        ];
    };
    let mut result: Vec<QualityInfo> = Vec::new();
    for segment in minfo.split(';') {
        let Some(caps) = minfo_regex().captures(segment) else {
            continue;
        };
        let kind = match &caps[2] {
            "4000" => "flac24bit",
            "2000" => "flac",
            "320" => "320k",
            "128" => "128k",
            _ => continue,
        };
        if result.iter().all(|existing| existing.kind != kind) {
            result.push(QualityInfo {
                kind: kind.to_string(),
                size: caps[4].to_uppercase(),
                hash: None,
            });
        }
    }
    if result.is_empty() {
        result.push(QualityInfo {
            kind: "128k".to_string(),
            size: String::new(),
            hash: None,
        });
    }
    result
}

fn parse_kuwo_search_song(obj: &Map<String, Value>) -> Option<Track> {
    let raw_rid = obj.get("MUSICRID").as_non_blank_text()?;
    let rid = raw_rid
        .strip_prefix("MUSIC_")
        .unwrap_or(&raw_rid)
        .to_string();
    let raw_title = obj
        .get("SONGNAME")
        .as_non_blank_text()
        .or_else(|| obj.get("NAME").as_non_blank_text())?;
    let title = decode_html(&raw_title);
    if title.is_empty() {
        return None;
    }
    let artist = parse_kuwo_artist(obj.get("ARTIST").as_text().as_deref());
    let duration_ms = obj
        .get("DURATION")
        .as_uint()
        .unwrap_or(0)
        .saturating_mul(1000);
    let raw_pic = obj
        .get("hts_MVPIC")
        .as_non_blank_text()
        .or_else(|| obj.get("web_albumpic_short").as_non_blank_text())
        .or_else(|| obj.get("albumpic").as_non_blank_text());
    let qualities = parse_minfo_qualities(
        obj.get("N_MINFO")
            .as_non_blank_text()
            .or_else(|| obj.get("n_minfo").as_non_blank_text())
            .as_deref(),
    );
    Some(Track {
        id: format!("kw_{rid}"),
        title,
        artist,
        album: decode_html(obj.get("ALBUM").as_text().as_deref().unwrap_or("")),
        source: MusicSource::Kw,
        songmid: rid,
        duration_ms,
        cover_url: normalize_cover(raw_pic.as_deref()),
        album_id: obj.get("ALBUMID").as_text(),
        qualities,
        ..Track::default()
    })
}

fn parse_kuwo_search_body(body: &str) -> Result<Vec<Track>> {
    let value: Value = serde_json::from_str(body).context("invalid Kuwo search JSON")?;
    let Some(root) = value.as_object() else {
        return Ok(Vec::new());
    };
    let Some(rows) = root.get("abslist").and_then(|value| value.as_array()) else {
        return Ok(Vec::new());
    };
    Ok(rows
        .iter()
        .filter_map(|value| value.as_object().and_then(parse_kuwo_search_song))
        .collect())
}

fn search_kuwo(query: &str, page: u32, limit: u32) -> Result<Vec<Track>> {
    let Some(term) = valid_search_term(query) else {
        return Ok(Vec::new());
    };
    ensure!(
        (1..=50).contains(&page) && (1..=35).contains(&limit),
        "invalid Kuwo search paging"
    );
    let pn_s = (page - 1).to_string();
    let rn_s = limit.to_string();
    let url = url_with_params(
        "https://search.kuwo.cn/r.s",
        &[
            ("client", "kt"),
            ("all", &term),
            ("pn", &pn_s),
            ("rn", &rn_s),
            ("uid", "794762570"),
            ("ver", "kwplayer_ar_9.2.2.1"),
            ("vipver", "1"),
            ("show_copyright_off", "1"),
            ("newver", "1"),
            ("ft", "music"),
            ("cluster", "0"),
            ("strategy", "2012"),
            ("encoding", "utf8"),
            ("rformat", "json"),
            ("vermerge", "1"),
            ("mobi", "1"),
            ("issubtitle", "1"),
        ],
    )?;
    let body = http_request(&url, None).context("酷我音乐未返回公开搜索结果。")?;
    parse_kuwo_search_body(&body)
}

fn kuwo_get_json(endpoint: &str, params: &[(&str, &str)]) -> Result<Map<String, Value>> {
    let url = url_with_params(endpoint, params)?;
    let body = http_request(&url, None)?;
    parse_json_object(&body)
        .ok()
        .context("酷我没有返回可读取的数据。")
}

fn parse_kuwo_hot_playlists(root: &Map<String, Value>, limit: usize) -> Result<Vec<DiscoveryPlaylist>> {
    ensure!(
        root.get("code").as_int() == Some(200),
        "酷我未开放这份推荐内容。"
    );
    let rows = root
        .get("data")
        .and_then(|data| data.get("data"))
        .and_then(|value| value.as_array())
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let mut playlists: Vec<DiscoveryPlaylist> = Vec::new();
    for value in rows.iter().take(limit) {
        let Some(obj) = value.as_object() else {
            continue;
        };
        let Some(id) = obj
            .get("id")
            .as_non_blank_text()
            .filter(|id| valid_numeric_id(id))
        else {
            continue;
        };
        let name = {
            let decoded = decode_html(obj.get("name").as_text().as_deref().unwrap_or(""));
            let trimmed = take_chars(decoded.trim(), 400);
            if trimmed.is_empty() {
                continue;
            }
            trimmed
        };
        let creator = take_chars(
            &decode_html(obj.get("uname").as_text().as_deref().unwrap_or("")),
            300,
        );
        let description = take_chars(
            &decode_html(obj.get("desc").as_text().as_deref().unwrap_or("")),
            4000,
        );
        let playlist = DiscoveryPlaylist {
            id: id.clone(),
            source: MusicSource::Kw,
            name,
            cover_url: normalize_cover(obj.get("img").as_text().as_deref()),
            creator,
            play_count: format_play_count(obj.get("listencnt").as_uint().unwrap_or(0)),
            description,
            track_count: obj.get("total").as_int().unwrap_or(0).max(0) as usize,
        };
        if !playlists.iter().any(|existing| existing.id == id) {
            playlists.push(playlist);
        }
    }
    Ok(playlists)
}

fn get_kuwo_hot_playlists(page: u32, limit: u32) -> Result<Vec<DiscoveryPlaylist>> {
    ensure!(
        (1..=30).contains(&page) && (1..=30).contains(&limit),
        "invalid Kuwo playlist paging"
    );
    let pn_s = page.to_string();
    let rn_s = limit.to_string();
    let root = kuwo_get_json(
        "https://wapi.kuwo.cn/api/pc/classify/playlist/getRcmPlayList",
        &[("pn", &pn_s), ("rn", &rn_s), ("order", "hot")],
    )
    .context("酷我没有返回公开推荐歌单。")?;
    parse_kuwo_hot_playlists(&root, limit as usize)
}

fn parse_kuwo_track(obj: &Map<String, Value>) -> Option<Track> {
    let rid = obj
        .get("id")
        .as_non_blank_text()
        .filter(|id| valid_numeric_id(id))?;
    let title = {
        let decoded = decode_html(obj.get("name").as_text().as_deref().unwrap_or(""));
        let trimmed = take_chars(decoded.trim(), 400);
        if trimmed.is_empty() {
            return None;
        }
        trimmed
    };
    let artist = take_chars(&parse_kuwo_artist(obj.get("artist").as_text().as_deref()), 400);
    let cover = ["albumpic", "pic", "web_albumpic_short", "pic120"]
        .iter()
        .find_map(|key| normalize_cover(obj.get(*key).as_text().as_deref()));
    let duration_sec = obj
        .get("duration")
        .as_int()
        .unwrap_or(0)
        .clamp(0, 86_400) as u64;
    let qualities = parse_minfo_qualities(
        obj.get("N_MINFO")
            .as_non_blank_text()
            .or_else(|| obj.get("n_minfo").as_non_blank_text())
            .as_deref(),
    );
    Some(Track {
        id: format!("kw_{rid}"),
        title,
        artist,
        album: take_chars(
            &decode_html(obj.get("album").as_text().as_deref().unwrap_or("")),
            400,
        ),
        source: MusicSource::Kw,
        songmid: rid,
        duration_ms: duration_sec.saturating_mul(1000),
        cover_url: cover,
        album_id: obj.get("albumid").as_text().map(|id| take_chars(&id, 64)),
        qualities,
        ..Track::default()
    })
}

fn parse_kuwo_leaderboard_detail(
    board: &LeaderboardItem,
    root: &Map<String, Value>,
) -> Result<PlaylistDetailResult> {
    let rows = root
        .get("musiclist")
        .and_then(|value| value.as_array())
        .context("没有找到酷我榜单曲目。")?;
    let tracks = parse_track_list(rows, 100, parse_kuwo_track);
    ensure!(!tracks.is_empty(), "没有找到可读取的酷我榜单曲目。");
    let picture = ["pic5", "pic2", "v9_pic2", "pic"]
        .iter()
        .find_map(|key| normalize_cover(root.get(*key).as_text().as_deref()));
    let name = root
        .get("name")
        .as_non_blank_text()
        .map(|name| take_chars(&name, 400))
        .unwrap_or_else(|| board.name.clone());
    Ok(PlaylistDetailResult {
        id: board.bang_id.clone(),
        source: MusicSource::Kw,
        name,
        cover_url: picture,
        creator: "酷我音乐官方榜".to_string(),
        description: String::new(),
        tracks,
    })
}

fn get_kuwo_leaderboard_detail(board: &LeaderboardItem) -> Result<PlaylistDetailResult> {
    ensure!(
        board.source == MusicSource::Kw
            && leaderboards(MusicSource::Kw)
                .iter()
                .any(|candidate| candidate.bang_id == board.bang_id),
        "无法识别酷我榜单。"
    );
    let root = kuwo_get_json(
        "https://kbangserver.kuwo.cn/ksong.s",
        &[
            ("from", "pc"),
            ("fmt", "json"),
            ("pn", "0"),
            ("rn", "100"),
            ("type", "bang"),
            ("data", "content"),
            ("id", &board.bang_id),
            ("pcmp4", "1"),
            ("isbang", "1"),
        ],
    )
    .context("酷我没有返回公开榜单。")?;
    parse_kuwo_leaderboard_detail(board, &root)
}

fn collect_kuwo_playlist<F>(id: &str, mut fetch_page: F) -> Result<PlaylistDetailResult>
where
    F: FnMut(usize) -> Result<Map<String, Value>>,
{
    const PAGE_SIZE: usize = 100;
    ensure!(valid_numeric_id(id), "无法识别酷我歌单 ID。");
    let mut tracks: Vec<Track> = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();
    let mut meta: Option<Map<String, Value>> = None;
    let mut total: Option<i64> = None;
    let mut parsed_rows: usize = 0;
    let mut complete = false;

    for page in 0..20usize {
        let root = fetch_page(page).context("酷我没有返回完整的公开歌单，未导入任何内容。")?;
        let failed = root
            .get("result")
            .as_text()
            .is_some_and(|result| result.eq_ignore_ascii_case("fail"));
        ensure!(!failed, "酷我歌单不存在或未公开。");
        if page == 0
            && root.get("validtotal").as_int() == Some(0)
            && root.get("total").as_int().unwrap_or(0) > 0
        {
            bail!("酷我只返回了歌单简介，未公开曲目；没有导入空歌单。");
        }
        if meta.is_none() {
            if let Some(value) = root.get("total").as_int() {
                ensure!(
                    (0..=MAX_PLAYLIST_TRACKS as i64).contains(&value),
                    "酷我歌单曲目超出上限。"
                );
                total = Some(value);
            }
            meta = Some(root.clone());
        }
        let rows = root
            .get("musiclist")
            .and_then(|value| value.as_array())
            .context("酷我没有返回公开歌单曲目。")?;
        ensure!(
            rows.len() <= PAGE_SIZE && parsed_rows + rows.len() <= MAX_PLAYLIST_TRACKS,
            "酷我歌单曲目超出上限。"
        );
        let before = tracks.len();
        for row in rows {
            let obj = row
                .as_object()
                .context("酷我返回了不完整的曲目，未导入任何内容。")?;
            let track = parse_kuwo_track(obj)
                .context("酷我返回了不完整的曲目，未导入任何内容。")?;
            if seen.insert(track.id.clone()) {
                tracks.push(track);
            }
        }
        parsed_rows += rows.len();
        match total {
            Some(target) if parsed_rows as i64 >= target => {
                complete = true;
                break;
            }
            None if rows.len() < PAGE_SIZE => {
                complete = true;
                break;
            }
            _ => {}
        }
        if rows.is_empty() || tracks.len() == before || rows.len() < PAGE_SIZE {
            break;
        }
    }
    ensure!(
        complete && !tracks.is_empty(),
        "酷我没有返回完整歌单曲目，未导入任何内容。"
    );
    let item = meta.context("酷我没有返回完整的公开歌单，未导入任何内容。")?;
    let name = {
        let decoded = decode_html(item.get("title").as_text().as_deref().unwrap_or(""));
        let trimmed = take_chars(decoded.trim(), 400);
        if trimmed.is_empty() {
            "酷我歌单".to_string()
        } else {
            trimmed
        }
    };
    let creator = take_chars(
        &decode_html(item.get("uname").as_text().as_deref().unwrap_or("")),
        300,
    );
    let description = take_chars(
        &decode_html(item.get("info").as_text().as_deref().unwrap_or("")),
        4000,
    );
    Ok(PlaylistDetailResult {
        id: id.to_string(),
        source: MusicSource::Kw,
        name,
        cover_url: normalize_cover(item.get("pic").as_text().as_deref()),
        creator,
        description,
        tracks,
    })
}

fn get_kuwo_playlist_detail(id: &str) -> Result<PlaylistDetailResult> {
    ensure!(valid_numeric_id(id), "无法识别酷我歌单 ID。");
    collect_kuwo_playlist(id, |page| {
        let page_s = page.to_string();
        let url = url_with_params(
            "https://nplserver.kuwo.cn/pl.svc",
            &[
                ("op", "getlistinfo"),
                ("pid", id),
                ("pn", &page_s),
                ("rn", "100"),
                ("encode", "utf8"),
                ("keyset", "pl2012"),
                ("newver", "1"),
            ],
        )?;
        let body = http_request(&url, None)?;
        parse_json_object(&body)
            .ok()
            .context("酷我没有返回公开歌单数据。")
    })
}

fn parse_kuwo_lyric_json(body: &str) -> ParsedLyrics {
    if body.trim().is_empty() {
        return ParsedLyrics::default();
    }
    let Ok(root) = parse_json_object(body) else {
        return ParsedLyrics::default();
    };
    let Some(data) = root.get("data").and_then(|value| value.as_object()) else {
        return ParsedLyrics::default();
    };
    if let Some(rows) = data.get("lrclist").and_then(|value| value.as_array()) {
        let mut lines: Vec<LyricLine> = Vec::new();
        for row in rows {
            let Some(obj) = row.as_object() else {
                continue;
            };
            let Some(seconds) = obj.get("time").as_float() else {
                continue;
            };
            if !seconds.is_finite() {
                continue;
            }
            let text = decode_html(
                obj.get("lineLyric")
                    .as_text()
                    .as_deref()
                    .unwrap_or(""),
            );
            if text.is_empty() {
                continue;
            }
            lines.push(LyricLine {
                time_ms: (seconds * 1000.0).round().max(0.0) as u64,
                text,
                translation: None,
                words: Vec::new(),
            });
        }
        if !lines.is_empty() {
            lines.sort_by_key(|line| line.time_ms);
            return ParsedLyrics {
                lines,
                has_translation: false,
            };
        }
    }
    let Some(raw_lrc) = data.get("lrc").as_non_blank_text() else {
        return ParsedLyrics::default();
    };
    parse_lrc(&raw_lrc, None)
}

fn fetch_kuwo_lyrics(songmid: &str) -> Option<ParsedLyrics> {
    if !valid_numeric_id(songmid) {
        return None;
    }
    let first = url_with_params(
        "https://www.kuwo.cn/openapi/v1/www/lyric/getlyric",
        &[("musicId", songmid), ("httpsStatus", "1")],
    )
    .ok()
    .and_then(|url| http_request(&url, None).ok());
    if let Some(body) = first {
        let parsed = parse_kuwo_lyric_json(&body);
        if !parsed.is_empty() {
            return Some(parsed);
        }
    }
    let second = url_with_params(
        "https://m.kuwo.cn/newh5/singles/songinfoandlrc",
        &[("musicId", songmid), ("httpsStatus", "1")],
    )
    .ok()
    .and_then(|url| http_request(&url, None).ok())?;
    let parsed = parse_kuwo_lyric_json(&second);
    (!parsed.is_empty()).then_some(parsed)
}

// ---------------------------------------------------------------------------
// Kugou (Kg) search + lyrics
// ---------------------------------------------------------------------------

fn parse_kugou_search_song(obj: &Map<String, Value>) -> Option<Track> {
    let hash = obj.get("FileHash").as_non_blank_text()?;
    let audio_id = obj
        .get("Audioid")
        .as_non_blank_text()
        .unwrap_or_else(|| hash.clone());
    let base_name = decode_html(
        obj.get("OriSongName")
            .as_non_blank_text()
            .or_else(|| obj.get("SongName").as_non_blank_text())
            .as_deref()
            .unwrap_or(""),
    );
    if base_name.is_empty() {
        return None;
    }
    let suffix = decode_html(obj.get("Suffix").as_text().as_deref().unwrap_or(""));
    let title = if suffix.trim().is_empty() {
        base_name
    } else {
        format!("{base_name} {suffix}")
    };
    let artist_list: Vec<String> = obj
        .get("Singers")
        .and_then(|value| value.as_array())
        .map(|rows| {
            rows.iter()
                .filter_map(|singer| singer.as_object()?.get("name").as_non_blank_text())
                .map(|name| decode_html(&name).trim().to_string())
                .filter(|name| !name.is_empty())
                .collect()
        })
        .unwrap_or_default();
    let mut singers = if artist_list.is_empty() {
        decode_html(obj.get("SingerName").as_text().as_deref().unwrap_or(""))
    } else {
        artist_list.join(" / ")
    };
    if singers.trim().is_empty() {
        singers = "未知歌手".to_string();
    }

    let mut qualities: Vec<QualityInfo> = Vec::new();
    let file_size = obj.get("FileSize").as_uint().unwrap_or(0);
    let hq_size = obj.get("HQFileSize").as_uint().unwrap_or(0);
    let sq_size = obj.get("SQFileSize").as_uint().unwrap_or(0);
    let res_size = obj.get("ResFileSize").as_uint().unwrap_or(0);
    let hq_hash = obj.get("HQFileHash").as_non_blank_text();
    let sq_hash = obj.get("SQFileHash").as_non_blank_text();
    let res_hash = obj.get("ResFileHash").as_non_blank_text();
    if file_size > 0 {
        qualities.push(QualityInfo {
            kind: "128k".to_string(),
            size: format_size(file_size),
            hash: Some(hash.clone()),
        });
    }
    if hq_size > 0 {
        if let Some(hq_hash) = hq_hash {
            qualities.push(QualityInfo {
                kind: "320k".to_string(),
                size: format_size(hq_size),
                hash: Some(hq_hash),
            });
        }
    }
    if sq_size > 0 {
        if let Some(sq_hash) = sq_hash {
            qualities.push(QualityInfo {
                kind: "flac".to_string(),
                size: format_size(sq_size),
                hash: Some(sq_hash),
            });
        }
    }
    if res_size > 0 {
        if let Some(res_hash) = res_hash {
            qualities.push(QualityInfo {
                kind: "flac24bit".to_string(),
                size: format_size(res_size),
                hash: Some(res_hash),
            });
        }
    }
    if qualities.is_empty() {
        qualities.push(QualityInfo {
            kind: "128k".to_string(),
            size: String::new(),
            hash: Some(hash.clone()),
        });
    }

    let cover = obj.get("Image").as_non_blank_text().map(|url| {
        url.replace("{size}", "400")
            .replace("http://", "https://")
    });
    Some(Track {
        id: format!("kg_{audio_id}_{hash}"),
        title,
        artist: singers,
        album: decode_html(obj.get("AlbumName").as_text().as_deref().unwrap_or("")),
        source: MusicSource::Kg,
        songmid: audio_id,
        duration_ms: obj
            .get("Duration")
            .as_uint()
            .unwrap_or(0)
            .saturating_mul(1000),
        cover_url: cover,
        album_id: obj.get("AlbumID").as_text(),
        hash: Some(hash),
        qualities,
        ..Track::default()
    })
}

fn parse_kugou_search_body(body: &str) -> Result<Vec<Track>> {
    let value: Value = serde_json::from_str(body).context("invalid Kugou search JSON")?;
    let Some(root) = value.as_object() else {
        return Ok(Vec::new());
    };
    if root.get("error_code").as_int() != Some(0) {
        return Ok(Vec::new());
    }
    let Some(rows) = root
        .get("data")
        .and_then(|data| data.get("lists"))
        .and_then(|value| value.as_array())
    else {
        return Ok(Vec::new());
    };
    Ok(rows
        .iter()
        .filter_map(|value| value.as_object().and_then(parse_kugou_search_song))
        .collect())
}

fn search_kugou(query: &str, page: u32, limit: u32) -> Result<Vec<Track>> {
    let Some(term) = valid_search_term(query) else {
        return Ok(Vec::new());
    };
    ensure!(
        (1..=50).contains(&page) && (1..=35).contains(&limit),
        "invalid Kugou search paging"
    );
    let page_s = page.to_string();
    let limit_s = limit.to_string();
    let url = url_with_params(
        "https://songsearch.kugou.com/song_search_v2",
        &[
            ("keyword", &term),
            ("page", &page_s),
            ("pagesize", &limit_s),
            ("userid", "0"),
            ("clientver", ""),
            ("platform", "WebFilter"),
            ("filter", "2"),
            ("iscorrection", "1"),
            ("privilege_filter", "0"),
            ("area_code", "1"),
        ],
    )?;
    let body = http_request(&url, None).context("酷狗音乐未返回公开搜索结果。")?;
    parse_kugou_search_body(&body)
}

fn decode_base64_flexible(raw: &str) -> Option<Vec<u8>> {
    let cleaned: String = raw
        .chars()
        .filter_map(|ch| match ch {
            '-' => Some('+'),
            '_' => Some('/'),
            ' ' | '\t' | '\r' | '\n' => None,
            other => Some(other),
        })
        .collect();
    if cleaned.is_empty() {
        return Some(Vec::new());
    }
    let mut padded = cleaned;
    match padded.len() % 4 {
        2 => padded.push_str("=="),
        3 => padded.push('='),
        _ => {}
    }
    base64::engine::general_purpose::STANDARD
        .decode(padded.as_bytes())
        .ok()
}

fn decode_base64_text(raw: &str) -> Option<String> {
    let cleaned: String = raw.chars().filter(|ch| !ch.is_whitespace()).collect();
    if cleaned.is_empty() {
        return None;
    }
    let mut padded = cleaned;
    match padded.len() % 4 {
        2 => padded.push_str("=="),
        3 => padded.push('='),
        _ => {}
    }
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(padded.as_bytes())
        .ok()
        .or_else(|| {
            base64::engine::general_purpose::URL_SAFE
                .decode(padded.as_bytes())
                .ok()
        })?;
    String::from_utf8(bytes).ok()
}

fn decrypt_krc(raw: &[u8]) -> Option<String> {
    if raw.len() <= 4 || &raw[..4] != b"krc1" {
        return None;
    }
    let payload: Vec<u8> = raw[4..]
        .iter()
        .enumerate()
        .map(|(index, &byte)| byte ^ KRC_XOR_KEY[index % KRC_XOR_KEY.len()])
        .collect();
    let decoder = ZlibDecoder::new(payload.as_slice());
    let mut output = Vec::new();
    decoder
        .take(MAX_KRC_OUTPUT_BYTES as u64 + 1)
        .read_to_end(&mut output)
        .ok()?;
    if output.len() > MAX_KRC_OUTPUT_BYTES {
        return None;
    }
    String::from_utf8(output).ok()
}

struct InlineText {
    text: String,
    words: Vec<LyricWord>,
}

fn word_tag_regex() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"([<(])(-?\d+),(-?\d+)(?:,(-?\d+))?([)>])").unwrap())
}

fn krc_language_regex() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"(?i)^\[language:(.*)]$").unwrap())
}

fn offset_tag_regex() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"(?i)^\[offset:([+-]?\d+)]$").unwrap())
}

fn krc_line_regex() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^\[(\d+),(\d+)]\s*(.*)$").unwrap())
}

fn parse_inline_words(content: &str, line_start_ms: i64, angle_relative: bool) -> InlineText {
    let mut tags: Vec<(bool, i64, i64, usize, usize)> = Vec::new();
    for caps in word_tag_regex().captures_iter(content) {
        let open = &caps[1];
        let close = &caps[5];
        let is_angle = open == "<";
        if !((open == "(" && close == ")") || (is_angle && close == ">")) {
            continue;
        }
        let Some(m) = caps.get(0) else {
            continue;
        };
        let raw_start = caps[2].parse::<i64>().unwrap_or(0);
        let raw_duration = caps
            .get(3)
            .and_then(|m| m.as_str().parse::<i64>().ok())
            .unwrap_or(0);
        tags.push((is_angle, raw_start, raw_duration, m.start(), m.end()));
    }
    if tags.is_empty() {
        return InlineText {
            text: decode_html(content.trim()),
            words: Vec::new(),
        };
    }

    let mut plain = String::with_capacity(content.len());
    let mut raw_words: Vec<(bool, i64, i64, &str)> = Vec::with_capacity(tags.len());
    for (index, &(is_angle, raw_start, raw_duration, start, end)) in tags.iter().enumerate() {
        if index == 0 && start > 0 {
            plain.push_str(&content[..start]);
        }
        let next_start = tags.get(index + 1).map_or(content.len(), |tag| tag.3);
        let chunk = if end <= next_start {
            &content[end..next_start]
        } else {
            ""
        };
        plain.push_str(chunk);
        raw_words.push((is_angle, raw_start, raw_duration, chunk));
    }

    let text = decode_html(plain.trim());
    let first_non_empty = raw_words.iter().position(|word| !word.3.is_empty());
    let last_non_empty = raw_words.iter().rposition(|word| !word.3.is_empty());
    let mut words = Vec::new();
    for (index, (is_angle, raw_start, raw_duration, raw_chunk)) in raw_words.into_iter().enumerate() {
        if raw_chunk.is_empty() {
            continue;
        }
        let mut chunk = raw_chunk;
        if Some(index) == first_non_empty {
            chunk = chunk.trim_start();
        }
        if Some(index) == last_non_empty {
            chunk = chunk.trim_end();
        }
        if chunk.is_empty() {
            continue;
        }
        let start_ms = if (is_angle && angle_relative) || raw_start < line_start_ms {
            line_start_ms + raw_start
        } else {
            raw_start
        };
        words.push(LyricWord {
            start_ms: start_ms.max(0) as u64,
            duration_ms: raw_duration.max(0) as u64,
            text: decode_html(chunk),
        });
    }
    InlineText { text, words }
}

fn primitive_text(value: &Value) -> Option<String> {
    match value {
        Value::String(text) => Some(text.clone()),
        Value::Number(number) => Some(number.to_string()),
        Value::Bool(flag) => Some(flag.to_string()),
        _ => None,
    }
}

fn parse_krc_translations(encoded: Option<&str>) -> Vec<Option<String>> {
    let Some(encoded) = encoded else {
        return Vec::new();
    };
    if encoded.trim().is_empty() {
        return Vec::new();
    }
    let Some(decoded) = decode_base64_text(encoded) else {
        return Vec::new();
    };
    let Ok(Value::Object(root)) = serde_json::from_str::<Value>(&decoded) else {
        return Vec::new();
    };
    let Some(layers) = root.get("content").and_then(|value| value.as_array()) else {
        return Vec::new();
    };
    let mut rows: Vec<Option<String>> = Vec::new();
    for layer in layers {
        let Some(layer) = layer.as_object() else {
            continue;
        };
        if layer.get("type").as_text().as_deref() != Some("1") {
            continue;
        }
        let Some(content) = layer.get("lyricContent").and_then(|value| value.as_array()) else {
            continue;
        };
        for (index, row_el) in content.iter().enumerate() {
            let row = match row_el {
                Value::Array(parts) => Some(parts.iter().filter_map(primitive_text).collect()),
                other => primitive_text(other),
            };
            let Some(text) = row.map(|text| text.trim().to_string()).filter(|text| !text.is_empty())
            else {
                continue;
            };
            if rows.len() <= index {
                rows.resize(index + 1, None);
            }
            if rows[index].as_deref().map_or(true, |existing| existing.trim().is_empty()) {
                rows[index] = Some(text);
            }
        }
    }
    rows
}

fn parse_krc(decrypted_text: &str) -> ParsedLyrics {
    if decrypted_text.trim().is_empty() {
        return ParsedLyrics::default();
    }
    let cleaned = decrypted_text
        .strip_prefix('\u{feff}')
        .unwrap_or(decrypted_text)
        .replace('\r', "");
    let mut offset_ms: i64 = 0;
    let mut language_base64: Option<String> = None;
    let mut entries: Vec<(usize, LyricLine)> = Vec::new();
    let mut timed_index: usize = 0;

    for raw_line in cleaned.lines() {
        let line = raw_line.strip_prefix('\u{feff}').unwrap_or(raw_line).trim();
        if line.is_empty() {
            continue;
        }
        if let Some(caps) = krc_language_regex().captures(line) {
            language_base64 = caps.get(1).map(|m| m.as_str().trim().to_string());
            continue;
        }
        if let Some(caps) = offset_tag_regex().captures(line) {
            offset_ms = caps
                .get(1)
                .and_then(|m| m.as_str().parse::<i64>().ok())
                .unwrap_or(0);
            continue;
        }
        let Some(caps) = krc_line_regex().captures(line) else {
            continue;
        };
        let Some(raw_start) = caps
            .get(1)
            .and_then(|m| m.as_str().parse::<i64>().ok())
        else {
            continue;
        };
        let shifted = (raw_start - offset_ms).max(0);
        let content = caps.get(3).map_or("", |m| m.as_str());
        let parsed = parse_inline_words(content, shifted, true);
        if !parsed.text.is_empty() {
            entries.push((
                timed_index,
                LyricLine {
                    time_ms: shifted as u64,
                    text: parsed.text,
                    translation: None,
                    words: parsed.words,
                },
            ));
        }
        timed_index += 1;
    }
    if entries.is_empty() {
        return ParsedLyrics::default();
    }

    let translations = parse_krc_translations(language_base64.as_deref());
    let mut has_translation = false;
    let mut lines: Vec<LyricLine> = Vec::with_capacity(entries.len());
    for (index, mut line) in entries {
        if let Some(translation) = translations
            .get(index)
            .and_then(|value| value.as_deref())
            .filter(|value| !value.trim().is_empty())
        {
            line.translation = Some(translation.to_string());
            has_translation = true;
        }
        lines.push(line);
    }
    lines.sort_by_key(|line| line.time_ms);
    ParsedLyrics {
        lines,
        has_translation,
    }
}

fn parse_krc_content(body: &str) -> Option<ParsedLyrics> {
    let root = parse_json_object(body).ok()?;
    let encoded = root
        .get("content")
        .as_non_blank_text()
        .filter(|content| content.chars().count() <= 1_500_000)?;
    let bytes = decode_base64_flexible(&encoded)?;
    let decrypted = decrypt_krc(&bytes)?;
    let parsed = parse_krc(&decrypted);
    (!parsed.is_empty()).then_some(parsed)
}

fn fetch_kugou_lyrics(track: &Track) -> Option<ParsedLyrics> {
    if track.source != MusicSource::Kg || !track.is_online() {
        return None;
    }
    let hash = track
        .hash
        .as_deref()
        .filter(|hash| hash.len() == 32 && hash.bytes().all(|byte| byte.is_ascii_hexdigit()))?;
    let keyword: String = format!("{}-{}", track.artist, track.title)
        .chars()
        .take(220)
        .collect();
    if keyword.trim().is_empty() || keyword.chars().any(char::is_control) {
        return None;
    }
    let duration = track.duration_ms.max(1000).to_string();
    let search_url = url_with_params(
        "https://krcs.kugou.com/search",
        &[
            ("ver", "1"),
            ("man", "yes"),
            ("keyword", &keyword),
            ("duration", &duration),
            ("hash", hash),
        ],
    )
    .ok()?;
    let search_body = http_request(&search_url, None).ok()?;
    let search_root = parse_json_object(&search_body).ok()?;
    let first = search_root
        .get("candidates")
        .and_then(|value| value.as_array())?
        .first()?
        .as_object()?;
    let id = first.get("id").as_non_blank_text().filter(|id| {
        !id.is_empty() && id.len() <= 20 && id.bytes().all(|byte| byte.is_ascii_digit())
    })?;
    let grant = first
        .get("accesskey")
        .as_non_blank_text()
        .filter(|grant| grant.chars().count() <= 256 && !grant.chars().any(char::is_control))?;

    let krc_url = url_with_params(
        "https://lyrics.kugou.com/download",
        &[
            ("ver", "1"),
            ("id", &id),
            ("accesskey", &grant),
            ("fmt", "krc"),
            ("charset", "utf8"),
        ],
    )
    .ok()?;
    if let Ok(krc_body) = http_request(&krc_url, None) {
        if let Some(parsed) = parse_krc_content(&krc_body) {
            return Some(parsed);
        }
    }
    let lrc_url = url_with_params(
        "https://lyrics.kugou.com/download",
        &[
            ("ver", "1"),
            ("id", &id),
            ("accesskey", &grant),
            ("fmt", "lrc"),
            ("charset", "utf8"),
        ],
    )
    .ok()?;
    let lrc_body = http_request(&lrc_url, None).ok()?;
    let lrc_root = parse_json_object(&lrc_body).ok()?;
    let encoded = lrc_root
        .get("content")
        .as_non_blank_text()
        .filter(|content| content.chars().count() <= 350_000)?;
    let bytes = decode_base64_flexible(&encoded)?;
    let decoded = String::from_utf8(bytes).ok()?;
    let parsed = parse_lrc(&decoded, None);
    (!parsed.is_empty()).then_some(parsed)
}

// ---------------------------------------------------------------------------
// Lyrics entry points
// ---------------------------------------------------------------------------

fn direct_lookup_id(track: &Track) -> Option<String> {
    if !track.is_online() {
        return None;
    }
    let songmid = track.songmid.trim();
    if !songmid.is_empty() {
        return Some(songmid.to_string());
    }
    if track.source == MusicSource::Kg {
        let hash = track.hash.as_deref().unwrap_or("").trim();
        if !hash.is_empty() {
            return Some(hash.to_string());
        }
    }
    None
}

fn fetch_direct_lyrics_inner(track: &Track) -> Option<ParsedLyrics> {
    if !track.is_online() {
        return None;
    }
    let id = direct_lookup_id(track)?;
    let parsed = match track.source {
        MusicSource::Wy => fetch_netease_lyrics(&id)?,
        MusicSource::Tx => fetch_qq_lyrics(&id)?,
        MusicSource::Kw => fetch_kuwo_lyrics(&id)?,
        MusicSource::Kg => fetch_kugou_lyrics(track)?,
        _ => return None,
    };
    (!parsed.is_empty()).then_some(parsed)
}

fn try_direct_once(
    track: &Track,
    attempted: &mut HashSet<String>,
) -> Option<ParsedLyrics> {
    let supported = matches!(
        track.source,
        MusicSource::Wy | MusicSource::Tx | MusicSource::Kw | MusicSource::Kg
    );
    if !supported {
        return None;
    }
    let id = direct_lookup_id(track)?;
    let key = format!("{}:{id}", track.source.code());
    if !attempted.insert(key) {
        return None;
    }
    fetch_direct_lyrics_inner(track)
}

pub fn fetch_lyrics(track: &Track) -> Option<ParsedLyrics> {
    let mut attempted: HashSet<String> = HashSet::new();
    if let Some(parsed) = try_direct_once(track, &mut attempted) {
        return Some(parsed);
    }
    for alternate in &track.alternates {
        if let Some(parsed) = try_direct_once(alternate, &mut attempted) {
            return Some(parsed);
        }
    }
    // Title + primary artist search works for online tracks without a usable direct id
    // and for local tracks that have no platform id at all.
    if track.title.trim().is_empty() {
        return None;
    }
    let primary = primary_artist(track);
    let query = format!("{} {}", track.title.trim(), primary)
        .trim()
        .to_string();
    if query.is_empty() {
        return None;
    }
    for source in [MusicSource::Wy, MusicSource::Tx] {
        let Ok(candidates) = search_platform(source, &query, 1, 5) else {
            continue;
        };
        let matched = candidates
            .into_iter()
            .filter(|candidate| {
                let Some(id) = direct_lookup_id(candidate) else {
                    return false;
                };
                let key = format!("{}:{id}", candidate.source.code());
                !attempted.contains(&key) && is_track_match(track, candidate, 10_000)
            })
            .take(2)
            .collect::<Vec<_>>();
        for candidate in matched {
            if let Some(parsed) = try_direct_once(&candidate, &mut attempted) {
                return Some(parsed);
            }
        }
    }
    None
}

// ---------------------------------------------------------------------------
// Share-link recognition + import
// ---------------------------------------------------------------------------

fn share_token_regex() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r#"(?i)https?://[^\s<>"'，。；）》]+"#).unwrap())
}

fn playlist_share_tokens(raw: &str) -> Vec<String> {
    let input = raw.trim();
    if input.is_empty() || input.chars().count() > 2048 {
        return Vec::new();
    }
    let all: Vec<String> = share_token_regex()
        .find_iter(input)
        .take(9)
        .map(|m| {
            m.as_str()
                .trim_end_matches([')', ']', ','])
                .to_string()
        })
        .collect();
    if all.is_empty() || all.len() > 8 {
        return Vec::new();
    }
    let mut distinct: Vec<String> = Vec::new();
    for token in all {
        if !distinct.contains(&token) {
            distinct.push(token);
        }
    }
    distinct
}

fn numerical_parameter(url: &Url, key: &str) -> Option<String> {
    let mut values = url
        .query_pairs()
        .filter(|(name, _)| name == key)
        .map(|(_, value)| value.into_owned());
    let value = values.next()?;
    if values.next().is_some() {
        return None;
    }
    valid_numeric_id(&value).then_some(value)
}

fn recognize_share_url(hit: &str) -> Option<(MusicSource, String)> {
    let url = Url::parse(hit).ok()?;
    if url.scheme() != "https"
        || url.port_or_known_default() != Some(443)
        || !url.username().is_empty()
        || url.password().is_some_and(|password| !password.is_empty())
    {
        return None;
    }
    match url.host_str()? {
        "i2.y.qq.com" | "y.qq.com" => recognize_qq_share(&url),
        "music.163.com" | "y.music.163.com" => recognize_netease_share(&url),
        "www.kuwo.cn" | "kuwo.cn" | "m.kuwo.cn" => recognize_kuwo_share(&url),
        _ => None,
    }
}

fn recognize_qq_share(url: &Url) -> Option<(MusicSource, String)> {
    let host = url.host_str()?;
    let segments: Vec<&str> = url
        .path_segments()
        .map(|segments| segments.collect())
        .unwrap_or_default();
    let path_id = if segments.len() >= 2
        && matches!(
            segments[segments.len() - 2].to_ascii_lowercase().as_str(),
            "playlist" | "playsquare"
        )
    {
        let last = segments[segments.len() - 1];
        let stripped = last.strip_suffix(".html").unwrap_or(last);
        valid_numeric_id(stripped).then(|| stripped.to_string())
    } else {
        None
    };
    let qq_app_share =
        host == "i2.y.qq.com" && url.path() == "/n3/other/pages/details/playlist.html";
    let has_playlist_segment = segments.iter().any(|segment| {
        matches!(
            segment.to_ascii_lowercase().as_str(),
            "playlist" | "playsquare"
        )
    });
    let mut ids: Vec<String> = Vec::new();
    if let Some(path_id) = path_id {
        ids.push(path_id);
    }
    if qq_app_share || has_playlist_segment {
        for key in ["id", "tid", "disstid"] {
            if let Some(value) = numerical_parameter(url, key) {
                if !ids.contains(&value) {
                    ids.push(value);
                }
            }
        }
    }
    if ids.len() != 1 {
        return None;
    }
    Some((MusicSource::Tx, ids.pop()?))
}

fn recognize_netease_share(url: &Url) -> Option<(MusicSource, String)> {
    let id = match url.path() {
        "/playlist" | "/m/playlist" => numerical_parameter(url, "id"),
        "/" => {
            let fragment = url.fragment()?;
            if !fragment.starts_with("/playlist?") {
                return None;
            }
            let nested = Url::parse(&format!("https://music.163.com{fragment}")).ok()?;
            numerical_parameter(&nested, "id")
        }
        _ => None,
    }?;
    Some((MusicSource::Wy, id))
}

fn matches_kuwo_public_path(parts: &[&str]) -> bool {
    matches!(
        parts,
        ["playlist"]
            | ["playlist_detail"]
            | ["newh5app", "playlist_detail"]
            | ["h5app", "playlist"]
    )
}

fn recognize_kuwo_share(url: &Url) -> Option<(MusicSource, String)> {
    let segments: Vec<&str> = url
        .path()
        .split('/')
        .filter(|segment| !segment.is_empty())
        .collect();
    let known_page = matches_kuwo_public_path(&segments);
    let path_id = if segments.len() >= 2
        && matches_kuwo_public_path(&segments[..segments.len() - 1])
    {
        let last = segments[segments.len() - 1];
        valid_numeric_id(last).then(|| last.to_string())
    } else {
        None
    };
    let has_page_context = known_page || path_id.is_some();
    if has_page_context {
        for key in ["id", "pid"] {
            let present = url.query_pairs().any(|(name, _)| name == key);
            if present && numerical_parameter(url, key).is_none() {
                return None;
            }
        }
    }
    let mut ids: Vec<String> = Vec::new();
    if let Some(path_id) = path_id {
        ids.push(path_id);
    }
    if has_page_context {
        for key in ["id", "pid"] {
            if let Some(value) = numerical_parameter(url, key) {
                if !ids.contains(&value) {
                    ids.push(value);
                }
            }
        }
    }
    if ids.len() != 1 {
        return None;
    }
    Some((MusicSource::Kw, ids.pop()?))
}

fn is_short_token(value: &str) -> bool {
    (4..=64).contains(&value.len())
        && value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_' || byte == b'-')
}

fn is_public_share_url(url: &Url) -> bool {
    url.scheme() == "https"
        && url.port_or_known_default() == Some(443)
        && url.username().is_empty()
        && !url.password().is_some_and(|password| !password.is_empty())
}

fn first_party_short_share(raw: &str) -> Option<(MusicSource, Url)> {
    let from = Url::parse(raw).ok()?;
    if !from.username().is_empty()
        || from.password().is_some_and(|password| !password.is_empty())
        || from.fragment().is_some()
    {
        return None;
    }
    let url = if from.scheme() == "http"
        && from.host_str() == Some("163cn.tv")
        && from.port_or_known_default() == Some(80)
    {
        let mut upgraded = from.clone();
        upgraded.set_scheme("https").ok()?;
        let _ = upgraded.set_port(None);
        upgraded
    } else {
        from
    };
    if !is_public_share_url(&url) {
        return None;
    }
    match url.host_str()? {
        "163cn.tv" => {
            let segments: Vec<&str> = url.path_segments()?.collect();
            if segments.len() == 1 && is_short_token(segments[0]) {
                let mut clean = url.clone();
                clean.set_query(None);
                Some((MusicSource::Wy, clean))
            } else {
                None
            }
        }
        "c6.y.qq.com" => {
            if url.path() != "/base/fcgi-bin/u" {
                return None;
            }
            let values: Vec<String> = url
                .query_pairs()
                .filter(|(name, _)| name == "__")
                .map(|(_, value)| value.into_owned())
                .collect();
            if values.len() != 1 || !is_short_token(&values[0]) {
                return None;
            }
            let mut clean = url.clone();
            clean.set_query(None);
            clean.query_pairs_mut().append_pair("__", &values[0]);
            Some((MusicSource::Tx, clean))
        }
        _ => None,
    }
}

enum ShareChoice {
    Direct(MusicSource, String),
    Short(MusicSource, Url),
}

fn share_choice_eq(a: &ShareChoice, b: &ShareChoice) -> bool {
    match (a, b) {
        (ShareChoice::Direct(source_a, id_a), ShareChoice::Direct(source_b, id_b)) => {
            source_a == source_b && id_a == id_b
        }
        (ShareChoice::Short(platform_a, url_a), ShareChoice::Short(platform_b, url_b)) => {
            platform_a == platform_b && url_a == url_b
        }
        _ => false,
    }
}

fn parse_share_choices(raw: &str) -> Vec<ShareChoice> {
    let input = raw.trim();
    if input.is_empty() || input.chars().count() > 2048 {
        return Vec::new();
    }
    if valid_numeric_id(input) {
        return vec![ShareChoice::Direct(MusicSource::Wy, input.to_string())];
    }
    let mut choices: Vec<ShareChoice> = Vec::new();
    for token in playlist_share_tokens(input) {
        let direct = recognize_share_url(&token);
        let short = first_party_short_share(&token);
        if direct.is_none() && short.is_none() {
            continue;
        }
        let choice = match (direct, short) {
            (Some((source, id)), _) => ShareChoice::Direct(source, id),
            (None, Some((platform, url))) => ShareChoice::Short(platform, url),
            (None, None) => continue,
        };
        if !choices.iter().any(|existing| share_choice_eq(existing, &choice)) {
            choices.push(choice);
        }
    }
    choices
}

#[allow(dead_code)]
pub fn recognize_share_link(raw: &str) -> Option<(MusicSource, String)> {
    let choices = parse_share_choices(raw);
    if choices.len() != 1 {
        return None;
    }
    match choices.into_iter().next()? {
        ShareChoice::Direct(source, id) => Some((source, id)),
        ShareChoice::Short(_, _) => None,
    }
}

fn read_public_share_redirect(address: &Url) -> Result<(u16, Option<String>)> {
    ensure!(
        first_party_short_share(address.as_str()).is_some_and(|(_, url)| url == *address),
        "不支持的分享短链地址。"
    );
    let client = share_client()?;
    for attempt in 0..2 {
        match client
            .get(address.as_str())
            .header("User-Agent", "Sona/2.0")
            .header("Accept", "*/*")
            .send()
        {
            Ok(response) => {
                let status = response.status().as_u16();
                let location = response
                    .headers()
                    .get(reqwest::header::LOCATION)
                    .and_then(|value| value.to_str().ok())
                    .map(str::to_string);
                return Ok((status, location));
            }
            Err(err) => {
                let transient = err.is_timeout() || err.is_connect();
                if attempt == 0 && transient {
                    std::thread::sleep(Duration::from_millis(250));
                    continue;
                }
                bail!(if transient {
                    "读取分享短链连接超时。"
                } else {
                    "无法读取分享短链。"
                });
            }
        }
    }
    bail!("无法读取分享短链。")
}

fn follow_short_share(platform: MusicSource, mut address: Url) -> Result<(MusicSource, String)> {
    let mut seen: HashSet<String> = HashSet::new();
    for _ in 0..3 {
        if !seen.insert(address.as_str().to_string()) {
            bail!("分享短链出现循环跳转。");
        }
        let (status, location) = read_public_share_redirect(&address)?;
        if matches!(status, 401 | 403 | 429) {
            bail!("平台拒绝读取此分享链接（HTTP {status}），没有自动重试。");
        }
        if !matches!(status, 301 | 302 | 303 | 307 | 308) {
            bail!("分享短链没有指向可导入的歌单。");
        }
        let location = location.context("分享短链缺少跳转地址。")?;
        if location.is_empty()
            || location.len() > 2048
            || location.chars().any(char::is_control)
        {
            bail!("分享短链跳转地址无效。");
        }
        let target = address
            .join(&location)
            .context("无法解析分享短链跳转地址。")?;
        if !is_public_share_url(&target) {
            bail!("分享短链跳转到了不安全的地址。");
        }
        if let Some((source, id)) = recognize_share_url(target.as_str()) {
            ensure!(source == platform, "分享短链跳转到了其他平台。");
            return Ok((source, id));
        }
        let (next_platform, next_url) =
            first_party_short_share(target.as_str()).context("分享短链没有指向可导入的歌单。")?;
        ensure!(next_platform == platform, "分享短链跳转到了其他平台。");
        address = next_url;
    }
    bail!("分享短链跳转次数过多。")
}

pub fn import_shared_playlist(raw_input: &str) -> Result<PlaylistDetailResult> {
    let choices = parse_share_choices(raw_input);
    ensure!(
        choices.len() == 1,
        "无法识别这份歌单分享链接，或一次提供了多个不同的链接。"
    );
    match choices.into_iter().next().expect("single choice") {
        ShareChoice::Direct(source, id) => get_playlist_detail(source, &id),
        ShareChoice::Short(platform, address) => {
            let (source, id) = follow_short_share(platform, address)?;
            get_playlist_detail(source, &id)
        }
    }
}

// ---------------------------------------------------------------------------
// Discovery + public entry points
// ---------------------------------------------------------------------------

pub fn leaderboards(source: MusicSource) -> Vec<LeaderboardItem> {
    let rows: &[(&str, &str, &str, &str)] = match source {
        MusicSource::Wy => &[
            ("wy_bsb", "19723756", "飙升榜", "每日更新 · 网易云"),
            ("wy_rgb", "3778678", "热歌榜", "全站热门 · 网易云"),
            ("wy_xgb", "3779629", "新歌榜", "近期新曲 · 网易云"),
            ("wy_ycb", "2884035", "原创榜", "独立原创 · 网易云"),
            ("wy_dyb", "2250011882", "抖音热歌榜", "潮流爆款 · 网易云"),
            ("wy_scb", "991319590", "说唱榜", "中文说唱 · 网易云"),
            ("wy_dy", "1978921795", "电音榜", "节拍律动 · 网易云"),
            ("wy_gd", "71384707", "古典榜", "经典器乐 · 网易云"),
        ],
        MusicSource::Tx => &[
            ("tx_lxb", "4", "流行指数榜", "实时飙升 · QQ"),
            ("tx_rgb", "26", "热歌榜", "全网热门 · QQ"),
            ("tx_xgb", "27", "新歌榜", "最新发行 · QQ"),
            ("tx_bsb", "62", "飙升榜", "热度暴涨 · QQ"),
            ("tx_dyb", "60", "抖快榜", "短视频热曲 · QQ"),
            ("tx_ndb", "5", "内地榜", "华语精选 · QQ"),
            ("tx_omb", "3", "欧美榜", "Billboard · QQ"),
            ("tx_hgb", "16", "韩国榜", "K-Pop · QQ"),
        ],
        MusicSource::Kw => &[
            ("kw_bsb", "93", "飙升榜", "热门飙升 · 酷我"),
            ("kw_rgb", "16", "热歌榜", "全站热播 · 酷我"),
            ("kw_xgb", "17", "新歌榜", "最新上架 · 酷我"),
            ("kw_dyb", "158", "抖音热歌榜", "爆款单曲 · 酷我"),
            ("kw_hyb", "104", "华语榜", "经典华语 · 酷我"),
            ("kw_omb", "22", "欧美榜", "潮流欧美 · 酷我"),
        ],
        _ => return Vec::new(),
    };
    rows.iter()
        .map(|&(id, bang_id, name, subtitle)| LeaderboardItem {
            id: id.to_string(),
            bang_id: bang_id.to_string(),
            source,
            name: name.to_string(),
            subtitle: subtitle.to_string(),
        })
        .collect()
}

pub fn search_platform(
    source: MusicSource,
    query: &str,
    page: u32,
    limit: u32,
) -> Result<Vec<Track>> {
    match source {
        MusicSource::Wy => search_netease(query, page, limit),
        MusicSource::Tx => search_qq(query, page, limit),
        MusicSource::Kw => search_kuwo(query, page, limit),
        MusicSource::Kg => search_kugou(query, page, limit),
        _ => Ok(Vec::new()),
    }
}

pub fn get_hot_playlists(
    source: MusicSource,
    page: u32,
    limit: u32,
) -> Result<Vec<DiscoveryPlaylist>> {
    match source {
        MusicSource::Wy => get_netease_hot_playlists(page, limit),
        MusicSource::Tx => get_qq_hot_playlists(page, limit),
        MusicSource::Kw => get_kuwo_hot_playlists(page, limit),
        _ => Ok(Vec::new()),
    }
}

pub fn get_playlist_detail(source: MusicSource, id: &str) -> Result<PlaylistDetailResult> {
    match source {
        MusicSource::Wy => get_netease_playlist_detail(id),
        MusicSource::Tx => get_qq_playlist_detail(id),
        MusicSource::Kw => get_kuwo_playlist_detail(id),
        _ => bail!("这一平台没有可直接读取的公开歌单。"),
    }
}

pub fn get_leaderboard_detail(board: &LeaderboardItem) -> Result<PlaylistDetailResult> {
    match board.source {
        MusicSource::Wy => get_netease_playlist_detail(&board.bang_id),
        MusicSource::Tx => get_qq_leaderboard_detail(board),
        MusicSource::Kw => get_kuwo_leaderboard_detail(board),
        _ => bail!("这一平台没有可直接读取的公开榜单。"),
    }
}

// ---------------------------------------------------------------------------
// Cover art disk cache
// ---------------------------------------------------------------------------

fn fnv1a_64(bytes: &[u8]) -> u64 {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for &byte in bytes {
        hash ^= byte as u64;
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    hash
}

pub fn cached_cover_path_if_exists(url: &str, covers_dir: &Path) -> Option<String> {
    let url = url.trim();
    if url.is_empty() {
        return None;
    }
    let hash = format!("{:016x}", fnv1a_64(url.as_bytes()));
    let target = covers_dir.join(format!("{hash}.jpg"));
    target
        .is_file()
        .then(|| target.to_string_lossy().into_owned())
}

pub fn ensure_cached_cover(url: &str, covers_dir: &Path) -> Option<String> {
    let url = url.trim();
    if url.is_empty() {
        return None;
    }
    let hash = format!("{:016x}", fnv1a_64(url.as_bytes()));
    let target = covers_dir.join(format!("{hash}.jpg"));
    if target.is_file() {
        return Some(target.to_string_lossy().into_owned());
    }
    let bytes = download_media_bytes(url, MAX_COVER_BYTES).ok()?;
    let image = image::load_from_memory(&bytes).ok()?;
    let resized = if image.width() > MAX_COVER_DIM || image.height() > MAX_COVER_DIM {
        image.resize(MAX_COVER_DIM, MAX_COVER_DIM, FilterType::Lanczos3)
    } else {
        image
    };
    let rgb = resized.to_rgb8();
    let mut encoded = Vec::new();
    JpegEncoder::new_with_quality(&mut encoded, 85)
        .encode_image(&rgb)
        .ok()?;
    std::fs::create_dir_all(covers_dir).ok()?;
    let tmp = covers_dir.join(format!("{hash}.jpg.tmp"));
    std::fs::write(&tmp, encoded).ok()?;
    if std::fs::rename(&tmp, &target).is_err() {
        let _ = std::fs::remove_file(&tmp);
        if !target.is_file() {
            return None;
        }
    }
    Some(target.to_string_lossy().into_owned())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    use std::sync::atomic::{AtomicU64, Ordering};

    static NEXT_ID: AtomicU64 = AtomicU64::new(0);

    fn temp_dir(label: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "lx_pure_rust_catalog_{label}_{}_{}",
            std::process::id(),
            NEXT_ID.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn sample_track(id: &str, title: &str, artist: &str, duration_ms: u64) -> Track {
        Track {
            id: id.to_string(),
            title: title.to_string(),
            artist: artist.to_string(),
            source: MusicSource::Wy,
            duration_ms,
            songmid: id.split('_').last().unwrap_or(id).to_string(),
            ..Track::default()
        }
    }

    #[test]
    fn decodes_html_entities_and_lenient_json_values() {
        let decoded = decode_html("A &lt;b&gt; &amp; <em>C</em><br/>D&#10;E &#x4F60;");
        assert_eq!(decoded, "A <b> & C\nD\nE 你");

        let value: Value = serde_json::json!({
            "text": "  hello  ",
            "numeric_text": 42,
            "float_text": "12.0",
            "count": "123",
            "not_number": "abc"
        });
        let obj = value.as_object().unwrap();
        assert_eq!(obj.get("text").as_non_blank_text().as_deref(), Some("hello"));
        assert_eq!(obj.get("numeric_text").as_text().as_deref(), Some("42"));
        assert_eq!(obj.get("numeric_text").as_uint(), Some(42));
        assert_eq!(obj.get("float_text").as_int(), Some(12));
        assert_eq!(obj.get("count").as_uint(), Some(123));
        assert_eq!(obj.get("not_number").as_int(), None);
    }

    #[test]
    fn parses_netease_search_and_playlist_fixtures() {
        let search_body = r#"{"code":200,"result":{"songs":[
            {"id":3701,"name":"纸飞机","artists":[{"name":"Sona合成"}],
             "album":{"id":8,"name":"合成专辑","picUrl":"http://p1.music.126.net/example.jpg"},
             "duration":"72000"},
            {"id":3702,"name":"另一首","ar":[{"name":"甲"},{"name":"乙"}],
             "al":{"id":"9","name":"专辑 B"},"dt":180000,
             "privilege":{"maxbr":999000,"maxBrLevel":"hires"},
             "l":{"size":3145728},"h":{"size":9437184},
             "sq":{"size":28311552},"hr":{"size":75497472}},
            {"id":3701,"name":"重复项","artists":[{"name":"重复"}]}
        ]}}"#;
        let root = parse_netease_response(search_body).unwrap();
        let tracks = parse_netease_search_root(&root, 10);
        assert_eq!(tracks.len(), 2);

        let first = &tracks[0];
        assert_eq!(first.id, "wy_3701");
        assert_eq!(first.title, "纸飞机");
        assert_eq!(first.artist, "Sona合成");
        assert_eq!(first.album, "合成专辑");
        assert_eq!(first.songmid, "3701");
        assert_eq!(first.duration_ms, 72_000);
        assert_eq!(first.album_id.as_deref(), Some("8"));
        assert_eq!(
            first.cover_url.as_deref(),
            Some("https://p1.music.126.net/example.jpg")
        );
        assert_eq!(
            first.qualities.iter().map(|q| q.kind.as_str()).collect::<Vec<_>>(),
            vec!["128k", "320k"]
        );

        let second = &tracks[1];
        assert_eq!(second.id, "wy_3702");
        assert_eq!(second.artist, "甲 / 乙");
        assert_eq!(second.album_id.as_deref(), Some("9"));
        assert_eq!(second.duration_ms, 180_000);
        assert_eq!(
            second.qualities.iter().map(|q| q.kind.as_str()).collect::<Vec<_>>(),
            vec!["128k", "320k", "flac", "flac24bit"]
        );
        assert_eq!(second.qualities[0].size, "3.0MB");

        let playlists_body = r#"{"code":200,"playlists":[
            {"id":30,"name":"合成歌单","coverImgUrl":"http://example.com/c.jpg",
             "creator":{"nickname":"用户"},"playCount":123456,"description":"简介","trackCount":"2"},
            {"id":"bad","name":"坏"}
        ]}"#;
        let playlists_root = parse_netease_response(playlists_body).unwrap();
        let playlists = parse_netease_playlists_root(&playlists_root, 10);
        assert_eq!(playlists.len(), 1);
        assert_eq!(playlists[0].id, "30");
        assert_eq!(playlists[0].source, MusicSource::Wy);
        assert_eq!(playlists[0].name, "合成歌单");
        assert_eq!(
            playlists[0].cover_url.as_deref(),
            Some("https://example.com/c.jpg")
        );
        assert_eq!(playlists[0].creator, "用户");
        assert_eq!(playlists[0].play_count, "12.3万");
        assert_eq!(playlists[0].description, "简介");
        assert_eq!(playlists[0].track_count, 2);

        let detail_body = r#"{"code":200,"result":{"id":30,"name":"合成样本","trackCount":1,
            "tracks":[{"id":3701,"name":"纸飞机","artists":[{"name":"Sona合成"}],
            "album":{"id":8,"name":"合成专辑","picUrl":"https://p1.music.126.net/example.jpg"},
            "duration":72000}]}}"#;
        let detail = parse_netease_playlist_detail(detail_body).unwrap();
        assert_eq!(detail.id, "30");
        assert_eq!(detail.name, "合成样本");
        assert_eq!(detail.tracks.len(), 1);
        assert_eq!(detail.tracks[0].id, "wy_3701");

        let incomplete = detail_body.replace("\"trackCount\":1", "\"trackCount\":3");
        assert!(parse_netease_playlist_detail(&incomplete).is_err());
    }

    #[test]
    fn parses_qq_search_playlist_pages_and_leaderboard_fixtures() {
        let search_body = r#"{"code":0,"data":{"song":{"list":[
            {"songmid":"MobileQQ","songid":4301,"songname":"纸飞机","singer":[{"name":"Sona合成"}],
             "albummid":"AlbumQq","albumname":"乡野","strMediaMid":"PrivateSandboxId",
             "size320":500,"interval":72},
            {"songmid":"LiveQQ","songname":"纸飞机 (Live)","singer":[{"name":"Sona合成"}],"interval":72}
        ]}}}"#;
        let tracks = parse_qq_search_body(search_body, 10).unwrap();
        assert_eq!(tracks.len(), 2);
        let first = &tracks[0];
        assert_eq!(first.id, "tx_MobileQQ");
        assert_eq!(first.title, "纸飞机");
        assert_eq!(first.artist, "Sona合成");
        assert_eq!(first.album, "乡野");
        assert_eq!(first.album_id.as_deref(), Some("AlbumQq"));
        assert_eq!(first.album_mid.as_deref(), Some("AlbumQq"));
        assert_eq!(first.str_media_mid.as_deref(), Some("PrivateSandboxId"));
        assert_eq!(first.song_id.as_deref(), Some("4301"));
        assert_eq!(first.duration_ms, 72_000);
        assert_eq!(
            first.cover_url.as_deref(),
            Some("https://y.gtimg.cn/music/photo_new/T002R500x500M000AlbumQq.jpg")
        );
        assert_eq!(
            first.qualities.iter().map(|q| q.kind.as_str()).collect::<Vec<_>>(),
            vec!["320k"]
        );
        assert_eq!(first.qualities[0].size, "1KB");

        let second = &tracks[1];
        assert_eq!(second.id, "tx_LiveQQ");
        assert_eq!(second.title, "纸飞机 (Live)");
        assert_eq!(second.album_id, None);
        assert_eq!(second.cover_url, None);
        assert_eq!(second.qualities.len(), 1);
        assert_eq!(second.qualities[0].kind, "128k");

        let hot_outer = r#"{"code":0,"playlist":{"code":0,"data":{"v_playlist":[
            {"tid":15,"title":"合法 &amp; 合成播放清单","creator_info":{"nick":"测试用户"},
             "cover_url_medium":"http://example.com/q.jpg","access_num":50000,"song_ids":[9,4,5,6]}
        ]}}}"#;
        let hot_data = parse_qq_operation(hot_outer, "playlist").unwrap();
        let hot = parse_qq_hot_playlists(&hot_data, 20);
        assert_eq!(hot.len(), 1);
        assert_eq!(hot[0].id, "15");
        assert_eq!(hot[0].name, "合法 & 合成播放清单");
        assert_eq!(hot[0].creator, "测试用户");
        assert_eq!(hot[0].track_count, 4);
        assert_eq!(hot[0].play_count, "5.0万");
        assert_eq!(
            hot[0].cover_url.as_deref(),
            Some("https://example.com/q.jpg")
        );

        let refused = r#"{"code":0,"playlist":{"code":2001,"data":null}}"#;
        assert!(parse_qq_operation(refused, "playlist").is_err());

        let page_body = |rows: &str| {
            format!(
                r#"{{"code":0,"req_1":{{"code":0,"data":{{"total_song_num":4,
                "dirinfo":{{"title":"合成歌单","picurl":"http://example.com/p.jpg","host_nick":"上传者"}},
                "songlist":[{rows}]}}}}}}"#
            )
        };
        let songs = |ids: &[(&str, &str, usize)]| -> String {
            ids.iter()
                .map(|(mid, title, idx)| {
                    format!(
                        r#"{{"mid":"{mid}","id":{},"title":"{title}","singer":[{{"name":"Synthetic Artist"}}],
                        "album":{{"mid":"Album{mid}","name":"Synthetic Album"}},
                        "file":{{"media_mid":"Media{mid}","size_320mp3":250}},"interval":40}}"#,
                        2001 + idx
                    )
                })
                .collect::<Vec<_>>()
                .join(",")
        };
        let page_zero = page_body(&songs(&[("First", "First", 0), ("Second", "Second", 1)]));
        let page_two = page_body(&songs(&[("Second", "Second", 1), ("Third", "Third", 2)]));
        let mut offsets = Vec::new();
        let detail = collect_qq_playlist("15", |offset| {
            offsets.push(offset);
            let body = if offset == 0 { &page_zero } else { &page_two };
            parse_qq_operation(body, "req_1")
        })
        .unwrap();
        assert_eq!(offsets, vec![0, 2]);
        assert_eq!(
            detail.tracks.iter().map(|t| t.id.as_str()).collect::<Vec<_>>(),
            vec!["tx_First", "tx_Second", "tx_Third"]
        );
        assert_eq!(detail.name, "合成歌单");
        assert_eq!(detail.creator, "上传者");
        assert_eq!(detail.tracks[0].str_media_mid.as_deref(), Some("MediaFirst"));
        assert_eq!(detail.tracks[0].song_id.as_deref(), Some("2001"));

        let board = leaderboards(MusicSource::Tx).into_iter().next().unwrap();
        let leader_outer = r#"{"code":0,"toplist":{"code":0,"data":{"data":{"title":"模拟热歌榜",
            "frontPicUrl":"http://example.com/top.jpg"},"songInfoList":[
            {"mid":"One","id":7,"title":"One","singer":[{"name":"合成"}],"interval":40}]}}}"#;
        let leader_data = parse_qq_operation(leader_outer, "toplist").unwrap();
        let chart = parse_qq_leaderboard_detail(&board, &leader_data).unwrap();
        assert_eq!(chart.name, "模拟热歌榜");
        assert_eq!(chart.tracks.len(), 1);
        assert_eq!(chart.tracks[0].id, "tx_One");
        assert_eq!(chart.creator, "QQ 音乐官方榜");
        assert_eq!(
            chart.cover_url.as_deref(),
            Some("https://example.com/top.jpg")
        );
    }

    #[test]
    fn parses_kuwo_search_playlist_leaderboard_and_lyric_fixtures() {
        let search_body = r#"{"abslist":[{"MUSICRID":"MUSIC_1047","SONGNAME":"合成 &amp; 歌曲",
            "ARTIST":"甲&乙","ALBUM":"合成专辑","DURATION":"132","hts_MVPIC":"120/cover.jpg",
            "ALBUMID":"77","N_MINFO":"level:2,bitrate:2000,format:flac,size:4M"}]}"#;
        let tracks = parse_kuwo_search_body(search_body).unwrap();
        assert_eq!(tracks.len(), 1);
        let track = &tracks[0];
        assert_eq!(track.id, "kw_1047");
        assert_eq!(track.title, "合成 & 歌曲");
        assert_eq!(track.artist, "甲 / 乙");
        assert_eq!(track.album, "合成专辑");
        assert_eq!(track.duration_ms, 132_000);
        assert_eq!(
            track.cover_url.as_deref(),
            Some("https://img1.kuwo.cn/star/albumcover/500/cover.jpg")
        );
        assert_eq!(track.album_id.as_deref(), Some("77"));
        assert_eq!(
            track.qualities.iter().map(|q| q.kind.as_str()).collect::<Vec<_>>(),
            vec!["flac"]
        );
        assert_eq!(track.qualities[0].size, "4M");

        assert_eq!(
            normalize_cover(Some("https://bad.example/star/cover.jpg")).as_deref(),
            Some("https://bad.example/star/cover.jpg")
        );
        assert_eq!(
            normalize_cover(Some("http://cdn.synthetic.example/cover.jpg?x=1")).as_deref(),
            Some("https://cdn.synthetic.example/cover.jpg?x=1")
        );
        assert_eq!(
            normalize_cover(Some("//img2.kuwo.cn/other/cover.png")).as_deref(),
            Some("https://img2.kuwo.cn/other/cover.png")
        );
        assert_eq!(
            normalize_cover(Some("120/abc.jpg")).as_deref(),
            Some("https://img1.kuwo.cn/star/albumcover/500/abc.jpg")
        );
        assert_eq!(
            normalize_cover(Some("abc.jpg")).as_deref(),
            Some("https://img1.kuwo.cn/star/albumcover/abc.jpg")
        );
        assert_eq!(normalize_cover(Some("ftp://bad.example/cover.jpg")), None);
        assert_eq!(normalize_cover(None), None);

        let hot_body = r#"{"code":200,"data":{"data":[
            {"id":"2345","name":"合成 &amp; 公开歌单","img":"http://img1.kuwo.cn/star/cover.jpg",
             "uname":"测试者","total":2,"listencnt":20000,"desc":"描述"}]}}"#;
        let hot_root = parse_json_object(hot_body).unwrap();
        let hot = parse_kuwo_hot_playlists(&hot_root, 20).unwrap();
        assert_eq!(hot.len(), 1);
        assert_eq!(hot[0].id, "2345");
        assert_eq!(hot[0].name, "合成 & 公开歌单");
        assert_eq!(hot[0].creator, "测试者");
        assert_eq!(hot[0].play_count, "2.0万");
        assert_eq!(hot[0].track_count, 2);
        assert_eq!(
            hot[0].cover_url.as_deref(),
            Some("https://img1.kuwo.cn/star/cover.jpg")
        );

        let first_song = r#"{"id":1047,"name":"First","artist":"甲&乙","album":"Album","duration":132,
            "N_MINFO":"level:2,bitrate:2000,format:flac,size:4M"}"#;
        let second_song = r#"{"id":"1048","name":"Second","artist":"独唱","duration":"120"}"#;
        let page_zero = format!(
            r#"{{"result":"ok","total":"2","title":"合成歌单","musiclist":[{first_song},{second_song}]}}"#
        );
        let mut pages = Vec::new();
        let detail = collect_kuwo_playlist("2345", |page| {
            pages.push(page);
            parse_json_object(&page_zero)
        })
        .unwrap();
        assert_eq!(pages, vec![0]);
        assert_eq!(
            detail.tracks.iter().map(|t| t.id.as_str()).collect::<Vec<_>>(),
            vec!["kw_1047", "kw_1048"]
        );
        assert_eq!(detail.name, "合成歌单");
        assert_eq!(detail.tracks[0].artist, "甲 / 乙");
        assert_eq!(detail.tracks[1].artist, "独唱");
        assert_eq!(detail.tracks[1].duration_ms, 120_000);

        let partial = format!(r#"{{"result":"ok","total":20,"title":"partial","musiclist":[{first_song}]}}"#);
        assert!(collect_kuwo_playlist("789", |_| parse_json_object(&partial)).is_err());
        let failed = r#"{"result":"fail"}"#;
        assert!(collect_kuwo_playlist("789", |_| parse_json_object(failed)).is_err());

        let board = leaderboards(MusicSource::Kw).into_iter().next().unwrap();
        let board_body = format!(
            r#"{{"name":"合成飙升榜","pic5":"http://img1.kuwo.cn/star/bang.jpg","musiclist":[{first_song},{second_song}]}}"#
        );
        let board_root = parse_json_object(&board_body).unwrap();
        let chart = parse_kuwo_leaderboard_detail(&board, &board_root).unwrap();
        assert_eq!(chart.id, "93");
        assert_eq!(chart.name, "合成飙升榜");
        assert_eq!(
            chart.tracks.iter().map(|t| t.id.as_str()).collect::<Vec<_>>(),
            vec!["kw_1047", "kw_1048"]
        );
        assert_eq!(
            chart.cover_url.as_deref(),
            Some("https://img1.kuwo.cn/star/bang.jpg")
        );

        let lyric_body = r#"{"status":200,"data":{"lrclist":[
            {"time":"2.250","lineLyric":"合成第二句"},
            {"time":1.125,"lineLyric":"测试 &amp; 合成第一句"}]}}"#;
        let lyrics = parse_kuwo_lyric_json(lyric_body);
        assert_eq!(
            lyrics.lines.iter().map(|l| l.time_ms).collect::<Vec<_>>(),
            vec![1125, 2250]
        );
        assert_eq!(lyrics.lines[0].text, "测试 & 合成第一句");
        assert_eq!(lyrics.lines[1].text, "合成第二句");
        assert!(!lyrics.has_translation);

        let fallback = r#"{"data":{"lrclist":[],"lrc":"[00:01.00]Hello &amp; world"}}"#;
        let fallback_lyrics = parse_kuwo_lyric_json(fallback);
        assert_eq!(fallback_lyrics.lines.len(), 1);
        assert_eq!(fallback_lyrics.lines[0].text, "Hello & world");
        assert!(parse_kuwo_lyric_json("{}").is_empty());
    }

    #[test]
    fn parses_kugou_search_fixture_with_hashes_and_quoted_numbers() {
        let hash = "abcdef0123456789abcdef0123456789";
        let body = format!(
            r#"{{"error_code":0,"data":{{"lists":[{{
                "FileHash":"{hash}","Audioid":"9001","SongName":"合成歌曲",
                "OriSongName":"合成 &amp; 歌曲","Suffix":"flac",
                "Singers":[{{"name":"歌手甲"}},{{"name":"歌手乙"}}],"SingerName":"合成歌手",
                "AlbumName":"专辑","AlbumID":"88","Duration":"132","FileSize":"4000000",
                "HQFileSize":10000000,"HQFileHash":"hqhash",
                "SQFileSize":30000000,"SQFileHash":"sqhash",
                "Image":"http://imge.kugou.com/{{size}}/cover.jpg"
            }}]}}}}"#
        );
        let tracks = parse_kugou_search_body(&body).unwrap();
        assert_eq!(tracks.len(), 1);
        let track = &tracks[0];
        assert_eq!(track.id, format!("kg_9001_{hash}"));
        assert_eq!(track.title, "合成 & 歌曲 flac");
        assert_eq!(track.artist, "歌手甲 / 歌手乙");
        assert_eq!(track.album, "专辑");
        assert_eq!(track.duration_ms, 132_000);
        assert_eq!(
            track.cover_url.as_deref(),
            Some("https://imge.kugou.com/400/cover.jpg")
        );
        assert_eq!(track.album_id.as_deref(), Some("88"));
        assert_eq!(track.hash.as_deref(), Some(hash));
        assert_eq!(track.songmid, "9001");
        assert_eq!(
            track.qualities.iter().map(|q| q.kind.as_str()).collect::<Vec<_>>(),
            vec!["128k", "320k", "flac"]
        );
        assert_eq!(
            track.qualities.iter().map(|q| q.hash.as_deref()).collect::<Vec<_>>(),
            vec![Some(hash), Some("hqhash"), Some("sqhash")]
        );

        let failed = r#"{"error_code":1,"data":{"lists":[]}}"#;
        assert!(parse_kugou_search_body(failed).unwrap().is_empty());
        assert!(parse_kugou_search_body(r#"{"error_code":0,"data":{}}"#)
            .unwrap()
            .is_empty());
    }

    #[test]
    fn aggregated_search_interleaves_groups_platform_copies_and_rejects_variants() {
        let wy_1 = sample_track("wy_1", "纸飞机", "Sona合成", 72_000);
        let wy_2 = sample_track("wy_2", "晴天", "周杰伦", 240_000);

        let mut tx_1 = sample_track("tx_1", "纸飞机", "Sona合成", 73_000);
        tx_1.source = MusicSource::Tx;
        tx_1.cover_url = Some("https://y.gtimg.cn/cover.jpg".to_string());
        tx_1.qualities = vec![
            QualityInfo { kind: "128k".into(), size: String::new(), hash: None },
            QualityInfo { kind: "320k".into(), size: String::new(), hash: None },
            QualityInfo { kind: "flac".into(), size: String::new(), hash: None },
        ];
        let mut tx_live = sample_track("tx_live", "纸飞机 (Live)", "Sona合成", 72_000);
        tx_live.source = MusicSource::Tx;

        let mut kw_old = sample_track("kw_old", "纸飞机", "Sona合成", 100_000);
        kw_old.source = MusicSource::Kw;
        let mut kw_1 = sample_track("kw_1", "纸飞机", "Sona合成", 71_500);
        kw_1.source = MusicSource::Kw;

        let batches = vec![
            vec![wy_1, wy_2],
            vec![tx_1, tx_live],
            vec![kw_old, kw_1],
            Vec::new(),
        ];
        let results = aggregate_search_batches(batches);
        assert_eq!(
            results.iter().map(|t| t.id.as_str()).collect::<Vec<_>>(),
            vec!["wy_1", "kw_old", "wy_2", "tx_live"]
        );

        // Wy wins by platform priority even though Tx has the cover and more qualities;
        // Tx and Kw equivalents join as alternates and the primary inherits Tx's cover.
        let primary = &results[0];
        assert_eq!(primary.source, MusicSource::Wy);
        assert_eq!(
            primary
                .alternates
                .iter()
                .map(|t| t.id.as_str())
                .collect::<Vec<_>>(),
            vec!["tx_1", "kw_1"]
        );
        assert_eq!(
            primary.cover_url.as_deref(),
            Some("https://y.gtimg.cn/cover.jpg")
        );

        // Postponed duplicate: same key+duration as the first group's head but the group
        // already contains every source later on; here duration > 12s kept it out.
        assert_eq!(results[1].id, "kw_old");
        assert!(results[1].alternates.is_empty());

        assert!(has_variant_mismatch("纸飞机", "纸飞机 (Live)"));
        assert!(has_variant_mismatch("纸飞机", "纸飞机 伴奏"));
        assert!(!has_variant_mismatch("纸飞机", "纸飞机"));

        let source = sample_track("wy_9", "纸飞机", "Sona合成", 72_000);
        let mut good = sample_track("tx_9", "纸飞机", "Sona合成", 73_000);
        good.source = MusicSource::Tx;
        assert!(is_track_match(&source, &good, 10_000));

        let mut live = sample_track("tx_live", "纸飞机 (Live)", "Sona合成", 72_000);
        live.source = MusicSource::Tx;
        assert!(!is_track_match(&source, &live, 10_000));

        let mut wrong_artist = sample_track("tx_10", "纸飞机", "陌生艺人", 72_000);
        wrong_artist.source = MusicSource::Tx;
        assert!(!is_track_match(&source, &wrong_artist,10_000));

        let mut wrong_duration = sample_track("tx_11", "纸飞机", "Sona合成", 98_000);
        wrong_duration.source = MusicSource::Tx;
        assert!(!is_track_match(&source, &wrong_duration, 10_000));
        // Unknown duration (0) is tolerated by the matcher.
        let mut unknown_duration = wrong_duration.clone();
        unknown_duration.duration_ms = 0;
        assert!(is_track_match(&source, &unknown_duration, 10_000));
    }

    #[test]
    fn recognizes_share_links_but_rejects_spoofed_or_ambiguous_ones() {
        let cases: &[(&str, Option<(MusicSource, &str)>)] = &[
            ("224456", Some((MusicSource::Wy, "224456"))),
            (
                "分享歌单 https://music.163.com/#/playlist?id=224456&userid=888。",
                Some((MusicSource::Wy, "224456")),
            ),
            (
                "https://music.163.com/playlist?id=123",
                Some((MusicSource::Wy, "123")),
            ),
            (
                "https://y.qq.com/n/ryqq/playlist/14735?source=copy",
                Some((MusicSource::Tx, "14735")),
            ),
            (
                "https://i2.y.qq.com/a/playlist/540",
                Some((MusicSource::Tx, "540")),
            ),
            (
                "打开歌曲分享 https://y.qq.com/n/yqq/playsquare/540.html",
                Some((MusicSource::Tx, "540")),
            ),
            (
                "https://y.qq.com/n/yqq/playsquare/index.html?disstid=540",
                Some((MusicSource::Tx, "540")),
            ),
            (
                "https://www.kuwo.cn/playlist_detail/556677?source=test",
                Some((MusicSource::Kw, "556677")),
            ),
            (
                "https://m.kuwo.cn/h5app/playlist/2345",
                Some((MusicSource::Kw, "2345")),
            ),
            (
                "https://www.kuwo.cn/playlist?id=2345",
                Some((MusicSource::Kw, "2345")),
            ),
            (
                "https://music.163.com/playlist?id=123 https://music.163.com/playlist?id=123",
                Some((MusicSource::Wy, "123")),
            ),
            (
                "https://music.163.com.bad.example/playlist?id=123",
                None,
            ),
            (
                "https://music.163.com@bad.example/playlist?id=123",
                None,
            ),
            ("http://music.163.com/playlist?id=123", None),
            ("https://music.163.com:444/playlist?id=123", None),
            ("https://music.163.com/playlist?id=123&id=456", None),
            ("https://163cn.tv/ABC", None),
            ("https://www.kuwo.cn/imposter/playlist_detail/123", None),
            ("file:///playlist.m3u", None),
            (
                "https://music.163.com/playlist?id=123 https://www.kuwo.cn/playlist_detail/999",
                None,
            ),
            ("https://another.example/playlist/540", None),
            ("https://y.qq.com/n/ryqq/playlist/540?id=541", None),
            ("https://y.qq.com/n/ryqq/artist/123?id=540", None),
            ("https://www.kuwo.cn/playlist_detail/23?pid=24", None),
            ("https://www.kuwo.cn/artist/23?id=24", None),
        ];
        for (input, expected) in cases {
            let actual = recognize_share_link(input);
            let expected = expected.map(|(source, id)| (source, id.to_string()));
            assert_eq!(actual, expected, "input: {input}");
        }
    }

    #[test]
    fn parses_qq_base64_lyrics_with_entities_and_translation() {
        let encode = |text: &str| {
            base64::engine::general_purpose::STANDARD.encode(text.as_bytes())
        };
        let lyric = encode("[00:01.00]Hello &amp; world&#10;[00:02.50]Second line");
        let trans = encode("[00:01.00]你好&#10;[00:02.50]第二句");
        // Exercise flexible decoding with URL-safe alphabet and a missing pad character.
        let lyric_flexible = lyric.replace('+', "-").replace('/', "_").trim_end_matches('=').to_string();
        let body = format!(
            r#"{{"code":0,"lyric":"{lyric_flexible}","trans":"{trans}"}}"#
        );
        let parsed = parse_qq_lyric_json(&body).expect("parsed lyrics");
        assert_eq!(
            parsed.lines.iter().map(|l| l.time_ms).collect::<Vec<_>>(),
            vec![1000, 2500]
        );
        assert_eq!(
            parsed.lines.iter().map(|l| l.text.as_str()).collect::<Vec<_>>(),
            vec!["Hello & world", "Second line"]
        );
        assert_eq!(
            parsed.lines.iter().map(|l| l.translation.as_deref()).collect::<Vec<_>>(),
            vec![Some("你好"), Some("第二句")]
        );
        assert!(parsed.has_translation);

        let empty = r#"{"code":0,"lyric":""}"#;
        assert!(parse_qq_lyric_json(empty).is_none());
    }

    #[test]
    fn parses_netease_lyrics_preferring_yrc_and_translation() {
        let yrc_body = r#"{"code":200,
            "yrc":{"lyric":"[1000,2000](1000,500,0)你(1500,500,0)好"},
            "ytlrc":{"lyric":"[1000,2000](0,100,0)译文"},
            "lrc":{"lyric":"[00:01.00]fallback"}}"#;
        let parsed = parse_netease_lyric_response(yrc_body).unwrap();
        assert_eq!(parsed.lines.len(), 1);
        assert_eq!(parsed.lines[0].time_ms, 1000);
        assert_eq!(parsed.lines[0].text, "你好");
        assert_eq!(parsed.lines[0].translation.as_deref(), Some("译文"));
        assert_eq!(
            parsed.lines[0].words.iter().map(|w| w.start_ms).collect::<Vec<_>>(),
            vec![1000, 1500]
        );
        assert!(parsed.has_translation);

        let lrc_body = r#"{"code":200,"lrc":{"lyric":"[00:01.00]Hello"},"tlyric":{"lyric":"[00:01.00]你好"}}"#;
        let parsed = parse_netease_lyric_response(lrc_body).unwrap();
        assert_eq!(parsed.lines.len(), 1);
        assert_eq!(parsed.lines[0].text, "Hello");
        assert_eq!(parsed.lines[0].translation.as_deref(), Some("你好"));

        assert!(parse_netease_lyric_response(r#"{"code":400,"lrc":{"lyric":"[00:01.00]x"}}"#).is_none());
    }

    #[test]
    fn decrypts_and_parses_krc_with_embedded_translation() {
        use flate2::Compression;
        use flate2::write::ZlibEncoder;

        let language_json = r#"{"content":[{"type":1,"lyricContent":[["你好译文"],["世界译文"]]}],"version":1}"#;
        let language_b64 =
            base64::engine::general_purpose::STANDARD.encode(language_json.as_bytes());
        let plain = format!(
            "[ti:测试]\n[language:{language_b64}]\n[1000,2000]<0,500,0>你<500,500,0>好\n[3000,1000]<0,400,0>世<400,600,0>界\n"
        );
        let mut encoder = ZlibEncoder::new(Vec::new(), Compression::default());
        encoder.write_all(plain.as_bytes()).unwrap();
        let deflated = encoder.finish().unwrap();
        let mut encrypted = b"krc1".to_vec();
        encrypted.extend(
            deflated
                .iter()
                .enumerate()
                .map(|(index, &byte)| byte ^ KRC_XOR_KEY[index % KRC_XOR_KEY.len()]),
        );

        let decrypted = decrypt_krc(&encrypted).expect("krc decrypts");
        assert_eq!(decrypted, plain);

        let parsed = parse_krc(&decrypted);
        assert!(parsed.has_translation);
        assert_eq!(
            parsed.lines.iter().map(|l| l.time_ms).collect::<Vec<_>>(),
            vec![1000, 3000]
        );
        assert_eq!(
            parsed.lines.iter().map(|l| l.text.as_str()).collect::<Vec<_>>(),
            vec!["你好", "世界"]
        );
        assert_eq!(
            parsed.lines.iter().map(|l| l.translation.as_deref()).collect::<Vec<_>>(),
            vec![Some("你好译文"), Some("世界译文")]
        );
        assert_eq!(
            parsed.lines[0].words.iter().map(|w| w.start_ms).collect::<Vec<_>>(),
            vec![1000, 1500]
        );
        assert_eq!(
            parsed.lines[0].words.iter().map(|w| w.duration_ms).collect::<Vec<_>>(),
            vec![500, 500]
        );
        assert_eq!(
            parsed.lines[0].words.iter().map(|w| w.text.as_str()).collect::<Vec<_>>(),
            vec!["你", "好"]
        );
        assert_eq!(
            parsed.lines[1].words.iter().map(|w| w.start_ms).collect::<Vec<_>>(),
            vec![3000, 3400]
        );
        assert_eq!(
            parsed.lines[1].words.iter().map(|w| w.duration_ms).collect::<Vec<_>>(),
            vec![400, 600]
        );

        let mut wrong = b"krc0".to_vec();
        wrong.extend(encrypted[4..].iter().copied());
        assert!(decrypt_krc(&wrong).is_none());

        let content_b64 = base64::engine::general_purpose::STANDARD.encode(&encrypted);
        let download_body = format!(r#"{{"status":200,"content":"{content_b64}"}}"#);
        let parsed_from_body = parse_krc_content(&download_body).expect("krc content parses");
        assert_eq!(parsed_from_body.lines.len(), 2);
    }

    #[test]
    fn cover_cache_hit_returns_existing_hashed_file_without_network() {
        let dir = temp_dir("cover_hit");
        let covers = dir.join("covers");
        std::fs::create_dir_all(&covers).unwrap();
        let url = "https://example.com/cover.jpg";
        let hash = format!("{:016x}", fnv1a_64(url.as_bytes()));
        let target = covers.join(format!("{hash}.jpg"));
        std::fs::write(&target, b"cached").unwrap();

        let cached = ensure_cached_cover(url, &covers).expect("cache hit");
        assert_eq!(cached, target.to_string_lossy());
        assert_eq!(std::fs::read(&cached).unwrap(), b"cached");
        assert_eq!(ensure_cached_cover("   ", &covers), None);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn leaderboards_match_original_platform_lists() {
        let wy: Vec<String> = leaderboards(MusicSource::Wy)
            .into_iter()
            .map(|l| l.bang_id)
            .collect();
        assert_eq!(
            wy,
            vec![
                "19723756", "3778678", "3779629", "2884035", "2250011882", "991319590",
                "1978921795", "71384707"
            ]
        );
        let kw: Vec<String> = leaderboards(MusicSource::Kw)
            .into_iter()
            .map(|l| l.bang_id)
            .collect();
        assert_eq!(kw, vec!["93", "16", "17", "158", "104", "22"]);
        let tx: Vec<String> = leaderboards(MusicSource::Tx)
            .into_iter()
            .map(|l| l.bang_id)
            .collect();
        assert_eq!(tx, vec!["4", "26", "27", "62", "60", "5", "3", "16"]);
        assert!(leaderboards(MusicSource::Kg).is_empty());
    }
}
