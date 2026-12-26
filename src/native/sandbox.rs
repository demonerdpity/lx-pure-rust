// QuickJS custom JS source sandbox bridge (`lxsandbox.dll`).

use anyhow::{Context, Result, anyhow, bail};
use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use libloading::Library;
use serde_json::{Map, Value, json};
use std::collections::HashMap;
use std::ffi::{CStr, CString, c_char, c_int, c_void};
use std::io::{Read, Write};
use std::sync::OnceLock;
use std::time::{Duration, Instant};

use aes::cipher::{BlockEncryptMut, KeyInit, KeyIvInit, block_padding::Pkcs7, generic_array::GenericArray};
use reqwest::blocking::{Client, Response, multipart::Form};
use reqwest::header::{CONTENT_TYPE, HeaderName, HeaderValue, LOCATION, USER_AGENT};
use rsa::pkcs8::DecodePublicKey;
use rsa::traits::PublicKeyParts;

use super::find_native_dll;
use crate::core::models::{AudioQuality, Track};

const PRELOAD: &str = include_str!("../../assets/user-api-preload.js");
const MAX_ZLIB_OUTPUT: usize = 8 * 1024 * 1024;
const MAX_REQUEST_BODY: usize = 2_000_000;
const MAX_RESPONSE_BODY: usize = 4_000_000;
const MAX_TIMER_COUNT: usize = 64;
const MAX_EVENTS: usize = 512;
const DEFAULT_REQUEST_TIMEOUT_MS: u64 = 10_000;
const INIT_HTTP_BUDGET: u32 = 10;
const SONG_HTTP_BUDGET: u32 = 15;
const EVENT_LOOP_TIMEOUT: Duration = Duration::from_secs(15);
const DEFAULT_USER_AGENT: &str = "LX-Pure-Desktop/0.4.6";

type LxqUtilFn = extern "C" fn(c_int, *const c_char, *mut c_char, c_int) -> c_int;
type LxqOpenFn = unsafe extern "C" fn(
    *const c_char,
    *const c_char,
    *const c_char,
    *const c_char,
    LxqUtilFn,
) -> *mut c_void;
type LxqCallFn = unsafe extern "C" fn(*mut c_void, *const c_char, *const c_char) -> c_int;
type LxqPumpFn = unsafe extern "C" fn(*mut c_void) -> c_int;
type LxqEventFn = unsafe extern "C" fn(*mut c_void) -> *const c_char;
type LxqPopFn = unsafe extern "C" fn(*mut c_void);
type LxqCloseFn = unsafe extern "C" fn(*mut c_void);

struct SandboxApi {
    _lib: Library,
    lxq_open: LxqOpenFn,
    lxq_call: LxqCallFn,
    lxq_pump: LxqPumpFn,
    lxq_event_action: LxqEventFn,
    lxq_event_data: LxqEventFn,
    lxq_pop: LxqPopFn,
    lxq_close: LxqCloseFn,
}

// Safety: C symbols are immutable function pointers backed by a process-lifetime DLL handle.
unsafe impl Send for SandboxApi {}
unsafe impl Sync for SandboxApi {}

static SANDBOX_API: OnceLock<Result<SandboxApi, String>> = OnceLock::new();

