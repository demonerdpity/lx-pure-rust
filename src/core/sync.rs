// LX Sync v4 cloud synchronization client (pairing, DPAPI storage, WebSocket deltas).

use aes::Aes128;
use anyhow::{Context, Result, anyhow, bail};
use base64::{Engine as _, engine::general_purpose::STANDARD as BASE64};
use ecb::cipher::{BlockDecryptMut, BlockEncryptMut, KeyInit, block_padding::Pkcs7};
use ecb::{Decryptor, Encryptor};
use flate2::Compression;
use flate2::read::GzDecoder;
use flate2::write::GzEncoder;
use md5::{Digest as _, Md5};
use rsa::pkcs8::EncodePublicKey;
use rsa::{Oaep, RsaPrivateKey};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::io::{Read, Write};
use std::path::PathBuf;
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tungstenite::stream::MaybeTlsStream;
use tungstenite::{Message, WebSocket};
use url::Url;
use windows_sys::Win32::Foundation::LocalFree;
use windows_sys::Win32::Security::Cryptography::{
    CRYPT_INTEGER_BLOB, CRYPTPROTECT_UI_FORBIDDEN, CryptProtectData, CryptUnprotectData,
};

use super::models::{MusicSource, PlaylistRecord, QualityInfo, Track};

const LX_HELLO: &str = "Hello~::^-^::~v4~";
const AUTH_PREFIX: &str = "lx-music auth::";
const DEVICE_LABEL: &str = "轻雪音乐 Desktop";
const ID_PREFIX: &str = "OjppZDo6";
const MAX_MESSAGE_BYTES: usize = 16 * 1024 * 1024;
const MAX_HTTP_BYTES: usize = 32 * 1024;
const MAX_DEVICE_FILE_BYTES: u64 = 64 * 1024;
const EMPTY_SNAPSHOT_JSON: &str = r#"{"defaultList":[],"loveList":[],"userList":[]}"#;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LxSyncDevice {
    pub address: String,
    pub server_id: String,
    pub client_id: String,
    pub secret: String,
    pub server_name: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SyncState {
    Disconnected,
    Connecting,
    Connected,
    PausedBackground,
    Error(String),
}

#[derive(Debug, Clone, Default)]
pub struct LxSnapshot {
    #[allow(dead_code)]
    pub default_list: Vec<Track>,
    pub love_list: Vec<Track>,
    pub user_lists: Vec<PlaylistRecord>,
}

pub fn normalize_sync_address(raw: &str, allow_http_loopback: bool) -> Result<String> {
    let link = Url::parse(raw.trim()).context("请输入完整的 HTTPS 地址。")?;
    if !matches!(link.scheme(), "https" | "http") || !link.has_host() {
        bail!("请输入完整的 HTTPS 地址。");
    }
    let loopback = matches!(
        link.host_str(),
        Some("127.0.0.1" | "::1" | "[::1]" | "localhost" | "10.0.2.2")
    );
    if link.scheme() != "https" && !(allow_http_loopback && loopback) {
        bail!("洛雪同步必须通过 HTTPS 连接。");
    }
    if !link.username().is_empty()
        || link.password().is_some()
        || link.query().is_some()
        || link.fragment().is_some()
    {
        bail!("服务地址不要包含用户名、密码、查询参数或片段。");
    }
    Ok(link.as_str().trim_end_matches('/').to_string())
}

pub fn aes_ecb_encrypt(plaintext: &str, key_b64: &str) -> Result<String> {
    let key = aes_key(key_b64)?;
    let encrypted = Encryptor::<Aes128>::new(&key.into())
        .encrypt_padded_vec_mut::<Pkcs7>(plaintext.as_bytes());
    Ok(BASE64.encode(encrypted))
}

pub fn aes_ecb_decrypt(cipher_b64: &str, key_b64: &str) -> Result<String> {
    let key = aes_key(key_b64)?;
    let cipher = BASE64.decode(cipher_b64).context("无法解码加密数据。")?;
    let plain = Decryptor::<Aes128>::new(&key.into())
        .decrypt_padded_vec_mut::<Pkcs7>(&cipher)
        .map_err(|_| anyhow!("无法解密数据。"))?;
    String::from_utf8(plain).context("无法解密数据。")
}

pub fn rsa_oaep_sha1_decrypt(private_key: &RsaPrivateKey, cipher_b64: &str) -> Result<String> {
    let cipher = BASE64.decode(cipher_b64).context("配对响应无效。")?;
    let plain = private_key
        .decrypt(Oaep::new::<sha1::Sha1>(), &cipher)
        .context("配对响应无效。")?;
    String::from_utf8(plain).context("配对响应无效。")
}

pub fn encode_ws_frame(json_text: &str) -> Result<String> {
    if json_text.len() > MAX_MESSAGE_BYTES {
        bail!("歌单数据过大。");
    }
    if json_text.len() <= 1024 {
        return Ok(json_text.to_string());
    }
    let mut encoder = GzEncoder::new(Vec::new(), Compression::default());
    encoder
        .write_all(json_text.as_bytes())
        .context("无法压缩同步数据。")?;
    let compressed = encoder.finish().context("无法压缩同步数据。")?;
    Ok(format!("cg_{}", BASE64.encode(compressed)))
}

pub fn decode_ws_frame(frame: &str) -> Result<String> {
    if frame.len() > MAX_MESSAGE_BYTES {
        bail!("歌单数据过大。");
    }
    if !frame.starts_with("cg_") {
        return Ok(frame.to_string());
    }
    let compressed = BASE64.decode(&frame[3..]).context("无法解码同步数据。")?;
    let mut decompressed = Vec::new();
    GzDecoder::new(compressed.as_slice())
        .take((MAX_MESSAGE_BYTES + 1) as u64)
        .read_to_end(&mut decompressed)
        .context("无法解压同步数据。")?;
    if decompressed.len() > MAX_MESSAGE_BYTES {
        bail!("解压后的歌单数据过大。");
    }
    String::from_utf8(decompressed).context("无法解析洛雪同步数据，请确认服务器版本。")
}

