//! Instant online playback via 64 KiB aligned HTTP byte-range pages.
//! Mirrors the desktop `DesktopAudioRanges` / `lxaudio_range.inc` contract.
use reqwest::StatusCode;
use reqwest::blocking::Client;
use reqwest::header::{
    ACCEPT_ENCODING, CONTENT_ENCODING, CONTENT_RANGE, ETAG, IF_RANGE, LAST_MODIFIED, RANGE,
    REFERER,
};
use std::collections::VecDeque;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, SystemTime};
use url::Url;

pub const RANGE_PAGE_SIZE: u64 = 65_536;
const MAX_MEDIA_BYTES: u64 = 180_000_000;
const MAX_RAM_PAGES: usize = 8;
const MAX_DISK_CACHE_BYTES: u64 = 150 * 1024 * 1024;
const MAX_READ_BYTES: usize = 262_144;

static DISK_WRITE_SEQ: AtomicU64 = AtomicU64::new(0);

fn range_client() -> Option<&'static Client> {
    static CLIENT: OnceLock<Client> = OnceLock::new();
    if let Some(client) = CLIENT.get() {
        return Some(client);
    }
    let built = Client::builder()
        .connect_timeout(Duration::from_secs(10))
        .timeout(Duration::from_secs(20))
        .no_gzip()
        .no_deflate()
        .user_agent(super::catalog::DESKTOP_BROWSER_UA)
        .build()
        .ok()?;
    Some(CLIENT.get_or_init(|| built))
}

fn sniff_range_format(raw: &[u8]) -> i32 {
    if raw.len() < 12 {
        return 0;
    }
    if raw.starts_with(b"fLaC") {
        1
    } else if raw.starts_with(b"ID3") || (raw[0] == 0xFF && (raw[1] & 0xE0) == 0xE0) {
        2
    } else if raw.starts_with(b"RIFF") && &raw[8..12] == b"WAVE" {
        3
    } else {
        0
    }
}

fn is_digits(text: &str) -> bool {
    !text.is_empty() && text.bytes().all(|byte| byte.is_ascii_digit())
}

fn parse_content_range(header: &str) -> Option<(u64, u64, u64)> {
    let rest = header.strip_prefix("bytes ")?;
    let (span, total) = rest.split_once('/')?;
    let (start, end) = span.split_once('-')?;
    if !is_digits(start) || !is_digits(end) || !is_digits(total) {
        return None;
    }
    Some((start.parse().ok()?, end.parse().ok()?, total.parse().ok()?))
}

fn host_matches(host: &str, domain: &str) -> bool {
    host == domain
        || host
            .strip_suffix(domain)
            .is_some_and(|prefix| prefix.ends_with('.'))
}

fn referer_for_url(url: &str) -> Option<&'static str> {
    let host = Url::parse(url).ok()?.host_str()?.to_ascii_lowercase();
    if host_matches(&host, "qq.com") || host_matches(&host, "gtimg.cn") {
        Some("https://y.qq.com/")
    } else if host_matches(&host, "kuwo.cn") {
        Some("https://www.kuwo.cn/")
    } else if host_matches(&host, "kugou.com") {
        Some("https://www.kugou.com/")
    } else if host_matches(&host, "126.net") || host == "music.163.com" {
        Some("https://music.163.com/")
    } else {
        None
    }
}

fn identity_encoded(headers: &reqwest::header::HeaderMap) -> bool {
    headers
        .get(CONTENT_ENCODING)
        .and_then(|value| value.to_str().ok())
        .is_none_or(|encoding| encoding.eq_ignore_ascii_case("identity"))
}

fn read_exact_body(response: reqwest::blocking::Response, expected: usize) -> Option<Vec<u8>> {
    if response
        .content_length()
        .is_some_and(|length| length != expected as u64)
    {
        return None;
    }
    let mut data = Vec::with_capacity(expected);
    response
        .take(expected as u64 + 1)
        .read_to_end(&mut data)
        .ok()?;
    (data.len() == expected).then_some(data)
}