impl SandboxApi {
    fn global() -> Result<&'static SandboxApi> {
        let res = SANDBOX_API.get_or_init(|| Self::load().map_err(|e| format!("{e:#}")));
        match res {
            Ok(api) => Ok(api),
            Err(message) => bail!("{message}"),
        }
    }

    fn load() -> Result<Self> {
        let path = find_native_dll("lxsandbox.dll")?;
        unsafe {
            let lib = Library::new(&path)
                .with_context(|| format!("Failed to load {}", path.display()))?;
            Ok(Self {
                lxq_open: *lib.get(b"lxq_open\0")?,
                lxq_call: *lib.get(b"lxq_call\0")?,
                lxq_pump: *lib.get(b"lxq_pump\0")?,
                lxq_event_action: *lib.get(b"lxq_event_action\0")?,
                lxq_event_data: *lib.get(b"lxq_event_data\0")?,
                lxq_pop: *lib.get(b"lxq_pop\0")?,
                lxq_close: *lib.get(b"lxq_close\0")?,
                _lib: lib,
            })
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SourceInitInfo {
    pub sources: HashMap<String, Vec<String>>,
}

pub struct SandboxSession {
    api: &'static SandboxApi,
    handle: *mut c_void,
    timers: HashMap<u64, Instant>,
    http_remaining: u32,
}

impl SandboxSession {
    pub fn open(meta: [&str; 6], script: &str) -> Result<(Self, SourceInitInfo)> {
        let api = SandboxApi::global()?;
        let key = uuid::Uuid::new_v4().simple().to_string();
        let meta_fields: Vec<String> = meta
            .iter()
            .map(|field| field.chars().take(900).collect())
            .collect();
        let meta_json = serde_json::to_string(&meta_fields).context("serialize source metadata")?;

        let c_preload = CString::new(PRELOAD).context("invalid preload script")?;
        let c_meta = CString::new(meta_json).context("invalid source metadata")?;
        let c_script = CString::new(script).map_err(|_| anyhow!("音源脚本包含非法空字符"))?;
        let c_key = CString::new(key).context("invalid session key")?;

        let handle = unsafe {
            (api.lxq_open)(
                c_preload.as_ptr(),
                c_meta.as_ptr(),
                c_script.as_ptr(),
                c_key.as_ptr(),
                lxq_util_callback as LxqUtilFn,
            )
        };
        if handle.is_null() {
            bail!("音源脚本未能初始化");
        }

        let mut session = Self {
            api,
            handle,
            timers: HashMap::new(),
            http_remaining: INIT_HTTP_BUDGET,
        };
        let deadline = Instant::now() + EVENT_LOOP_TIMEOUT;
        let init = session
            .wait_for("init", deadline, None)
            .ok_or_else(|| anyhow!("音源脚本初始化超时或未响应"))?;
        if !is_success_status(&init) {
            let message = init
                .get("errorMessage")
                .and_then(Value::as_str)
                .filter(|text| !text.is_empty())
                .unwrap_or("音源脚本初始化失败");
            bail!("{message}");
        }
        Ok((session, parse_init_info(&init)))
    }

    pub fn resolve_music_url(&mut self, track: &Track, quality: AudioQuality) -> Result<String> {
        let request_key = uuid::Uuid::new_v4().to_string();
        let payload = json!({
            "requestKey": request_key,
            "data": {
                "source": track.source.code(),
                "action": "musicUrl",
                "info": {
                    "type": quality.lx_type(),
                    "musicInfo": track.to_lx_music_info_json(),
                }
            }
        });
        self.http_remaining = SONG_HTTP_BUDGET;
        if !self.call("request", &payload.to_string()) {
            bail!("脚本执行失败或超时");
        }

        let deadline = Instant::now() + EVENT_LOOP_TIMEOUT;
        let Some(reply) = self.wait_for("response", deadline, Some(&request_key)) else {
            if Instant::now() >= deadline {
                bail!("音源请求超时");
            }
            bail!("音源脚本未返回播放地址");
        };
        if !is_success_status(&reply) {
            let message = reply
                .get("errorMessage")
                .and_then(Value::as_str)
                .filter(|text| !text.is_empty())
                .unwrap_or("音源脚本返回失败");
            bail!("{message}");
        }
        let url = reply
            .pointer("/result/data/url")
            .and_then(Value::as_str)
            .map(str::trim)
            .unwrap_or("");
        if url.is_empty() || parse_http_url(url).is_none() {
            bail!("音源脚本返回的播放地址无效");
        }
        Ok(url.to_string())
    }

    fn call(&mut self, action: &str, data: &str) -> bool {
        let Ok(c_action) = CString::new(action) else {
            return false;
        };
        let Ok(c_data) = CString::new(data) else {
            return false;
        };
        unsafe { (self.api.lxq_call)(self.handle, c_action.as_ptr(), c_data.as_ptr()) == 0 }
    }

    fn event_action(&self) -> Option<String> {
        let ptr = unsafe { (self.api.lxq_event_action)(self.handle) };
        if ptr.is_null() {
            None
        } else {
            Some(unsafe { CStr::from_ptr(ptr) }.to_string_lossy().into_owned())
        }
    }

    fn event_data(&self) -> String {
        let ptr = unsafe { (self.api.lxq_event_data)(self.handle) };
        if ptr.is_null() {
            String::new()
        } else {
            unsafe { CStr::from_ptr(ptr) }.to_string_lossy().into_owned()
        }
    }

    fn wait_for(&mut self, action: &str, deadline: Instant, key: Option<&str>) -> Option<Value> {
        let mut events = 0usize;
        while Instant::now() < deadline && events < MAX_EVENTS {
            if unsafe { (self.api.lxq_pump)(self.handle) } < 0 {
                return None;
            }
            while events < MAX_EVENTS {
                let Some(name) = self.event_action() else {
                    break;
                };
                let data = self.event_data();
                unsafe { (self.api.lxq_pop)(self.handle) };
                events += 1;
                let Ok(body) = serde_json::from_str::<Value>(&data) else {
                    continue;
                };
                if name == action {
                    if let Some(object) = body.as_object() {
                        if key.is_none()
                            || object.get("requestKey").and_then(Value::as_str) == key
                        {
                            return Some(body);
                        }
                    }
                }
                match name.as_str() {
                    "timer_add" => {
                        let Some(items) = body.as_array() else { continue };
                        let id = items.first().and_then(value_as_u64);
                        let delay_ms = items.get(1).and_then(value_as_u64);
                        if let (Some(id), Some(delay_ms)) = (id, delay_ms) {
                            if self.timers.len() < MAX_TIMER_COUNT {
                                let delay = Duration::from_millis(delay_ms.min(60_000));
                                self.timers.insert(id, Instant::now() + delay);
                            }
                        }
                    }
                    "timer_clear" => {
                        let id = body
                            .as_array()
                            .and_then(|items| items.first())
                            .and_then(value_as_u64);
                        if let Some(id) = id {
                            self.timers.remove(&id);
                        }
                    }
                    "request" => {
                        if !self.handle_request_event(&body, deadline) {
                            return None;
                        }
                    }
                    _ => {}
                }
            }

            let next_timer = self
                .timers
                .iter()
                .min_by_key(|(_, due)| **due)
                .map(|(&id, &due)| (id, due));
            if let Some((id, due)) = next_timer {
                let now = Instant::now();
                if due <= now {
                    self.timers.remove(&id);
                    if !self.call("__set_timeout__", &id.to_string()) {
                        return None;
                    }
                } else {
                    std::thread::sleep((due - now).min(Duration::from_millis(10)));
                }
            } else if events == 0 {
                return None;
            } else if self.event_action().is_none() {
                let pumped = unsafe { (self.api.lxq_pump)(self.handle) };
                if pumped < 0 || self.event_action().is_none() {
                    return None;
                }
            }
        }
        None
    }

    fn handle_request_event(&mut self, body: &Value, deadline: Instant) -> bool {
        let Some(request_key) = body
            .get("requestKey")
            .and_then(Value::as_str)
            .filter(|key| key.len() <= 128)
        else {
            return true;
        };
        let url = body.get("url").and_then(Value::as_str).unwrap_or("");
        let options = body.get("options").cloned().unwrap_or_else(|| json!({}));

        let remaining = deadline.saturating_duration_since(Instant::now());
        let reply = if remaining < Duration::from_millis(250) {
            Err("音源请求超时".to_string())
        } else if parse_http_url(url).is_none() {
            Err("无效的请求地址".to_string())
        } else if self.http_remaining == 0 {
            Err("音源请求次数超限".to_string())
        } else {
            self.http_remaining -= 1;
            execute_http(url, &options, remaining)
        };

        let payload = match reply {
            Ok(response) => json!({
                "requestKey": request_key,
                "error": Value::Null,
                "response": response,
            }),
            Err(error) => json!({
                "requestKey": request_key,
                "error": error,
                "response": Value::Null,
            }),
        };
        self.call("response", &payload.to_string())
    }
}

impl Drop for SandboxSession {
    fn drop(&mut self) {
        if !self.handle.is_null() {
            unsafe { (self.api.lxq_close)(self.handle) };
            self.handle = std::ptr::null_mut();
        }
    }
}

fn is_success_status(body: &Value) -> bool {
    match body.get("status") {
        Some(Value::Bool(value)) => *value,
        Some(Value::String(text)) => text == "true",
        _ => false,
    }
}

fn parse_init_info(init: &Value) -> SourceInitInfo {
    let mut sources = HashMap::new();
    if let Some(map) = init.pointer("/info/sources").and_then(Value::as_object) {
        for (platform, support) in map {
            let Some(support) = support.as_object() else {
                continue;
            };
            let supports_music_url = support
                .get("actions")
                .and_then(Value::as_array)
                .map(|items| items.iter().any(|item| item.as_str() == Some("musicUrl")))
                .unwrap_or(false);
            if !supports_music_url {
                continue;
            }
            let qualities = support
                .get("qualitys")
                .and_then(Value::as_array)
                .map(|items| {
                    items
                        .iter()
                        .filter_map(|item| item.as_str().map(str::to_string))
                        .collect()
                })
                .unwrap_or_default();
            sources.insert(platform.clone(), qualities);
        }
    }
    SourceInitInfo { sources }
}

/// Accepts ordinary http/https URLs, rejecting control characters and oversized input.
pub(crate) fn parse_http_url(raw: &str) -> Option<url::Url> {
    if raw.is_empty() || raw.len() > 4096 || raw.chars().any(char::is_control) {
        return None;
    }
    let parsed = url::Url::parse(raw).ok()?;
    if !matches!(parsed.scheme(), "http" | "https") {
        return None;
    }
    if parsed.host_str().is_none_or(str::is_empty) {
        return None;
    }
    Some(parsed)
}

// ---------------------------------------------------------------------------
// Script utility bridge (`lxq_util` opcodes 0..=8)
// ---------------------------------------------------------------------------

extern "C" fn lxq_util_callback(
    op: c_int,
    args_json: *const c_char,
    out: *mut c_char,
    cap: c_int,
) -> c_int {
    let run = || -> Option<c_int> {
        if args_json.is_null() || out.is_null() || cap <= 0 {
            return None;
        }
        let args_text = unsafe { CStr::from_ptr(args_json) }.to_str().ok()?;
        let args: Vec<String> = serde_json::from_str(args_text).ok()?;
        let value = util_value(op, &args)?;
        let bytes = value.as_bytes();
        if bytes.len() >= cap as usize {
            return None;
        }
        unsafe { std::ptr::copy_nonoverlapping(bytes.as_ptr(), out as *mut u8, bytes.len()) };
        Some(bytes.len() as c_int)
    };
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(run))
        .ok()
        .flatten()
        .unwrap_or(-1)
}

fn util_value(op: c_int, args: &[String]) -> Option<String> {
    let arg = |index: usize| args.get(index).map(String::as_str).unwrap_or("");
    Some(match op {
        0 => str_to_b64(arg(0)),
        1 => b64_to_json_byte_array(arg(0)),
        2 => {
            let decoded = url_decode(arg(0)).unwrap_or_else(|| arg(0).to_string());
            md5_hex(decoded.as_bytes())
        }
        3 => aes_encrypt_b64(arg(0), arg(1), arg(2), arg(3)),
        4 => rsa_encrypt_b64(arg(0), arg(1)),
        5 => zlib_inflate_b64(arg(0)),
        6 => zlib_deflate_b64(arg(0)),
        7 => str_to_b64_latin1(arg(0)),
        8 => b64_to_latin1_string(arg(0)),
        _ => return None,
    })
}

fn decode_base64_flexible(raw: &str) -> Option<Vec<u8>> {
    let mut cleaned = String::with_capacity(raw.len() + 2);
    for ch in raw.chars() {
        match ch {
            '-' => cleaned.push('+'),
            '_' => cleaned.push('/'),
            ' ' | '\t' | '\r' | '\n' => {}
            _ => cleaned.push(ch),
        }
    }
    if cleaned.is_empty() {
        return Some(Vec::new());
    }
    match cleaned.len() % 4 {
        2 => cleaned.push_str("=="),
        3 => cleaned.push('='),
        _ => {}
    }
    STANDARD.decode(cleaned.as_bytes()).ok()
}

fn str_to_b64(input: &str) -> String {
    STANDARD.encode(input.as_bytes())
}

fn b64_to_json_byte_array(raw: &str) -> String {
    let Some(bytes) = decode_base64_flexible(raw) else {
        return "[]".to_string();
    };
    if bytes.is_empty() {
        return "[]".to_string();
    }
    let mut out = String::with_capacity(bytes.len() * 4 + 2);
    out.push('[');
    for (index, byte) in bytes.iter().enumerate() {
        if index > 0 {
            out.push(',');
        }
        out.push_str(&byte.to_string());
    }
    out.push(']');
    out
}

pub(crate) fn md5_hex(bytes: &[u8]) -> String {
    use md5::Digest;
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let digest = md5::Md5::digest(bytes);
    let mut out = String::with_capacity(32);
    for byte in digest {
        out.push(HEX[(byte >> 4) as usize] as char);
        out.push(HEX[(byte & 0x0f) as usize] as char);
    }
    out
}

fn url_decode(input: &str) -> Option<String> {
    let spaced = input.replace('+', " ");
    let bytes = spaced.as_bytes();
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'%' {
            let valid = index + 2 < bytes.len()
                && bytes[index + 1].is_ascii_hexdigit()
                && bytes[index + 2].is_ascii_hexdigit();
            if !valid {
                return None;
            }
            index += 3;
        } else {
            index += 1;
        }
    }
    percent_encoding::percent_decode_str(&spaced)
        .decode_utf8()
        .ok()
        .map(|decoded| decoded.into_owned())
}