pub fn pair_device(
    raw_address: &str,
    code: &str,
    existing: Option<&LxSyncDevice>,
    allow_http_loopback: bool,
) -> Result<LxSyncDevice> {
    let base = normalize_sync_address(raw_address, allow_http_loopback)?;
    if http_get(&format!("{base}/hello"), &[])? != LX_HELLO {
        bail!("此地址没有返回支持的洛雪同步协议。");
    }
    let id_reply = http_get(&format!("{base}/id"), &[])?;
    let server_id = id_reply
        .strip_prefix(ID_PREFIX)
        .filter(|id| !id.trim().is_empty() && id.chars().count() <= 256)
        .ok_or_else(|| anyhow!("无法确认洛雪同步服务器身份。"))?
        .to_string();

    let code = code.trim();
    if code.is_empty() {
        if let Some(device) = existing {
            if device.server_id == server_id && device.address.trim_end_matches('/') == base {
                let message = format!("{AUTH_PREFIX}{DEVICE_LABEL}");
                let m = aes_ecb_encrypt(&message, &device.secret)?;
                let reply = http_get(
                    &format!("{base}/ah"),
                    &[("i", &device.client_id), ("m", &m)],
                )?;
                if aes_ecb_decrypt(&reply, &device.secret)? != LX_HELLO {
                    bail!("已配对设备无法验证，请重新配对。");
                }
                return Ok(device.clone());
            }
        }
        bail!("请输入洛雪同步连接码。");
    }
    if code.chars().count() > 1024 {
        bail!("连接码过长。");
    }

    let md5_hex_code = md5_hex(code);
    let code_key = BASE64.encode(&md5_hex_code.as_bytes()[..16]);
    let mut rng = CryptoRngBridge;
    let private_key = RsaPrivateKey::new(&mut rng, 2048).context("无法生成配对密钥。")?;
    let public_der = private_key
        .to_public_key()
        .to_public_key_der()
        .context("无法导出配对公钥。")?;
    let public_key = BASE64.encode(public_der.as_bytes());
    let device_message = format!("{AUTH_PREFIX}\n{public_key}\n{DEVICE_LABEL}");
    let m = aes_ecb_encrypt(&device_message, &code_key)?;
    let response = http_get(&format!("{base}/ah"), &[("m", &m)])?;
    let plain = rsa_oaep_sha1_decrypt(&private_key, &response)?;
    let info: Value = serde_json::from_str(&plain).context("配对响应无效。")?;
    let client_id = info
        .get("clientId")
        .and_then(Value::as_str)
        .filter(|id| !id.trim().is_empty() && id.chars().count() <= 256)
        .context("配对响应缺少设备 ID。")?;
    let key = info
        .get("key")
        .and_then(Value::as_str)
        .context("配对响应缺少设备密钥。")?;
    if BASE64.decode(key).map(|bytes| bytes.len()) != Ok(16) {
        bail!("配对响应中的设备密钥无效。");
    }
    let server_name = info
        .get("serverName")
        .and_then(Value::as_str)
        .map(|name| take_chars(name, 140))
        .unwrap_or_default();
    Ok(LxSyncDevice {
        address: base,
        server_id,
        client_id: client_id.to_string(),
        secret: key.to_string(),
        server_name,
    })
}

pub struct SyncDeviceStore {
    root_dir: PathBuf,
}

impl SyncDeviceStore {
    pub fn default_store() -> Self {
        Self::new(super::store::data_root())
    }

    pub fn new(root_dir: PathBuf) -> Self {
        Self { root_dir }
    }

    fn dir(&self) -> PathBuf {
        self.root_dir.join("sync")
    }

    fn path(&self) -> PathBuf {
        self.dir().join("device.dpapi")
    }

    pub fn load(&self) -> Option<LxSyncDevice> {
        let bytes = std::fs::read(self.path()).ok()?;
        if bytes.len() as u64 > MAX_DEVICE_FILE_BYTES {
            return None;
        }
        let plain = dpapi(&bytes, false).ok()?;
        serde_json::from_slice(&plain).ok()
    }

    pub fn save(&self, device: &LxSyncDevice) -> Result<()> {
        let dir = self.dir();
        std::fs::create_dir_all(&dir)
            .with_context(|| format!("create sync dir {}", dir.display()))?;
        let encoded = serde_json::to_vec(device).context("serialize sync device")?;
        let protected = dpapi(&encoded, true)?;
        let path = self.path();
        let tmp = dir.join("device.dpapi.tmp");
        std::fs::write(&tmp, protected).with_context(|| format!("write {}", tmp.display()))?;
        std::fs::rename(&tmp, &path).with_context(|| format!("replace {}", path.display()))?;
        Ok(())
    }

    pub fn clear(&self) -> Result<()> {
        let path = self.path();
        match std::fs::remove_file(&path) {
            Ok(()) => Ok(()),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(err) => Err(err).with_context(|| format!("remove {}", path.display())),
        }
    }
}

pub fn to_lx_track_row(track: &Track) -> Option<Value> {
    let source = track.source;
    if !matches!(
            source,
            MusicSource::Wy | MusicSource::Tx | MusicSource::Kw | MusicSource::Kg | MusicSource::Mg
        )
        || track.songmid.trim().is_empty()
        || track.songmid.chars().count() > 512
        || track.title.trim().is_empty()
        || track.title.chars().count() > 512
    {
        return None;
    }
    let song_id = track.songmid.as_str();
    let id = match source {
        MusicSource::Kg => {
            let hash = track
                .hash
                .as_deref()
                .filter(|hash| !hash.trim().is_empty() && hash.chars().count() <= 128)?;
            format!("{song_id}_{hash}")
        }
        _ => format!("{}_{song_id}", source.code()),
    };

    let music_info = track.to_lx_music_info_json();
    let source_meta = music_info.get("meta")?;
    let mut meta = serde_json::Map::new();
    let safe_number = song_id
        .parse::<i64>()
        .ok()
        .filter(|number| (0..=9_007_199_254_740_991).contains(number) && number.to_string() == song_id);
    match safe_number {
        Some(number) if source == MusicSource::Wy => {
            meta.insert("songId".into(), json!(number));
        }
        _ => {
            meta.insert("songId".into(), Value::String(song_id.to_string()));
        }
    }
    meta.insert(
        "albumName".into(),
        Value::String(take_chars(&track.album, 512)),
    );
    meta.insert(
        "picUrl".into(),
        picture_url(track.cover_url.as_deref())
            .map(Value::String)
            .unwrap_or(Value::Null),
    );
    if let Some(album_id) = &track.album_id {
        meta.insert(
            "albumId".into(),
            Value::String(take_chars(album_id, 512)),
        );
    }
    let qualitys: Vec<Value> = source_meta
        .get("qualitys")
        .and_then(Value::as_array)
        .map(|items| items.iter().take(16).cloned().collect())
        .unwrap_or_default();
    let supported_keys: Vec<&str> = qualitys
        .iter()
        .filter_map(|quality| quality.get("type").and_then(Value::as_str))
        .collect();
    let mut filtered_qualitys = serde_json::Map::new();
    if let Some(original) = source_meta.get("_qualitys").and_then(Value::as_object) {
        for (key, value) in original {
            if supported_keys.contains(&key.as_str()) {
                filtered_qualitys.insert(key.clone(), value.clone());
            }
        }
    }
    meta.insert("qualitys".into(), Value::Array(qualitys));
    meta.insert("_qualitys".into(), Value::Object(filtered_qualitys));
    match source {
        MusicSource::Tx => {
            if let Some(value) = &track.str_media_mid {
                meta.insert(
                    "strMediaMid".into(),
                    Value::String(take_chars(value, 512)),
                );
            }
            if let Some(value) = &track.album_mid {
                meta.insert("albumMid".into(), Value::String(take_chars(value, 512)));
            }
            if let Some(value) = track.song_id.as_deref().and_then(|v| v.parse::<i64>().ok()) {
                meta.insert("id".into(), json!(value));
            }
        }
        MusicSource::Kg => {
            meta.insert("hash".into(), Value::String(track.hash.clone()?));
        }
        MusicSource::Mg => {
            meta.insert("copyrightId".into(), Value::String(song_id.to_string()));
        }
        _ => {}
    }

    let interval = if track.duration_ms > 0 {
        Value::String(track.formatted_duration())
    } else {
        Value::Null
    };
    Some(json!({
        "id": id,
        "name": track.title.as_str(),
        "singer": take_chars(&track.artist, 512),
        "source": source.code(),
        "interval": interval,
        "meta": Value::Object(meta),
    }))
}

