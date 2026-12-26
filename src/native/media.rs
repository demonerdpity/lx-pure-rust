use anyhow::{Context, Result, bail, ensure};
use libloading::Library;
use std::ffi::{c_int, c_void};
use std::os::windows::ffi::{OsStrExt, OsStringExt};
use std::path::PathBuf;
use std::sync::{Arc, Mutex, OnceLock};

use super::find_native_dll;

const MAX_DURATION_MS: u64 = 86_400_000;
const MAX_TEXT_CHARS: usize = 240;

type MediaActionCallback = extern "C" fn(c_int, i64);

pub struct NativeMediaApi {
    _lib: Library,
    lx_trim_working_set: unsafe extern "C" fn() -> c_int,
    lx_dialog_pick_folder: unsafe extern "C" fn(*mut c_void, *const u16, *mut u16, c_int) -> c_int,
    lx_dialog_open_files: unsafe extern "C" fn(
        *mut c_void,
        *const u16,
        *const u16,
        *const u16,
        c_int,
        *mut u16,
        c_int,
    ) -> c_int,
    lx_dialog_save_file: unsafe extern "C" fn(
        *mut c_void,
        *const u16,
        *const u16,
        *const u16,
        *const u16,
        *mut u16,
        c_int,
    ) -> c_int,
    lx_media_open: unsafe extern "C" fn(*mut c_void, MediaActionCallback, *mut *mut c_void) -> c_int,
    lx_media_update: unsafe extern "C" fn(
        *mut c_void,
        c_int,
        c_int,
        c_int,
        c_int,
        *const u16,
        *const u16,
    ) -> c_int,
    lx_media_timeline: unsafe extern "C" fn(*mut c_void, i64, i64) -> c_int,
    lx_media_verify: unsafe extern "C" fn(*mut c_void, c_int, *const u16) -> c_int,
    lx_media_close: unsafe extern "C" fn(*mut c_void),
    lx_set_window_chrome: unsafe extern "C" fn(*mut c_void, c_int, c_int) -> c_int,
}

unsafe impl Send for NativeMediaApi {}
unsafe impl Sync for NativeMediaApi {}

static MEDIA_API: OnceLock<Result<NativeMediaApi, String>> = OnceLock::new();

fn to_wide_nul(s: &str) -> Vec<u16> {
    std::ffi::OsStr::new(s).encode_wide().chain(Some(0)).collect()
}

fn from_wide_nul(buf: &[u16]) -> String {
    let end = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
    std::ffi::OsString::from_wide(&buf[..end])
        .to_string_lossy()
        .into_owned()
}