fn aes_encrypt_b64(data_b64: &str, key_b64: &str, iv_b64: &str, mode: &str) -> String {
    let Some(data) = decode_base64_flexible(data_b64) else {
        return String::new();
    };
    let Some(key) = decode_base64_flexible(key_b64) else {
        return String::new();
    };
    let is_cbc = mode.to_ascii_uppercase().contains("/CBC/");
    let mut iv = [0u8; 16];
    if !iv_b64.is_empty() {
        let Some(raw_iv) = decode_base64_flexible(iv_b64) else {
            return String::new();
        };
        let len = raw_iv.len().min(16);
        iv[..len].copy_from_slice(&raw_iv[..len]);
    }
    let Some(encrypted) = aes_encrypt_bytes(&data, &key, &iv, is_cbc) else {
        return String::new();
    };
    STANDARD.encode(encrypted)
}

fn aes_encrypt_bytes(data: &[u8], key: &[u8], iv: &[u8; 16], is_cbc: bool) -> Option<Vec<u8>> {
    let iv: &GenericArray<u8, _> = iv.into();
    let encrypted = match (is_cbc, key.len()) {
        (true, 16) => cbc::Encryptor::<aes::Aes128>::new(GenericArray::from_slice(key), iv)
            .encrypt_padded_vec_mut::<Pkcs7>(data),
        (true, 24) => cbc::Encryptor::<aes::Aes192>::new(GenericArray::from_slice(key), iv)
            .encrypt_padded_vec_mut::<Pkcs7>(data),
        (true, 32) => cbc::Encryptor::<aes::Aes256>::new(GenericArray::from_slice(key), iv)
            .encrypt_padded_vec_mut::<Pkcs7>(data),
        (false, 16) => ecb::Encryptor::<aes::Aes128>::new(GenericArray::from_slice(key))
            .encrypt_padded_vec_mut::<Pkcs7>(data),
        (false, 24) => ecb::Encryptor::<aes::Aes192>::new(GenericArray::from_slice(key))
            .encrypt_padded_vec_mut::<Pkcs7>(data),
        (false, 32) => ecb::Encryptor::<aes::Aes256>::new(GenericArray::from_slice(key))
            .encrypt_padded_vec_mut::<Pkcs7>(data),
        _ => return None,
    };
    Some(encrypted)
}

