use anyhow::{Context, Result, ensure};
use libloading::Library;
use std::ffi::{CString, c_char, c_float, c_int, c_void};
use std::os::windows::ffi::OsStrExt;
use std::path::Path;
use std::sync::{Arc, OnceLock};

use super::find_native_dll;
use crate::core::range_stream::HttpRangeStream;

type LxReadAtFn = unsafe extern "C" fn(*mut c_void, u64, *mut c_void, c_int) -> c_int;

pub struct NativeAudioApi {
    _lib: Library,
    lx_audio_abi: unsafe extern "C" fn() -> c_int,
    lx_audio_supports_vorbis: unsafe extern "C" fn() -> c_int,
    lx_audio_supports_opus: unsafe extern "C" fn() -> c_int,
    lx_audio_new: unsafe extern "C" fn(c_int) -> *mut c_void,
    lx_audio_free: unsafe extern "C" fn(*mut c_void),
    lx_audio_open: unsafe extern "C" fn(*mut c_void, *const c_char) -> c_int,
    lx_audio_open_w: unsafe extern "C" fn(*mut c_void, *const u16) -> c_int,
    lx_audio_open_range: unsafe extern "C" fn(*mut c_void, c_int, u64, LxReadAtFn, *mut c_void) -> c_int,
    lx_audio_queue_path_w: unsafe extern "C" fn(*mut c_void, *const u16, *mut i64) -> c_int,
    lx_audio_cancel_queue: unsafe extern "C" fn(*mut c_void) -> c_int,
    lx_audio_unload: unsafe extern "C" fn(*mut c_void),
    lx_audio_play: unsafe extern "C" fn(*mut c_void) -> c_int,
    lx_audio_pause: unsafe extern "C" fn(*mut c_void) -> c_int,
    lx_audio_rate: unsafe extern "C" fn(*mut c_void) -> c_int,
    lx_audio_channels: unsafe extern "C" fn(*mut c_void) -> c_int,
    lx_audio_length: unsafe extern "C" fn(*mut c_void) -> i64,
    lx_audio_position: unsafe extern "C" fn(*mut c_void) -> i64,
    lx_audio_seek: unsafe extern "C" fn(*mut c_void, i64) -> c_int,
    lx_audio_ended: unsafe extern "C" fn(*mut c_void) -> c_int,
    lx_audio_output_rerouted: unsafe extern "C" fn(*mut c_void) -> c_int,
    lx_audio_volume: unsafe extern "C" fn(*mut c_void, c_float),
}

// Safety: C symbols are immutable function pointers backed by a process-lifetime DLL handle.
unsafe impl Send for NativeAudioApi {}
unsafe impl Sync for NativeAudioApi {}

#[derive(Debug, Clone)]
pub struct AudioCapabilities {
    pub abi_version: i32,
    pub supports_vorbis: bool,
    pub supports_opus: bool,
}

static AUDIO_API: OnceLock<Result<NativeAudioApi, String>> = OnceLock::new();

impl NativeAudioApi {
    pub fn global() -> Result<&'static NativeAudioApi> {
        let res = AUDIO_API.get_or_init(|| Self::load().map_err(|e| format!("{e:#}")));
        match res {
            Ok(api) => Ok(api),
            Err(msg) => anyhow::bail!("{msg}"),
        }
    }

    fn load() -> Result<Self> {
        let path = find_native_dll("lxaudio.dll")?;
        unsafe {
            let lib = Library::new(&path)
                .with_context(|| format!("Failed to load {}", path.display()))?;
            let api = Self {
                lx_audio_abi: *lib.get(b"lx_audio_abi\0")?,
                lx_audio_supports_vorbis: *lib.get(b"lx_audio_supports_vorbis\0")?,
                lx_audio_supports_opus: *lib.get(b"lx_audio_supports_opus\0")?,
                lx_audio_new: *lib.get(b"lx_audio_new\0")?,
                lx_audio_free: *lib.get(b"lx_audio_free\0")?,
                lx_audio_open: *lib.get(b"lx_audio_open\0")?,
                lx_audio_open_w: *lib.get(b"lx_audio_open_w\0")?,
                lx_audio_open_range: *lib.get(b"lx_audio_open_range\0")?,
                lx_audio_queue_path_w: *lib.get(b"lx_audio_queue_path_w\0")?,
                lx_audio_cancel_queue: *lib.get(b"lx_audio_cancel_queue\0")?,
                lx_audio_unload: *lib.get(b"lx_audio_unload\0")?,
                lx_audio_play: *lib.get(b"lx_audio_play\0")?,
                lx_audio_pause: *lib.get(b"lx_audio_pause\0")?,
                lx_audio_rate: *lib.get(b"lx_audio_rate\0")?,
                lx_audio_channels: *lib.get(b"lx_audio_channels\0")?,
                lx_audio_length: *lib.get(b"lx_audio_length\0")?,
                lx_audio_position: *lib.get(b"lx_audio_position\0")?,
                lx_audio_seek: *lib.get(b"lx_audio_seek\0")?,
                lx_audio_ended: *lib.get(b"lx_audio_ended\0")?,
                lx_audio_output_rerouted: *lib.get(b"lx_audio_output_rerouted\0")?,
                lx_audio_volume: *lib.get(b"lx_audio_volume\0")?,
                _lib: lib,
            };
            let abi = (api.lx_audio_abi)();
            ensure!(abi == 1, "Unexpected lxaudio ABI version: {abi}");
            Ok(api)
        }
    }

    pub fn capabilities(&self) -> AudioCapabilities {
        unsafe {
            AudioCapabilities {
                abi_version: (self.lx_audio_abi)(),
                supports_vorbis: (self.lx_audio_supports_vorbis)() == 1,
                supports_opus: (self.lx_audio_supports_opus)() == 1,
            }
        }
    }
}