impl NativeMediaApi {
    pub fn global() -> Result<&'static NativeMediaApi> {
        let res = MEDIA_API.get_or_init(|| Self::load().map_err(|e| format!("{e:#}")));
        match res {
            Ok(api) => Ok(api),
            Err(msg) => anyhow::bail!("{msg}"),
        }
    }

    fn load() -> Result<Self> {
        let path = find_native_dll("lxmedia.dll")?;
        unsafe {
            let lib = Library::new(&path)
                .with_context(|| format!("Failed to load {}", path.display()))?;
            Ok(Self {
                lx_trim_working_set: *lib.get(b"lx_trim_working_set\0")?,
                lx_dialog_pick_folder: *lib.get(b"lx_dialog_pick_folder\0")?,
                lx_dialog_open_files: *lib.get(b"lx_dialog_open_files\0")?,
                lx_dialog_save_file: *lib.get(b"lx_dialog_save_file\0")?,
                lx_media_open: *lib.get(b"lx_media_open\0")?,
                lx_media_update: *lib.get(b"lx_media_update\0")?,
                lx_media_timeline: *lib.get(b"lx_media_timeline\0")?,
                lx_media_verify: *lib.get(b"lx_media_verify\0")?,
                lx_media_close: *lib.get(b"lx_media_close\0")?,
                lx_set_window_chrome: *lib.get(b"lx_set_window_chrome\0")?,
                _lib: lib,
            })
        }
    }

    pub fn trim_working_set(&self) -> bool {
        unsafe { (self.lx_trim_working_set)() != 0 }
    }

    /// Applies dark title-bar, rounded corners and border color via DWM.
    pub fn set_window_chrome(&self, hwnd: isize, dark_mode: bool, round_corners: bool) -> bool {
        if hwnd == 0 {
            return false;
        }
        let rc = unsafe {
            (self.lx_set_window_chrome)(
                hwnd as *mut c_void,
                dark_mode as c_int,
                round_corners as c_int,
            )
        };
        rc == 0
    }

    /// Shows the native Windows 11 folder picker dialog. Returns `None` if cancelled.
    pub fn pick_folder(&self, title: &str) -> Option<PathBuf> {
        let w_title = to_wide_nul(title);
        let mut buf = vec![0u16; 32768];
        let rc = unsafe {
            (self.lx_dialog_pick_folder)(
                std::ptr::null_mut(),
                w_title.as_ptr(),
                buf.as_mut_ptr(),
                buf.len() as c_int,
            )
        };
        if rc > 0 {
            let s = from_wide_nul(&buf);
            if !s.is_empty() {
                return Some(PathBuf::from(s));
            }
        }
        None
    }

    /// Shows the native Windows 11 file open dialog.
    pub fn open_files(
        &self,
        title: &str,
        filter_name: &str,
        filter_spec: &str,
        multi_select: bool,
    ) -> Vec<PathBuf> {
        let w_title = to_wide_nul(title);
        let w_name = to_wide_nul(filter_name);
        let w_spec = to_wide_nul(filter_spec);
        let mut buf = vec![0u16; 65536];
        let rc = unsafe {
            (self.lx_dialog_open_files)(
                std::ptr::null_mut(),
                w_title.as_ptr(),
                w_name.as_ptr(),
                w_spec.as_ptr(),
                if multi_select { 1 } else { 0 },
                buf.as_mut_ptr(),
                buf.len() as c_int,
            )
        };
        if rc <= 0 {
            return Vec::new();
        }
        from_wide_nul(&buf)
            .lines()
            .filter(|l| !l.trim().is_empty())
            .map(PathBuf::from)
            .collect()
    }

    /// Shows the native Windows 11 save file dialog.
    pub fn save_file(
        &self,
        title: &str,
        default_name: &str,
        filter_name: &str,
        filter_spec: &str,
    ) -> Option<PathBuf> {
        let w_title = to_wide_nul(title);
        let w_default = to_wide_nul(default_name);
        let w_name = to_wide_nul(filter_name);
        let w_spec = to_wide_nul(filter_spec);
        let mut buf = vec![0u16; 32768];
        let rc = unsafe {
            (self.lx_dialog_save_file)(
                std::ptr::null_mut(),
                w_title.as_ptr(),
                w_default.as_ptr(),
                w_name.as_ptr(),
                w_spec.as_ptr(),
                buf.as_mut_ptr(),
                buf.len() as c_int,
            )
        };
        if rc > 0 {
            let s = from_wide_nul(&buf);
            if !s.is_empty() {
                return Some(PathBuf::from(s));
            }
        }
        None
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum SmtcStatus {
    #[default]
    Closed = 0,
    Paused = 1,
    Playing = 2,
    Changing = 3,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SmtcAction {
    Play,
    Pause,
    Previous,
    Next,
    SeekMs(u64),
}

type SmtcCallback = dyn Fn(SmtcAction) + Send + Sync;

static SMTC_CALLBACK: Mutex<Option<Arc<SmtcCallback>>> = Mutex::new(None);

#[cfg(test)]
pub(crate) static SMTC_TEST_LOCK: Mutex<()> = Mutex::new(());

fn sanitize_text(text: &str) -> String {
    text.chars()
        .filter(|c| !c.is_control())
        .take(MAX_TEXT_CHARS)
        .collect()
}

fn decode_smtc_action(action: c_int, value: i64) -> Option<SmtcAction> {
    match action {
        1 => Some(SmtcAction::Play),
        2 => Some(SmtcAction::Pause),
        3 => Some(SmtcAction::Previous),
        4 => Some(SmtcAction::Next),
        5 if (0..=(MAX_DURATION_MS as i64)).contains(&value) => {
            Some(SmtcAction::SeekMs(value as u64))
        }
        _ => None,
    }
}

extern "C" fn smtc_trampoline(action: c_int, value: i64) {
    let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let callback = SMTC_CALLBACK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone();
        if let (Some(callback), Some(action)) = (callback, decode_smtc_action(action, value)) {
            callback(action);
        }
    }));
}