fn rsa_encrypt_b64(data_b64: &str, public_key_body: &str) -> String {
    let clean_key: String = public_key_body
        .replace("-----BEGIN PUBLIC KEY-----", "")
        .replace("-----END PUBLIC KEY-----", "")
        .chars()
        .filter(|ch| !ch.is_whitespace())
        .collect();
    let Some(key_bytes) = decode_base64_flexible(&clean_key) else {
        return String::new();
    };
    let Some(data_bytes) = decode_base64_flexible(data_b64) else {
        return String::new();
    };
    if data_bytes.is_empty() {
        return String::new();
    }
    let Ok(public_key) = rsa::RsaPublicKey::from_public_key_der(&key_bytes) else {
        return String::new();
    };
    let modulus_size = public_key.size();
    if data_bytes.len() > modulus_size {
        return String::new();
    }
    let message = rsa::BigUint::from_bytes_be(&data_bytes);
    let encrypted = message.modpow(public_key.e(), public_key.n());
    let raw = encrypted.to_bytes_be();
    if raw.len() > modulus_size {
        return String::new();
    }
    let mut padded = vec![0u8; modulus_size - raw.len()];
    padded.extend_from_slice(&raw);
    STANDARD.encode(padded)
}

fn zlib_inflate_b64(data_b64: &str) -> String {
    let Some(input) = decode_base64_flexible(data_b64) else {
        return String::new();
    };
    if input.is_empty() {
        return String::new();
    }
    let decoder = flate2::read::ZlibDecoder::new(input.as_slice());
    let mut out = Vec::new();
    let mut reader = decoder.take((MAX_ZLIB_OUTPUT + 1) as u64);
    if reader.read_to_end(&mut out).is_err() || out.len() > MAX_ZLIB_OUTPUT {
        return String::new();
    }
    STANDARD.encode(out)
}

fn zlib_deflate_b64(data_b64: &str) -> String {
    let Some(input) = decode_base64_flexible(data_b64) else {
        return String::new();
    };
    if input.is_empty() {
        return String::new();
    }
    let mut encoder = flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::default());
    if encoder.write_all(&input).is_err() {
        return String::new();
    }
    match encoder.finish() {
        Ok(output) => STANDARD.encode(output),
        Err(_) => String::new(),
    }
}

fn str_to_b64_latin1(input: &str) -> String {
    let bytes: Vec<u8> = input
        .chars()
        .map(|ch| {
            let code = ch as u32;
            if code <= 0xff { code as u8 } else { b'?' }
        })
        .collect();
    STANDARD.encode(bytes)
}

fn b64_to_latin1_string(raw: &str) -> String {
    decode_base64_flexible(raw)
        .unwrap_or_default()
        .into_iter()
        .map(|byte| byte as char)
        .collect()
}

// ---------------------------------------------------------------------------
// Script HTTP bridge
// ---------------------------------------------------------------------------

enum BodySpec {
    None,
    Text { text: String, is_json: bool },
    Form(Vec<(String, String)>),
    Multipart(Vec<(String, String)>),
}

fn http_client() -> Result<Client, String> {
    static CLIENT: OnceLock<Result<Client, String>> = OnceLock::new();
    let result = CLIENT.get_or_init(|| {
        Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .map_err(|_| "无法初始化网络客户端".to_string())
    });
    match result {
        Ok(client) => Ok(client.clone()),
        Err(message) => Err(message.clone()),
    }
}