pub struct NativeAudioPlayer {
    api: &'static NativeAudioApi,
    handle: *mut c_void,
    active_range: Option<Arc<HttpRangeStream>>,
}

// Safety: Handle is owned exclusively and callers synchronize access via Mutex/single owner.
unsafe impl Send for NativeAudioPlayer {}

unsafe extern "C" fn range_read_trampoline(
    opaque: *mut c_void,
    offset: u64,
    out: *mut c_void,
    wanted: c_int,
) -> c_int {
    if opaque.is_null() || out.is_null() || wanted <= 0 {
        return -1;
    }
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| unsafe {
        let stream = &*(opaque as *const HttpRangeStream);
        let slice = std::slice::from_raw_parts_mut(out as *mut u8, wanted as usize);
        stream.read_at(offset, slice)
    }));
    result.unwrap_or(-1)
}

impl NativeAudioPlayer {
    pub fn new(silent: bool) -> Result<Self> {
        let api = NativeAudioApi::global()?;
        let handle = unsafe { (api.lx_audio_new)(if silent { 1 } else { 0 }) };
        ensure!(!handle.is_null(), "Failed to initialize native audio device");
        Ok(Self {
            api,
            handle,
            active_range: None,
        })
    }

    /// Stops any range-backed source, unloads it, and only then releases the stream.
    fn release_source(&mut self) {
        if let Some(old) = self.active_range.as_ref() {
            old.stop();
        }
        unsafe { (self.api.lx_audio_unload)(self.handle) };
        self.active_range = None;
    }

    pub fn open(&mut self, path: &Path) -> Result<i64> {
        ensure!(path.is_file(), "Audio file does not exist: {}", path.display());
        self.release_source();
        let wide: Vec<u16> = path.as_os_str().encode_wide().chain(Some(0)).collect();
        let code = unsafe { (self.api.lx_audio_open_w)(self.handle, wide.as_ptr()) };
        if code != 0 {
            if let Ok(c_path) = CString::new(path.to_string_lossy().as_bytes()) {
                let fallback = unsafe { (self.api.lx_audio_open)(self.handle, c_path.as_ptr()) };
                ensure!(fallback == 0, "Failed to open audio (code {fallback})");
            } else {
                anyhow::bail!("Failed to open audio (code {code})");
            }
        }
        Ok(self.duration_ms())
    }

    pub fn open_range(&mut self, stream: Arc<HttpRangeStream>) -> Result<i64> {
        self.release_source();
        self.active_range = Some(Arc::clone(&stream));
        let opaque = Arc::as_ptr(self.active_range.as_ref().expect("active range")) as *mut c_void;
        let code = unsafe {
            (self.api.lx_audio_open_range)(
                self.handle,
                stream.format(),
                stream.length(),
                range_read_trampoline,
                opaque,
            )
        };
        if code != 0 {
            self.active_range = None;
            anyhow::bail!("Failed to open audio range (code {code})");
        }
        Ok(self.duration_ms())
    }

    pub fn queue_next(&mut self, path: &Path) -> Result<Option<(i32, i64)>> {
        if !path.is_file() {
            return Ok(None);
        }
        let wide: Vec<u16> = path.as_os_str().encode_wide().chain(Some(0)).collect();
        let mut duration: i64 = 0;
        let lane = unsafe { (self.api.lx_audio_queue_path_w)(self.handle, wide.as_ptr(), &mut duration) };
        if (0..=1).contains(&lane) && duration > 0 {
            Ok(Some((lane, duration)))
        } else {
            Ok(None)
        }
    }

    pub fn cancel_queue(&mut self) -> bool {
        unsafe { (self.api.lx_audio_cancel_queue)(self.handle) != 0 }
    }

    pub fn unload(&mut self) {
        self.release_source();
    }

    pub fn play(&mut self) -> Result<()> {
        let code = unsafe { (self.api.lx_audio_play)(self.handle) };
        ensure!(code == 0, "Failed to start audio playback (code {code})");
        Ok(())
    }

    pub fn pause(&mut self) {
        unsafe { (self.api.lx_audio_pause)(self.handle) };
    }

    pub fn seek_ms(&mut self, ms: i64) -> Result<()> {
        let code = unsafe { (self.api.lx_audio_seek)(self.handle, ms.max(0)) };
        ensure!(code == 0, "Failed to seek audio (code {code})");
        Ok(())
    }

    pub fn position_ms(&self) -> i64 {
        unsafe { (self.api.lx_audio_position)(self.handle) }
    }

    pub fn duration_ms(&self) -> i64 {
        unsafe { (self.api.lx_audio_length)(self.handle) }
    }

    pub fn sample_rate(&self) -> i32 {
        unsafe { (self.api.lx_audio_rate)(self.handle) }
    }

    pub fn channels(&self) -> i32 {
        unsafe { (self.api.lx_audio_channels)(self.handle) }
    }

    pub fn ended(&self) -> bool {
        unsafe { (self.api.lx_audio_ended)(self.handle) != 0 }
    }

    pub fn output_rerouted(&self) -> bool {
        unsafe { (self.api.lx_audio_output_rerouted)(self.handle) != 0 }
    }

    pub fn set_volume(&mut self, volume: f32) {
        unsafe { (self.api.lx_audio_volume)(self.handle, volume.clamp(0.0, 1.0)) };
    }
}

impl Drop for NativeAudioPlayer {
    fn drop(&mut self) {
        if let Some(old) = self.active_range.as_ref() {
            old.stop();
        }
        if !self.handle.is_null() {
            unsafe { (self.api.lx_audio_free)(self.handle) };
            self.handle = std::ptr::null_mut();
        }
        self.active_range = None;
    }
}