fn clear_smtc_callback() {
    let mut slot = SMTC_CALLBACK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    *slot = None;
}

#[derive(Clone)]
struct SmtcSnapshot {
    status: SmtcStatus,
    can_prev: bool,
    can_next: bool,
    title: String,
    artist: String,
    duration_ms: u64,
    position_bucket: u64,
}

/// Owns one system media transport controls session tied to a live window handle.
pub struct SmtcSession {
    api: &'static NativeMediaApi,
    handle: *mut c_void,
    snapshot: Option<SmtcSnapshot>,
}

impl SmtcSession {
    /// Opens a session whose callbacks are valid until the returned session is dropped.
    pub fn open(hwnd: isize, on_action: Box<dyn Fn(SmtcAction) + Send + Sync>) -> Result<Self> {
        if hwnd == 0 {
            bail!("Windows 媒体会话缺少窗口句柄。");
        }
        let api = NativeMediaApi::global()?;
        {
            let mut slot = SMTC_CALLBACK
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            *slot = Some(Arc::from(on_action));
        }
        let mut handle: *mut c_void = std::ptr::null_mut();
        let rc = unsafe { (api.lx_media_open)(hwnd as *mut c_void, smtc_trampoline, &mut handle) };
        if rc != 0 || handle.is_null() {
            clear_smtc_callback();
            bail!("Windows 媒体会话初始化失败（0x{:08X}）。", rc as u32);
        }
        Ok(Self {
            api,
            handle,
            snapshot: None,
        })
    }

    /// Pushes the current playback state to SMTC, skipping redundant update calls.
    pub fn update(
        &mut self,
        status: SmtcStatus,
        can_prev: bool,
        can_next: bool,
        title: &str,
        artist: &str,
        pos_ms: u64,
        dur_ms: u64,
    ) -> Result<()> {
        let title = sanitize_text(title);
        let artist = sanitize_text(artist);
        let duration = dur_ms.min(MAX_DURATION_MS);
        let position = pos_ms.min(duration);
        let bucket = position / 5000;

        let previous = self.snapshot.as_ref();
        let metadata_changed =
            previous.is_none_or(|s| s.title != title || s.artist != artist);
        let controls_changed = previous.is_none_or(|s| {
            s.status != status || s.can_prev != can_prev || s.can_next != can_next
        });

        if metadata_changed || controls_changed {
            let w_title = to_wide_nul(&title);
            let w_artist = to_wide_nul(&artist);
            let rc = unsafe {
                (self.api.lx_media_update)(
                    self.handle,
                    status as c_int,
                    can_prev as c_int,
                    can_next as c_int,
                    metadata_changed as c_int,
                    w_title.as_ptr(),
                    w_artist.as_ptr(),
                )
            };
            ensure!(rc == 0, "Windows 媒体会话更新失败（0x{:08X}）。", rc as u32);
        }

        if duration > 0
            && (metadata_changed
                || controls_changed
                || previous.is_none_or(|s| {
                    s.duration_ms != duration || s.position_bucket != bucket
                }))
        {
            let rc =
                unsafe { (self.api.lx_media_timeline)(self.handle, position as i64, duration as i64) };
            ensure!(rc == 0, "Windows 媒体时间轴更新失败（0x{:08X}）。", rc as u32);
        }

        self.snapshot = Some(SmtcSnapshot {
            status,
            can_prev,
            can_next,
            title,
            artist,
            duration_ms: duration,
            position_bucket: bucket,
        });
        Ok(())
    }

    /// Reads back the registered session state; used to verify the native bridge.
    pub fn verify(&self, status: SmtcStatus, title: &str) -> bool {
        let title = sanitize_text(title);
        let w_title = to_wide_nul(&title);
        let rc = unsafe {
            (self.api.lx_media_verify)(self.handle, status as c_int, w_title.as_ptr())
        };
        rc == 0
    }
}