fn execute_http(url: &str, options: &Value, max_wait: Duration) -> Result<Value, String> {
    let initial = parse_http_url(url).ok_or_else(|| "无效的请求地址".to_string())?;
    let method = parse_http_method(options)?;
    let headers = collect_request_headers(options);
    let body = parse_body_spec(options)?;
    let timeout_ms = bounded_timeout_ms(options).min(max_wait.as_millis().max(1) as u64);
    let follow_max = match option_i64(options, "follow_max") {
        None => 5,
        Some(value) if value <= 0 => 0,
        Some(value) => value.min(20) as u32,
    };
    let binary = option_is_true(options.get("binary"));

    let has_user_agent = headers
        .iter()
        .any(|(name, _)| name.as_str().eq_ignore_ascii_case("user-agent"));
    let explicit_content_type = headers
        .iter()
        .rev()
        .find(|(name, _)| name.as_str().eq_ignore_ascii_case("content-type"))
        .map(|(_, value)| value.clone())
        .filter(|value| value.to_str().map(looks_like_media_type).unwrap_or(false));
    let headers: Vec<(HeaderName, HeaderValue)> = headers
        .into_iter()
        .filter(|(name, _)| !name.as_str().eq_ignore_ascii_case("content-type"))
        .collect();

    let client = http_client()?;
    let mut current = initial;
    let mut current_method = method;
    let mut hops = 0u32;
    loop {
        let mut request = client
            .request(current_method.clone(), current.clone())
            .timeout(Duration::from_millis(timeout_ms.max(1)));
        for (name, value) in &headers {
            request = request.header(name.clone(), value.clone());
        }
        if !has_user_agent {
            request = request.header(USER_AGENT, DEFAULT_USER_AGENT);
        }
        let sends_body =
            current_method != reqwest::Method::GET && current_method != reqwest::Method::HEAD;
        if sends_body {
            request = match &body {
                BodySpec::Text { text, is_json } => {
                    let content_type = explicit_content_type.clone().unwrap_or_else(|| {
                        if *is_json {
                            HeaderValue::from_static("application/json; charset=utf-8")
                        } else {
                            HeaderValue::from_static("text/plain; charset=utf-8")
                        }
                    });
                    request.header(CONTENT_TYPE, content_type).body(text.clone())
                }
                BodySpec::Form(fields) => request.form(fields),
                BodySpec::Multipart(fields) => {
                    let mut form = Form::new();
                    for (name, value) in fields {
                        form = form.text(name.clone(), value.clone());
                    }
                    request.multipart(form)
                }
                BodySpec::None if is_bodyless_method_with_empty_payload(&current_method) => {
                    let content_type = explicit_content_type.clone().unwrap_or_else(|| {
                        HeaderValue::from_static("text/plain; charset=utf-8")
                    });
                    request.header(CONTENT_TYPE, content_type).body(String::new())
                }
                BodySpec::None => request,
            };
        } else if let Some(content_type) = explicit_content_type.clone() {
            request = request.header(CONTENT_TYPE, content_type);
        }

        let response = request.send().map_err(|error| {
            if error.is_timeout() {
                "音源请求超时".to_string()
            } else {
                "音源网络请求失败".to_string()
            }
        })?;

        let status = response.status().as_u16();
        if matches!(status, 301 | 302 | 303 | 307 | 308) && hops < follow_max {
            if let Some(next) = redirect_target(&current, &response) {
                if status == 303
                    || (matches!(status, 301 | 302)
                        && current_method != reqwest::Method::GET
                        && current_method != reqwest::Method::HEAD)
                {
                    current_method = reqwest::Method::GET;
                }
                current = next;
                hops += 1;
                continue;
            }
        }
        return build_script_response(response, binary);
    }
}

fn parse_http_method(options: &Value) -> Result<reqwest::Method, String> {
    let raw = options
        .get("method")
        .and_then(Value::as_str)
        .unwrap_or("GET")
        .to_ascii_uppercase();
    match raw.as_str() {
        "GET" | "HEAD" | "POST" | "PUT" | "DELETE" | "PATCH" | "OPTIONS" => {
            reqwest::Method::from_bytes(raw.as_bytes()).map_err(|_| "不支持的请求方式".to_string())
        }
        _ => Err("不支持的请求方式".to_string()),
    }
}

fn is_bodyless_method_with_empty_payload(method: &reqwest::Method) -> bool {
    *method == reqwest::Method::POST
        || *method == reqwest::Method::PUT
        || *method == reqwest::Method::PATCH
}

fn collect_request_headers(options: &Value) -> Vec<(HeaderName, HeaderValue)> {
    let Some(map) = options.get("headers").and_then(Value::as_object) else {
        return Vec::new();
    };
    let mut headers = Vec::new();
    for (name, raw) in map.iter().take(64) {
        if name.trim().is_empty() || name.len() > 128 {
            continue;
        }
        let Some(value) = json_scalar_string(raw) else {
            continue;
        };
        if value.len() > 2048 || value.chars().any(char::is_control) {
            continue;
        }
        let Ok(header_name) = HeaderName::from_bytes(name.as_bytes()) else {
            continue;
        };
        let Ok(header_value) = HeaderValue::from_str(&value) else {
            continue;
        };
        headers.push((header_name, header_value));
    }
    headers
}

fn parse_body_spec(options: &Value) -> Result<BodySpec, String> {
    if let Some(map) = options.get("formData").and_then(Value::as_object) {
        let fields = collect_form_fields(map)?;
        return Ok(BodySpec::Multipart(fields));
    }
    if let Some(map) = options.get("form").and_then(Value::as_object) {
        let fields = collect_form_fields(map)?;
        return Ok(BodySpec::Form(fields));
    }
    let Some(item) = options.get("body").filter(|value| !value.is_null()) else {
        return Ok(BodySpec::None);
    };
    let (text, is_json) = match item {
        Value::String(text) => (text.clone(), false),
        Value::Array(_) | Value::Object(_) => (item.to_string(), true),
        _ => (item.to_string(), false),
    };
    if text.len() > MAX_REQUEST_BODY {
        return Err("脚本请求体超限".to_string());
    }
    Ok(BodySpec::Text { text, is_json })
}

fn collect_form_fields(map: &Map<String, Value>) -> Result<Vec<(String, String)>, String> {
    let mut fields = Vec::new();
    let mut total = 0usize;
    for (name, raw) in map.iter().take(64) {
        let Some(value) = json_scalar_string(raw) else {
            continue;
        };
        total += name.len() + value.len();
        fields.push((name.clone(), value));
    }
    if total > MAX_REQUEST_BODY {
        return Err("脚本请求体超限".to_string());
    }
    Ok(fields)
}

fn json_scalar_string(value: &Value) -> Option<String> {
    match value {
        Value::String(text) => Some(text.clone()),
        Value::Number(number) => Some(number.to_string()),
        Value::Bool(value) => Some(value.to_string()),
        _ => None,
    }
}