fn range_request(
    client: &Client,
    url: &str,
    range: String,
    validator: Option<&str>,
) -> Option<reqwest::blocking::RequestBuilder> {
    let parsed = Url::parse(url).ok()?;
    let mut request = client
        .get(parsed)
        .header(RANGE, range)
        .header(ACCEPT_ENCODING, "identity");
    if let Some(referer) = referer_for_url(url) {
        request = request.header(REFERER, referer);
    }
    if let Some(validator) = validator {
        request = request.header(IF_RANGE, validator);
    }
    Some(request)
}

fn fnv1a_64(bytes: &[u8]) -> u64 {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for &byte in bytes {
        hash ^= byte as u64;
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    hash
}

fn cache_key(final_url: &str, validator: &str, total: u64) -> String {
    let material = format!("{final_url}\0{validator}\0{total}");
    format!("{:016x}", fnv1a_64(material.as_bytes()))
}

struct PageCache {
    pages: VecDeque<(u64, Vec<u8>)>,
}

impl PageCache {
    fn with_page(offset: u64, data: Vec<u8>) -> Self {
        let mut pages = VecDeque::new();
        pages.push_back((offset, data));
        Self { pages }
    }

    fn get(&mut self, offset: u64) -> Option<Vec<u8>> {
        let index = self.pages.iter().position(|(page, _)| *page == offset)?;
        let page = self.pages.remove(index)?;
        let data = page.1.clone();
        self.pages.push_back(page);
        Some(data)
    }

    fn insert(&mut self, offset: u64, data: Vec<u8>) {
        if let Some(index) = self.pages.iter().position(|(page, _)| *page == offset) {
            self.pages.remove(index);
        }
        self.pages.push_back((offset, data));
        while self.pages.len() > MAX_RAM_PAGES {
            self.pages.pop_front();
        }
    }
}

struct DiskCache {
    dir: PathBuf,
    key: String,
}

impl DiskCache {
    fn new(dir: &Path, final_url: &str, validator: &str, total: u64) -> Self {
        Self {
            dir: dir.to_path_buf(),
            key: cache_key(final_url, validator, total),
        }
    }

    fn page_path(&self, offset: u64) -> PathBuf {
        self.dir.join(format!("{}-{offset:x}.lxpage", self.key))
    }

    fn load_page(&self, offset: u64, expected: usize) -> Option<Vec<u8>> {
        let path = self.page_path(offset);
        let data = std::fs::read(&path).ok()?;
        if data.len() == expected {
            Some(data)
        } else {
            let _ = std::fs::remove_file(path);
            None
        }
    }

    fn store_page(&self, offset: u64, data: &[u8]) {
        if data.is_empty() || data.len() > RANGE_PAGE_SIZE as usize {
            return;
        }
        if std::fs::create_dir_all(&self.dir).is_err() {
            return;
        }
        let seq = DISK_WRITE_SEQ.fetch_add(1, Ordering::Relaxed);
        let temp = self.dir.join(format!(".{}-{offset:x}-{seq}.tmp", self.key));
        if std::fs::write(&temp, data).is_err() {
            let _ = std::fs::remove_file(&temp);
            return;
        }
        if std::fs::rename(&temp, self.page_path(offset)).is_err() {
            let _ = std::fs::remove_file(&temp);
            return;
        }
        if seq % 32 == 0 {
            prune_disk_cache(&self.dir);
        }
    }
}

fn prune_disk_cache(dir: &Path) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    let mut files: Vec<(SystemTime, PathBuf, u64)> = entries
        .filter_map(|entry| entry.ok())
        .filter_map(|entry| {
            let path = entry.path();
            if path.extension().and_then(|ext| ext.to_str()) != Some("lxpage") {
                return None;
            }
            let meta = entry.metadata().ok()?;
            if !meta.is_file() {
                return None;
            }
            Some((
                meta.modified().unwrap_or(SystemTime::UNIX_EPOCH),
                path,
                meta.len(),
            ))
        })
        .collect();
    let mut total: u64 = files.iter().map(|(_, _, len)| *len).sum();
    if total <= MAX_DISK_CACHE_BYTES {
        return;
    }
    files.sort_by_key(|(modified, _, _)| *modified);
    for (_, path, len) in files {
        if total <= MAX_DISK_CACHE_BYTES {
            break;
        }
        if std::fs::remove_file(&path).is_ok() {
            total = total.saturating_sub(len);
        }
    }
}

