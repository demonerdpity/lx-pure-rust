use anyhow::{Context, Result};
use libloading::Library;
use std::ffi::{c_int, c_void};
use std::os::windows::ffi::{OsStrExt, OsStringExt};
use std::path::PathBuf;
use std::sync::OnceLock;

use super::find_native_dll;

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
                _lib: lib,
            })
        }
    }

    pub fn trim_working_set(&self) -> bool {
        unsafe { (self.lx_trim_working_set)() != 0 }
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
