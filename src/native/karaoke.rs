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

    /// Decodes any supported audio file into interleaved float32 PCM (default `44100` Hz, `2` channels).
    pub fn decode_to_pcm(
        &self,
        input_path: &Path,
        out_pcm: &Path,
        sample_rate: i32,
        channels: i32,
    ) -> Result<()> {
        ensure!(input_path.is_file(), "Input audio not found: {}", input_path.display());
        let c_in = CString::new(input_path.to_string_lossy().as_bytes())?;
        let c_out = CString::new(out_pcm.to_string_lossy().as_bytes())?;
        let rc = unsafe {
            (self.lx_karaoke_decode_to_pcm)(c_in.as_ptr(), c_out.as_ptr(), sample_rate, channels)
        };
        ensure!(rc == 0, "lx_karaoke_decode_to_pcm failed with code {rc}");
        Ok(())
    }
}

fn c_path(path: Option<&Path>) -> Result<CString> {
    match path {
        Some(path) => Ok(CString::new(path.to_string_lossy().as_bytes())?),
        None => Ok(CString::new("")?),
    }
}

/// Dual-track synced karaoke playback session (accompaniment + guide vocal + mic capture).
pub struct NativeKaraokeSession {
    api: &'static NativeKaraokeApi,
    handle: *mut c_void,
}

unsafe impl Send for NativeKaraokeSession {}

impl NativeKaraokeSession {
    #[allow(clippy::too_many_arguments)]
    pub fn open(
        acc_pcm: &Path,
        voc_pcm: Option<&Path>,
        rec_out_pcm: Option<&Path>,
        enable_mic: bool,
        silent: bool,
        playback_device_index: i32,
        capture_device_index: i32,
    ) -> Result<Self> {
        let api = NativeKaraokeApi::global()?;
        let c_acc = c_path(Some(acc_pcm))?;
        let c_voc = c_path(voc_pcm)?;
        let c_rec = c_path(rec_out_pcm)?;
        let handle = unsafe {
            (api.lx_karaoke_open_ex)(
                c_acc.as_ptr(),
                c_voc.as_ptr(),
                c_rec.as_ptr(),
                enable_mic as c_int,
                silent as c_int,
                playback_device_index,
                capture_device_index,
            )
        };
        ensure!(!handle.is_null(), "Failed to open karaoke session: {}", acc_pcm.display());
        Ok(Self { api, handle })
    }

    pub fn play(&self) -> Result<()> {
        let rc = unsafe { (self.api.lx_karaoke_play)(self.handle) };
        ensure!(rc == 0, "lx_karaoke_play failed with code {rc}");
        Ok(())
    }

    pub fn pause(&self) {
        let _ = unsafe { (self.api.lx_karaoke_pause)(self.handle) };
    }

    pub fn seek_ms(&self, ms: i64) -> Result<()> {
        let rc = unsafe { (self.api.lx_karaoke_seek_ms)(self.handle, ms.max(0)) };
        ensure!(rc == 0, "lx_karaoke_seek_ms failed with code {rc}");
        Ok(())
    }

    pub fn position_ms(&self) -> u64 {
        unsafe { (self.api.lx_karaoke_position_ms)(self.handle) }.max(0) as u64
    }

    pub fn duration_ms(&self) -> u64 {
        unsafe { (self.api.lx_karaoke_duration_ms)(self.handle) }.max(0) as u64
    }

    pub fn is_playing(&self) -> bool {
        unsafe { (self.api.lx_karaoke_is_playing)(self.handle) != 0 }
    }

    pub fn set_gains(&self, acc_gain: f32, voc_gain: f32) {
        unsafe { (self.api.lx_karaoke_set_gains)(self.handle, acc_gain, voc_gain) };
    }

    pub fn set_pitch_shift(&self, semitones: f32) {
        unsafe { (self.api.lx_karaoke_set_pitch_shift)(self.handle, semitones) };
    }