impl Drop for SmtcSession {
    fn drop(&mut self) {
        unsafe { (self.api.lx_media_close)(self.handle) };
        clear_smtc_callback();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows_sys::Win32::UI::WindowsAndMessaging::{CreateWindowExW, DestroyWindow, WS_POPUP};

    fn test_window() -> isize {
        let class = to_wide_nul("STATIC");
        let title = to_wide_nul("LXPureRustMediaTest");
        let hwnd = unsafe {
            CreateWindowExW(
                0,
                class.as_ptr(),
                title.as_ptr(),
                WS_POPUP,
                0,
                0,
                1,
                1,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                std::ptr::null(),
            )
        };
        assert!(!hwnd.is_null(), "failed to create hidden test window");
        hwnd as isize
    }

    fn destroy_window(hwnd: isize) {
        unsafe { DestroyWindow(hwnd as _) };
    }

    #[test]
    fn rejects_invalid_window_for_chrome_and_smtc() {
        let api = NativeMediaApi::global().expect("lxmedia.dll should load");
        assert!(!api.set_window_chrome(0, true, true));
        assert!(SmtcSession::open(0, Box::new(|_| {})).is_err());
    }

    #[test]
    fn smtc_trampoline_dispatches_actions_safely() {
        let _guard = SMTC_TEST_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let hwnd = test_window();
        let seen = Arc::new(Mutex::new(Vec::new()));
        let sink = Arc::clone(&seen);
        let session = SmtcSession::open(
            hwnd,
            Box::new(move |action| sink.lock().expect("seen lock").push(action)),
        )
        .expect("open SMTC session");

        smtc_trampoline(1, 0);
        smtc_trampoline(2, 0);
        smtc_trampoline(3, 0);
        smtc_trampoline(4, 0);
        smtc_trampoline(5, 1234);
        smtc_trampoline(5, -1);
        smtc_trampoline(5, 86_400_001);
        smtc_trampoline(99, 0);
        assert_eq!(
            *seen.lock().expect("seen lock"),
            vec![
                SmtcAction::Play,
                SmtcAction::Pause,
                SmtcAction::Previous,
                SmtcAction::Next,
                SmtcAction::SeekMs(1234),
            ]
        );

        drop(session);
        smtc_trampoline(1, 0);
        assert_eq!(seen.lock().expect("seen lock").len(), 5);
        destroy_window(hwnd);
    }

    #[test]
    fn smtc_session_updates_metadata_controls_and_timeline() {
        let _guard = SMTC_TEST_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let hwnd = test_window();
        let mut session = SmtcSession::open(hwnd, Box::new(|_| {})).expect("open SMTC session");

        session
            .update(
                SmtcStatus::Playing,
                true,
                true,
                "合成\u{0007}曲目",
                "合成作者",
                1_100,
                20_000,
            )
            .expect("playing update");
        assert!(session.verify(SmtcStatus::Playing, "合成曲目"));

        session
            .update(
                SmtcStatus::Playing,
                true,
                true,
                "合成曲目",
                "合成作者",
                5_900,
                20_000,
            )
            .expect("position bucket update");
        assert!(session.verify(SmtcStatus::Playing, "合成曲目"));

        session
            .update(
                SmtcStatus::Paused,
                false,
                true,
                "合成曲目",
                "合成作者",
                5_900,
                20_000,
            )
            .expect("paused update");
        assert!(session.verify(SmtcStatus::Paused, "合成曲目"));

        session
            .update(
                SmtcStatus::Changing,
                false,
                true,
                "合成曲目",
                "合成作者",
                6_000,
                20_000,
            )
            .expect("changing update");
        assert!(session.verify(SmtcStatus::Changing, "合成曲目"));

        session
            .update(SmtcStatus::Closed, false, false, "", "", 0, 0)
            .expect("closed update");
        assert!(session.verify(SmtcStatus::Closed, ""));

        drop(session);
        destroy_window(hwnd);
    }
}