pub fn from_lx_track_row(row: &Value) -> Option<Track> {
    let source = match row.get("source").and_then(Value::as_str)? {
        "wy" => MusicSource::Wy,
        "tx" => MusicSource::Tx,
        "kw" => MusicSource::Kw,
        "kg" => MusicSource::Kg,
        "mg" => MusicSource::Mg,
        _ => return None,
    };
    let meta = row.get("meta")?.as_object()?;
    let id = row
        .get("id")
        .and_then(Value::as_str)
        .filter(|value| (1..=512).contains(&value.chars().count()))?
        .to_string();
    let song_id = scalar(meta.get("songId"))
        .filter(|value| (1..=512).contains(&value.chars().count()))?;
    let title = row
        .get("name")
        .and_then(Value::as_str)
        .filter(|value| (1..=512).contains(&value.chars().count()))?
        .to_string();
    let duration_ms = row
        .get("interval")
        .and_then(Value::as_str)
        .map(parse_interval_ms)
        .unwrap_or(0);
    let qualities = meta
        .get("qualitys")
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .take(16)
                .filter_map(|element| {
                    let kind = element
                        .get("type")
                        .and_then(Value::as_str)
                        .map(|kind| take_chars(kind, 32))
                        .filter(|kind| !kind.trim().is_empty())?;
                    Some(QualityInfo {
                        kind,
                        size: scalar(element.get("size"))
                            .map(|size| take_chars(&size, 64))
                            .unwrap_or_default(),
                        hash: element
                            .get("hash")
                            .and_then(Value::as_str)
                            .map(|hash| take_chars(hash, 128)),
                    })
                })
                .collect()
        })
        .unwrap_or_default();
    Some(Track {
        id,
        title,
        artist: row
            .get("singer")
            .and_then(Value::as_str)
            .map(|value| take_chars(value, 512))
            .unwrap_or_default(),
        album: meta
            .get("albumName")
            .and_then(Value::as_str)
            .map(|value| take_chars(value, 512))
            .unwrap_or_default(),
        source,
        duration_ms,
        songmid: song_id,
        cover_url: picture_url(meta.get("picUrl").and_then(Value::as_str)),
        album_id: scalar(meta.get("albumId")).map(|value| take_chars(&value, 512)),
        album_mid: meta
            .get("albumMid")
            .and_then(Value::as_str)
            .map(|value| take_chars(value, 512)),
        hash: meta
            .get("hash")
            .and_then(Value::as_str)
            .map(|value| take_chars(value, 128)),
        str_media_mid: meta
            .get("strMediaMid")
            .and_then(Value::as_str)
            .map(|value| take_chars(value, 512)),
        song_id: scalar(meta.get("id")).map(|value| take_chars(&value, 512)),
        qualities,
        ..Track::default()
    })
}

pub fn parse_lx_snapshot(value: &Value) -> Result<LxSnapshot> {
    let snapshot = value
        .as_object()
        .context("服务器响应缺少有效的歌单字段。")?;
    let default_list = tracks_from_rows(snapshot_rows(snapshot, "defaultList")?)?;
    let love_list = tracks_from_rows(snapshot_rows(snapshot, "loveList")?)?;
    let mut user_lists = Vec::new();
    for row in snapshot_rows(snapshot, "userList")? {
        let item = row
            .as_object()
            .context("服务器返回了不支持的歌单格式。")?;
        let id = item
            .get("id")
            .and_then(Value::as_str)
            .filter(|id| !id.trim().is_empty() && id.chars().count() <= 256 && *id != "temp")
            .context("服务器歌单缺少有效的 ID。")?;
        let raw_name = item.get("name").and_then(Value::as_str).unwrap_or("");
        let name = take_chars(raw_name, 140);
        let name = if name.trim().is_empty() {
            "未命名歌单".to_string()
        } else {
            name
        };
        let tracks = tracks_from_rows(snapshot_rows(item, "list")?)?;
        user_lists.push(PlaylistRecord {
            id: id.to_string(),
            name,
            created_at_ms: now_ms(),
            tracks,
        });
    }
    Ok(LxSnapshot {
        default_list,
        love_list,
        user_lists,
    })
}

pub fn merge_snapshot_into_library(
    snapshot: &LxSnapshot,
    favorites: &mut Vec<Track>,
    playlists: &mut Vec<PlaylistRecord>,
) -> (usize, usize) {
    let mut added_favorites = 0;
    for track in &snapshot.love_list {
        if !favorites.iter().any(|existing| existing.id == track.id) {
            favorites.push(track.clone());
            added_favorites += 1;
        }
    }
    let mut merged_playlists = 0;
    for cloud in &snapshot.user_lists {
        if let Some(existing) = playlists
            .iter_mut()
            .find(|playlist| playlist.id == cloud.id || playlist.name == cloud.name)
        {
            let mut changed = false;
            for track in &cloud.tracks {
                if !existing.tracks.iter().any(|t| t.id == track.id) {
                    existing.tracks.push(track.clone());
                    changed = true;
                }
            }
            if changed {
                merged_playlists += 1;
            }
        } else {
            playlists.push(cloud.clone());
            merged_playlists += 1;
        }
    }
    (added_favorites, merged_playlists)
}

pub fn pull_cloud_snapshot(device: &LxSyncDevice) -> Result<LxSnapshot> {
    pull_cloud_snapshot_with(device, false)
}

pub fn push_favorite_delta(device: &LxSyncDevice, track: &Track, added: bool) -> Result<()> {
    push_favorite_delta_with(device, track, added, false)
}

fn pull_cloud_snapshot_with(device: &LxSyncDevice, allow_http_loopback: bool) -> Result<LxSnapshot> {
    let session = SyncSession::open(device, allow_http_loopback)?;
    parse_lx_snapshot(&session.snapshot)
}

fn push_favorite_delta_with(
    device: &LxSyncDevice,
    track: &Track,
    added: bool,
    allow_http_loopback: bool,
) -> Result<()> {
    let row = to_lx_track_row(track).context("仅支持同步在线歌曲。")?;
    let track_id = row
        .get("id")
        .and_then(Value::as_str)
        .context("歌曲信息无效。")?
        .to_string();
    let action = if added {
        json!({
            "action": "list_music_add",
            "data": {"id": "love", "musicInfos": [row], "addMusicLocationType": "top"}
        })
    } else {
        json!({
            "action": "list_music_remove",
            "data": {"listId": "love", "ids": [track_id]}
        })
    };
    push_sync_action(device, action, allow_http_loopback)
}

fn http_get(url: &str, headers: &[(&str, &str)]) -> Result<String> {
    let client = reqwest::blocking::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .connect_timeout(Duration::from_secs(8))
        .timeout(Duration::from_secs(20))
        .build()
        .context("无法创建同步 HTTP 客户端。")?;
    let mut request = client.get(url);
    for (name, value) in headers {
        request = request.header(*name, *value);
    }
    let response = request
        .send()
        .map_err(|err| anyhow!("无法连接同步服务：{err}"))?;
    let status = response.status();
    match status.as_u16() {
        401 => bail!("验证失败，请检查连接码或重新配对。"),
        403 => bail!("服务器暂时拒绝连接，请稍后重试。"),
        404 => bail!("同步地址不存在，请检查反代路径。"),
        code if !status.is_success() => bail!("同步服务 HTTP {code}。"),
        _ => {}
    }
    let mut body = Vec::new();
    response
        .take((MAX_HTTP_BYTES + 1) as u64)
        .read_to_end(&mut body)
        .context("无法读取同步服务响应。")?;
    if body.len() > MAX_HTTP_BYTES {
        bail!("同步服务响应过大。");
    }
    String::from_utf8(body).context("同步服务返回了无效内容。")
}