    pub fn pitch_shift(&self) -> f32 {
        unsafe { (self.api.lx_karaoke_get_pitch_shift)(self.handle) }
    }

    pub fn set_monitor_preset(&self, gain: f32, preset: i32) {
        unsafe { (self.api.lx_karaoke_set_monitor_preset)(self.handle, gain, preset) };
    }

    pub fn set_exclusive(&self, enable: bool) -> bool {
        unsafe { (self.api.lx_karaoke_set_exclusive)(self.handle, enable as c_int) != 0 }
    }

    pub fn is_exclusive(&self) -> bool {
        unsafe { (self.api.lx_karaoke_is_exclusive)(self.handle) != 0 }
    }

    pub fn monitor_latency_ms(&self) -> i32 {
        unsafe { (self.api.lx_karaoke_get_monitor_latency_ms)(self.handle) }
    }

    pub fn poll_mic(&self, buf: &mut [f32]) -> usize {
        if buf.is_empty() {
            return 0;
        }
        let max_frames = buf.len().min(c_int::MAX as usize) as c_int;
        let read = unsafe {
            (self.api.lx_karaoke_poll_mic)(self.handle, buf.as_mut_ptr(), max_frames)
        };
        read.max(0) as usize
    }
}

impl Drop for NativeKaraokeSession {
    fn drop(&mut self) {
        if !self.handle.is_null() {
            unsafe { (self.api.lx_karaoke_close)(self.handle) };
            self.handle = std::ptr::null_mut();
        }
    }
}

/// Review mix session (accompaniment + recorded mono vocal with offset & reverb).
pub struct NativeKaraokeReviewSession {
    api: &'static NativeKaraokeApi,
    handle: *mut c_void,
}

unsafe impl Send for NativeKaraokeReviewSession {}

impl NativeKaraokeReviewSession {
    pub fn open(
        acc_pcm: &Path,
        rec_mono_pcm: Option<&Path>,
        silent: bool,
        playback_device_index: i32,
    ) -> Result<Self> {
        let api = NativeKaraokeApi::global()?;
        let c_acc = c_path(Some(acc_pcm))?;
        let c_rec = c_path(rec_mono_pcm)?;
        let handle = unsafe {
            (api.lx_karaoke_open_review_ex)(
                c_acc.as_ptr(),
                c_rec.as_ptr(),
                silent as c_int,
                playback_device_index,
            )
        };
        ensure!(!handle.is_null(), "Failed to open karaoke review session: {}", acc_pcm.display());
        Ok(Self { api, handle })
    }

    pub fn play(&self) -> Result<()> {
        let rc = unsafe { (self.api.lx_karaoke_play)(self.handle) };
        ensure!(rc == 0, "lx_karaoke_play failed with code {rc}");
        Ok(())
    }

    pub fn pause(&self) {
        let _ = unsafe { (self.api.lx_karaoke_pause)(self.handle) };
    }

    pub fn seek_ms(&self, ms: i64) -> Result<()> {
        let rc = unsafe { (self.api.lx_karaoke_seek_ms)(self.handle, ms.max(0)) };
        ensure!(rc == 0, "lx_karaoke_seek_ms failed with code {rc}");
        Ok(())
    }

    pub fn position_ms(&self) -> u64 {
        unsafe { (self.api.lx_karaoke_position_ms)(self.handle) }.max(0) as u64
    }

    pub fn duration_ms(&self) -> u64 {
        unsafe { (self.api.lx_karaoke_duration_ms)(self.handle) }.max(0) as u64
    }

    pub fn is_playing(&self) -> bool {
        unsafe { (self.api.lx_karaoke_is_playing)(self.handle) != 0 }
    }

    pub fn set_mix(&self, acc_gain: f32, rec_gain: f32, offset_ms: i32, reverb_wet: f32) {
        unsafe {
            (self.api.lx_karaoke_set_review_mix)(self.handle, acc_gain, rec_gain, offset_ms, reverb_wet)
        };
    }