pub struct HttpRangeStream {
    final_url: String,
    validator: String,
    length: u64,
    format: i32,
    pages: Mutex<PageCache>,
    disk: Option<DiskCache>,
    stopped: AtomicBool,
}

impl HttpRangeStream {
    pub fn probe(url: &str, disk_cache_dir: Option<&Path>) -> Option<Arc<Self>> {
        let client = range_client()?;
        let request = range_request(
            client,
            url,
            format!("bytes=0-{}", RANGE_PAGE_SIZE - 1),
            None,
        )?;
        let response = request.send().ok()?;
        if response.status() != StatusCode::PARTIAL_CONTENT
            || !identity_encoded(response.headers())
        {
            return None;
        }
        let content_range = response.headers().get(CONTENT_RANGE)?.to_str().ok()?;
        let (start, end, total) = parse_content_range(content_range)?;
        if start != 0
            || !(1..=MAX_MEDIA_BYTES).contains(&total)
            || end != (RANGE_PAGE_SIZE - 1).min(total - 1)
        {
            return None;
        }
        let expected = (end - start + 1) as usize;
        let final_url = response.url().to_string();
        let strong_etag = response
            .headers()
            .get(ETAG)
            .and_then(|value| value.to_str().ok())
            .filter(|etag| etag.len() >= 3 && etag.len() <= 160 && etag.starts_with('"') && etag.ends_with('"'))
            .map(str::to_owned);
        let last_modified = response
            .headers()
            .get(LAST_MODIFIED)
            .and_then(|value| value.to_str().ok())
            .map(str::to_owned);
        let validator = strong_etag.or(last_modified).unwrap_or_default();
        let first_page = read_exact_body(response, expected)?;
        let format = sniff_range_format(&first_page);
        if format == 0 {
            return None;
        }
        let disk = disk_cache_dir.map(|dir| DiskCache::new(dir, &final_url, &validator, total));
        if let Some(disk) = &disk {
            disk.store_page(0, &first_page);
        }
        Some(Arc::new(Self {
            final_url,
            validator,
            length: total,
            format,
            pages: Mutex::new(PageCache::with_page(0, first_page)),
            disk,
            stopped: AtomicBool::new(false),
        }))
    }

    pub fn format(&self) -> i32 {
        self.format
    }

    pub fn length(&self) -> u64 {
        self.length
    }

    pub fn stop(&self) {
        self.stopped.store(true, Ordering::SeqCst);
    }

    pub fn read_at(&self, offset: u64, out: &mut [u8]) -> i32 {
        if self.stopped.load(Ordering::SeqCst)
            || out.is_empty()
            || out.len() > MAX_READ_BYTES
            || offset > self.length
            || (out.len() as u64) > self.length - offset
        {
            return -1;
        }
        let mut written = 0;
        while written < out.len() {
            if self.stopped.load(Ordering::SeqCst) {
                return -1;
            }
            let position = offset + written as u64;
            let begin = position / RANGE_PAGE_SIZE * RANGE_PAGE_SIZE;
            let expected = (self.length - begin).min(RANGE_PAGE_SIZE) as usize;
            let page = if let Some(page) = self.cached_page(begin) {
                page
            } else if let Some(page) = self
                .disk
                .as_ref()
                .and_then(|disk| disk.load_page(begin, expected))
            {
                self.remember_page(begin, page.clone());
                page
            } else {
                let Some(page) = self.fetch_page(begin, expected) else {
                    return -1;
                };
                if let Some(disk) = &self.disk {
                    disk.store_page(begin, &page);
                }
                self.remember_page(begin, page.clone());
                page
            };
            let start = (position - begin) as usize;
            if start >= page.len() {
                return -1;
            }
            let take = (page.len() - start).min(out.len() - written);
            out[written..written + take].copy_from_slice(&page[start..start + take]);
            written += take;
        }
        written as i32
    }

