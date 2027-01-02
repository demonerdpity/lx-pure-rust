// Windows system host: tray icon, global hotkeys, window show/hide, and SMTC bridge.

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use std::collections::VecDeque;
use std::ffi::c_void;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::Duration;
use windows_sys::Win32::Foundation::{
    CloseHandle, ERROR_ALREADY_EXISTS, ERROR_CLASS_ALREADY_EXISTS, GetLastError, HANDLE, HINSTANCE,
    HWND, LPARAM, LRESULT, POINT, WPARAM,
};
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::UI::Input::KeyboardAndMouse::{
    MOD_ALT, MOD_CONTROL, MOD_NOREPEAT, MOD_SHIFT, RegisterHotKey, UnregisterHotKey,
};
use windows_sys::Win32::UI::Shell::{
    NIF_ICON, NIF_MESSAGE, NIF_TIP, NIM_ADD, NIM_DELETE, NIM_MODIFY, NOTIFYICONDATAW,
    Shell_NotifyIconW,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    AppendMenuW, CreatePopupMenu, CreateWindowExW, DefWindowProcW, DestroyIcon, DestroyMenu,
    DestroyWindow, DispatchMessageW, FindWindowW, GWLP_USERDATA, GetCursorPos, GetMessageW,
    GetWindowLongPtrW, GetWindowThreadProcessId, HCURSOR, HICON, HMENU, IDI_APPLICATION,
    IMAGE_ICON, IsIconic, LR_LOADFROMFILE, LoadIconW, LoadImageW, MF_SEPARATOR, MF_STRING, MSG,
    PostMessageW,
    PostQuitMessage, RegisterWindowMessageW, SW_HIDE, SW_RESTORE, SW_SHOW, SetForegroundWindow,
    SetWindowLongPtrW, ShowWindow, TPM_BOTTOMALIGN, TPM_LEFTALIGN, TPM_NONOTIFY, TPM_RETURNCMD,
    TPM_RIGHTBUTTON, TrackPopupMenu, TranslateMessage, WM_APP, WM_CLOSE, WM_CONTEXTMENU,
    WM_DESTROY, WM_HOTKEY, WM_LBUTTONDBLCLK, WM_LBUTTONUP, WM_NULL, WM_RBUTTONUP,
    WS_EX_TOOLWINDOW, WS_POPUP,
};

use super::media::{SmtcAction, SmtcSession, SmtcStatus};
use crate::core::store::data_root;

const WINDOW_CLASS: &str = "SonaSystemHost";
const TRAY_TOOLTIP: &str = "Sona";
const TRAY_ICON_ID: u32 = 1;
const HOTKEY_ID_BASE: i32 = 100;
const SINGLE_INSTANCE_MUTEX: &str = "Local\\SonaMusicSingleInstance";
const WM_TRAY_ICON: u32 = WM_APP + 1;
const WM_APP_HOTKEYS: u32 = WM_APP + 2;
const WM_APP_MEDIA: u32 = WM_APP + 3;
const WM_APP_ACTIVATE: u32 = WM_APP + 4;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum HotkeyAction {
    Previous,
    Toggle,
    Next,
}

impl HotkeyAction {
    pub const ALL: [HotkeyAction; 3] = [Self::Previous, Self::Toggle, Self::Next];