fn option_i64(options: &Value, key: &str) -> Option<i64> {
    match options.get(key)? {
        Value::Number(number) => number
            .as_i64()
            .or_else(|| number.as_f64().map(|value| value as i64)),
        Value::String(text) => text.trim().parse().ok(),
        _ => None,
    }
}

fn option_is_true(value: Option<&Value>) -> bool {
    match value {
        Some(Value::Bool(value)) => *value,
        Some(Value::String(text)) => text == "true",
        _ => false,
    }
}

fn value_as_u64(value: &Value) -> Option<u64> {
    match value {
        Value::Number(number) => number
            .as_u64()
            .or_else(|| number.as_i64().and_then(|v| u64::try_from(v).ok())),
        Value::String(text) => text.trim().parse().ok(),
        _ => None,
    }
}

fn bounded_timeout_ms(options: &Value) -> u64 {
    option_i64(options, "timeout")
        .map(|ms| ms.clamp(1000, 30_000) as u64)
        .unwrap_or(DEFAULT_REQUEST_TIMEOUT_MS)
}

fn looks_like_media_type(value: &str) -> bool {
    let essence = value.split(';').next().unwrap_or("").trim();
    match essence.split_once('/') {
        Some((kind, subtype)) => {
            !kind.is_empty()
                && !subtype.is_empty()
                && !essence.contains(|ch: char| ch.is_whitespace())
        }
        None => false,
    }
}

fn redirect_target(current: &url::Url, response: &Response) -> Option<url::Url> {
    let location = response.headers().get(LOCATION)?.to_str().ok()?;
    if location.is_empty() || location.len() > 4096 || location.chars().any(char::is_control) {
        return None;
    }
    let resolved = current.join(location).ok()?;
    parse_http_url(resolved.as_str())
}