    fn cached_page(&self, begin: u64) -> Option<Vec<u8>> {
        let mut pages = self.pages.lock().unwrap_or_else(|err| err.into_inner());
        pages.get(begin)
    }

    fn remember_page(&self, begin: u64, page: Vec<u8>) {
        let mut pages = self.pages.lock().unwrap_or_else(|err| err.into_inner());
        pages.insert(begin, page);
    }

    fn fetch_page(&self, begin: u64, expected: usize) -> Option<Vec<u8>> {
        let end = (begin + RANGE_PAGE_SIZE - 1).min(self.length - 1);
        for _ in 0..2 {
            if self.stopped.load(Ordering::SeqCst) {
                return None;
            }
            if let Some(page) = self.fetch_page_once(begin, end, expected) {
                return Some(page);
            }
        }
        None
    }

    fn fetch_page_once(&self, begin: u64, end: u64, expected: usize) -> Option<Vec<u8>> {
        let client = range_client()?;
        let validator = (!self.validator.is_empty()).then_some(self.validator.as_str());
        let request = range_request(
            client,
            &self.final_url,
            format!("bytes={begin}-{end}"),
            validator,
        )?;
        let response = request.send().ok()?;
        if response.status() != StatusCode::PARTIAL_CONTENT
            || !identity_encoded(response.headers())
        {
            return None;
        }
        if !self.validator.is_empty() {
            let current = if self.validator.starts_with('"') {
                response.headers().get(ETAG).and_then(|value| value.to_str().ok())
            } else {
                response
                    .headers()
                    .get(LAST_MODIFIED)
                    .and_then(|value| value.to_str().ok())
            };
            if current != Some(self.validator.as_str()) {
                return None;
            }
        }
        let content_range = response.headers().get(CONTENT_RANGE)?.to_str().ok()?;
        let (start, actual_end, total) = parse_content_range(content_range)?;
        if start != begin || actual_end != end || total != self.length {
            return None;
        }
        read_exact_body(response, expected)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::local_music::write_test_wav;
    use crate::native::audio::NativeAudioPlayer;
    use std::io::Write;
    use std::net::{TcpListener, TcpStream};
    use std::sync::atomic::AtomicUsize;
    use std::thread::JoinHandle;

    static NEXT_ID: AtomicUsize = AtomicUsize::new(0);

    fn temp_dir(label: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "lx_pure_rust_range_stream_{label}_{}_{}",
            std::process::id(),
            NEXT_ID.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn serve_connection(conn: &mut TcpStream, body: &[u8]) -> std::io::Result<()> {
        let _ = conn.set_read_timeout(Some(Duration::from_secs(5)));
        let mut request = Vec::new();
        let mut buf = [0u8; 1024];
        while !request.windows(4).any(|window| window == b"\r\n\r\n") {
            let n = conn.read(&mut buf)?;
            if n == 0 || request.len() > 16_384 {
                return Ok(());
            }
            request.extend_from_slice(&buf[..n]);
        }
        let request = String::from_utf8_lossy(&request);
        let range = request.lines().find_map(|line| {
            let (name, value) = line.split_once(':')?;
            name.eq_ignore_ascii_case("range")
                .then(|| value.trim().to_owned())
        });
        let Some(span) = range
            .as_deref()
            .and_then(|value| value.strip_prefix("bytes="))
        else {
            return Ok(());
        };
        let Some((start, end)) = span.split_once('-') else {
            return Ok(());
        };
        let (Ok(start), Ok(end)) = (start.parse::<u64>(), end.parse::<u64>()) else {
            return Ok(());
        };
        let total = body.len() as u64;
        let start = start.min(total - 1);
        let end = end.min(total - 1).max(start);
        let slice = &body[start as usize..=end as usize];
        let header = format!(
            "HTTP/1.1 206 Partial Content\r\nContent-Type: audio/wav\r\nAccept-Ranges: bytes\r\nContent-Range: bytes {start}-{end}/{total}\r\nContent-Length: {}\r\nETag: \"range-fixture\"\r\nConnection: close\r\n\r\n",
            slice.len()
        );
        conn.write_all(header.as_bytes())?;
        conn.write_all(slice)?;
        conn.flush()
    }

    fn start_range_server(body: Vec<u8>) -> (u16, Arc<AtomicBool>, JoinHandle<()>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let port = listener.local_addr().unwrap().port();
        let stop = Arc::new(AtomicBool::new(false));
        let server_stop = Arc::clone(&stop);
        let handle = std::thread::spawn(move || {
            while !server_stop.load(Ordering::SeqCst) {
                match listener.accept() {
                    Ok((mut conn, _)) => {
                        let _ = serve_connection(&mut conn, &body);
                    }
                    Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                        std::thread::sleep(Duration::from_millis(5));
                    }
                    Err(_) => break,
                }
            }
        });
        (port, stop, handle)
    }

    #[test]
    fn sniff_range_format_and_content_range_parsing() {
        let mut flac = vec![0u8; 16];
        flac[..4].copy_from_slice(b"fLaC");
        assert_eq!(sniff_range_format(&flac), 1);

        let mut mp3_id3 = vec![0u8; 16];
        mp3_id3[..3].copy_from_slice(b"ID3");
        assert_eq!(sniff_range_format(&mp3_id3), 2);

        let mut mp3_frame = vec![0u8; 16];
        mp3_frame[0] = 0xFF;
        mp3_frame[1] = 0xFB;
        assert_eq!(sniff_range_format(&mp3_frame), 2);

        let mut wav = vec![0u8; 16];
        wav[..4].copy_from_slice(b"RIFF");
        wav[8..12].copy_from_slice(b"WAVE");
        assert_eq!(sniff_range_format(&wav), 3);

        let mut m4a = vec![0u8; 16];
        m4a[4..8].copy_from_slice(b"ftyp");
        assert_eq!(sniff_range_format(&m4a), 0);
        assert_eq!(sniff_range_format(&[0u8; 11]), 0);

        assert_eq!(
            parse_content_range("bytes 0-65535/1048576"),
            Some((0, 65_535, 1_048_576))
        );
        assert_eq!(parse_content_range("bytes 0-100/101"), Some((0, 100, 101)));
        for invalid in [
            "",
            "bytes */1048576",
            "bytes 0-100",
            "bytes 0-100/*",
            "bytes 0-100/200 extra",
            "bytes +0-100/200",
            "items 0-100/200",
        ] {
            assert_eq!(parse_content_range(invalid), None, "{invalid}");
        }
    }

    #[test]
    fn range_stream_opens_and_seeks_real_lxaudio_dll_over_loopback_http() {
        let dir = temp_dir("play");
        let wav_path = dir.join("fixture.wav");
        write_test_wav(&wav_path, 1_500);
        let wav = std::fs::read(&wav_path).unwrap();
        let _ = std::fs::remove_file(&wav_path);
        assert!(wav.len() > RANGE_PAGE_SIZE as usize);

        let cache_dir = dir.join("cache");
        let (port, stop, handle) = start_range_server(wav.clone());
        let url = format!("http://127.0.0.1:{port}/fixture.wav");
        let stream =
            HttpRangeStream::probe(&url, Some(&cache_dir)).expect("probe should succeed");
        assert_eq!(stream.format(), 3);
        assert_eq!(stream.length(), wav.len() as u64);

        let mut player = NativeAudioPlayer::new(true).expect("silent audio player");
        let duration_ms = player.open_range(Arc::clone(&stream)).expect("open range");
        assert!(duration_ms > 0, "duration {duration_ms}");
        assert!(player.play().is_ok());
        assert!(player.seek_ms(100).is_ok());
        player.unload();

        let cached_pages = std::fs::read_dir(&cache_dir)
            .map(|entries| {
                entries
                    .filter_map(|entry| entry.ok())
                    .filter(|entry| {
                        entry
                            .path()
                            .extension()
                            .is_some_and(|ext| ext == "lxpage")
                    })
                    .count()
            })
            .unwrap_or(0);
        assert!(cached_pages > 0, "probe should persist page 0 to disk cache");

        stop.store(true, Ordering::SeqCst);
        handle.join().unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }
}