    pub fn label(&self) -> &'static str {
        match self {
            Self::Previous => "上一首",
            Self::Toggle => "播放 / 暂停",
            Self::Next => "下一首",
        }
    }

    fn index(self) -> usize {
        match self {
            Self::Previous => 0,
            Self::Toggle => 1,
            Self::Next => 2,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct HotkeyBindings {
    pub previous: String,
    pub toggle: String,
    pub next: String,
}

impl HotkeyBindings {
    pub fn get(&self, action: HotkeyAction) -> &str {
        match action {
            HotkeyAction::Previous => &self.previous,
            HotkeyAction::Toggle => &self.toggle,
            HotkeyAction::Next => &self.next,
        }
    }

    pub fn set(&mut self, action: HotkeyAction, chord: impl Into<String>) {
        match action {
            HotkeyAction::Previous => self.previous = chord.into(),
            HotkeyAction::Toggle => self.toggle = chord.into(),
            HotkeyAction::Next => self.next = chord.into(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedChord {
    pub mods: u32,
    pub vk: u32,
    pub canonical: String,
}

pub fn parse_chord(raw: &str) -> Result<ParsedChord> {
    if raw.trim().is_empty() {
        bail!("快捷键不能为空。");
    }
    let parts: Vec<String> = raw
        .trim()
        .split('+')
        .map(|part| part.trim().to_ascii_uppercase())
        .collect();
    let mut distinct = parts.clone();
    distinct.sort();
    distinct.dedup();
    if !(2..=4).contains(&parts.len()) || distinct.len() != parts.len() {
        bail!("快捷键需包含且不重复地使用 Ctrl／Alt 等修饰键。");
    }

    let mut mods = 0u32;
    for part in &parts[..parts.len() - 1] {
        let flag = match part.as_str() {
            "CTRL" | "CONTROL" => MOD_CONTROL,
            "ALT" => MOD_ALT,
            "SHIFT" => MOD_SHIFT,
            _ => bail!("只支持 Ctrl、Alt 和 Shift 修饰键。"),
        };
        if mods & flag != 0 {
            bail!("修饰键不能重复。");
        }
        mods |= flag;
    }
    if mods & (MOD_CONTROL | MOD_ALT) == 0 {
        bail!("请至少使用 Ctrl 或 Alt，避免拦截日常输入。");
    }

    let key = parts.last().map(String::as_str).unwrap_or_default();
    let Some(vk) = key_vk(key) else {
        bail!("支持字母、数字、方向键、Space、Home/End/PageUp/PageDown/Insert/Delete 和 F1–F12。");
    };

    let mut canonical = String::new();
    if mods & MOD_CONTROL != 0 {
        canonical.push_str("Ctrl+");
    }
    if mods & MOD_ALT != 0 {
        canonical.push_str("Alt+");
    }
    if mods & MOD_SHIFT != 0 {
        canonical.push_str("Shift+");
    }
    canonical.push_str(key_label(key).unwrap_or(key));
    Ok(ParsedChord {
        mods: mods | MOD_NOREPEAT,
        vk,
        canonical,
    })
}

fn key_label(key: &str) -> Option<&'static str> {
    match key {
        "SPACE" => Some("Space"),
        "LEFT" => Some("Left"),
        "UP" => Some("Up"),
        "RIGHT" => Some("Right"),
        "DOWN" => Some("Down"),
        "HOME" => Some("Home"),
        "END" => Some("End"),
        "PAGEUP" => Some("PageUp"),
        "PAGEDOWN" => Some("PageDown"),
        "INSERT" => Some("Insert"),
        "DELETE" => Some("Delete"),
        _ => None,
    }
}

fn key_vk(key: &str) -> Option<u32> {
    match key {
        "F1" | "F2" | "F3" | "F4" | "F5" | "F6" | "F7" | "F8" | "F9" | "F10" | "F11" | "F12" => {
            Some(0x6F + key[1..].parse::<u32>().ok()?)
        }
        "SPACE" => Some(0x20),
        "LEFT" => Some(0x25),
        "UP" => Some(0x26),
        "RIGHT" => Some(0x27),
        "DOWN" => Some(0x28),
        "HOME" => Some(0x24),
        "END" => Some(0x23),
        "PAGEUP" => Some(0x21),
        "PAGEDOWN" => Some(0x22),
        "INSERT" => Some(0x2D),
        "DELETE" => Some(0x2E),
        _ => {
            let bytes = key.as_bytes();
            (bytes.len() == 1 && (bytes[0].is_ascii_uppercase() || bytes[0].is_ascii_digit()))
                .then(|| bytes[0] as u32)
        }
    }
}

pub fn validate_bindings(bindings: &HotkeyBindings) -> Result<Vec<(HotkeyAction, ParsedChord)>> {
    let mut parsed: Vec<(HotkeyAction, ParsedChord)> = Vec::new();
    for action in HotkeyAction::ALL {
        let raw = bindings.get(action);
        if raw.trim().is_empty() {
            continue;
        }
        let chord = parse_chord(raw)
            .with_context(|| format!("「{}」快捷键设置无效。", action.label()))?;
        if parsed
            .iter()
            .any(|(_, existing)| existing.mods == chord.mods && existing.vk == chord.vk)
        {
            bail!(
                "三个动作不能使用同一个快捷键（「{}」与其他动作重复）。",
                action.label()
            );
        }
        parsed.push((action, chord));
    }
    Ok(parsed)
}

pub struct HotkeyStore {
    file: PathBuf,
}

impl HotkeyStore {
    pub fn default_store() -> Self {
        Self::new(data_root())
    }

    pub fn new(root_dir: impl AsRef<Path>) -> Self {
        Self {
            file: root_dir.as_ref().join("hotkeys.v1.json"),
        }
    }

    pub fn load(&self) -> HotkeyBindings {
        std::fs::read(&self.file)
            .ok()
            .filter(|bytes| bytes.len() <= 4096)
            .and_then(|bytes| serde_json::from_slice(&bytes).ok())
            .unwrap_or_default()
    }

    pub fn save(&self, bindings: &HotkeyBindings) -> Result<()> {
        validate_bindings(bindings)?;
        if let Some(parent) = self.file.parent() {
            std::fs::create_dir_all(parent)
                .with_context(|| format!("无法创建配置目录 {}", parent.display()))?;
        }
        let tmp = self.file.with_extension("json.tmp");
        let bytes = serde_json::to_vec_pretty(bindings).context("序列化快捷键设置失败")?;
        std::fs::write(&tmp, bytes).with_context(|| format!("无法写入 {}", tmp.display()))?;
        if let Err(err) = std::fs::rename(&tmp, &self.file) {
            let _ = std::fs::remove_file(&tmp);
            return Err(err).with_context(|| format!("无法保存 {}", self.file.display()));
        }
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SystemCommand {
    ShowWindow,
    QuitApp,
    TogglePlayPause,
    SetPlaying(bool),
    Previous,
    Next,
    SeekMs(u64),
    ToggleDesktopLyrics,
    UnlockDesktopLyrics,
}

#[derive(Debug, Clone, Default)]
pub struct MediaMetaUpdate {
    pub status: SmtcStatus,
    pub can_prev: bool,
    pub can_next: bool,
    pub title: String,
    pub artist: String,
    pub position_ms: u64,
    pub duration_ms: u64,
}

struct HotkeyRequest {
    wanted: Vec<(HotkeyAction, ParsedChord)>,
    reply: Sender<std::result::Result<(), String>>,
}

#[derive(Default)]
struct Shared {
    pending_media: Mutex<Option<MediaMetaUpdate>>,
    hotkey_requests: Mutex<VecDeque<HotkeyRequest>>,
}

pub struct WinSystemHost {
    hwnd: isize,
    shared: Arc<Shared>,
    thread: Option<JoinHandle<()>>,
}

impl WinSystemHost {
    pub fn start(
        initial_hotkeys: HotkeyBindings,
        enable_tray: bool,
    ) -> Result<(Self, Receiver<SystemCommand>)> {
        let initial = validate_bindings(&initial_hotkeys)?;
        let shared = Arc::new(Shared::default());
        let (cmd_tx, cmd_rx) = mpsc::channel();
        let (ready_tx, ready_rx) = mpsc::channel();
        let shared_for_thread = Arc::clone(&shared);
        let thread = std::thread::Builder::new()
            .name("lx-win-system-host".to_string())
            .spawn(move || pump_thread(ready_tx, initial, enable_tray, shared_for_thread, cmd_tx))
            .context("无法启动 Windows 系统托盘线程")?;
        match ready_rx.recv_timeout(Duration::from_secs(5)) {
            Ok(Ok(hwnd)) => Ok((
                Self {
                    hwnd,
                    shared,
                    thread: Some(thread),
                },
                cmd_rx,
            )),
            Ok(Err(message)) => {
                let _ = thread.join();
                bail!("{message}");
            }
            Err(_) => bail!("Windows 系统托盘线程启动超时。"),
        }
    }

    pub fn update_hotkeys(&self, bindings: HotkeyBindings) -> Result<()> {
        let wanted = validate_bindings(&bindings)?;
        let (reply_tx, reply_rx) = mpsc::channel();
        {
            let mut queue = self
                .shared
                .hotkey_requests
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            queue.push_back(HotkeyRequest {
                wanted,
                reply: reply_tx,
            });
        }
        let posted = unsafe { PostMessageW(self.hwnd as HWND, WM_APP_HOTKEYS, 0, 0) };
        if posted == 0 {
            bail!("无法通知 Windows 快捷键线程。");
        }
        match reply_rx.recv_timeout(Duration::from_secs(2)) {
            Ok(Ok(())) => Ok(()),
            Ok(Err(message)) => bail!("{message}"),
            Err(RecvTimeoutError::Timeout) => bail!("更新全局快捷键超时。"),
            Err(RecvTimeoutError::Disconnected) => bail!("Windows 快捷键线程已停止。"),
        }
    }

    pub fn update_media(&self, meta: MediaMetaUpdate) {
        {
            let mut slot = self
                .shared
                .pending_media
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            *slot = Some(meta);
        }
        unsafe {
            PostMessageW(self.hwnd as HWND, WM_APP_MEDIA, 0, 0);
        }
    }
}

impl Drop for WinSystemHost {
    fn drop(&mut self) {
        if self.hwnd != 0 {
            unsafe {
                PostMessageW(self.hwnd as HWND, WM_CLOSE, 0, 0);
            }
        }
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

fn wide_nul(text: &str) -> Vec<u16> {
    text.encode_utf16().chain(Some(0)).collect()
}

fn write_wide_buf(buf: &mut [u16], text: &str) {
    buf.fill(0);
    let max_chars = buf.len().saturating_sub(1) / 2;
    let end = text
        .char_indices()
        .nth(max_chars)
        .map_or(text.len(), |(index, _)| index);
    for (slot, unit) in buf.iter_mut().zip(text[..end].encode_utf16()) {
        *slot = unit;
    }
}

// `WNDCLASSEXW`/`RegisterClassExW` live behind the `Win32_Graphics_Gdi` feature in
// windows-sys, which this crate does not enable, so declare the tiny ABI locally.
type WndProcFn = Option<unsafe extern "system" fn(HWND, u32, WPARAM, LPARAM) -> LRESULT>;

#[repr(C)]
struct WndClassExW {
    cb_size: u32,
    style: u32,
    lpfn_wnd_proc: WndProcFn,
    cb_cls_extra: i32,
    cb_wnd_extra: i32,
    h_instance: HINSTANCE,
    h_icon: HICON,
    h_cursor: HCURSOR,
    h_br_background: *mut c_void,
    lpsz_menu_name: *const u16,
    lpsz_class_name: *const u16,
    h_icon_sm: HICON,
}

#[link(name = "user32")]
unsafe extern "system" {
    fn RegisterClassExW(wc: *const WndClassExW) -> u16;
}

struct PumpState {
    hwnd: HWND,
    tx: Sender<SystemCommand>,
    shared: Arc<Shared>,
    smtc: Option<SmtcSession>,
    tray_enabled: bool,
    tray_added: bool,
    menu_open: bool,
    taskbar_created_msg: u32,
    tooltip: String,
    icon: HICON,
    icon_owned: bool,
    hotkeys: Vec<(HotkeyAction, ParsedChord)>,
}

impl PumpState {
    fn hotkey_id(action: HotkeyAction) -> i32 {
        HOTKEY_ID_BASE + action.index() as i32
    }

    fn init_tray(&mut self) {
        if !self.tray_enabled {
            return;
        }
        if self.icon.is_null() {
            let (icon, icon_owned) = load_tray_icon();
            self.icon = icon;
            self.icon_owned = icon_owned;
        }
        let mut data: NOTIFYICONDATAW = unsafe { std::mem::zeroed() };
        data.cbSize = std::mem::size_of::<NOTIFYICONDATAW>() as u32;
        data.hWnd = self.hwnd;
        data.uID = TRAY_ICON_ID;
        data.uFlags = NIF_MESSAGE | NIF_ICON | NIF_TIP;
        data.uCallbackMessage = WM_TRAY_ICON;
        data.hIcon = self.icon;
        write_wide_buf(&mut data.szTip, TRAY_TOOLTIP);
        if unsafe { Shell_NotifyIconW(NIM_ADD, &data) } != 0 {
            self.tray_added = true;
            self.tooltip = TRAY_TOOLTIP.to_string();
        } else {
            tracing::warn!("无法添加 Windows 系统托盘图标。");
        }
    }

    fn open_smtc(&mut self) {
        let tx = self.tx.clone();
        let callback = Box::new(move |action: SmtcAction| {
            let command = match action {
                SmtcAction::Play => SystemCommand::SetPlaying(true),
                SmtcAction::Pause => SystemCommand::SetPlaying(false),
                SmtcAction::Previous => SystemCommand::Previous,
                SmtcAction::Next => SystemCommand::Next,
                SmtcAction::SeekMs(ms) => SystemCommand::SeekMs(ms),
            };
            let _ = tx.send(command);
        });
        match SmtcSession::open(self.hwnd as isize, callback) {
            Ok(session) => self.smtc = Some(session),
            Err(err) => tracing::warn!("Windows 媒体会话不可用：{err:#}"),
        }
    }

    fn apply_hotkeys(&mut self, wanted: &[(HotkeyAction, ParsedChord)]) -> Result<()> {
        let previous = self.hotkeys.clone();
        for (action, _) in &self.hotkeys {
            unsafe { UnregisterHotKey(self.hwnd, Self::hotkey_id(*action)) };
        }
        self.hotkeys.clear();

        for (action, chord) in wanted {
            let ok = unsafe {
                RegisterHotKey(self.hwnd, Self::hotkey_id(*action), chord.mods, chord.vk)
            };
            if ok == 0 {
                for (registered, _) in &self.hotkeys {
                    unsafe { UnregisterHotKey(self.hwnd, Self::hotkey_id(*registered)) };
                }
                self.hotkeys.clear();
                let mut restored = true;
                for (old_action, old_chord) in &previous {
                    let ok = unsafe {
                        RegisterHotKey(
                            self.hwnd,
                            Self::hotkey_id(*old_action),
                            old_chord.mods,
                            old_chord.vk,
                        )
                    };
                    if ok != 0 {
                        self.hotkeys.push((*old_action, old_chord.clone()));
                    } else {
                        restored = false;
                    }
                }
                if restored {
                    bail!("「{}」快捷键已被系统或其他程序占用；原设置已保留。", action.label());
                } else {
                    bail!(
                        "「{}」快捷键已被系统或其他程序占用，且原快捷键无法恢复，请检查设置。",
                        action.label()
                    );
                }
            }
            self.hotkeys.push((*action, chord.clone()));
        }
        Ok(())
    }

    fn process_hotkey_requests(&mut self) {
        let requests: Vec<HotkeyRequest> = {
            let mut queue = self
                .shared
                .hotkey_requests
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            queue.drain(..).collect()
        };
        for request in requests {
            let result = self
                .apply_hotkeys(&request.wanted)
                .map_err(|err| format!("{err:#}"));
            let _ = request.reply.send(result);
        }
    }

    fn process_media_update(&mut self) {
        let meta = {
            let mut slot = self
                .shared
                .pending_media
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            slot.take()
        };
        let Some(meta) = meta else {
            return;
        };
        if let Some(smtc) = self.smtc.as_mut() {
            if let Err(err) = smtc.update(
                meta.status,
                meta.can_prev,
                meta.can_next,
                &meta.title,
                &meta.artist,
                meta.position_ms,
                meta.duration_ms,
            ) {
                tracing::warn!("更新 Windows 媒体会话失败：{err:#}");
            }
        }
        let title: String = meta
            .title
            .chars()
            .filter(|c| !c.is_control())
            .take(80)
            .collect();
        let tooltip = if meta.status == SmtcStatus::Playing && !title.trim().is_empty() {
            format!("{TRAY_TOOLTIP} · {}", title.trim())
        } else {
            TRAY_TOOLTIP.to_string()
        };
        self.set_tooltip(&tooltip);
    }

    fn set_tooltip(&mut self, text: &str) {
        if !self.tray_added || self.tooltip == text {
            return;
        }
        let mut data: NOTIFYICONDATAW = unsafe { std::mem::zeroed() };
        data.cbSize = std::mem::size_of::<NOTIFYICONDATAW>() as u32;
        data.hWnd = self.hwnd;
        data.uID = TRAY_ICON_ID;
        data.uFlags = NIF_TIP;
        write_wide_buf(&mut data.szTip, text);
        if unsafe { Shell_NotifyIconW(NIM_MODIFY, &data) } != 0 {
            self.tooltip = text.to_string();
        }
    }

    fn cleanup(&mut self) {
        if self.tray_added {
            let mut data: NOTIFYICONDATAW = unsafe { std::mem::zeroed() };
            data.cbSize = std::mem::size_of::<NOTIFYICONDATAW>() as u32;
            data.hWnd = self.hwnd;
            data.uID = TRAY_ICON_ID;
            unsafe { Shell_NotifyIconW(NIM_DELETE, &data) };
            self.tray_added = false;
        }
        if self.icon_owned && !self.icon.is_null() {
            unsafe { DestroyIcon(self.icon) };
            self.icon = std::ptr::null_mut();
        }
        let registered = std::mem::take(&mut self.hotkeys);
        for (action, _) in registered {
            unsafe { UnregisterHotKey(self.hwnd, Self::hotkey_id(action)) };
        }
        self.smtc = None;
    }
}

fn pump_thread(
    ready: Sender<std::result::Result<isize, String>>,
    initial_hotkeys: Vec<(HotkeyAction, ParsedChord)>,
    enable_tray: bool,
    shared: Arc<Shared>,
    tx: Sender<SystemCommand>,
) {
    let mut state = match create_pump_state(enable_tray, tx, shared) {
        Ok(state) => state,
        Err(err) => {
            let _ = ready.send(Err(format!("{err:#}")));
            return;
        }
    };
    state.init_tray();
    state.open_smtc();
    if let Err(err) = state.apply_hotkeys(&initial_hotkeys) {
        tracing::warn!("初始全局快捷键注册失败：{err:#}");
    }
    let hwnd = state.hwnd;
    let state_ptr = Box::into_raw(state);
    unsafe { SetWindowLongPtrW(hwnd, GWLP_USERDATA, state_ptr as isize) };
    let _ = ready.send(Ok(hwnd as isize));

    let mut msg: MSG = unsafe { std::mem::zeroed() };
    loop {
        let got = unsafe { GetMessageW(&mut msg, std::ptr::null_mut(), 0, 0) };
        if got <= 0 {
            break;
        }
        unsafe {
            TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    }
    unsafe { SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0) };
    let mut state = unsafe { Box::from_raw(state_ptr) };
    state.cleanup();
}

fn create_pump_state(
    enable_tray: bool,
    tx: Sender<SystemCommand>,
    shared: Arc<Shared>,
) -> Result<Box<PumpState>> {
    let hinstance = unsafe { GetModuleHandleW(std::ptr::null()) };
    let class_name = wide_nul(WINDOW_CLASS);
    let window_name = wide_nul(WINDOW_CLASS);
    let hwnd = unsafe {
        let wc = WndClassExW {
            cb_size: std::mem::size_of::<WndClassExW>() as u32,
            style: 0,
            lpfn_wnd_proc: Some(wnd_proc),
            cb_cls_extra: 0,
            cb_wnd_extra: 0,
            h_instance: hinstance,
            h_icon: std::ptr::null_mut(),
            h_cursor: std::ptr::null_mut(),
            h_br_background: std::ptr::null_mut(),
            lpsz_menu_name: std::ptr::null(),
            lpsz_class_name: class_name.as_ptr(),
            h_icon_sm: std::ptr::null_mut(),
        };
        if RegisterClassExW(&wc) == 0 {
            let code = GetLastError();
            if code != ERROR_CLASS_ALREADY_EXISTS {
                bail!("注册隐藏系统宿主窗口类失败（错误码 {code}）。");
            }
        }
        // Do NOT set WS_EX_NOACTIVATE: SetForegroundWindow() must succeed so the tray
        // context menu (TrackPopupMenu) opens reliably on Windows 10/11.
        let hwnd = CreateWindowExW(
            WS_EX_TOOLWINDOW,
            class_name.as_ptr(),
            window_name.as_ptr(),
            WS_POPUP,
            0,
            0,
            1,
            1,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            hinstance,
            std::ptr::null(),
        );
        if hwnd.is_null() {
            bail!("创建隐藏系统宿主窗口失败（错误码 {}）。", GetLastError());
        }
        hwnd
    };
    let taskbar_created_msg =
        unsafe { RegisterWindowMessageW(wide_nul("TaskbarCreated").as_ptr()) };
    Ok(Box::new(PumpState {
        hwnd,
        tx,
        shared,
        smtc: None,
        tray_enabled: enable_tray,
        tray_added: false,
        menu_open: false,
        taskbar_created_msg,
        tooltip: String::new(),
        icon: std::ptr::null_mut(),
        icon_owned: false,
        hotkeys: Vec::new(),
    }))
}

unsafe fn pump_state(hwnd: HWND) -> Option<&'static mut PumpState> {
    let ptr = unsafe { GetWindowLongPtrW(hwnd, GWLP_USERDATA) } as *mut PumpState;
    if ptr.is_null() {
        None
    } else {
        Some(unsafe { &mut *ptr })
    }
}

unsafe extern "system" fn wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    let Some(state) = (unsafe { pump_state(hwnd) }) else {
        return unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) };
    };
    match msg {
        WM_HOTKEY => {
            let id = wparam as i32;
            if let Some(action) = HotkeyAction::ALL
                .into_iter()
                .find(|action| PumpState::hotkey_id(*action) == id)
            {
                let command = match action {
                    HotkeyAction::Previous => SystemCommand::Previous,
                    HotkeyAction::Toggle => SystemCommand::TogglePlayPause,
                    HotkeyAction::Next => SystemCommand::Next,
                };
                let _ = state.tx.send(command);
            }
            0
        }
        WM_TRAY_ICON => {
            match (lparam as u32) & 0xFFFF {
                WM_LBUTTONUP | WM_LBUTTONDBLCLK => {
                    let _ = state.tx.send(SystemCommand::ShowWindow);
                }
                WM_RBUTTONUP | WM_CONTEXTMENU => {
                    if !state.menu_open {
                        state.menu_open = true;
                        show_tray_menu(hwnd, &state.tx);
                        state.menu_open = false;
                    }
                }
                _ => {}
            }
            0
        }
        WM_APP_HOTKEYS => {
            state.process_hotkey_requests();
            0
        }
        WM_APP_MEDIA => {
            state.process_media_update();
            0
        }
        WM_APP_ACTIVATE => {
            let _ = state.tx.send(SystemCommand::ShowWindow);
            0
        }
        WM_CLOSE => {
            unsafe { DestroyWindow(hwnd) };
            0
        }
        WM_DESTROY => {
            unsafe { PostQuitMessage(0) };
            0
        }
        _ if state.taskbar_created_msg != 0 && msg == state.taskbar_created_msg => {
            if state.tray_enabled {
                state.tray_added = false;
                state.init_tray();
            }
            0
        }
        _ => unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) },
    }
}

fn show_tray_menu(hwnd: HWND, tx: &Sender<SystemCommand>) {
    const MENU_TOGGLE: u32 = 1;
    const MENU_PREVIOUS: u32 = 2;
    const MENU_NEXT: u32 = 3;
    const MENU_DESKTOP_LYRICS: u32 = 6;
    const MENU_UNLOCK_LYRICS: u32 = 7;
    const MENU_SHOW: u32 = 4;
    const MENU_QUIT: u32 = 5;

    let menu = unsafe { CreatePopupMenu() };
    if menu.is_null() {
        return;
    }
    append_menu(menu, MENU_TOGGLE, "播放 / 暂停");
    append_menu(menu, MENU_PREVIOUS, "上一首");
    append_menu(menu, MENU_NEXT, "下一首");
    unsafe { AppendMenuW(menu, MF_SEPARATOR, 0, std::ptr::null()) };
    append_menu(menu, MENU_DESKTOP_LYRICS, "显示 / 隐藏桌面歌词");
    append_menu(menu, MENU_UNLOCK_LYRICS, "解锁桌面歌词穿透");
    unsafe { AppendMenuW(menu, MF_SEPARATOR, 0, std::ptr::null()) };
    append_menu(menu, MENU_SHOW, "显示 Sona");
    append_menu(menu, MENU_QUIT, "退出 Sona");

    let mut point = POINT { x: 0, y: 0 };
    unsafe { GetCursorPos(&mut point) };
    let chosen = unsafe {
        SetForegroundWindow(hwnd);
        let chosen = TrackPopupMenu(
            menu,
            TPM_LEFTALIGN | TPM_BOTTOMALIGN | TPM_RIGHTBUTTON | TPM_RETURNCMD | TPM_NONOTIFY,
            point.x,
            point.y,
            0,
            hwnd,
            std::ptr::null(),
        ) as u32;
        PostMessageW(hwnd, WM_NULL, 0, 0);
        chosen
    };
    unsafe { DestroyMenu(menu) };

    let command = match chosen {
        MENU_TOGGLE => SystemCommand::TogglePlayPause,
        MENU_PREVIOUS => SystemCommand::Previous,
        MENU_NEXT => SystemCommand::Next,
        MENU_DESKTOP_LYRICS => SystemCommand::ToggleDesktopLyrics,
        MENU_UNLOCK_LYRICS => SystemCommand::UnlockDesktopLyrics,
        MENU_SHOW => SystemCommand::ShowWindow,
        MENU_QUIT => SystemCommand::QuitApp,
        _ => return,
    };
    let _ = tx.send(command);
}

fn append_menu(menu: HMENU, id: u32, label: &str) {
    let text = wide_nul(label);
    unsafe { AppendMenuW(menu, MF_STRING, id as usize, text.as_ptr()) };
}

fn load_tray_icon() -> (HICON, bool) {
    let mut candidates = Vec::new();
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            candidates.push(dir.join("assets").join("app-icon.ico"));
        }
    }
    candidates.push(PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("assets").join("app-icon.ico"));
    for path in candidates {
        if !path.is_file() {
            continue;
        }
        let wide = wide_nul(path.to_string_lossy().as_ref());
        let handle =
            unsafe { LoadImageW(std::ptr::null_mut(), wide.as_ptr(), IMAGE_ICON, 32, 32, LR_LOADFROMFILE) };
        if !handle.is_null() {
            return (handle, true);
        }
    }
    let fallback = unsafe { LoadIconW(std::ptr::null_mut(), IDI_APPLICATION) };
    (fallback, false)
}

/// Finds a top-level window with the exact title that belongs to this process.
pub fn find_window_by_title(title: &str) -> Option<isize> {
    let wide = wide_nul(title);
    let hwnd = unsafe { FindWindowW(std::ptr::null(), wide.as_ptr()) };
    if hwnd.is_null() {
        return None;
    }
    let mut pid = 0u32;
    unsafe { GetWindowThreadProcessId(hwnd, &mut pid) };
    (pid == std::process::id()).then_some(hwnd as isize)
}

pub fn is_window_minimized(hwnd: isize) -> bool {
    hwnd != 0 && unsafe { IsIconic(hwnd as HWND) != 0 }
}

pub fn hide_window(hwnd: isize) {
    if hwnd != 0 {
        unsafe { ShowWindow(hwnd as HWND, SW_HIDE) };
    }
}

pub fn restore_window(hwnd: isize) {
    if hwnd == 0 {
        return;
    }
    let hwnd = hwnd as HWND;
    unsafe {
        ShowWindow(hwnd, SW_RESTORE);
        ShowWindow(hwnd, SW_SHOW);
        SetForegroundWindow(hwnd);
    }
}

/// Owns the single-instance mutex; closing it on drop lets the next launch take over.
pub struct SingleInstanceGuard(HANDLE);

impl Drop for SingleInstanceGuard {
    fn drop(&mut self) {
        if !self.0.is_null() {
            unsafe { CloseHandle(self.0) };
        }
    }
}

// `CreateMutexW` lives behind the `Win32_Security` feature in windows-sys, which this crate
// does not enable, so declare the tiny ABI locally (same as `RegisterClassExW`).
#[link(name = "kernel32")]
unsafe extern "system" {
    fn CreateMutexW(attributes: *const c_void, initial_owner: i32, name: *const u16) -> HANDLE;
}

/// Returns `None` when another instance already owns the mutex.
fn try_acquire_named_mutex(name: &str) -> Option<SingleInstanceGuard> {
    let handle = unsafe { CreateMutexW(std::ptr::null(), 0, wide_nul(name).as_ptr()) };
    let error = unsafe { GetLastError() };
    if handle.is_null() {
        tracing::warn!(
            "无法创建单实例互斥量「{name}」（错误码 {error}），本次启动不阻止重复实例。"
        );
        return Some(SingleInstanceGuard(std::ptr::null_mut()));
    }
    if error == ERROR_ALREADY_EXISTS {
        unsafe { CloseHandle(handle) };
        return None;
    }
    Some(SingleInstanceGuard(handle))
}

/// Claims the single-instance mutex, or wakes the running instance and reports `None`.
pub fn acquire_single_instance() -> Option<SingleInstanceGuard> {
    if let Some(guard) = try_acquire_named_mutex(SINGLE_INSTANCE_MUTEX) {
        return Some(guard);
    }
    let class = wide_nul(WINDOW_CLASS);
    let host_hwnd = unsafe { FindWindowW(class.as_ptr(), class.as_ptr()) };
    if !host_hwnd.is_null() {
        unsafe { PostMessageW(host_hwnd, WM_APP_ACTIVATE, 0, 0) };
    } else {
        let title = wide_nul("Sona");
        let main_hwnd = unsafe { FindWindowW(std::ptr::null(), title.as_ptr()) };
        if !main_hwnd.is_null() {
            restore_window(main_hwnd as isize);
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::native::media::SMTC_TEST_LOCK;
    use std::time::Instant;

    fn lock_smtc() -> std::sync::MutexGuard<'static, ()> {
        SMTC_TEST_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    #[test]
    fn parses_and_canonicalizes_hotkey_chords() {
        let chord = parse_chord("ctrl+alt+p").unwrap();
        assert_eq!(chord.mods, MOD_CONTROL | MOD_ALT | MOD_NOREPEAT);
        assert_eq!(chord.vk, 'P' as u32);
        assert_eq!(chord.canonical, "Ctrl+Alt+P");

        let chord = parse_chord(" shift + control + f12 ").unwrap();
        assert_eq!(chord.mods, MOD_CONTROL | MOD_SHIFT | MOD_NOREPEAT);
        assert_eq!(chord.vk, 0x7B);
        assert_eq!(chord.canonical, "Ctrl+Shift+F12");

        let chord = parse_chord("alt+space").unwrap();
        assert_eq!(chord.mods, MOD_ALT | MOD_NOREPEAT);
        assert_eq!(chord.vk, 0x20);
        assert_eq!(chord.canonical, "Alt+Space");

        let chord = parse_chord("Alt+Ctrl+Shift+PageDown").unwrap();
        assert_eq!(chord.mods, MOD_CONTROL | MOD_ALT | MOD_SHIFT | MOD_NOREPEAT);
        assert_eq!(chord.vk, 0x22);
        assert_eq!(chord.canonical, "Ctrl+Alt+Shift+PageDown");

        let chord = parse_chord("ctrl+1").unwrap();
        assert_eq!(chord.mods, MOD_CONTROL | MOD_NOREPEAT);
        assert_eq!(chord.vk, '1' as u32);
        assert_eq!(chord.canonical, "Ctrl+1");

        let chord = parse_chord("alt+home").unwrap();
        assert_eq!(chord.vk, 0x24);
        assert_eq!(parse_chord("alt+delete").unwrap().vk, 0x2E);
        assert_eq!(parse_chord("CONTROL+Insert").unwrap().vk, 0x2D);
        assert_eq!(parse_chord("Alt+F1").unwrap().vk, 0x70);
        assert_eq!(parse_chord("alt+left").unwrap().vk, 0x25);
        assert_eq!(parse_chord("alt+up").unwrap().vk, 0x26);
        assert_eq!(parse_chord("alt+right").unwrap().vk, 0x27);
        assert_eq!(parse_chord("alt+down").unwrap().vk, 0x28);
        assert_eq!(parse_chord("alt+end").unwrap().vk, 0x23);
        assert_eq!(parse_chord("alt+pageup").unwrap().vk, 0x21);
    }

    #[test]
    fn rejects_invalid_hotkey_chords() {
        let err = parse_chord("Shift+P").unwrap_err();
        assert!(format!("{err:#}").contains("Ctrl 或 Alt"));

        assert!(parse_chord("P").is_err());
        assert!(parse_chord("").is_err());
        assert!(parse_chord("   ").is_err());

        let err = parse_chord("Ctrl+Control+P").unwrap_err();
        assert!(format!("{err:#}").contains("修饰键不能重复"));
        assert!(parse_chord("Ctrl+Ctrl+P").is_err());
        assert!(parse_chord("Ctrl+Alt").is_err());
        assert!(parse_chord("Ctrl+Alt+Shift+Meta+P").is_err());
        assert!(parse_chord("Ctrl+Alt+Enter").is_err());
        assert!(parse_chord("Win+P").is_err());
        assert!(parse_chord("Ctrl+Shift+F13").is_err());
    }

    #[test]
    fn validates_bindings_and_rejects_duplicates() {
        assert!(validate_bindings(&HotkeyBindings::default()).unwrap().is_empty());

        let mut bindings = HotkeyBindings::default();
        bindings.set(HotkeyAction::Previous, "ctrl+alt+left");
        bindings.set(HotkeyAction::Toggle, "Ctrl+Alt+Space");
        bindings.set(HotkeyAction::Next, "alt+ctrl+Right");
        let parsed = validate_bindings(&bindings).unwrap();
        assert_eq!(parsed.len(), 3);
        assert_eq!(parsed[0].0, HotkeyAction::Previous);
        assert_eq!(parsed[0].1.canonical, "Ctrl+Alt+Left");
        assert_eq!(parsed[1].0, HotkeyAction::Toggle);
        assert_eq!(parsed[1].1.canonical, "Ctrl+Alt+Space");
        assert_eq!(parsed[2].0, HotkeyAction::Next);
        assert_eq!(parsed[2].1.canonical, "Ctrl+Alt+Right");
        assert_eq!(bindings.get(HotkeyAction::Toggle), "Ctrl+Alt+Space");
        assert_eq!(HotkeyAction::Previous.label(), "上一首");
        assert_eq!(HotkeyAction::Toggle.label(), "播放 / 暂停");
        assert_eq!(HotkeyAction::Next.label(), "下一首");

        let mut partial = HotkeyBindings::default();
        partial.set(HotkeyAction::Toggle, "Ctrl+Shift+Space");
        assert_eq!(validate_bindings(&partial).unwrap().len(), 1);

        let mut duplicate = HotkeyBindings::default();
        duplicate.set(HotkeyAction::Previous, "Ctrl+Alt+P");
        duplicate.set(HotkeyAction::Next, "alt+control+p");
        let err = validate_bindings(&duplicate).unwrap_err();
        assert!(format!("{err:#}").contains("同一个快捷键"));

        let mut invalid = HotkeyBindings::default();
        invalid.set(HotkeyAction::Toggle, "Shift+P");
        let err = validate_bindings(&invalid).unwrap_err();
        assert!(format!("{err:#}").contains("Ctrl 或 Alt"));
    }

    #[test]
    fn hotkey_store_round_trips_atomically() {
        let dir =
            std::env::temp_dir().join(format!("sona_hotkey_store_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let store = HotkeyStore::new(&dir);
        assert_eq!(store.load(), HotkeyBindings::default());

        let mut bindings = HotkeyBindings::default();
        bindings.set(HotkeyAction::Previous, "Ctrl+Alt+Left");
        bindings.set(HotkeyAction::Toggle, "Ctrl+Alt+Space");
        bindings.set(HotkeyAction::Next, "Ctrl+Alt+Right");
        store.save(&bindings).unwrap();
        assert_eq!(store.load(), bindings);
        assert!(dir.join("hotkeys.v1.json").is_file());
        assert!(!dir.join("hotkeys.v1.json.tmp").exists());

        let mut updated = bindings.clone();
        updated.set(HotkeyAction::Next, "Ctrl+Alt+End");
        store.save(&updated).unwrap();
        assert_eq!(store.load(), updated);

        let mut invalid = HotkeyBindings::default();
        invalid.set(HotkeyAction::Previous, "Shift+P");
        assert!(store.save(&invalid).is_err());
        assert_eq!(store.load(), updated);

        let default_store = HotkeyStore::default_store();
        assert!(default_store.file.starts_with(data_root()));
        assert!(default_store.file.ends_with("hotkeys.v1.json"));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn start_rejects_invalid_initial_hotkeys() {
        let bindings = HotkeyBindings {
            previous: "Shift+P".to_string(),
            ..Default::default()
        };
        assert!(WinSystemHost::start(bindings, false).is_err());
    }

    #[test]
    fn window_helpers_ignore_missing_window() {
        hide_window(0);
        restore_window(0);
        assert!(find_window_by_title("LXPureRust不存在的窗口标题").is_none());
    }

    #[test]
    fn single_instance_mutex_blocks_duplicate_until_dropped() {
        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |elapsed| elapsed.as_nanos());
        let name = format!(
            "Local\\SonaSingleInstanceTest-{}-{stamp}",
            std::process::id()
        );

        let first = try_acquire_named_mutex(&name).expect("首次获取单实例互斥量应成功");
        assert!(
            try_acquire_named_mutex(&name).is_none(),
            "第二次获取应被已有实例阻止"
        );
        drop(first);
        assert!(
            try_acquire_named_mutex(&name).is_some(),
            "释放后应能重新获取"
        );
    }

    #[test]
    fn activate_message_delivers_show_window_command() {
        let _guard = lock_smtc();
        let (host, commands) =
            WinSystemHost::start(HotkeyBindings::default(), false).expect("start host");

        // 先让它跑一次媒体更新：lxmedia.dll 在会话尚未更新就被关闭后，同进程内下一次
        // lx_media_open 会访问违例（既有缺陷），这里避开这条从未更新就关闭的路径。
        host.update_media(MediaMetaUpdate::default());

        let posted = unsafe { PostMessageW(host.hwnd as HWND, WM_APP_ACTIVATE, 0, 0) };
        assert_ne!(posted, 0, "投递激活消息应成功");
        assert_eq!(
            commands.recv_timeout(Duration::from_secs(5)).ok(),
            Some(SystemCommand::ShowWindow)
        );
    }

    #[test]
    fn win_system_host_updates_media_and_shuts_down_cleanly() {
        let _guard = lock_smtc();
        for _ in 0..2 {
            let (host, commands) =
                WinSystemHost::start(HotkeyBindings::default(), false).expect("start host");
            assert!(find_window_by_title(WINDOW_CLASS).is_some());

            host.update_media(MediaMetaUpdate {
                status: SmtcStatus::Playing,
                can_prev: true,
                can_next: false,
                title: "测试曲目".to_string(),
                artist: "测试歌手".to_string(),
                position_ms: 1_500,
                duration_ms: 30_000,
            });
            host.update_hotkeys(HotkeyBindings::default())
                .expect("empty hotkey update should succeed");
            let invalid = HotkeyBindings {
                toggle: "Shift+P".to_string(),
                ..Default::default()
            };
            assert!(host.update_hotkeys(invalid).is_err());

            std::thread::sleep(Duration::from_millis(50));
            assert!(commands.try_recv().is_err());

            let started = Instant::now();
            drop(host);
            assert!(
                started.elapsed() < Duration::from_secs(2),
                "host drop must join the pump thread promptly"
            );
            assert!(find_window_by_title(WINDOW_CLASS).is_none());
        }
    }
}
