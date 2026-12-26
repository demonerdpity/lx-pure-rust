use anyhow::{Context, Result, ensure};
use libloading::Library;
use std::ffi::{CString, c_char, c_float, c_int, c_void};
use std::path::Path;
use std::sync::OnceLock;

use super::find_native_dll;

#[derive(Debug, Clone)]
pub struct KaraokeAudioDevice {
    pub index: i32,
    pub is_default: bool,
    pub name: String,
}

#[allow(dead_code)]
pub struct NativeKaraokeApi {
    _lib: Library,
    lx_karaoke_decode_to_pcm: unsafe extern "C" fn(*const c_char, *const c_char, c_int, c_int) -> c_int,
    lx_karaoke_pitch_shift_pcm: unsafe extern "C" fn(*const c_char, *const c_char, c_float) -> c_int,
    lx_karaoke_list_devices: unsafe extern "C" fn(c_int, *mut c_char, c_int) -> c_int,
    lx_karaoke_open_ex: unsafe extern "C" fn(*const c_char, *const c_char, *const c_char, c_int, c_int, c_int, c_int) -> *mut c_void,
    lx_karaoke_open_review_ex: unsafe extern "C" fn(*const c_char, *const c_char, c_int, c_int) -> *mut c_void,
    lx_karaoke_play: unsafe extern "C" fn(*mut c_void) -> c_int,
    lx_karaoke_pause: unsafe extern "C" fn(*mut c_void) -> c_int,
    lx_karaoke_seek_ms: unsafe extern "C" fn(*mut c_void, i64) -> c_int,
    lx_karaoke_position_ms: unsafe extern "C" fn(*mut c_void) -> i64,
    lx_karaoke_duration_ms: unsafe extern "C" fn(*mut c_void) -> i64,
    lx_karaoke_is_playing: unsafe extern "C" fn(*mut c_void) -> c_int,
    lx_karaoke_set_gains: unsafe extern "C" fn(*mut c_void, c_float, c_float),
    lx_karaoke_set_pitch_shift: unsafe extern "C" fn(*mut c_void, c_float),
    lx_karaoke_get_pitch_shift: unsafe extern "C" fn(*mut c_void) -> c_float,
    lx_karaoke_set_monitor_preset: unsafe extern "C" fn(*mut c_void, c_float, c_int),
    lx_karaoke_set_exclusive: unsafe extern "C" fn(*mut c_void, c_int) -> c_int,
    lx_karaoke_get_monitor_latency_ms: unsafe extern "C" fn(*mut c_void) -> c_int,
    lx_karaoke_is_exclusive: unsafe extern "C" fn(*mut c_void) -> c_int,
    lx_karaoke_set_review_mix: unsafe extern "C" fn(*mut c_void, c_float, c_float, c_int, c_float),
    lx_karaoke_poll_mic: unsafe extern "C" fn(*mut c_void, *mut c_float, c_int) -> c_int,
    lx_karaoke_default_output_device: unsafe extern "C" fn(*mut c_char, c_int) -> c_int,
    lx_karaoke_close: unsafe extern "C" fn(*mut c_void),
}

unsafe impl Send for NativeKaraokeApi {}
unsafe impl Sync for NativeKaraokeApi {}

static KARAOKE_API: OnceLock<Result<NativeKaraokeApi, String>> = OnceLock::new();