fn aes_key(key_b64: &str) -> Result<[u8; 16]> {
    let raw = BASE64.decode(key_b64).context("无效的 AES 密钥。")?;
    raw.try_into().map_err(|_| anyhow!("无效的 AES 密钥。"))
}

/// Bridges `rand` 0.9 to the `rand_core` 0.6 traits required by `rsa`.
struct CryptoRngBridge;

impl rsa::rand_core::RngCore for CryptoRngBridge {
    fn next_u32(&mut self) -> u32 {
        rand::RngCore::next_u32(&mut rand::rng())
    }

    fn next_u64(&mut self) -> u64 {
        rand::RngCore::next_u64(&mut rand::rng())
    }

    fn fill_bytes(&mut self, dest: &mut [u8]) {
        rand::RngCore::fill_bytes(&mut rand::rng(), dest);
    }

    fn try_fill_bytes(&mut self, dest: &mut [u8]) -> Result<(), rsa::rand_core::Error> {
        rand::RngCore::fill_bytes(&mut rand::rng(), dest);
        Ok(())
    }
}

impl rsa::rand_core::CryptoRng for CryptoRngBridge {}

fn md5_hex(value: &str) -> String {
    Md5::digest(value.as_bytes())
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

fn take_chars(value: &str, max: usize) -> String {
    value.chars().take(max).collect()
}

fn scalar(value: Option<&Value>) -> Option<String> {
    match value? {
        Value::String(text) => Some(text.clone()),
        Value::Number(number) => Some(number.to_string()),
        Value::Bool(flag) => Some(flag.to_string()),
        _ => None,
    }
}

fn int_value(value: &Value) -> Option<i64> {
    match value {
        Value::Number(number) => number.as_i64(),
        Value::String(text) => text.trim().parse().ok(),
        _ => None,
    }
}

fn picture_url(value: Option<&str>) -> Option<String> {
    let raw = value.filter(|raw| raw.len() <= 4096)?;
    let parsed = Url::parse(raw).ok()?;
    if !matches!(parsed.scheme(), "http" | "https") || !parsed.has_host() {
        return None;
    }
    if !parsed.username().is_empty() || parsed.password().is_some() {
        return None;
    }
    Some(parsed.to_string())
}

fn parse_interval_ms(raw: &str) -> u64 {
    let parts: Vec<u64> = raw
        .split(':')
        .map(|part| part.parse::<u64>().ok().filter(|part| *part <= 10000).unwrap_or(0))
        .collect();
    if !(2..=3).contains(&parts.len()) {
        return 0;
    }
    parts
        .iter()
        .fold(0u64, |acc, part| acc * 60 + part)
        * 1000
}

fn snapshot_rows<'a>(
    obj: &'a serde_json::Map<String, Value>,
    key: &str,
) -> Result<&'a Vec<Value>> {
    obj.get(key)
        .and_then(Value::as_array)
        .with_context(|| format!("服务器响应缺少有效的歌单字段（{key}）。"))
}

fn tracks_from_rows(rows: &[Value]) -> Result<Vec<Track>> {
    let mut tracks = Vec::new();
    for row in rows {
        let has_id = row.get("id").and_then(Value::as_str).is_some_and(|id| !id.is_empty());
        if !row.is_object() || !has_id {
            bail!("服务器歌单包含缺少 ID 的歌曲，不能安全使用。");
        }
        if let Some(track) = from_lx_track_row(row) {
            tracks.push(track);
        }
    }
    Ok(tracks)
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_millis() as u64)
}

fn dpapi(data: &[u8], encrypt: bool) -> Result<Vec<u8>> {
    let input = CRYPT_INTEGER_BLOB {
        cbData: data.len() as u32,
        pbData: data.as_ptr() as *mut u8,
    };
    let mut output = CRYPT_INTEGER_BLOB {
        cbData: 0,
        pbData: std::ptr::null_mut(),
    };
    let ok = unsafe {
        if encrypt {
            CryptProtectData(
                &input,
                std::ptr::null(),
                std::ptr::null(),
                std::ptr::null(),
                std::ptr::null(),
                CRYPTPROTECT_UI_FORBIDDEN,
                &mut output,
            )
        } else {
            CryptUnprotectData(
                &input,
                std::ptr::null_mut(),
                std::ptr::null(),
                std::ptr::null(),
                std::ptr::null(),
                CRYPTPROTECT_UI_FORBIDDEN,
                &mut output,
            )
        }
    };
    if ok == 0 {
        bail!("本机安全存储不可用。");
    }
    let result = if output.pbData.is_null() || output.cbData == 0 {
        Vec::new()
    } else {
        unsafe { std::slice::from_raw_parts(output.pbData, output.cbData as usize) }.to_vec()
    };
    if !output.pbData.is_null() {
        unsafe {
            LocalFree(output.pbData as _);
        }
    }
    Ok(result)
}

type SyncSocket = WebSocket<MaybeTlsStream<std::net::TcpStream>>;

fn encode_query(value: &str) -> String {
    percent_encoding::utf8_percent_encode(value, percent_encoding::NON_ALPHANUMERIC).to_string()
}

fn connect_sync_socket(device: &LxSyncDevice, allow_http_loopback: bool) -> Result<SyncSocket> {
    let base = normalize_sync_address(&device.address, allow_http_loopback)?;
    let ws_base = if let Some(rest) = base.strip_prefix("https://") {
        format!("wss://{rest}")
    } else if let Some(rest) = base.strip_prefix("http://") {
        format!("ws://{rest}")
    } else {
        bail!("请输入完整的 HTTPS 地址。");
    };
    let token = aes_ecb_encrypt("lx-music connect", &device.secret)?;
    let url = format!(
        "{ws_base}/socket?i={}&t={}",
        encode_query(&device.client_id),
        encode_query(&token)
    );
    let (socket, _) = tungstenite::connect(url.as_str())
        .map_err(|err| anyhow!("无法建立同步连接：{err}"))?;
    Ok(socket)
}

enum Incoming {
    Reply {
        name: String,
        ok: bool,
    },
    Request {
        name: String,
        op: Option<String>,
        data: Vec<Value>,
    },
}

fn parse_incoming(text: &str) -> Result<Option<Incoming>> {
    // v2.1.2 also emits a text heartbeat for previously registered mobile devices.
    if text == "ping" {
        return Ok(None);
    }
    let decoded = decode_ws_frame(text)?;
    let request: Value =
        serde_json::from_str(&decoded).context("无法解析洛雪同步数据，请确认服务器版本。")?;
    let Some(object) = request.as_object() else {
        return Ok(None);
    };
    let Some(name) = object
        .get("name")
        .and_then(Value::as_str)
        .filter(|name| name.len() <= 256)
    else {
        return Ok(None);
    };
    let path: Vec<Value> = match object.get("path") {
        Some(Value::Array(items)) => items.clone(),
        _ => Vec::new(),
    };
    if path.is_empty() {
        let ok = matches!(object.get("error"), None | Some(Value::Null));
        return Ok(Some(Incoming::Reply {
            name: name.to_string(),
            ok,
        }));
    }
    let op = if path.len() == 1 {
        scalar(Some(&path[0]))
    } else {
        None
    };
    let data: Vec<Value> = match object.get("data") {
        Some(Value::Array(items)) => items.clone(),
        _ => Vec::new(),
    };
    Ok(Some(Incoming::Request {
        name: name.to_string(),
        op,
        data,
    }))
}