    pub fn set_pitch_shift(&self, semitones: f32) {
        unsafe { (self.api.lx_karaoke_set_pitch_shift)(self.handle, semitones) };
    }
}

impl Drop for NativeKaraokeReviewSession {
    fn drop(&mut self) {
        if !self.handle.is_null() {
            unsafe { (self.api.lx_karaoke_close)(self.handle) };
            self.handle = std::ptr::null_mut();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::f32::consts::TAU;
    use std::fs;
    use std::path::PathBuf;
    use std::time::{Duration, Instant};
    use crate::core::karaoke_models::retry_sharing;

    fn temp_dir(label: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "lx_karaoke_native_{label}_{}_{}",
            std::process::id(),
            uuid::Uuid::new_v4()
        ));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn write_pcm(path: &Path, channels: usize, frames: usize, mut sample: impl FnMut(usize) -> f32) {
        let mut bytes = Vec::with_capacity(frames * channels * 4);
        for i in 0..frames {
            let value = sample(i);
            for _ in 0..channels {
                bytes.extend_from_slice(&value.to_le_bytes());
            }
        }
        retry_sharing(|| fs::write(path, &bytes)).unwrap();
    }

    fn write_test_wav(path: &Path, sample_rate: u32, channels: u16, frames: usize, sample: i16) {
        let data_bytes = (frames * channels as usize * 2) as u32;
        let mut bytes = Vec::with_capacity(44 + data_bytes as usize);
        bytes.extend_from_slice(b"RIFF");
        bytes.extend_from_slice(&(36 + data_bytes).to_le_bytes());
        bytes.extend_from_slice(b"WAVE");
        bytes.extend_from_slice(b"fmt ");
        bytes.extend_from_slice(&16u32.to_le_bytes());
        bytes.extend_from_slice(&1u16.to_le_bytes());
        bytes.extend_from_slice(&channels.to_le_bytes());
        bytes.extend_from_slice(&sample_rate.to_le_bytes());
        bytes.extend_from_slice(&(sample_rate * channels as u32 * 2).to_le_bytes());
        bytes.extend_from_slice(&(channels * 2).to_le_bytes());
        bytes.extend_from_slice(&16u16.to_le_bytes());
        bytes.extend_from_slice(b"data");
        bytes.extend_from_slice(&data_bytes.to_le_bytes());
        for _ in 0..frames * channels as usize {
            bytes.extend_from_slice(&sample.to_le_bytes());
        }
        retry_sharing(|| fs::write(path, &bytes)).unwrap();
    }

    #[test]
    fn decode_to_pcm_converts_wav_to_stereo_float_pcm() {
        let api = NativeKaraokeApi::global().expect("lxaudio.dll should load");
        let dir = temp_dir("decode");
        let wav = dir.join("tone.wav");
        let pcm = dir.join("tone.pcm");
        write_test_wav(&wav, 22_050, 1, 22_050, 8192);
        api.decode_to_pcm(&wav, &pcm, 44_100, 2)
            .expect("decode to pcm should succeed");

        let bytes = retry_sharing(|| fs::read(&pcm)).unwrap();
        let frames = bytes.len() / 8;
        assert!((44_090..=44_110).contains(&frames), "frames={frames}");
        for i in (frames / 2)..(frames / 2 + 64) {
            let left = f32::from_le_bytes(bytes[i * 8..i * 8 + 4].try_into().unwrap());
            let right = f32::from_le_bytes(bytes[i * 8 + 4..i * 8 + 8].try_into().unwrap());
            assert!((left - 0.25).abs() < 0.02, "left={left}");
            assert!((left - right).abs() < 1e-4, "left={left} right={right}");
        }

        // Mono output has half the frame stride.
        let mono = dir.join("mono.pcm");
        api.decode_to_pcm(&wav, &mono, 44_100, 1).unwrap();
        assert_eq!(fs::read(&mono).unwrap().len(), frames * 4);

        // Missing input is rejected before crossing the FFI boundary.
        assert!(api.decode_to_pcm(&dir.join("missing.wav"), &pcm, 44_100, 2).is_err());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn silent_session_plays_seeks_and_reports_state() {
        let dir = temp_dir("session");
        let acc = dir.join("acc.pcm");
        let voc = dir.join("voc.pcm");
        let frames = 44_100usize;
        write_pcm(&acc, 2, frames, |i| {
            0.2 * (TAU * 440.0 * i as f32 / 44_100.0).sin()
        });
        write_pcm(&voc, 2, frames, |_| 0.1);

        let session = NativeKaraokeSession::open(&acc, Some(&voc), None, false, true, -1, -1)
            .expect("silent session should open");
        assert_eq!(session.duration_ms(), 1000);
        assert_eq!(session.position_ms(), 0);
        assert!(!session.is_playing());
        assert!(session.seek_ms(500).is_ok());
        assert_eq!(session.position_ms(), 500);
        assert!(session.seek_ms(9_999_999).is_ok());
        assert_eq!(session.position_ms(), 1000);
        assert!(session.seek_ms(-5).is_ok());
        assert_eq!(session.position_ms(), 0);
        assert!(session.seek_ms(0).is_ok());

        session.set_gains(0.8, 0.2);
        session.set_pitch_shift(-2.0);
        assert!((session.pitch_shift() + 2.0).abs() < 1e-4);
        session.set_monitor_preset(8.0, 1);
        assert!(!session.set_exclusive(true), "silent mode cannot use exclusive output");
        assert!(!session.is_exclusive());
        assert!(session.monitor_latency_ms() >= 0);

        let mut mic = [0.0f32; 64];
        assert_eq!(session.poll_mic(&mut mic), 0);
        assert_eq!(session.poll_mic(&mut []), 0);

        session.play().expect("silent playback should start");
        assert!(session.is_playing());
        let deadline = Instant::now() + Duration::from_secs(3);
        while session.position_ms() < 80 && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(session.position_ms() >= 80, "position={}", session.position_ms());
        session.pause();
        assert!(!session.is_playing());
        let paused = session.position_ms();
        std::thread::sleep(Duration::from_millis(120));
        assert!(session.position_ms().abs_diff(paused) <= 10);
        drop(session);

        // Optional guide vocal / capture output paths may be omitted.
        let session = NativeKaraokeSession::open(&acc, None, None, false, true, -1, -1)
            .expect("accompaniment-only session should open");
        assert_eq!(session.duration_ms(), 1000);
        drop(session);

        assert!(NativeKaraokeSession::open(&dir.join("missing.pcm"), None, None, false, true, -1, -1).is_err());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn silent_review_session_mixes_seeks_and_plays() {
        let dir = temp_dir("review");
        let acc = dir.join("acc.pcm");
        let rec = dir.join("rec.pcm");
        let frames = 44_100usize;
        write_pcm(&acc, 2, frames, |_| 0.15);
        write_pcm(&rec, 1, frames, |_| 0.1);

        let review = NativeKaraokeReviewSession::open(&acc, Some(&rec), true, -1)
            .expect("silent review session should open");
        assert_eq!(review.duration_ms(), 1000);
        assert_eq!(review.position_ms(), 0);
        assert!(!review.is_playing());
        review.set_mix(0.7, 1.0, 120, 0.35);
        review.set_mix(0.7, 1.0, -80, 0.2);
        review.set_pitch_shift(2.0);
        assert!(review.seek_ms(250).is_ok());
        assert_eq!(review.position_ms(), 250);

        review.play().expect("silent review playback should start");
        assert!(review.is_playing());
        let deadline = Instant::now() + Duration::from_secs(3);
        while review.position_ms() < 280 && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(review.position_ms() >= 280, "position={}", review.position_ms());
        review.pause();
        assert!(!review.is_playing());
        drop(review);

        let review = NativeKaraokeReviewSession::open(&acc, None, true, -1)
            .expect("review without recording should open");
        assert_eq!(review.duration_ms(), 1000);
        let _ = fs::remove_dir_all(&dir);
    }
}