impl NativeKaraokeApi {
    pub fn global() -> Result<&'static NativeKaraokeApi> {
        let res = KARAOKE_API.get_or_init(|| Self::load().map_err(|e| format!("{e:#}")));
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
            Ok(Self {
                lx_karaoke_decode_to_pcm: *lib.get(b"lx_karaoke_decode_to_pcm\0")?,
                lx_karaoke_pitch_shift_pcm: *lib.get(b"lx_karaoke_pitch_shift_pcm\0")?,
                lx_karaoke_list_devices: *lib.get(b"lx_karaoke_list_devices\0")?,
                lx_karaoke_open_ex: *lib.get(b"lx_karaoke_open_ex\0")?,
                lx_karaoke_open_review_ex: *lib.get(b"lx_karaoke_open_review_ex\0")?,
                lx_karaoke_play: *lib.get(b"lx_karaoke_play\0")?,
                lx_karaoke_pause: *lib.get(b"lx_karaoke_pause\0")?,
                lx_karaoke_seek_ms: *lib.get(b"lx_karaoke_seek_ms\0")?,
                lx_karaoke_position_ms: *lib.get(b"lx_karaoke_position_ms\0")?,
                lx_karaoke_duration_ms: *lib.get(b"lx_karaoke_duration_ms\0")?,
                lx_karaoke_is_playing: *lib.get(b"lx_karaoke_is_playing\0")?,
                lx_karaoke_set_gains: *lib.get(b"lx_karaoke_set_gains\0")?,
                lx_karaoke_set_pitch_shift: *lib.get(b"lx_karaoke_set_pitch_shift\0")?,
                lx_karaoke_get_pitch_shift: *lib.get(b"lx_karaoke_get_pitch_shift\0")?,
                lx_karaoke_set_monitor_preset: *lib.get(b"lx_karaoke_set_monitor_preset\0")?,
                lx_karaoke_set_exclusive: *lib.get(b"lx_karaoke_set_exclusive\0")?,
                lx_karaoke_get_monitor_latency_ms: *lib.get(b"lx_karaoke_get_monitor_latency_ms\0")?,
                lx_karaoke_is_exclusive: *lib.get(b"lx_karaoke_is_exclusive\0")?,
                lx_karaoke_set_review_mix: *lib.get(b"lx_karaoke_set_review_mix\0")?,
                lx_karaoke_poll_mic: *lib.get(b"lx_karaoke_poll_mic\0")?,
                lx_karaoke_default_output_device: *lib.get(b"lx_karaoke_default_output_device\0")?,
                lx_karaoke_close: *lib.get(b"lx_karaoke_close\0")?,
                _lib: lib,
            })
        }
    }

    pub fn list_devices(&self, is_capture: bool) -> Vec<KaraokeAudioDevice> {
        let mut buf = vec![0u8; 65536];
        let count = unsafe {
            (self.lx_karaoke_list_devices)(
                if is_capture { 1 } else { 0 },
                buf.as_mut_ptr() as *mut c_char,
                buf.len() as c_int,
            )
        };
        if count <= 0 {
            return Vec::new();
        }
        let nul = buf.iter().position(|&b| b == 0).unwrap_or(buf.len());
        let text = String::from_utf8_lossy(&buf[..nul]);
        text.lines()
            .filter(|l| !l.is_empty())
            .filter_map(|line| {
                let mut parts = line.splitn(3, '\t');
                let index = parts.next()?.parse::<i32>().ok()?;
                let is_default = parts.next()? == "1";
                let name = parts.next()?.to_string();
                Some(KaraokeAudioDevice { index, is_default, name })
            })
            .take(count as usize)
            .collect()
    }

    pub fn default_output_device(&self) -> Option<String> {
        let mut buf = vec![0u8; 512];
        let rc = unsafe {
            (self.lx_karaoke_default_output_device)(buf.as_mut_ptr() as *mut c_char, buf.len() as c_int)
        };
        if rc != 0 {
            return None;
        }
        let nul = buf.iter().position(|&b| b == 0).unwrap_or(buf.len());
        Some(String::from_utf8_lossy(&buf[..nul]).into_owned())
    }

    pub fn pitch_shift_pcm(&self, in_pcm: &Path, out_pcm: &Path, semitones: f32) -> Result<()> {
        ensure!(in_pcm.is_file(), "Input PCM not found: {}", in_pcm.display());
        let c_in = CString::new(in_pcm.to_string_lossy().as_bytes())?;
        let c_out = CString::new(out_pcm.to_string_lossy().as_bytes())?;
        let rc = unsafe { (self.lx_karaoke_pitch_shift_pcm)(c_in.as_ptr(), c_out.as_ptr(), semitones) };
        ensure!(rc == 0, "lx_karaoke_pitch_shift_pcm failed with code {rc}");
        Ok(())
    }
}