fn empty_snapshot_value() -> Value {
    json!({"defaultList": [], "loveList": [], "userList": []})
}

struct SyncSession {
    socket: SyncSocket,
    feature_accepted: bool,
    list_finished: bool,
    snapshot: Value,
}

impl SyncSession {
    fn open(device: &LxSyncDevice, allow_http_loopback: bool) -> Result<Self> {
        let socket = connect_sync_socket(device, allow_http_loopback)?;
        let mut session = Self {
            socket,
            feature_accepted: false,
            list_finished: false,
            snapshot: empty_snapshot_value(),
        };
        session.handshake()?;
        Ok(session)
    }

    fn read_incoming(&mut self) -> Result<Option<Incoming>> {
        loop {
            let message = match self.socket.read() {
                Ok(message) => message,
                Err(
                    tungstenite::Error::ConnectionClosed
                    | tungstenite::Error::AlreadyClosed,
                ) => bail!("同步连接已关闭。"),
                Err(err) => return Err(anyhow!("同步连接失败：{err}")),
            };
            match message {
                Message::Text(text) => {
                    if let Some(incoming) = parse_incoming(&text)? {
                        return Ok(Some(incoming));
                    }
                }
                Message::Close(_) => bail!("同步连接已关闭。"),
                _ => {}
            }
        }
    }

    fn send_json(&mut self, value: &Value) -> Result<()> {
        let text = serde_json::to_string(value).context("无法编码同步消息。")?;
        let frame = encode_ws_frame(&text)?;
        self.socket
            .send(Message::Text(frame))
            .context("同步连接已断开。")?;
        Ok(())
    }

    fn send_success(&mut self, name: &str, data: Value) -> Result<()> {
        self.send_json(&json!({"name": name, "error": Value::Null, "data": data}))
    }

    fn send_failure(&mut self, name: &str) -> Result<()> {
        self.send_json(&json!({"name": name, "error": "Unsupported LX playlist operation"}))
    }

    /// Handles one server RPC; returns `true` once the list protocol has finished.
    fn handle_request(&mut self, name: &str, op: &str, data: &[Value]) -> Result<bool> {
        let result = match op {
            "getEnabledFeatures" => {
                let kind = data.first().and_then(Value::as_str);
                let versions = data.get(1).and_then(Value::as_object);
                let list_version = versions
                    .and_then(|versions| versions.get("list"))
                    .and_then(int_value);
                self.feature_accepted = kind == Some("server") && list_version == Some(1);
                if self.feature_accepted {
                    json!({"list": {"skipSnapshot": true}})
                } else {
                    json!({})
                }
            }
            // Always present an empty client on handshake: the official server then sends
            // its data without changing song lists.
            "list_sync_get_list_data" => empty_snapshot_value(),
            "list_sync_get_md5" => Value::String(md5_hex(EMPTY_SNAPSHOT_JSON)),
            "list_sync_get_sync_mode" => Value::String("cancel".to_string()),
            "list_sync_set_list_data" => {
                let snapshot = data
                    .first()
                    .filter(|value| value.is_object())
                    .context("同步服务返回的数据格式不正确。")?;
                self.snapshot = snapshot.clone();
                Value::Null
            }
            "list_sync_finished" => {
                self.list_finished = true;
                Value::Null
            }
            "onListSyncAction" | "finished" => Value::Null,
            _ => {
                self.send_failure(name)?;
                return Ok(false);
            }
        };
        self.send_success(name, result)?;
        if op == "finished" {
            if self.feature_accepted && self.list_finished {
                return Ok(true);
            }
            bail!("服务器没有完成歌单协议协商。");
        }
        Ok(false)
    }

    fn handshake(&mut self) -> Result<()> {
        loop {
            let Some(Incoming::Request { name, op, data }) = self.read_incoming()? else {
                continue;
            };
            match op {
                Some(op) if self.handle_request(&name, &op, &data)? => return Ok(()),
                Some(_) => {}
                None => self.send_failure(&name)?,
            }
        }
    }
}