fn build_script_response(response: Response, binary: bool) -> Result<Value, String> {
    let status_code = response.status().as_u16();
    let status_message = response.status().canonical_reason().unwrap_or("").to_string();
    let final_url = response.url().as_str().to_string();
    let content_type = response
        .headers()
        .get(CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .map(str::to_string);
    let mut response_headers = Map::new();
    let names: Vec<HeaderName> = response.headers().keys().take(64).cloned().collect();
    for name in names {
        let joined = response
            .headers()
            .get_all(&name)
            .iter()
            .map(|value| String::from_utf8_lossy(value.as_bytes()).into_owned())
            .collect::<Vec<_>>()
            .join(", ");
        if joined.len() <= 8192 {
            response_headers.insert(name.as_str().to_string(), Value::String(joined));
        }
    }

    let mut body_bytes = Vec::new();
    let mut reader = response.take((MAX_RESPONSE_BODY + 1) as u64);
    reader
        .read_to_end(&mut body_bytes)
        .map_err(|_| "音源网络请求失败".to_string())?;
    if body_bytes.len() > MAX_RESPONSE_BODY {
        return Err("脚本响应超限".to_string());
    }
    let body = source_response_body(&body_bytes, content_type.as_deref(), binary);
    Ok(json!({
        "statusCode": status_code,
        "statusMessage": status_message,
        "headers": Value::Object(response_headers),
        "binary": binary,
        "body": body,
        "finalUrl": final_url,
    }))
}

fn source_response_body(bytes: &[u8], content_type: Option<&str>, binary: bool) -> Value {
    if binary {
        return Value::String(STANDARD.encode(bytes));
    }
    let decoded = String::from_utf8_lossy(bytes);
    let text = decoded.strip_prefix('\u{FEFF}').unwrap_or(&decoded);
    let trimmed = text.trim_start();
    let json_mime = content_type
        .and_then(|value| value.split(';').next())
        .and_then(|essence| essence.split('/').nth(1))
        .map(|subtype| subtype.to_ascii_lowercase().contains("json"))
        .unwrap_or(false);
    if json_mime || trimmed.starts_with('{') || trimmed.starts_with('[') {
        if let Ok(parsed) = serde_json::from_str::<Value>(text) {
            if strict_json_depth(&parsed, 0) {
                return parsed;
            }
        }
    }
    Value::String(text.to_string())
}

fn strict_json_depth(value: &Value, depth: usize) -> bool {
    if depth > 64 {
        return false;
    }
    match value {
        Value::Object(map) => map.values().all(|entry| strict_json_depth(entry, depth + 1)),
        Value::Array(items) => items.iter().all(|entry| strict_json_depth(entry, depth + 1)),
        _ => true,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::models::MusicSource;
    use std::io::{BufRead, BufReader};
    use std::net::TcpListener;
    use std::sync::{Arc, Mutex};

    fn call_util(op: c_int, args: &[&str]) -> Result<String, c_int> {
        let args_json = serde_json::to_string(args).unwrap();
        let c_args = CString::new(args_json).unwrap();
        let mut out = vec![0u8; 1 << 20];
        let written = lxq_util_callback(
            op,
            c_args.as_ptr(),
            out.as_mut_ptr() as *mut c_char,
            out.len() as c_int,
        );
        if written < 0 {
            return Err(written);
        }
        out.truncate(written as usize);
        Ok(String::from_utf8(out).unwrap())
    }

    fn util(op: c_int, args: &[&str]) -> String {
        call_util(op, args).expect("utility call failed")
    }

    #[test]
    fn util_op0_str2b64_encodes_utf8() {
        assert_eq!(util(0, &["hello"]), "aGVsbG8=");
        assert_eq!(util(0, &["音乐"]), STANDARD.encode("音乐".as_bytes()));
    }

    #[test]
    fn util_op1_b642buf_decodes_flexible_base64() {
        assert_eq!(util(1, &["aGVsbG8="]), "[104,101,108,108,111]");
        assert_eq!(util(1, &[" aGVs\nbG8= "]), "[104,101,108,108,111]");
        assert_eq!(util(1, &["-_8"]), "[251,255]");
        assert_eq!(util(1, &["YQ"]), "[97]");
        assert_eq!(util(1, &[""]), "[]");
        assert_eq!(util(1, &["!!!not-base64!!!"]), "[]");
    }

    #[test]
    fn util_op2_str2md5_url_decodes_then_hashes() {
        assert_eq!(util(2, &["hello"]), "5d41402abc4b2a76b9719d911017c592");
        assert_eq!(util(2, &["a%20b%2Bc%2Fd"]), "19dd1cbe3dc62214bae334e667918b96");
        assert_eq!(util(2, &["%zz%"]), "983c88a6d2bed1e7e8f9b0d8b84c17db");
    }

    #[test]
    fn util_op3_aes_encrypt_matches_reference_vectors() {
        let plaintext = "TFggUHVyZSBzYW5kYm94IEFFUyB0ZXN0";
        assert_eq!(
            util(3, &[plaintext, "AAECAwQFBgcICQoLDA0ODw==", "EBESExQVFhcYGRobHB0eHw==", "AES/CBC/PKCS7Padding"]),
            "zXsWxg2kIVGHujv0/LyVMvgALWVOzz2+fM5ZlASpzQI="
        );
        assert_eq!(
            util(3, &[plaintext, "AAECAwQFBgcICQoLDA0ODw==", "", "AES"]),
            "cxy4AlIM+rYb3fjhv+tjEcVpaHVaU0SVR3oBBPyPBcs="
        );
        assert_eq!(
            util(3, &[plaintext, "AAECAwQFBgcICQoLDA0ODxAREhMUFRYX", "Dw4NDAsKCQgHBgUEAwIBAA==", "AES/CBC/PKCS7Padding"]),
            "WFDuETpNexpxj1KwBOw1CAbrN8LBz8T0KiWAQJu2zoc="
        );
        assert_eq!(
            util(3, &[plaintext, "AAECAwQFBgcICQoLDA0ODxAREhMUFRYXGBkaGxwdHh8=", "", "AES"]),
            "zxhL4/NDQeKO6fhqqmyEJOExvCI1kRpv/9gWq9igLbA="
        );
        assert_eq!(util(3, &[plaintext, "AAECAwQ=", "", "AES"]), "");
        assert_eq!(util(3, &["!!!", "AAECAwQFBgcICQoLDA0ODw==", "", "AES"]), "");
    }

    #[test]
    fn util_op4_rsa_encrypt_is_textbook_modpow() {
        let der = "MIGfMA0GCSqGSIb3DQEBAQUAA4GNADCBiQKBgQDPb3oq7NuM/ZpZnvQxudnC5rsVJuFfW0PQdjEUXKuBNY+sgG12GHNAWV9YH/y94K4Sy2TGetrtFTs5L003Xk4ho93T7b97eVDm8l+79XKsXQMOQYPBR/OUofg74nK39vcrYyAopg8NrKpl17DDlhOqZbLZK3SdZHylydLRW6B4EQIDAQAB";
        let pem_body = format!("-----BEGIN PUBLIC KEY-----\n{der}\n-----END PUBLIC KEY-----");
        assert_eq!(
            util(4, &["aGVsbG8gcnNhIQ==", &pem_body, "RSA/ECB/NoPadding"]),
            "SZTvllwYyjJeAPB1LY7uo42nsQqYb/JICngp11u99SgzkeNZ7W4GKdNUxG6q3r4Tnudda34X066MwV05xualT+DpuyNapgluMnnKj2gaHtCvDPBRmZyceVnO8+4fdDaEMIhmAKgNEmE9joW3HgNrOrDZYhFIZyU9Fj+yoZSI5Io="
        );
        assert_eq!(util(4, &["aGVsbG8gcnNhIQ==", "not a key", "RSA/ECB/NoPadding"]), "");
        assert_eq!(
            util(4, &[&STANDARD.encode([7u8; 200]), &pem_body, "RSA/ECB/NoPadding"]),
            ""
        );
    }

    #[test]
    fn util_op5_op6_zlib_round_trip_rfc1950() {
        assert_eq!(util(5, &["eJzLSM3JyVfIqQAADhsDGQ=="]), "aGVsbG8gbHg=");
        let deflated = util(6, &["aGVsbG8gbHg="]);
        assert!(!deflated.is_empty());
        assert_eq!(util(5, &[&deflated]), "aGVsbG8gbHg=");
        assert_eq!(util(5, &[""]), "");
        assert_eq!(util(6, &[""]), "");
        assert_eq!(util(5, &[&STANDARD.encode("not zlib")]), "");
    }

    #[test]
    fn util_op7_op8_btoa_atob_use_latin1() {
        assert_eq!(util(7, &["hello"]), "aGVsbG8=");
        assert_eq!(util(7, &["é"]), "6Q==");
        assert_eq!(util(7, &["€"]), "Pw==");
        assert_eq!(util(8, &["aGVsbG8="]), "hello");
        assert_eq!(util(8, &["6Q=="]), "é");
        assert_eq!(util(8, &["-_8"]), "\u{00fb}\u{00ff}");
        assert_eq!(util(8, &["!!!"]), "");
    }

    #[test]
    fn util_overflow_returns_negative_one() {
        let args = CString::new(r#"["hello"]"#).unwrap();
        let mut tight = vec![0u8; 8];
        let result = lxq_util_callback(0, args.as_ptr(), tight.as_mut_ptr() as *mut c_char, 8);
        assert_eq!(result, -1);
        let mut roomy = vec![0u8; 9];
        let result = lxq_util_callback(0, args.as_ptr(), roomy.as_mut_ptr() as *mut c_char, 9);
        assert_eq!(result, 8);
    }

    #[test]
    fn sandbox_end_to_end_init_timer_and_music_url() {
        let script = r#"
            lx.on('request', async ({ source, action, info }) => {
                if (action !== 'musicUrl') return ''
                const digest = lx.utils.crypto.md5('lx:' + source + ':' + info.musicInfo.songmid)
                const latin = (btoa('hello') === 'aGVsbG8=' && atob('aGVsbG8=') === 'hello') ? 'ok' : 'bad'
                await new Promise((resolve) => setTimeout(resolve, 5))
                return 'https://cdn.example.com/' + lx.currentScriptInfo.name + '/' + source + '/' + info.type + '/' + latin + '/' + digest + '.mp3'
            })
            setTimeout(() => {
                lx.send('inited', {
                    status: true,
                    sources: {
                        kw: { type: 'music', actions: ['musicUrl'], qualitys: ['128k', '320k'] },
                        wy: { type: 'music', actions: ['lyric'], qualitys: ['128k'] }
                    }
                })
            }, 10)
        "#;
        let (mut session, info) = SandboxSession::open(
            ["user_api_test", "TestSource", "desc", "1.0.0", "author", "https://example.com"],
            script,
        )
        .expect("open sandbox");
        assert_eq!(
            info.sources.get("kw"),
            Some(&vec!["128k".to_string(), "320k".to_string()])
        );
        assert!(!info.sources.contains_key("wy"));

        let track = Track {
            id: "t1".to_string(),
            title: "Test Song".to_string(),
            artist: "Artist".to_string(),
            album: "Album".to_string(),
            source: MusicSource::Kw,
            songmid: "12345".to_string(),
            duration_ms: 180_000,
            ..Track::default()
        };
        let url = session
            .resolve_music_url(&track, AudioQuality::Q320k)
            .expect("resolve music url");
        let digest = md5_hex(b"lx:kw:12345");
        assert_eq!(
            url,
            format!("https://cdn.example.com/TestSource/kw/320k/ok/{digest}.mp3")
        );
    }

    fn spawn_http_server(
        expected_requests: usize,
        received: Arc<Mutex<Vec<String>>>,
    ) -> (u16, std::thread::JoinHandle<()>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let handle = std::thread::spawn(move || {
            for _ in 0..expected_requests {
                let (mut stream, _) = listener.accept().unwrap();
                stream
                    .set_read_timeout(Some(Duration::from_secs(5)))
                    .unwrap();
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                let mut request_line = String::new();
                reader.read_line(&mut request_line).unwrap();
                let mut content_length = 0usize;
                let mut raw_headers = String::new();
                loop {
                    let mut line = String::new();
                    reader.read_line(&mut line).unwrap();
                    if line == "\r\n" || line.is_empty() {
                        break;
                    }
                    raw_headers.push_str(&line);
                    if let Some(value) = line.to_ascii_lowercase().strip_prefix("content-length:") {
                        content_length = value.trim().parse().unwrap_or(0);
                    }
                }
                let mut body = vec![0u8; content_length];
                if content_length > 0 {
                    reader.read_exact(&mut body).unwrap();
                }
                let request_text = format!(
                    "{}\n{}\n{}",
                    request_line.trim(),
                    raw_headers,
                    String::from_utf8_lossy(&body)
                );
                received.lock().unwrap().push(request_text.clone());
                let response_body = if request_text.starts_with("POST /post") {
                    r#"{"url":"https://cdn.example.com/from-bridge.mp3"}"#.to_string()
                } else {
                    r#"{"token":"abc123"}"#.to_string()
                };
                let response = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    response_body.len(),
                    response_body
                );
                stream.write_all(response.as_bytes()).unwrap();
                stream.flush().unwrap();
            }
        });
        (port, handle)
    }

    #[test]
    fn sandbox_http_bridge_get_json_and_post_form() {
        let received = Arc::new(Mutex::new(Vec::new()));
        let (port, server) = spawn_http_server(2, received.clone());
        let base = format!("http://127.0.0.1:{port}");
        let script = format!(
            r#"
            lx.on('request', async ({{ info }}) => {{
                const base = info.musicInfo.songmid
                const first = await new Promise((resolve, reject) => {{
                    lx.request(base + '/get', {{ method: 'get', headers: {{ 'X-Test': 'yes' }} }}, (err, resp) => {{
                        if (err) reject(err); else resolve(resp)
                    }})
                }})
                const second = await new Promise((resolve, reject) => {{
                    lx.request(base + '/post', {{ method: 'post', form: {{ token: first.body.token, song: base }} }}, (err, resp) => {{
                        if (err) reject(err); else resolve(resp)
                    }})
                }})
                if (!second.body.url) throw new Error('missing url')
                return second.body.url
            }})
            lx.send('inited', {{ sources: {{ kw: {{ type: 'music', actions: ['musicUrl'], qualitys: ['320k'] }} }} }})
            "#
        );
        let (mut session, info) = SandboxSession::open(
            ["user_api_test", "HttpSource", "desc", "1.0.0", "author", "https://example.com"],
            &script,
        )
        .expect("open sandbox");
        assert!(info.sources.contains_key("kw"));

        let track = Track {
            id: "t2".to_string(),
            title: "Bridge Song".to_string(),
            artist: "Artist".to_string(),
            album: "Album".to_string(),
            source: MusicSource::Kw,
            songmid: base.clone(),
            ..Track::default()
        };
        let url = session
            .resolve_music_url(&track, AudioQuality::Q320k)
            .expect("resolve through http bridge");
        assert_eq!(url, "https://cdn.example.com/from-bridge.mp3");
        server.join().unwrap();

        let received = received.lock().unwrap();
        assert_eq!(received.len(), 2);
        assert!(received[0].starts_with("GET /get"));
        assert!(received[0].to_ascii_lowercase().contains("x-test: yes"));
        assert!(received[1].starts_with("POST /post"));
        assert!(received[1].contains("token=abc123"));
        assert!(received[1].contains("song=http%3A%2F%2F127.0.0.1%3A"));
    }

    #[test]
    fn sandbox_open_rejects_invalid_script_and_bad_url() {
        assert!(SandboxSession::open(["id", "Bad", "", "", "", ""], "function ( {").is_err());

        let script = r#"
            lx.on('request', () => 'ftp://invalid.example.com/song.mp3')
            lx.send('inited', { sources: { kw: { type: 'music', actions: ['musicUrl'], qualitys: ['128k'] } } })
        "#;
        let (mut session, _) = SandboxSession::open(["id", "BadUrl", "", "", "", ""], script).unwrap();
        let track = Track {
            id: "t3".to_string(),
            source: MusicSource::Kw,
            songmid: "1".to_string(),
            ..Track::default()
        };
        assert!(session.resolve_music_url(&track, AudioQuality::Q128k).is_err());
    }
}
