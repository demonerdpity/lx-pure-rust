use anyhow::{Context, Result};
use libloading::Library;
use std::ffi::c_int;
use std::sync::OnceLock;

use super::find_native_dll;

pub struct NativeMediaApi {
    _lib: Library,
    lx_trim_working_set: unsafe extern "C" fn() -> c_int,
}

unsafe impl Send for NativeMediaApi {}
unsafe impl Sync for NativeMediaApi {}

static MEDIA_API: OnceLock<Result<NativeMediaApi, String>> = OnceLock::new();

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
                _lib: lib,
            })
        }
    }

    pub fn trim_working_set(&self) -> bool {
        unsafe { (self.lx_trim_working_set)() != 0 }
    }
}