fn push_sync_action(device: &LxSyncDevice, action: Value, allow_http_loopback: bool) -> Result<()> {
    let mut session = SyncSession::open(device, allow_http_loopback)?;
    let name = format!("onListSyncAction__{}", uuid::Uuid::new_v4());
    session.send_json(&json!({
        "name": name,
        "path": ["onListSyncAction"],
        "data": [action],
    }))?;
    loop {
        let Some(incoming) = session.read_incoming()? else {
            continue;
        };
        match incoming {
            Incoming::Reply { name: reply_name, ok } if reply_name == name => {
                if ok {
                    return Ok(());
                }
                bail!("服务器没有确认本次修改。");
            }
            Incoming::Reply { .. } => {}
            Incoming::Request { name, op, data } => match op {
                Some(op) => {
                    session.handle_request(&name, &op, &data)?;
                }
                None => session.send_failure(&name)?,
            },
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rsa::pkcs8::DecodePublicKey;
    use rsa::RsaPublicKey;
    use std::collections::HashMap;
    use std::net::{TcpListener, TcpStream};
    use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
    use std::sync::{Arc, Mutex};
    use std::thread;

    static NEXT_ID: AtomicU64 = AtomicU64::new(0);

    fn temp_dir(label: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "lx_pure_rust_sync_{label}_{}_{}",
            std::process::id(),
            NEXT_ID.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    type Headers = HashMap<String, String>;

    fn read_http_request(stream: &mut TcpStream) -> Option<(String, Headers)> {
        let mut buf = Vec::new();
        let mut chunk = [0u8; 1024];
        loop {
            let read = stream.read(&mut chunk).ok()?;
            if read == 0 {
                break;
            }
            buf.extend_from_slice(&chunk[..read]);
            if buf.windows(4).any(|window| window == b"\r\n\r\n") {
                break;
            }
        }
        let text = String::from_utf8_lossy(&buf);
        let mut lines = text.split("\r\n");
        let path = lines.next()?.split_whitespace().nth(1)?.to_string();
        let mut headers = HashMap::new();
        for line in lines {
            if line.is_empty() {
                break;
            }
            if let Some((name, value)) = line.split_once(':') {
                headers.insert(name.trim().to_ascii_lowercase(), value.trim().to_string());
            }
        }
        Some((path, headers))
    }

    fn spawn_http_server<F>(handler: F) -> (String, Arc<AtomicBool>, thread::JoinHandle<()>)
    where
        F: Fn(&str, &Headers) -> String + Send + 'static,
    {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let port = listener.local_addr().unwrap().port();
        let stop = Arc::new(AtomicBool::new(false));
        let stop_thread = stop.clone();
        let handle = thread::spawn(move || {
            while !stop_thread.load(Ordering::Relaxed) {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        let _ = stream.set_nonblocking(false);
                        let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
                        if let Some((path, headers)) = read_http_request(&mut stream) {
                            let body = handler(&path, &headers);
                            let response = format!(
                                "HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                                body.len(),
                                body
                            );
                            let _ = stream.write_all(response.as_bytes());
                            let _ = stream.flush();
                        }
                    }
                    Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(5));
                    }
                    Err(_) => break,
                }
            }
        });
        (format!("http://127.0.0.1:{port}"), stop, handle)
    }

    #[test]
    fn normalize_address_enforces_https_and_strips_trailing_slashes() {
        assert_eq!(
            normalize_sync_address(" https://sync.example.com/ ", false).unwrap(),
            "https://sync.example.com"
        );
        assert_eq!(
            normalize_sync_address("https://sync.example.com/proxy///", false).unwrap(),
            "https://sync.example.com/proxy"
        );
        assert_eq!(
            normalize_sync_address("https://sync.example.com:8443/a/b/", false).unwrap(),
            "https://sync.example.com:8443/a/b"
        );
        assert!(normalize_sync_address("http://sync.example.com", false).is_err());
        assert!(normalize_sync_address("http://sync.example.com", true).is_err());
        assert_eq!(
            normalize_sync_address("http://127.0.0.1:8080/", true).unwrap(),
            "http://127.0.0.1:8080"
        );
        assert_eq!(
            normalize_sync_address("http://localhost:8080", true).unwrap(),
            "http://localhost:8080"
        );
        assert_eq!(
            normalize_sync_address("http://[::1]:8080/", true).unwrap(),
            "http://[::1]:8080"
        );
        assert!(normalize_sync_address("https://user:pass@sync.example.com", false).is_err());
        assert!(normalize_sync_address("https://sync.example.com?a=1", false).is_err());
        assert!(normalize_sync_address("https://sync.example.com#frag", false).is_err());
        assert!(normalize_sync_address("ftp://sync.example.com", false).is_err());
        assert!(normalize_sync_address("not a url", false).is_err());
    }

    #[test]
    fn aes_128_ecb_round_trip_with_pkcs7() {
        let key = BASE64.encode([7u8; 16]);
        let plain = "lx-music auth::轻雪音乐 Desktop";
        let encrypted = aes_ecb_encrypt(plain, &key).unwrap();
        assert_ne!(encrypted, plain);
        assert_eq!(aes_ecb_decrypt(&encrypted, &key).unwrap(), plain);
        // PKCS#7 pads a 16-byte-aligned plaintext with a full extra block.
        let aligned = "0123456789abcdef";
        let encrypted_aligned = aes_ecb_encrypt(aligned, &key).unwrap();
        assert_eq!(BASE64.decode(&encrypted_aligned).unwrap().len(), 32);
        assert_eq!(aes_ecb_decrypt(&encrypted_aligned, &key).unwrap(), aligned);
        assert!(aes_ecb_decrypt("not base64!", &key).is_err());
        assert!(aes_ecb_encrypt(plain, &BASE64.encode([1u8; 8])).is_err());
    }

    #[test]
    fn rsa_oaep_sha1_round_trip() {
        let mut rng = CryptoRngBridge;
        let key = RsaPrivateKey::new(&mut rng, 2048).unwrap();
        let public = key.to_public_key();
        let message = "lx-music auth::\n{\"clientId\":\"c1\"}\n轻雪音乐 Desktop";
        let cipher = public
            .encrypt(&mut rng, Oaep::new::<sha1::Sha1>(), message.as_bytes())
            .unwrap();
        let encrypted = BASE64.encode(cipher);
        assert_eq!(rsa_oaep_sha1_decrypt(&key, &encrypted).unwrap(), message);
        assert!(rsa_oaep_sha1_decrypt(&key, "not base64!").is_err());
    }

    #[test]
    fn cg_gzip_frame_round_trip() {
        let short = r#"{"name":"finished"}"#;
        assert_eq!(encode_ws_frame(short).unwrap(), short);
        assert_eq!(decode_ws_frame(short).unwrap(), short);

        let long = format!(r#"{{"data":"{}"}}"#, "歌单".repeat(400));
        let frame = encode_ws_frame(&long).unwrap();
        assert!(frame.starts_with("cg_"));
        assert_eq!(decode_ws_frame(&frame).unwrap(), long);

        assert!(decode_ws_frame("cg_!!!!").is_err());
        let mut encoder = GzEncoder::new(Vec::new(), Compression::default());
        encoder
            .write_all(&vec![b'a'; MAX_MESSAGE_BYTES + 1])
            .unwrap();
        let oversized = format!("cg_{}", BASE64.encode(encoder.finish().unwrap()));
        assert!(decode_ws_frame(&oversized).is_err());
    }

    #[test]
    fn pairing_round_trip_and_reauth_over_loopback_http() {
        let code = "123456";
        let md5_hex_code = md5_hex(code);
        let code_key = BASE64.encode(&md5_hex_code.as_bytes()[..16]);
        let secret = BASE64.encode([9u8; 16]);
        let secret_for_server = secret.clone();
        let (base, stop, handle) = spawn_http_server(move |path, headers| match path {
            "/hello" => LX_HELLO.to_string(),
            "/id" => format!("{ID_PREFIX}server-1"),
            "/ah" => {
                let m = headers.get("m").expect("missing m header");
                let plain = aes_ecb_decrypt(m, &code_key).expect("decrypt pairing request");
                let parts: Vec<&str> = plain.split('\n').collect();
                assert_eq!(parts.len(), 3);
                assert_eq!(parts[0], AUTH_PREFIX);
                assert_eq!(parts[2], DEVICE_LABEL);
                let der = BASE64.decode(parts[1]).unwrap();
                let public = RsaPublicKey::from_public_key_der(&der).unwrap();
                let mut rng = CryptoRngBridge;
                let info = json!({
                    "clientId": "client-1",
                    "key": secret_for_server.clone(),
                    "serverName": "我的同步服"
                });
                let cipher = public
                    .encrypt(&mut rng, Oaep::new::<sha1::Sha1>(), info.to_string().as_bytes())
                    .unwrap();
                BASE64.encode(cipher)
            }
            other => panic!("unexpected path {other}"),
        });

        let device = pair_device(&base, &format!(" {code} "), None, true).unwrap();
        assert_eq!(device.address, base);
        assert_eq!(device.server_id, "server-1");
        assert_eq!(device.client_id, "client-1");
        assert_eq!(device.secret, secret);
        assert_eq!(device.server_name, "我的同步服");

        let secret_for_reauth = device.secret.clone();
        let (base2, stop2, handle2) = spawn_http_server(move |path, headers| match path {
            "/hello" => LX_HELLO.to_string(),
            "/id" => format!("{ID_PREFIX}server-1"),
            "/ah" => {
                assert_eq!(headers.get("i").map(String::as_str), Some("client-1"));
                let m = headers.get("m").unwrap();
                let plain = aes_ecb_decrypt(m, &secret_for_reauth).unwrap();
                assert_eq!(plain, format!("{AUTH_PREFIX}{DEVICE_LABEL}"));
                aes_ecb_encrypt(LX_HELLO, &secret_for_reauth).unwrap()
            }
            _ => String::new(),
        });
        let existing = LxSyncDevice {
            address: base2.clone(),
            ..device.clone()
        };
        let reauthed = pair_device(&base2, "   ", Some(&existing), true).unwrap();
        assert_eq!(reauthed, existing);
        assert!(pair_device(&base2, "", None, true).is_err());

        stop.store(true, Ordering::Relaxed);
        stop2.store(true, Ordering::Relaxed);
        handle.join().unwrap();
        handle2.join().unwrap();
    }

    #[test]
    fn dpapi_device_store_round_trip_and_clear() {
        let dir = temp_dir("device");
        let store = SyncDeviceStore::new(dir.clone());
        let device = LxSyncDevice {
            address: "https://sync.example.com".into(),
            server_id: "server-1".into(),
            client_id: "client-1".into(),
            secret: BASE64.encode([3u8; 16]),
            server_name: "Home Sync".into(),
        };
        assert_eq!(store.load(), None);

        store.save(&device).unwrap();
        let path = dir.join("sync").join("device.dpapi");
        assert!(path.is_file());
        assert!(!dir.join("sync").join("device.dpapi.tmp").exists());
        let raw = std::fs::read(&path).unwrap();
        assert!(!raw.windows(device.secret.len()).any(|w| w == device.secret.as_bytes()));
        assert!(!raw.windows("Home Sync".len()).any(|w| w == b"Home Sync"));
        assert_eq!(store.load(), Some(device.clone()));

        store.save(&device).unwrap();
        assert_eq!(store.load(), Some(device));
        store.clear().unwrap();
        assert_eq!(store.load(), None);
        store.clear().unwrap();

        std::fs::create_dir_all(dir.join("sync")).unwrap();
        std::fs::write(path, b"garbage").unwrap();
        assert_eq!(store.load(), None);
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn sample_wy_track() -> Track {
        Track {
            id: "wy_186016".into(),
            title: "晴天".into(),
            artist: "周杰伦".into(),
            album: "叶惠美".into(),
            source: MusicSource::Wy,
            duration_ms: 269_000,
            songmid: "186016".into(),
            cover_url: Some("https://p1.music.126.net/cover.jpg".into()),
            album_id: Some("42".into()),
            qualities: vec![
                QualityInfo {
                    kind: "320k".into(),
                    size: "10MB".into(),
                    hash: None,
                },
                QualityInfo {
                    kind: "flac".into(),
                    size: "30MB".into(),
                    hash: Some("abc".into()),
                },
            ],
            ..Track::default()
        }
    }

    #[test]
    fn track_row_codec_round_trip_for_online_sources() {
        let track = sample_wy_track();
        let row = to_lx_track_row(&track).unwrap();
        assert_eq!(row["id"], "wy_186016");
        assert_eq!(row["name"], "晴天");
        assert_eq!(row["singer"], "周杰伦");
        assert_eq!(row["source"], "wy");
        assert_eq!(row["interval"], "04:29");
        assert_eq!(row["meta"]["songId"], 186016);
        assert_eq!(row["meta"]["albumName"], "叶惠美");
        assert_eq!(row["meta"]["picUrl"], "https://p1.music.126.net/cover.jpg");
        assert_eq!(row["meta"]["albumId"], "42");
        assert_eq!(row["meta"]["qualitys"].as_array().unwrap().len(), 2);
        assert!(row["meta"]["_qualitys"].get("flac").is_some());

        let parsed = from_lx_track_row(&row).unwrap();
        assert_eq!(parsed.id, "wy_186016");
        assert_eq!(parsed.title, "晴天");
        assert_eq!(parsed.artist, "周杰伦");
        assert_eq!(parsed.album, "叶惠美");
        assert_eq!(parsed.source, MusicSource::Wy);
        assert_eq!(parsed.songmid, "186016");
        assert_eq!(parsed.duration_ms, 269_000);
        assert_eq!(
            parsed.cover_url.as_deref(),
            Some("https://p1.music.126.net/cover.jpg")
        );
        assert_eq!(parsed.album_id.as_deref(), Some("42"));
        assert_eq!(parsed.qualities.len(), 2);
        assert_eq!(parsed.qualities[1].hash.as_deref(), Some("abc"));

        let mut kg = sample_wy_track();
        kg.source = MusicSource::Kg;
        kg.songmid = "kgmid".into();
        kg.hash = Some("ABCDEF".into());
        let row = to_lx_track_row(&kg).unwrap();
        assert_eq!(row["id"], "kgmid_ABCDEF");
        assert_eq!(row["meta"]["hash"], "ABCDEF");
        let back = from_lx_track_row(&row).unwrap();
        assert_eq!(back.source, MusicSource::Kg);
        assert_eq!(back.songmid, "kgmid");
        assert_eq!(back.hash.as_deref(), Some("ABCDEF"));
        kg.hash = None;
        assert!(to_lx_track_row(&kg).is_none());

        let mut tx = sample_wy_track();
        tx.source = MusicSource::Tx;
        tx.songmid = "qqmid".into();
        tx.str_media_mid = Some("media-mid".into());
        tx.album_mid = Some("album-mid".into());
        tx.song_id = Some("9988".into());
        let row = to_lx_track_row(&tx).unwrap();
        assert_eq!(row["id"], "tx_qqmid");
        assert_eq!(row["meta"]["songId"], "qqmid");
        assert_eq!(row["meta"]["strMediaMid"], "media-mid");
        assert_eq!(row["meta"]["albumMid"], "album-mid");
        assert_eq!(row["meta"]["id"], 9988);
        let back = from_lx_track_row(&row).unwrap();
        assert_eq!(back.str_media_mid.as_deref(), Some("media-mid"));
        assert_eq!(back.song_id.as_deref(), Some("9988"));

        // Downloaded/cached online tracks keep their cloud identity and still sync cleanly.
        let mut cached_online = sample_wy_track();
        cached_online.local_path = Some("D:/music/a.flac".into());
        assert!(to_lx_track_row(&cached_online).is_some());
        let mut local_source = sample_wy_track();
        local_source.source = MusicSource::Local;
        assert!(to_lx_track_row(&local_source).is_none());
        let mut blank_title = sample_wy_track();
        blank_title.title = "   ".into();
        assert!(to_lx_track_row(&blank_title).is_none());
    }

    fn lx_row(source: &str, songmid: &str, title: &str) -> Value {
        json!({
            "id": format!("{source}_{songmid}"),
            "name": title,
            "singer": "歌手",
            "source": source,
            "interval": "03:00",
            "meta": {"songId": songmid, "albumName": "专辑", "qualitys": [{"type": "320k", "size": "1MB"}]}
        })
    }

    #[test]
    fn parse_snapshot_and_merge_into_library() {
        let snapshot_json = json!({
            "defaultList": [lx_row("wy", "1", "默认歌曲")],
            "loveList": [lx_row("wy", "1", "默认歌曲"), lx_row("tx", "2", "收藏歌曲")],
            "userList": [
                {"id": "list-a", "name": "通勤", "list": [lx_row("wy", "1", "默认歌曲"), lx_row("wy", "3", "第三首")]},
                {"id": "list-b", "name": "  ", "list": []},
                {"id": "list-bad", "name": "坏来源", "list": [{"id": "local_1", "name": "本地", "source": "local", "meta": {"songId": "1"}}]}
            ]
        });
        let snapshot = parse_lx_snapshot(&snapshot_json).unwrap();
        assert_eq!(snapshot.default_list.len(), 1);
        assert_eq!(snapshot.love_list.len(), 2);
        assert_eq!(snapshot.user_lists.len(), 3);
        assert_eq!(snapshot.user_lists[0].id, "list-a");
        assert_eq!(snapshot.user_lists[0].tracks.len(), 2);
        assert_eq!(snapshot.user_lists[0].tracks[1].title, "第三首");
        assert_eq!(snapshot.user_lists[0].tracks[1].duration_ms, 180_000);
        assert_eq!(snapshot.user_lists[1].name, "未命名歌单");
        assert!(snapshot.user_lists[2].tracks.is_empty());

        let mut favorites = vec![from_lx_track_row(&lx_row("wy", "1", "默认歌曲")).unwrap()];
        let mut playlists = vec![PlaylistRecord {
            id: "local-pl".into(),
            name: "通勤".into(),
            created_at_ms: 1,
            tracks: vec![from_lx_track_row(&lx_row("wy", "1", "默认歌曲")).unwrap()],
        }];
        let (added_favorites, merged_playlists) =
            merge_snapshot_into_library(&snapshot, &mut favorites, &mut playlists);
        assert_eq!(added_favorites, 1);
        assert_eq!(favorites.len(), 2);
        assert!(favorites.iter().any(|track| track.title == "收藏歌曲"));
        assert_eq!(merged_playlists, 3);
        assert_eq!(playlists.len(), 3);
        let commute = playlists.iter().find(|playlist| playlist.id == "local-pl").unwrap();
        assert_eq!(commute.tracks.len(), 2);
        assert!(commute.tracks.iter().any(|track| track.title == "第三首"));
        assert!(playlists.iter().all(|playlist| playlist.id != "list-a"));

        // Merging the same snapshot again is a no-op.
        assert_eq!(
            merge_snapshot_into_library(&snapshot, &mut favorites, &mut playlists),
            (0, 0)
        );

        assert!(parse_lx_snapshot(&json!({"defaultList": [], "loveList": []})).is_err());
        assert!(
            parse_lx_snapshot(&json!({
                "defaultList": [{"name": "no id"}],
                "loveList": [],
                "userList": []
            }))
            .is_err()
        );
        assert!(
            parse_lx_snapshot(&json!({
                "defaultList": [],
                "loveList": [],
                "userList": [{"id": "temp", "name": "x", "list": []}]
            }))
            .is_err()
        );
    }

    fn send_server_request(ws: &mut WebSocket<TcpStream>, name: &str, op: &str, data: Value) {
        let body = json!({"name": name, "path": [op], "data": data});
        let frame = encode_ws_frame(&body.to_string()).unwrap();
        ws.send(Message::Text(frame)).unwrap();
    }

    fn read_client_reply(ws: &mut WebSocket<TcpStream>) -> Value {
        loop {
            let message = ws.read().unwrap();
            if let Message::Text(text) = message {
                return serde_json::from_str(&decode_ws_frame(&text).unwrap()).unwrap();
            }
        }
    }

    fn expect_reply(ws: &mut WebSocket<TcpStream>, name: &str, data: Value) {
        let reply = read_client_reply(ws);
        assert_eq!(reply["name"], name);
        assert!(reply["error"].is_null());
        assert_eq!(reply["data"], data);
    }

    fn serve_handshake(ws: &mut WebSocket<TcpStream>, snapshot: Value) {
        send_server_request(ws, "features", "getEnabledFeatures", json!(["server", {"list": 1}]));
        expect_reply(ws, "features", json!({"list": {"skipSnapshot": true}}));
        send_server_request(ws, "data", "list_sync_get_list_data", json!([]));
        expect_reply(ws, "data", empty_snapshot_value());
        send_server_request(ws, "md5", "list_sync_get_md5", json!([]));
        expect_reply(ws, "md5", Value::String(md5_hex(EMPTY_SNAPSHOT_JSON)));
        send_server_request(ws, "mode", "list_sync_get_sync_mode", json!([]));
        expect_reply(ws, "mode", json!("cancel"));
        send_server_request(ws, "set", "list_sync_set_list_data", json!([snapshot]));
        expect_reply(ws, "set", Value::Null);
        send_server_request(ws, "list-finished", "list_sync_finished", json!([]));
        expect_reply(ws, "list-finished", Value::Null);
        send_server_request(ws, "finished", "finished", json!([]));
        expect_reply(ws, "finished", Value::Null);
    }

    fn test_device(port: u16) -> LxSyncDevice {
        LxSyncDevice {
            address: format!("http://127.0.0.1:{port}"),
            server_id: "server-1".into(),
            client_id: "client-1".into(),
            secret: BASE64.encode([5u8; 16]),
            server_name: "测试同步服".into(),
        }
    }

    #[test]
    fn websocket_pull_handshake_and_query_token() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let seen_query: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(None));
        let seen_query_thread = seen_query.clone();
        let handle = thread::spawn(move || {
            let (stream, _) = listener.accept().unwrap();
            let mut ws = tungstenite::accept_hdr(
                stream,
                |request: &tungstenite::handshake::server::Request,
                 response: tungstenite::handshake::server::Response| {
                    assert_eq!(request.uri().path(), "/socket");
                    *seen_query_thread.lock().unwrap() = request.uri().query().map(str::to_string);
                    Ok(response)
                },
            )
            .unwrap();
            let snapshot = json!({
                "defaultList": [],
                "loveList": [lx_row("wy", "9", "云端收藏")],
                "userList": [{"id": "cloud-list", "name": "云端歌单", "list": [lx_row("tx", "10", "歌单歌曲")]}]
            });
            serve_handshake(&mut ws, snapshot);
        });

        let device = test_device(port);
        let snapshot = pull_cloud_snapshot_with(&device, true).unwrap();
        handle.join().unwrap();
        assert_eq!(snapshot.love_list.len(), 1);
        assert_eq!(snapshot.love_list[0].title, "云端收藏");
        assert_eq!(snapshot.user_lists.len(), 1);
        assert_eq!(snapshot.user_lists[0].id, "cloud-list");
        assert_eq!(snapshot.user_lists[0].tracks[0].title, "歌单歌曲");

        let query = seen_query.lock().unwrap().clone().unwrap();
        let params: HashMap<String, String> = url::form_urlencoded::parse(query.as_bytes())
            .into_owned()
            .collect();
        assert_eq!(params.get("i").map(String::as_str), Some("client-1"));
        let token = aes_ecb_encrypt("lx-music connect", &device.secret).unwrap();
        assert_eq!(params.get("t"), Some(&token));
    }

    #[test]
    fn websocket_push_favorite_delta_actions() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let actions: Arc<Mutex<Vec<Value>>> = Arc::new(Mutex::new(Vec::new()));
        let actions_thread = actions.clone();
        let handle = thread::spawn(move || {
            for _ in 0..2 {
                let (stream, _) = listener.accept().unwrap();
                let mut ws = tungstenite::accept(stream).unwrap();
                serve_handshake(&mut ws, empty_snapshot_value());
                let request = read_client_reply(&mut ws);
                let name = request["name"].as_str().unwrap().to_string();
                assert!(name.starts_with("onListSyncAction__"));
                assert_eq!(request["path"], json!(["onListSyncAction"]));
                actions_thread.lock().unwrap().push(request["data"][0].clone());
                let ack = json!({"name": name, "error": Value::Null, "data": Value::Null});
                ws.send(Message::Text(ack.to_string())).unwrap();
            }
        });

        let device = test_device(port);
        let track = sample_wy_track();
        push_favorite_delta_with(&device, &track, true, true).unwrap();
        push_favorite_delta_with(&device, &track, false, true).unwrap();
        handle.join().unwrap();

        let actions = actions.lock().unwrap();
        assert_eq!(actions.len(), 2);
        assert_eq!(actions[0]["action"], "list_music_add");
        assert_eq!(actions[0]["data"]["id"], "love");
        assert_eq!(actions[0]["data"]["musicInfos"][0]["id"], "wy_186016");
        assert_eq!(actions[0]["data"]["addMusicLocationType"], "top");
        assert_eq!(actions[1]["action"], "list_music_remove");
        assert_eq!(actions[1]["data"]["listId"], "love");
        assert_eq!(actions[1]["data"]["ids"], json!(["wy_186016"]));

        let mut local = sample_wy_track();
        local.local_path = Some("D:/music/a.flac".into());
        assert!(push_favorite_delta(&device, &local, true).is_err());
    }
}
