// Native Win32 desktop lyrics overlay: a layered, topmost, never-activated tool window
// rendered into a premultiplied BGRA DIBSection and pushed with UpdateLayeredWindow.

use anyhow::{Context, Result, bail};
use std::ffi::c_void;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::Duration;
use windows_sys::Win32::Foundation::{
    ERROR_CLASS_ALREADY_EXISTS, GetLastError, HWND, LPARAM, LRESULT, POINT, RECT, SIZE, WPARAM,
};
use windows_sys::Win32::Graphics::Gdi::{
    AC_SRC_ALPHA, AC_SRC_OVER, ANTIALIASED_QUALITY, BI_RGB, BITMAPINFO, BITMAPINFOHEADER,
    BLENDFUNCTION, CLIP_DEFAULT_PRECIS, CreateCompatibleDC, CreateDIBSection, CreateFontW,
    DEFAULT_CHARSET, DEFAULT_PITCH, DIB_RGB_COLORS, DT_CENTER, DT_END_ELLIPSIS, DT_LEFT,
    DT_NOPREFIX, DT_SINGLELINE, DT_VCENTER, DeleteDC, DeleteObject, DrawTextW, FF_DONTCARE,
    FW_BOLD, FW_NORMAL, FW_SEMIBOLD, GdiFlush, GetDC, GetTextExtentPoint32W, HDC, HFONT, HGDIOBJ,
    OUT_DEFAULT_PRECIS, ReleaseDC, SelectObject, SetBkMode, SetTextColor, TRANSPARENT,
};
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::UI::Input::KeyboardAndMouse::{
    ReleaseCapture, SetCapture, TME_LEAVE, TRACKMOUSEEVENT, TrackMouseEvent,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    CS_DBLCLKS, CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, GetCursorPos,
    GetMessageW, GetSystemMetrics, GetWindowLongPtrW, GetWindowRect, HTCLIENT, IDC_HAND,
    IDC_SIZEALL, KillTimer, LoadCursorW, MA_NOACTIVATE, MSG, PostMessageW, PostQuitMessage,
    RegisterClassExW, SM_CXSCREEN, SM_CXVIRTUALSCREEN, SM_CYSCREEN, SM_CYVIRTUALSCREEN,
    SM_XVIRTUALSCREEN, SM_YVIRTUALSCREEN, SPI_GETWORKAREA, SWP_FRAMECHANGED, SWP_NOACTIVATE,
    SWP_NOMOVE, SWP_NOSIZE, SWP_NOZORDER, SW_SHOWNOACTIVATE, SetCursor, SetTimer,
    SetWindowLongPtrW, SetWindowPos, ShowWindow, SystemParametersInfoW, TranslateMessage,
    ULW_ALPHA, UpdateLayeredWindow, WNDCLASSEXW, WM_APP, WM_CAPTURECHANGED, WM_CLOSE, WM_DESTROY,
    WM_LBUTTONDBLCLK, WM_LBUTTONDOWN, WM_LBUTTONUP, WM_MOUSEACTIVATE, WM_MOUSEMOVE, WM_SETCURSOR,
    WM_TIMER, WS_EX_LAYERED, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_EX_TRANSPARENT,
    WS_POPUP, WS_VISIBLE, GWLP_USERDATA, GWL_EXSTYLE,
};

const WINDOW_CLASS: &str = "SonaDesktopLyrics";
const WINDOW_TITLE: &str = "Sona · 桌面歌词";
const FALLBACK_PRIMARY: &str = "Sona · 桌面歌词";
const FONT_FACE: &str = "Microsoft YaHei UI";

const WINDOW_WIDTH: i32 = 860;
const MIN_WINDOW_HEIGHT: i32 = 126;
const TOOLBAR_TOP: i32 = 6;
const TOOLBAR_HEIGHT: i32 = 26;
const TOOLBAR_BAND: i32 = 36;
const TOOLBAR_PADDING: i32 = 6;
const TOOLBAR_BUTTON_GAP: i32 = 4;
const LYRICS_BOTTOM_PADDING: i32 = 16;
const TEXT_PADDING_X: i32 = 28;
const TOOLBAR_FONT_SIZE: u32 = 14;
const MIN_FONT_SIZE: u32 = 18;
const MAX_FONT_SIZE: u32 = 48;
const DEFAULT_BOTTOM_MARGIN: i32 = 48;
const MIN_VISIBLE_WIDTH: i32 = 120;
const MIN_VISIBLE_HEIGHT: i32 = 48;

const HOVER_TIMER_ID: usize = 1;
const HOVER_FRAME_MS: u32 = 15;
const HOVER_STEP: f32 = 0.14;

// Provided by Win32_UI_Controls, which this crate does not enable.
const WM_MOUSELEAVE: u32 = 0x02A3;
const WM_APP_UPDATE: u32 = WM_APP + 1;

const COLOR_PRIMARY_UNPLAYED: [u8; 3] = [0xF0, 0xF6, 0xFC];
const COLOR_PRIMARY_PLAYED: [u8; 3] = [0x38, 0xBD, 0xF8];
const COLOR_SECONDARY: [u8; 3] = [0xCB, 0xD5, 0xE1];
const COLOR_TOOLBAR_TEXT: [u8; 3] = [0xE2, 0xE8, 0xF0];
const COLOR_TOOLBAR_ACTIVE: [u8; 3] = [0xFF, 0xFF, 0xFF];
const COLOR_GLASS: [u8; 3] = [0x0F, 0x14, 0x1F];
const COLOR_CLOSE_HOVER: [u8; 3] = [0xEF, 0x44, 0x44];
const COLOR_BORDER: [u8; 3] = [0xFF, 0xFF, 0xFF];

const SHADOW_OFFSET_X: i32 = 0;
const SHADOW_OFFSET_Y: i32 = 2;
const PRIMARY_TEXT_ALPHA: f32 = 1.0;
const PRIMARY_SHADOW_ALPHA: f32 = 0.82;
const SECONDARY_TEXT_ALPHA: f32 = 0.96;
const SECONDARY_SHADOW_ALPHA: f32 = 0.72;

#[derive(Debug, Clone, PartialEq)]
pub struct DesktopLyricsState {
    pub primary: String,
    pub secondary: String,
    pub word_progress: f32,
    pub is_playing: bool,
    pub font_size: u32,
    pub locked: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DesktopLyricsCommand {
    Previous,
    TogglePlayPause,
    Next,
    ToggleLock,
    FontSmaller,
    FontLarger,
    Close,
    PositionChanged(i32, i32),
}

pub struct DesktopLyricsWindow {
    hwnd: isize,
    shared: Arc<Shared>,
    thread: Option<JoinHandle<()>>,
}

impl DesktopLyricsWindow {
    /// Spawns a dedicated Win32 UI thread with a layered topmost tool window.
    /// `initial_pos` is an optional saved `(x, y)` screen position; when missing or
    /// off-screen the overlay is centered horizontally near the bottom of the primary
    /// work area.
    pub fn open(
        initial_pos: Option<(i32, i32)>,
        initial_state: DesktopLyricsState,
    ) -> Result<(Self, Receiver<DesktopLyricsCommand>)> {
        let shared = Arc::new(Shared::default());
        let (tx, rx) = mpsc::channel();
        let (ready_tx, ready_rx) = mpsc::channel();
        let shared_for_thread = Arc::clone(&shared);
        let thread = std::thread::Builder::new()
            .name("sona-desktop-lyrics".to_string())
            .spawn(move || {
                run_ui_thread(ready_tx, initial_pos, initial_state, shared_for_thread, tx);
            })
            .context("无法启动桌面歌词线程")?;
        match ready_rx.recv_timeout(Duration::from_secs(5)) {
            Ok(Ok(hwnd)) => Ok((
                Self {
                    hwnd,
                    shared,
                    thread: Some(thread),
                },
                rx,
            )),
            Ok(Err(message)) => {
                let _ = thread.join();
                bail!("{message}");
            }
            Err(_) => bail!("桌面歌词线程启动超时。"),
        }
    }

    /// Non-blocking state update; bursts of updates are coalesced into the latest one.
    pub fn update(&self, state: DesktopLyricsState) {
        self.shared.queue(
            self.hwnd,
            PendingUpdate {
                state: Some(state),
                locked: None,
            },
        );
    }

    /// Updates the mouse click-through flag immediately.
    pub fn set_locked(&self, locked: bool) {
        self.shared.queue(
            self.hwnd,
            PendingUpdate {
                state: None,
                locked: Some(locked),
            },
        );
    }

    /// Gracefully destroys the Win32 window and joins the UI thread.
    pub fn close(mut self) {
        self.shutdown();
    }

    fn shutdown(&mut self) {
        let Some(thread) = self.thread.take() else {
            return;
        };
        if self.hwnd != 0 {
            unsafe {
                PostMessageW(self.hwnd as HWND, WM_CLOSE, 0, 0);
            }
        }
        let _ = thread.join();
    }
}

impl Drop for DesktopLyricsWindow {
    fn drop(&mut self) {
        self.shutdown();
    }
}

#[derive(Default)]
struct PendingUpdate {
    state: Option<DesktopLyricsState>,
    locked: Option<bool>,
}

#[derive(Default)]
struct Shared {
    pending: Mutex<PendingUpdate>,
    queued: AtomicBool,
}

impl Shared {
    fn queue(&self, hwnd: isize, update: PendingUpdate) {
        {
            let mut pending = self
                .pending
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if let Some(state) = update.state {
                pending.state = Some(state);
            }
            if let Some(locked) = update.locked {
                pending.locked = Some(locked);
            }
        }
        if !self.queued.swap(true, Ordering::AcqRel)
            && unsafe { PostMessageW(hwnd as HWND, WM_APP_UPDATE, 0, 0) } == 0
        {
            self.queued.store(false, Ordering::Release);
        }
    }
}

fn wide_nul(text: &str) -> Vec<u16> {
    text.encode_utf16().chain(Some(0)).collect()
}

// ---------------------------------------------------------------------------
// Pure layout helpers
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct ScreenBox {
    left: i32,
    top: i32,
    right: i32,
    bottom: i32,
}

impl ScreenBox {
    fn width(self) -> i32 {
        (self.right - self.left).max(0)
    }
}

fn clamp_font_size(font_size: u32) -> u32 {
    font_size.clamp(MIN_FONT_SIZE, MAX_FONT_SIZE)
}

fn secondary_font_size(primary: u32) -> u32 {
    ((primary as f32 * 0.62).round() as u32).clamp(12, 30)
}

fn primary_line_height(font_size: u32) -> i32 {
    (font_size as f32 * 1.34).ceil() as i32
}

fn secondary_line_height(secondary_size: u32) -> i32 {
    (secondary_size as f32 * 1.34).ceil() as i32 + 2
}

fn window_height(font_size: u32, has_secondary: bool) -> i32 {
    let font_size = clamp_font_size(font_size);
    let mut block = primary_line_height(font_size);
    if has_secondary {
        block += secondary_line_height(secondary_font_size(font_size));
    }
    (TOOLBAR_BAND + block + LYRICS_BOTTOM_PADDING).max(MIN_WINDOW_HEIGHT)
}

fn window_size(state: &DesktopLyricsState) -> (i32, i32) {
    let has_secondary = !state.secondary.trim().is_empty();
    (
        WINDOW_WIDTH,
        window_height(state.font_size, has_secondary),
    )
}

fn lyrics_block_top(height: i32, block_height: i32) -> i32 {
    let area_top = TOOLBAR_BAND;
    let area_bottom = height - LYRICS_BOTTOM_PADDING;
    area_top + ((area_bottom - area_top - block_height).max(0) / 2)
}

fn fit_text_line(window_width: i32, measured_width: i32) -> (i32, i32, i32, u32) {
    let available = (window_width - TEXT_PADDING_X * 2).max(1);
    let visible = measured_width.min(available).max(0);
    if measured_width <= available {
        let left = (window_width - measured_width).max(0) / 2;
        (
            left,
            measured_width + 4,
            visible,
            DT_LEFT | DT_SINGLELINE | DT_VCENTER | DT_NOPREFIX,
        )
    } else {
        (
            TEXT_PADDING_X,
            available,
            visible,
            DT_LEFT | DT_SINGLELINE | DT_VCENTER | DT_NOPREFIX | DT_END_ELLIPSIS,
        )
    }
}

fn default_position(work_area: ScreenBox, size: (i32, i32)) -> (i32, i32) {
    let (width, height) = size;
    let x = work_area.left + (work_area.width() - width).max(0) / 2;
    let y = (work_area.bottom - height - DEFAULT_BOTTOM_MARGIN).max(work_area.top);
    (x, y)
}

fn position_is_on_screen(pos: (i32, i32), size: (i32, i32), screen: ScreenBox) -> bool {
    let (x, y) = pos;
    let (width, height) = size;
    let visible_width = (x + width).min(screen.right) - x.max(screen.left);
    let visible_height = (y + height).min(screen.bottom) - y.max(screen.top);
    visible_width >= MIN_VISIBLE_WIDTH && visible_height >= MIN_VISIBLE_HEIGHT
}

fn resolve_position(
    initial_pos: Option<(i32, i32)>,
    size: (i32, i32),
    work_area: ScreenBox,
    virtual_screen: ScreenBox,
) -> (i32, i32) {
    match initial_pos {
        Some(pos) if position_is_on_screen(pos, size, virtual_screen) => pos,
        _ => default_position(work_area, size),
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ToolbarButton {
    Previous,
    Toggle,
    Next,
    FontSmaller,
    FontLarger,
    ToggleLock,
    Close,
}

struct ButtonSpec {
    button: ToolbarButton,
    width: i32,
}

const TOOLBAR_BUTTONS: [ButtonSpec; 7] = [
    ButtonSpec {
        button: ToolbarButton::Previous,
        width: 78,
    },
    ButtonSpec {
        button: ToolbarButton::Toggle,
        width: 72,
    },
    ButtonSpec {
        button: ToolbarButton::Next,
        width: 78,
    },
    ButtonSpec {
        button: ToolbarButton::FontSmaller,
        width: 40,
    },
    ButtonSpec {
        button: ToolbarButton::FontLarger,
        width: 40,
    },
    ButtonSpec {
        button: ToolbarButton::ToggleLock,
        width: 78,
    },
    ButtonSpec {
        button: ToolbarButton::Close,
        width: 58,
    },
];

struct ToolbarLayout {
    bar: RECT,
    buttons: [(ToolbarButton, RECT); 7],
}

fn toolbar_layout(window_width: i32) -> ToolbarLayout {
    let content_width: i32 = TOOLBAR_BUTTONS.iter().map(|spec| spec.width).sum::<i32>()
        + TOOLBAR_BUTTON_GAP * (TOOLBAR_BUTTONS.len() as i32 - 1)
        + TOOLBAR_PADDING * 2;
    let left = (window_width - content_width) / 2;
    let bar = RECT {
        left,
        top: TOOLBAR_TOP,
        right: left + content_width,
        bottom: TOOLBAR_TOP + TOOLBAR_HEIGHT,
    };
    let mut x = left + TOOLBAR_PADDING;
    let buttons = std::array::from_fn(|index| {
        let spec = &TOOLBAR_BUTTONS[index];
        let rect = RECT {
            left: x,
            top: TOOLBAR_TOP + 2,
            right: x + spec.width,
            bottom: TOOLBAR_TOP + TOOLBAR_HEIGHT - 2,
        };
        x += spec.width + TOOLBAR_BUTTON_GAP;
        (spec.button, rect)
    });
    ToolbarLayout { bar, buttons }
}

fn hit_toolbar_button(layout: &ToolbarLayout, x: i32, y: i32) -> Option<ToolbarButton> {
    layout
        .buttons
        .iter()
        .find(|(_, rect)| x >= rect.left && x < rect.right && y >= rect.top && y < rect.bottom)
        .map(|(button, _)| *button)
}

fn toolbar_label(button: ToolbarButton, is_playing: bool) -> &'static str {
    match button {
        ToolbarButton::Previous => "|< 上一首",
        ToolbarButton::Toggle => {
            if is_playing {
                "|| 暂停"
            } else {
                "> 播放"
            }
        }
        ToolbarButton::Next => "下一首 >|",
        ToolbarButton::FontSmaller => "A-",
        ToolbarButton::FontLarger => "A+",
        ToolbarButton::ToggleLock => "锁定穿透",
        ToolbarButton::Close => "× 关闭",
    }
}

fn command_for(button: ToolbarButton) -> DesktopLyricsCommand {
    match button {
        ToolbarButton::Previous => DesktopLyricsCommand::Previous,
        ToolbarButton::Toggle => DesktopLyricsCommand::TogglePlayPause,
        ToolbarButton::Next => DesktopLyricsCommand::Next,
        ToolbarButton::FontSmaller => DesktopLyricsCommand::FontSmaller,
        ToolbarButton::FontLarger => DesktopLyricsCommand::FontLarger,
        ToolbarButton::ToggleLock => DesktopLyricsCommand::ToggleLock,
        ToolbarButton::Close => DesktopLyricsCommand::Close,
    }
}

fn rect_to_tuple(rect: &RECT) -> (f32, f32, f32, f32) {
    (
        rect.left as f32,
        rect.top as f32,
        rect.right as f32,
        rect.bottom as f32,
    )
}

// ---------------------------------------------------------------------------
// Software compositing (premultiplied BGRA)
// ---------------------------------------------------------------------------

/// Source-over blend of a straight-alpha color onto a premultiplied BGRA pixel.
#[inline]
fn blend_pixel(dst: &mut [u8], index: usize, color: [u8; 3], alpha: f32) {
    let source_alpha = alpha.clamp(0.0, 1.0);
    if source_alpha <= 0.0 {
        return;
    }
    let inverse = 1.0 - source_alpha;
    let channel = |straight: u8, under: u8| {
        (straight as f32 * source_alpha + under as f32 * inverse)
            .round()
            .clamp(0.0, 255.0) as u8
    };
    let out_alpha = (source_alpha * 255.0 + dst[index + 3] as f32 * inverse)
        .round()
        .clamp(0.0, 255.0) as u8;
    dst[index] = channel(color[2], dst[index]);
    dst[index + 1] = channel(color[1], dst[index + 1]);
    dst[index + 2] = channel(color[0], dst[index + 2]);
    dst[index + 3] = out_alpha;
}

fn lerp_rgb(from: [u8; 3], to: [u8; 3], t: f32) -> [u8; 3] {
    let t = t.clamp(0.0, 1.0);
    let mix = |a: u8, b: u8| (a as f32 + (b as f32 - a as f32) * t).round() as u8;
    [mix(from[0], to[0]), mix(from[1], to[1]), mix(from[2], to[2])]
}

fn rounded_rect_sdf(px: f32, py: f32, rect: (f32, f32, f32, f32), radius: f32) -> f32 {
    let (left, top, right, bottom) = rect;
    let half_width = ((right - left) * 0.5).max(0.0);
    let half_height = ((bottom - top) * 0.5).max(0.0);
    let radius = radius.max(0.0).min(half_width).min(half_height);
    let qx = (px - (left + half_width)).abs() - (half_width - radius);
    let qy = (py - (top + half_height)).abs() - (half_height - radius);
    qx.max(0.0).hypot(qy.max(0.0)) + qx.max(qy).min(0.0) - radius
}

fn rounded_rect_coverage(
    px: f32,
    py: f32,
    rect: (f32, f32, f32, f32),
    radius: f32,
    inset: f32,
) -> f32 {
    let (left, top, right, bottom) = rect;
    let inner = (left + inset, top + inset, right - inset, bottom - inset);
    if inner.2 <= inner.0 || inner.3 <= inner.1 {
        return 0.0;
    }
    let distance = rounded_rect_sdf(px, py, inner, (radius - inset).max(0.0));
    (0.5 - distance).clamp(0.0, 1.0)
}

#[allow(clippy::too_many_arguments)]
fn draw_rounded_panel(
    dst: &mut [u8],
    width: usize,
    height: usize,
    rect: (f32, f32, f32, f32),
    radius: f32,
    fill: [u8; 3],
    fill_alpha: f32,
    border: [u8; 3],
    border_alpha: f32,
) {
    if width == 0 || height == 0 || dst.len() < width * height * 4 {
        return;
    }
    let x0 = (rect.0.floor() as i32 - 1).max(0);
    let y0 = (rect.1.floor() as i32 - 1).max(0);
    let x1 = (rect.2.ceil() as i32 + 1).min(width as i32);
    let y1 = (rect.3.ceil() as i32 + 1).min(height as i32);
    for y in y0..y1 {
        for x in x0..x1 {
            let px = x as f32 + 0.5;
            let py = y as f32 + 0.5;
            let outer = rounded_rect_coverage(px, py, rect, radius, 0.0);
            if outer <= 0.0 {
                continue;
            }
            let index = (y as usize * width + x as usize) * 4;
            if fill_alpha > 0.0 {
                blend_pixel(dst, index, fill, fill_alpha * outer);
            }
            if border_alpha > 0.0 {
                let inner = rounded_rect_coverage(px, py, rect, radius, 1.0);
                let band = (outer - inner).max(0.0);
                if band > 0.0 {
                    blend_pixel(dst, index, border, border_alpha * band);
                }
            }
        }
    }
}

fn mask_coverage(mask: &[u8], width: usize, height: usize, x: i32, y: i32) -> f32 {
    if x < 0 || y < 0 || x >= width as i32 || y >= height as i32 {
        return 0.0;
    }
    // The mask is a 32bpp BGRA DIB (white text on black), so each pixel spans 4 bytes.
    mask[(y as usize * width + x as usize) * 4] as f32 / 255.0
}

fn shadow_coverage(mask: &[u8], width: usize, height: usize, center_x: i32, center_y: i32) -> f32 {
    const WEIGHTS: [[f32; 3]; 3] = [[1.0, 2.0, 1.0], [2.0, 4.0, 2.0], [1.0, 2.0, 1.0]];
    let mut sum = 0.0;
    for (dy, row) in WEIGHTS.iter().enumerate() {
        for (dx, weight) in row.iter().enumerate() {
            sum += weight
                * mask_coverage(
                    mask,
                    width,
                    height,
                    center_x + dx as i32 - 1,
                    center_y + dy as i32 - 1,
                );
        }
    }
    sum / 16.0
}

/// Composites a grayscale glyph coverage mask (white text on black) onto a premultiplied
/// BGRA buffer with a soft dark drop shadow. Pixels left of `sweep_x` blend `played`,
/// pixels right of it blend `unplayed`, with a one-pixel color transition on the edge.
#[allow(clippy::too_many_arguments)]
fn composite_text_mask(
    dst: &mut [u8],
    width: usize,
    height: usize,
    mask: &[u8],
    region: (i32, i32, i32, i32),
    sweep_x: f32,
    unplayed: [u8; 3],
    played: [u8; 3],
    text_alpha: f32,
    shadow_alpha: f32,
) {
    if width == 0 || height == 0 || dst.len() < width * height * 4 || mask.len() < width * height * 4 {
        return;
    }
    let pad = if shadow_alpha > 0.0 { 3 } else { 1 };
    let x0 = (region.0 - pad).max(0);
    let y0 = (region.1 - pad).max(0);
    let x1 = (region.0 + region.2 + pad).min(width as i32);
    let y1 = (region.1 + region.3 + pad).min(height as i32);
    for y in y0..y1 {
        for x in x0..x1 {
            let index = (y as usize * width + x as usize) * 4;
            if shadow_alpha > 0.0 {
                let shadow = shadow_coverage(
                    mask,
                    width,
                    height,
                    x - SHADOW_OFFSET_X,
                    y - SHADOW_OFFSET_Y,
                );
                if shadow > 0.0 {
                    blend_pixel(dst, index, [0, 0, 0], shadow * shadow_alpha);
                }
            }
            let coverage = mask_coverage(mask, width, height, x, y);
            if coverage > 0.0 {
                let edge = (sweep_x - (x as f32 + 0.5)).clamp(0.0, 1.0);
                let color = lerp_rgb(unplayed, played, edge);
                blend_pixel(dst, index, color, coverage * text_alpha);
            }
        }
    }
}

// ---------------------------------------------------------------------------
// GDI resources
// ---------------------------------------------------------------------------

struct GdiFont(HFONT);

impl GdiFont {
    fn new(pixel_height: u32, weight: u32, face: &str) -> Result<Self> {
        let face = wide_nul(face);
        let font = unsafe {
            CreateFontW(
                -(pixel_height as i32),
                0,
                0,
                0,
                weight as i32,
                0,
                0,
                0,
                DEFAULT_CHARSET as u32,
                OUT_DEFAULT_PRECIS as u32,
                CLIP_DEFAULT_PRECIS as u32,
                ANTIALIASED_QUALITY as u32,
                (DEFAULT_PITCH | FF_DONTCARE) as u32,
                face.as_ptr(),
            )
        };
        if font.is_null() {
            bail!("创建桌面歌词字体失败（错误码 {}）。", unsafe {
                GetLastError()
            });
        }
        Ok(Self(font))
    }
}

impl Drop for GdiFont {
    fn drop(&mut self) {
        if !self.0.is_null() {
            unsafe {
                DeleteObject(self.0);
            }
        }
    }
}

struct Fonts {
    primary: GdiFont,
    secondary: GdiFont,
    toolbar: GdiFont,
}

impl Fonts {
    fn new(font_size: u32) -> Result<Self> {
        let font_size = clamp_font_size(font_size);
        let secondary_size = secondary_font_size(font_size);
        Ok(Self {
            primary: GdiFont::new(font_size, FW_BOLD, FONT_FACE)?,
            secondary: GdiFont::new(secondary_size, FW_NORMAL, FONT_FACE)?,
            toolbar: GdiFont::new(TOOLBAR_FONT_SIZE, FW_SEMIBOLD, FONT_FACE)?,
        })
    }
}

struct DibSurface {
    dc: HDC,
    bitmap: HGDIOBJ,
    old_bitmap: HGDIOBJ,
    bits: *mut u8,
    width: i32,
    height: i32,
}

impl DibSurface {
    fn new(width: i32, height: i32) -> Result<Self> {
        if width <= 0 || height <= 0 {
            bail!("桌面歌词画布尺寸无效：{width}×{height}。");
        }
        let screen_dc = unsafe { GetDC(std::ptr::null_mut()) };
        if screen_dc.is_null() {
            bail!("无法获取屏幕设备上下文。");
        }
        let surface = unsafe { Self::create(screen_dc, width, height) };
        unsafe { ReleaseDC(std::ptr::null_mut(), screen_dc) };
        surface
    }

    unsafe fn create(screen_dc: HDC, width: i32, height: i32) -> Result<Self> {
        unsafe {
            let dc = CreateCompatibleDC(screen_dc);
            if dc.is_null() {
                bail!("创建桌面歌词内存画布失败。");
            }
            let mut bmi: BITMAPINFO = std::mem::zeroed();
            bmi.bmiHeader = BITMAPINFOHEADER {
                biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: width,
                biHeight: -height,
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB,
                biSizeImage: 0,
                biXPelsPerMeter: 0,
                biYPelsPerMeter: 0,
                biClrUsed: 0,
                biClrImportant: 0,
            };
            let mut bits: *mut c_void = std::ptr::null_mut();
            let bitmap = CreateDIBSection(
                screen_dc,
                &bmi,
                DIB_RGB_COLORS,
                &mut bits,
                std::ptr::null_mut(),
                0,
            );
            if bitmap.is_null() || bits.is_null() {
                DeleteDC(dc);
                bail!("创建桌面歌词 DIB 位图失败。");
            }
            let old_bitmap = SelectObject(dc, bitmap);
            Ok(Self {
                dc,
                bitmap,
                old_bitmap,
                bits: bits as *mut u8,
                width,
                height,
            })
        }
    }

    fn bytes(&self) -> &[u8] {
        let len = self.width as usize * self.height as usize * 4;
        unsafe { std::slice::from_raw_parts(self.bits, len) }
    }

    fn bytes_mut(&mut self) -> &mut [u8] {
        let len = self.width as usize * self.height as usize * 4;
        unsafe { std::slice::from_raw_parts_mut(self.bits, len) }
    }
}

impl Drop for DibSurface {
    fn drop(&mut self) {
        unsafe {
            SelectObject(self.dc, self.old_bitmap);
            DeleteObject(self.bitmap);
            DeleteDC(self.dc);
        }
    }
}

struct Renderer {
    width: i32,
    height: i32,
    font_size: u32,
    // Surfaces are declared before fonts so their DCs are deleted first on drop.
    main: DibSurface,
    scratch: DibSurface,
    fonts: Fonts,
}

impl Renderer {
    fn new(width: i32, height: i32, font_size: u32) -> Result<Self> {
        let font_size = clamp_font_size(font_size);
        let main = DibSurface::new(width, height)?;
        let scratch = DibSurface::new(width, height)?;
        let fonts = Fonts::new(font_size)?;
        Ok(Self {
            width,
            height,
            font_size,
            main,
            scratch,
            fonts,
        })
    }

    fn ensure(&mut self, width: i32, height: i32, font_size: u32) -> Result<()> {
        let font_size = clamp_font_size(font_size);
        if self.width == width && self.height == height && self.font_size == font_size {
            return Ok(());
        }
        *self = Self::new(width, height, font_size)?;
        Ok(())
    }

    fn render(
        &mut self,
        state: &DesktopLyricsState,
        hover_alpha: f32,
        hovered_button: Option<ToolbarButton>,
    ) {
        self.main.bytes_mut().fill(0);
        if hover_alpha > 0.0 && !state.locked {
            self.render_toolbar(state, hover_alpha, hovered_button);
        } else if !state.locked {
            // An invisible 1/255 hit backdrop keeps the layered window responsive to hover
            // and dragging while the toolbar is hidden; locked mode stays fully click-through.
            let width = self.width;
            let height = self.height;
            let backdrop = (1.0, 1.0, width as f32 - 1.0, height as f32 - 1.0);
            draw_rounded_panel(
                self.main.bytes_mut(),
                width as usize,
                height as usize,
                backdrop,
                17.0,
                [0, 0, 0],
                1.0 / 255.0,
                [0, 0, 0],
                0.0,
            );
        }
        self.render_lyrics(state);
        // Make GDI's text rasterization visible in the shared DIB memory before upload.
        unsafe {
            GdiFlush();
        }
    }

    fn render_toolbar(
        &mut self,
        state: &DesktopLyricsState,
        hover_alpha: f32,
        hovered_button: Option<ToolbarButton>,
    ) {
        let alpha = hover_alpha.clamp(0.0, 1.0);
        if alpha <= 0.0 {
            return;
        }
        let width = self.width;
        let height = self.height;
        let layout = toolbar_layout(width);

        let backdrop = (1.0, 1.0, width as f32 - 1.0, height as f32 - 1.0);
        draw_rounded_panel(
            self.main.bytes_mut(),
            width as usize,
            height as usize,
            backdrop,
            17.0,
            COLOR_GLASS,
            (175.0 / 255.0) * alpha,
            COLOR_BORDER,
            0.16 * alpha,
        );

        draw_rounded_panel(
            self.main.bytes_mut(),
            width as usize,
            height as usize,
            rect_to_tuple(&layout.bar),
            13.0,
            COLOR_BORDER,
            0.06 * alpha,
            COLOR_BORDER,
            0.10 * alpha,
        );

        for (button, rect) in &layout.buttons {
            if hovered_button != Some(*button) {
                continue;
            }
            let (fill, fill_alpha) = if *button == ToolbarButton::Close {
                (COLOR_CLOSE_HOVER, 0.72)
            } else {
                (COLOR_BORDER, 0.16)
            };
            draw_rounded_panel(
                self.main.bytes_mut(),
                width as usize,
                height as usize,
                rect_to_tuple(rect),
                9.0,
                fill,
                fill_alpha * alpha,
                COLOR_BORDER,
                0.0,
            );
        }

        self.draw_toolbar_labels(state.is_playing, &layout);
        for (button, rect) in &layout.buttons {
            let active = hovered_button == Some(*button);
            let color = if active {
                COLOR_TOOLBAR_ACTIVE
            } else {
                COLOR_TOOLBAR_TEXT
            };
            let text_alpha = if active { 1.0 } else { 0.90 } * alpha;
            let region = (
                rect.left - 1,
                rect.top - 1,
                rect.right - rect.left + 2,
                rect.bottom - rect.top + 2,
            );
            composite_text_mask(
                self.main.bytes_mut(),
                width as usize,
                height as usize,
                self.scratch.bytes(),
                region,
                0.0,
                color,
                color,
                text_alpha,
                0.0,
            );
        }
    }

    fn draw_toolbar_labels(&mut self, is_playing: bool, layout: &ToolbarLayout) {
        self.scratch.bytes_mut().fill(0);
        let labels: Vec<Vec<u16>> = layout
            .buttons
            .iter()
            .map(|(button, _)| {
                toolbar_label(*button, is_playing)
                    .encode_utf16()
                    .collect()
            })
            .collect();
        unsafe {
            SelectObject(self.scratch.dc, self.fonts.toolbar.0);
            SetBkMode(self.scratch.dc, TRANSPARENT as i32);
            SetTextColor(self.scratch.dc, 0x00FF_FFFF);
            for ((_, rect), label) in layout.buttons.iter().zip(&labels) {
                let mut text_rect = *rect;
                DrawTextW(
                    self.scratch.dc,
                    label.as_ptr(),
                    label.len() as i32,
                    &mut text_rect,
                    DT_CENTER | DT_VCENTER | DT_SINGLELINE | DT_NOPREFIX,
                );
                GdiFlush();
            }
        }
    }

    fn render_lyrics(&mut self, state: &DesktopLyricsState) {
        let width = self.width;
        let height = self.height;
        let font_size = self.font_size;
        let secondary_text = state.secondary.trim();
        let has_secondary = !secondary_text.is_empty();
        let primary_text = if state.primary.trim().is_empty() {
            FALLBACK_PRIMARY
        } else {
            state.primary.as_str()
        };
        let primary_height = primary_line_height(font_size);
        let secondary_height = if has_secondary {
            secondary_line_height(secondary_font_size(font_size))
        } else {
            0
        };
        let top = lyrics_block_top(height, primary_height + secondary_height);

        let measured = self.text_width(self.fonts.primary.0, primary_text);
        let (left, rect_width, visible_width, flags) = fit_text_line(width, measured);
        let mut rect = RECT {
            left,
            top,
            right: left + rect_width,
            bottom: top + primary_height,
        };
        self.draw_text_into_scratch(self.fonts.primary.0, primary_text, &mut rect, flags);
        let progress = state.word_progress.clamp(0.0, 1.0);
        let sweep_x = left as f32 + progress * visible_width as f32;
        composite_text_mask(
            self.main.bytes_mut(),
            width as usize,
            height as usize,
            self.scratch.bytes(),
            (left - 1, top, rect_width + 2, primary_height),
            sweep_x,
            COLOR_PRIMARY_UNPLAYED,
            COLOR_PRIMARY_PLAYED,
            PRIMARY_TEXT_ALPHA,
            PRIMARY_SHADOW_ALPHA,
        );

        if has_secondary {
            let secondary_top = top + primary_height;
            let measured = self.text_width(self.fonts.secondary.0, secondary_text);
            let (left, rect_width, _, flags) = fit_text_line(width, measured);
            let mut rect = RECT {
                left,
                top: secondary_top,
                right: left + rect_width,
                bottom: secondary_top + secondary_height,
            };
            self.draw_text_into_scratch(self.fonts.secondary.0, secondary_text, &mut rect, flags);
            composite_text_mask(
                self.main.bytes_mut(),
                width as usize,
                height as usize,
                self.scratch.bytes(),
                (left - 1, secondary_top, rect_width + 2, secondary_height),
                0.0,
                COLOR_SECONDARY,
                COLOR_SECONDARY,
                SECONDARY_TEXT_ALPHA,
                SECONDARY_SHADOW_ALPHA,
            );
        }
    }

    fn text_width(&self, font: HFONT, text: &str) -> i32 {
        if text.is_empty() {
            return 0;
        }
        let wide: Vec<u16> = text.encode_utf16().collect();
        let mut size = SIZE { cx: 0, cy: 0 };
        unsafe {
            SelectObject(self.scratch.dc, font);
            GetTextExtentPoint32W(self.scratch.dc, wide.as_ptr(), wide.len() as i32, &mut size);
        }
        size.cx
    }

    fn draw_text_into_scratch(&mut self, font: HFONT, text: &str, rect: &mut RECT, flags: u32) {
        self.scratch.bytes_mut().fill(0);
        if text.is_empty() {
            return;
        }
        let wide: Vec<u16> = text.encode_utf16().collect();
        unsafe {
            SelectObject(self.scratch.dc, font);
            SetBkMode(self.scratch.dc, TRANSPARENT as i32);
            SetTextColor(self.scratch.dc, 0x00FF_FFFF);
            DrawTextW(self.scratch.dc, wide.as_ptr(), wide.len() as i32, rect, flags);
            GdiFlush();
        }
    }

    fn present(&self, hwnd: HWND) -> Result<()> {
        let mut rect = RECT {
            left: 0,
            top: 0,
            right: 0,
            bottom: 0,
        };
        if unsafe { GetWindowRect(hwnd, &mut rect) } == 0 {
            bail!(
                "获取桌面歌词窗口位置失败（错误码 {}）。",
                unsafe { GetLastError() }
            );
        }
        let destination = POINT {
            x: rect.left,
            y: rect.top,
        };
        let size = SIZE {
            cx: self.width,
            cy: self.height,
        };
        let source = POINT { x: 0, y: 0 };
        let blend = BLENDFUNCTION {
            BlendOp: AC_SRC_OVER as u8,
            BlendFlags: 0,
            SourceConstantAlpha: 255,
            AlphaFormat: AC_SRC_ALPHA as u8,
        };
        let screen_dc = unsafe { GetDC(std::ptr::null_mut()) };
        if screen_dc.is_null() {
            bail!("无法获取屏幕设备上下文以更新桌面歌词。");
        }
        let ok = unsafe {
            UpdateLayeredWindow(
                hwnd,
                screen_dc,
                &destination,
                &size,
                self.main.dc,
                &source,
                0,
                &blend,
                ULW_ALPHA,
            )
        };
        let last_error = unsafe { GetLastError() };
        unsafe { ReleaseDC(std::ptr::null_mut(), screen_dc) };
        if ok == 0 {
            bail!("更新桌面歌词分层窗口失败（错误码 {last_error}）。");
        }
        Ok(())
    }
}

// ---------------------------------------------------------------------------
// Win32 window thread and message handling
// ---------------------------------------------------------------------------

struct UiState {
    hwnd: HWND,
    shared: Arc<Shared>,
    tx: Sender<DesktopLyricsCommand>,
    state: DesktopLyricsState,
    renderer: Renderer,
    hovered: bool,
    hovered_button: Option<ToolbarButton>,
    pressed_button: Option<ToolbarButton>,
    hover_alpha: f32,
    hover_target: f32,
    hover_timer_active: bool,
    dragging: bool,
    drag_anchor: (i32, i32),
    drag_origin: (i32, i32),
    window_pos: (i32, i32),
}

impl UiState {
    fn create(
        initial_pos: Option<(i32, i32)>,
        mut state: DesktopLyricsState,
        shared: Arc<Shared>,
        tx: Sender<DesktopLyricsCommand>,
    ) -> Result<Self> {
        state.font_size = clamp_font_size(state.font_size);
        state.word_progress = state.word_progress.clamp(0.0, 1.0);
        let (width, height) = window_size(&state);
        let renderer = Renderer::new(width, height, state.font_size)?;
        let hwnd = create_window(state.locked, initial_pos, (width, height))?;
        let mut rect = RECT {
            left: 0,
            top: 0,
            right: 0,
            bottom: 0,
        };
        unsafe { GetWindowRect(hwnd, &mut rect) };
        let window_pos = (rect.left, rect.top);
        Ok(Self {
            hwnd,
            shared,
            tx,
            state,
            renderer,
            hovered: false,
            hovered_button: None,
            pressed_button: None,
            hover_alpha: 0.0,
            hover_target: 0.0,
            hover_timer_active: false,
            dragging: false,
            drag_anchor: (0, 0),
            drag_origin: window_pos,
            window_pos,
        })
    }

    fn render_current(&mut self) -> Result<()> {
        let (width, height) = window_size(&self.state);
        let font_size = clamp_font_size(self.state.font_size);
        self.renderer.ensure(width, height, font_size)?;
        let hover_alpha = if self.state.locked {
            0.0
        } else {
            self.hover_alpha
        };
        self.renderer
            .render(&self.state, hover_alpha, self.hovered_button);
        self.renderer.present(self.hwnd)
    }

    fn render_current_or_warn(&mut self) {
        if let Err(err) = self.render_current() {
            tracing::warn!("渲染桌面歌词失败：{err:#}");
        }
    }

    fn drain_pending(&mut self) {
        self.shared.queued.store(false, Ordering::Release);
        let update = {
            let mut pending = self
                .shared
                .pending
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            std::mem::take(&mut *pending)
        };
        self.apply_update(update);
    }

    fn apply_update(&mut self, update: PendingUpdate) {
        let mut dirty = false;
        match (update.state, update.locked) {
            (Some(mut next), locked) => {
                next.font_size = clamp_font_size(next.font_size);
                next.word_progress = next.word_progress.clamp(0.0, 1.0);
                if let Some(locked) = locked {
                    next.locked = locked;
                }
                let lock_changed = next.locked != self.state.locked;
                if next != self.state {
                    self.state = next;
                    dirty = true;
                }
                if lock_changed {
                    self.apply_locked_style();
                }
            }
            (None, Some(locked)) => {
                if locked != self.state.locked {
                    self.state.locked = locked;
                    self.apply_locked_style();
                    dirty = true;
                }
            }
            (None, None) => {}
        }
        if dirty {
            self.render_current_or_warn();
        }
    }

    fn apply_locked_style(&mut self) {
        let ex_style = unsafe { GetWindowLongPtrW(self.hwnd, GWL_EXSTYLE) } as u32;
        let ex_style = if self.state.locked {
            ex_style | WS_EX_TRANSPARENT
        } else {
            ex_style & !WS_EX_TRANSPARENT
        };
        unsafe {
            SetWindowLongPtrW(self.hwnd, GWL_EXSTYLE, ex_style as isize);
            SetWindowPos(
                self.hwnd,
                std::ptr::null_mut(),
                0,
                0,
                0,
                0,
                SWP_NOMOVE
                    | SWP_NOSIZE
                    | SWP_NOZORDER
                    | SWP_NOACTIVATE
                    | SWP_FRAMECHANGED,
            );
        }
        if self.state.locked {
            self.clear_hover();
        }
    }

    fn clear_hover(&mut self) {
        self.hovered = false;
        self.hovered_button = None;
        self.pressed_button = None;
        self.hover_alpha = 0.0;
        self.hover_target = 0.0;
        self.stop_hover_timer();
        if self.dragging {
            self.dragging = false;
            unsafe { ReleaseCapture() };
        }
    }

    fn set_hover_target(&mut self, target: f32) {
        let target = if self.state.locked {
            0.0
        } else {
            target.clamp(0.0, 1.0)
        };
        self.hover_target = target;
        if (self.hover_alpha - target).abs() <= f32::EPSILON {
            self.hover_alpha = target;
            self.stop_hover_timer();
            return;
        }
        if !self.hover_timer_active {
            let timer = unsafe { SetTimer(self.hwnd, HOVER_TIMER_ID, HOVER_FRAME_MS, None) };
            if timer == 0 {
                self.hover_alpha = target;
                self.render_current_or_warn();
            } else {
                self.hover_timer_active = true;
            }
        }
    }

    fn stop_hover_timer(&mut self) {
        if self.hover_timer_active {
            unsafe {
                KillTimer(self.hwnd, HOVER_TIMER_ID);
            }
            self.hover_timer_active = false;
        }
    }

    fn on_hover_timer(&mut self) {
        if self.state.locked {
            self.stop_hover_timer();
            return;
        }
        let delta = self.hover_target - self.hover_alpha;
        if delta.abs() <= HOVER_STEP {
            self.hover_alpha = self.hover_target;
            self.stop_hover_timer();
        } else {
            self.hover_alpha += HOVER_STEP * delta.signum();
        }
        self.render_current_or_warn();
    }

    fn on_mouse_move(&mut self, x: i32, y: i32) {
        if self.state.locked {
            return;
        }
        if self.dragging {
            let mut point = POINT { x: 0, y: 0 };
            if unsafe { GetCursorPos(&mut point) } != 0 {
                let next_x = self.drag_origin.0 + (point.x - self.drag_anchor.0);
                let next_y = self.drag_origin.1 + (point.y - self.drag_anchor.1);
                if (next_x, next_y) != self.window_pos {
                    unsafe {
                        SetWindowPos(
                            self.hwnd,
                            std::ptr::null_mut(),
                            next_x,
                            next_y,
                            0,
                            0,
                            SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE,
                        );
                    }
                    self.window_pos = (next_x, next_y);
                }
            }
            return;
        }
        if !self.hovered {
            self.hovered = true;
            let mut track = TRACKMOUSEEVENT {
                cbSize: std::mem::size_of::<TRACKMOUSEEVENT>() as u32,
                dwFlags: TME_LEAVE,
                hwndTrack: self.hwnd,
                dwHoverTime: 0,
            };
            unsafe {
                TrackMouseEvent(&mut track);
            }
            self.set_hover_target(1.0);
        }
        let button = hit_toolbar_button(&toolbar_layout(WINDOW_WIDTH), x, y);
        if button != self.hovered_button {
            self.hovered_button = button;
            self.render_current_or_warn();
        }
    }

    fn on_mouse_leave(&mut self) {
        self.hovered = false;
        self.hovered_button = None;
        if !self.dragging {
            self.set_hover_target(0.0);
        }
    }

    fn on_lbutton_down(&mut self, x: i32, y: i32) {
        if self.state.locked {
            return;
        }
        let button = hit_toolbar_button(&toolbar_layout(WINDOW_WIDTH), x, y);
        if let Some(button) = button {
            self.pressed_button = Some(button);
            return;
        }
        let mut point = POINT { x: 0, y: 0 };
        let mut rect = RECT {
            left: 0,
            top: 0,
            right: 0,
            bottom: 0,
        };
        if unsafe { GetCursorPos(&mut point) } == 0
            || unsafe { GetWindowRect(self.hwnd, &mut rect) } == 0
        {
            return;
        }
        self.window_pos = (rect.left, rect.top);
        self.drag_origin = self.window_pos;
        self.drag_anchor = (point.x, point.y);
        self.dragging = true;
        unsafe {
            SetCapture(self.hwnd);
        }
    }

    fn on_lbutton_up(&mut self, x: i32, y: i32) {
        if let Some(pressed) = self.pressed_button.take() {
            if hit_toolbar_button(&toolbar_layout(WINDOW_WIDTH), x, y) == Some(pressed) {
                let _ = self.tx.send(command_for(pressed));
            }
            return;
        }
        if self.dragging {
            self.dragging = false;
            unsafe {
                ReleaseCapture();
            }
            if self.window_pos != self.drag_origin {
                let _ = self
                    .tx
                    .send(DesktopLyricsCommand::PositionChanged(
                        self.window_pos.0,
                        self.window_pos.1,
                    ));
            }
            if !cursor_inside_window(self.hwnd) {
                self.hovered = false;
                self.hovered_button = None;
                self.set_hover_target(0.0);
            }
        }
    }

    fn on_lbutton_dblclk(&mut self, x: i32, y: i32) {
        if self.state.locked {
            return;
        }
        if hit_toolbar_button(&toolbar_layout(WINDOW_WIDTH), x, y).is_some() {
            return;
        }
        if self.dragging {
            self.dragging = false;
            unsafe {
                ReleaseCapture();
            }
        }
        self.pressed_button = None;
        let _ = self.tx.send(DesktopLyricsCommand::TogglePlayPause);
    }
}

fn cursor_inside_window(hwnd: HWND) -> bool {
    let mut point = POINT { x: 0, y: 0 };
    let mut rect = RECT {
        left: 0,
        top: 0,
        right: 0,
        bottom: 0,
    };
    if unsafe { GetCursorPos(&mut point) } == 0
        || unsafe { GetWindowRect(hwnd, &mut rect) } == 0
    {
        return false;
    }
    point.x >= rect.left && point.x < rect.right && point.y >= rect.top && point.y < rect.bottom
}

fn client_point(lparam: LPARAM) -> (i32, i32) {
    let raw = lparam as u32;
    let x = (raw & 0xFFFF) as u16 as i16 as i32;
    let y = (raw >> 16) as u16 as i16 as i32;
    (x, y)
}

fn screen_metrics() -> (ScreenBox, ScreenBox) {
    let mut work = RECT {
        left: 0,
        top: 0,
        right: 0,
        bottom: 0,
    };
    let has_work = unsafe {
        SystemParametersInfoW(
            SPI_GETWORKAREA,
            0,
            (&mut work as *mut RECT).cast::<c_void>(),
            0,
        ) != 0
    };
    let work_area = if has_work && work.right > work.left && work.bottom > work.top {
        ScreenBox {
            left: work.left,
            top: work.top,
            right: work.right,
            bottom: work.bottom,
        }
    } else {
        let width = unsafe { GetSystemMetrics(SM_CXSCREEN) };
        let height = unsafe { GetSystemMetrics(SM_CYSCREEN) };
        ScreenBox {
            left: 0,
            top: 0,
            right: width,
            bottom: height,
        }
    };
    let vx = unsafe { GetSystemMetrics(SM_XVIRTUALSCREEN) };
    let vy = unsafe { GetSystemMetrics(SM_YVIRTUALSCREEN) };
    let vw = unsafe { GetSystemMetrics(SM_CXVIRTUALSCREEN) };
    let vh = unsafe { GetSystemMetrics(SM_CYVIRTUALSCREEN) };
    let virtual_screen = if vw > 0 && vh > 0 {
        ScreenBox {
            left: vx,
            top: vy,
            right: vx + vw,
            bottom: vy + vh,
        }
    } else {
        work_area
    };
    (work_area, virtual_screen)
}

fn create_window(
    locked: bool,
    initial_pos: Option<(i32, i32)>,
    size: (i32, i32),
) -> Result<HWND> {
    let hinstance = unsafe { GetModuleHandleW(std::ptr::null()) };
    let class_name = wide_nul(WINDOW_CLASS);
    let window_title = wide_nul(WINDOW_TITLE);
    let (work_area, virtual_screen) = screen_metrics();
    let (x, y) = resolve_position(initial_pos, size, work_area, virtual_screen);
    unsafe {
        let wc = WNDCLASSEXW {
            cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
            style: CS_DBLCLKS,
            lpfnWndProc: Some(wnd_proc),
            cbClsExtra: 0,
            cbWndExtra: 0,
            hInstance: hinstance,
            hIcon: std::ptr::null_mut(),
            hCursor: std::ptr::null_mut(),
            hbrBackground: std::ptr::null_mut(),
            lpszMenuName: std::ptr::null(),
            lpszClassName: class_name.as_ptr(),
            hIconSm: std::ptr::null_mut(),
        };
        if RegisterClassExW(&wc) == 0 {
            let code = GetLastError();
            if code != ERROR_CLASS_ALREADY_EXISTS {
                bail!("注册桌面歌词窗口类失败（错误码 {code}）。");
            }
        }
        let ex_style = WS_EX_TOPMOST
            | WS_EX_TOOLWINDOW
            | WS_EX_LAYERED
            | WS_EX_NOACTIVATE
            | if locked { WS_EX_TRANSPARENT } else { 0 };
        let hwnd = CreateWindowExW(
            ex_style,
            class_name.as_ptr(),
            window_title.as_ptr(),
            WS_POPUP | WS_VISIBLE,
            x,
            y,
            size.0,
            size.1,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            hinstance,
            std::ptr::null(),
        );
        if hwnd.is_null() {
            bail!("创建桌面歌词窗口失败（错误码 {}）。", GetLastError());
        }
        Ok(hwnd)
    }
}

fn run_ui_thread(
    ready: Sender<std::result::Result<isize, String>>,
    initial_pos: Option<(i32, i32)>,
    initial_state: DesktopLyricsState,
    shared: Arc<Shared>,
    tx: Sender<DesktopLyricsCommand>,
) {
    let state = match UiState::create(initial_pos, initial_state, shared, tx) {
        Ok(state) => state,
        Err(err) => {
            let _ = ready.send(Err(format!("{err:#}")));
            return;
        }
    };
    let hwnd = state.hwnd;
    let ptr = Box::into_raw(Box::new(state));
    let initial_render = unsafe {
        SetWindowLongPtrW(hwnd, GWLP_USERDATA, ptr as isize);
        ShowWindow(hwnd, SW_SHOWNOACTIVATE);
        (*ptr).render_current()
    };
    if let Err(err) = initial_render {
        unsafe {
            SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0);
            drop(Box::from_raw(ptr));
            DestroyWindow(hwnd);
        }
        let _ = ready.send(Err(format!("{err:#}")));
        return;
    }
    if ready.send(Ok(hwnd as isize)).is_err() {
        unsafe {
            DestroyWindow(hwnd);
        }
    }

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
    unsafe {
        SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0);
        drop(Box::from_raw(ptr));
    }
}

unsafe extern "system" fn wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    if msg == WM_MOUSEACTIVATE {
        return MA_NOACTIVATE as LRESULT;
    }
    if msg == WM_DESTROY {
        unsafe { PostQuitMessage(0) };
        return 0;
    }
    let ptr = unsafe { GetWindowLongPtrW(hwnd, GWLP_USERDATA) } as *mut UiState;
    if ptr.is_null() {
        return unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) };
    }
    match msg {
        WM_APP_UPDATE => {
            unsafe { (*ptr).drain_pending() };
            0
        }
        WM_MOUSEMOVE => {
            let (x, y) = client_point(lparam);
            unsafe { (*ptr).on_mouse_move(x, y) };
            0
        }
        WM_MOUSELEAVE => {
            unsafe { (*ptr).on_mouse_leave() };
            0
        }
        WM_TIMER if wparam == HOVER_TIMER_ID => {
            unsafe { (*ptr).on_hover_timer() };
            0
        }
        WM_LBUTTONDOWN => {
            let (x, y) = client_point(lparam);
            unsafe { (*ptr).on_lbutton_down(x, y) };
            0
        }
        WM_LBUTTONUP => {
            let (x, y) = client_point(lparam);
            unsafe { (*ptr).on_lbutton_up(x, y) };
            0
        }
        WM_LBUTTONDBLCLK => {
            let (x, y) = client_point(lparam);
            unsafe { (*ptr).on_lbutton_dblclk(x, y) };
            0
        }
        WM_CAPTURECHANGED => {
            unsafe {
                (*ptr).dragging = false;
                (*ptr).hovered = false;
                (*ptr).pressed_button = None;
            }
            0
        }
        WM_SETCURSOR => {
            if (lparam as u32 & 0xFFFF) == HTCLIENT {
                let hovered_button = unsafe { (*ptr).hovered_button };
                let cursor_id = if hovered_button.is_some() {
                    IDC_HAND
                } else {
                    IDC_SIZEALL
                };
                let cursor = unsafe { LoadCursorW(std::ptr::null_mut(), cursor_id) };
                if !cursor.is_null() {
                    unsafe {
                        SetCursor(cursor);
                    }
                }
                1
            } else {
                unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
            }
        }
        WM_CLOSE => {
            unsafe {
                DestroyWindow(hwnd);
            }
            0
        }
        _ => unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_state() -> DesktopLyricsState {
        DesktopLyricsState {
            primary: "晚风轻轻吹过山岗".to_string(),
            secondary: "The evening breeze blows over the hills".to_string(),
            word_progress: 0.25,
            is_playing: true,
            font_size: 28,
            locked: false,
        }
    }

    fn pixel_at(dst: &[u8], width: usize, x: usize, y: usize) -> [u8; 4] {
        let index = (y * width + x) * 4;
        [
            dst[index],
            dst[index + 1],
            dst[index + 2],
            dst[index + 3],
        ]
    }

    #[test]
    fn clamps_font_size_and_position_helpers() {
        assert_eq!(clamp_font_size(0), 18);
        assert_eq!(clamp_font_size(17), 18);
        assert_eq!(clamp_font_size(18), 18);
        assert_eq!(clamp_font_size(28), 28);
        assert_eq!(clamp_font_size(48), 48);
        assert_eq!(clamp_font_size(999), 48);
        assert_eq!(secondary_font_size(18), 12);
        assert_eq!(secondary_font_size(28), 17);
        assert_eq!(secondary_font_size(48), 30);

        let base = sample_state();
        assert_eq!(window_size(&base), (860, 126));
        let mut large = base.clone();
        large.font_size = 48;
        let (large_width, large_height) = window_size(&large);
        assert_eq!(large_width, 860);
        assert!(large_height > 126, "large fonts must grow the overlay height");
        let mut clamped = base.clone();
        clamped.font_size = 999;
        assert_eq!(window_size(&clamped), (large_width, large_height));
        let mut solo = base.clone();
        solo.secondary.clear();
        assert_eq!(window_size(&solo).1, 126);

        let work = ScreenBox {
            left: 0,
            top: 0,
            right: 1920,
            bottom: 1080,
        };
        let screen = work;
        assert_eq!(default_position(work, (860, 126)), (530, 906));
        assert_eq!(resolve_position(None, (860, 126), work, screen), (530, 906));
        assert_eq!(
            resolve_position(Some((120, 90)), (860, 126), work, screen),
            (120, 90)
        );
        assert_eq!(
            resolve_position(Some((-5000, -5000)), (860, 126), work, screen),
            (530, 906)
        );
        assert_eq!(
            resolve_position(Some((1910, 200)), (860, 126), work, screen),
            (530, 906)
        );
        assert!(position_is_on_screen((120, 90), (860, 126), screen));
        assert!(position_is_on_screen((1720, 200), (860, 126), screen));
        assert!(!position_is_on_screen((-5000, -5000), (860, 126), screen));
        assert!(!position_is_on_screen((1910, 200), (860, 126), screen));

        let offset_work = ScreenBox {
            left: 100,
            top: 50,
            right: 2020,
            bottom: 1130,
        };
        assert_eq!(default_position(offset_work, (860, 126)), (630, 956));

        let multi_screen = ScreenBox {
            left: -1920,
            top: 0,
            right: 1920,
            bottom: 1080,
        };
        assert_eq!(
            resolve_position(Some((-1800, 120)), (860, 126), work, multi_screen),
            (-1800, 120)
        );
    }

    #[test]
    fn composite_glyph_alpha_produces_valid_premultiplied_bgra() {
        let width = 16usize;
        let height = 12usize;
        let mut dst = vec![0u8; width * height * 4];
        let mut mask = vec![0u8; width * height * 4];
        // Solid glyph pixel on the played side and a half-covered glyph pixel on the unplayed side.
        mask[(4 * width + 4) * 4] = 255;
        mask[(4 * width + 6) * 4] = 128;

        composite_text_mask(
            &mut dst,
            width,
            height,
            &mask,
            (0, 0, width as i32, height as i32),
            5.5,
            COLOR_PRIMARY_UNPLAYED,
            COLOR_PRIMARY_PLAYED,
            1.0,
            0.8,
        );

        let mut lit = 0usize;
        for (index, pixel) in dst.chunks_exact(4).enumerate() {
            let (b, g, r, a) = (pixel[0], pixel[1], pixel[2], pixel[3]);
            assert!(
                b <= a && g <= a && r <= a,
                "pixel {index} must stay premultiplied: {pixel:?}"
            );
            if a > 0 {
                lit += 1;
            }
        }
        assert!(lit >= 3, "glyph, soft shadow and partial coverage must be visible");

        assert_eq!(pixel_at(&dst, width, 4, 4), [248, 189, 56, 255]);
        assert_eq!(pixel_at(&dst, width, 6, 4), [126, 123, 120, 128]);

        let shadow = pixel_at(&dst, width, 4, 6);
        assert_eq!(&shadow[..3], &[0, 0, 0]);
        assert!(shadow[3] > 0, "drop shadow below the glyph must be drawn");

        assert_eq!(pixel_at(&dst, width, 0, 0), [0, 0, 0, 0]);
        assert_eq!(pixel_at(&dst, width, 15, 11), [0, 0, 0, 0]);
    }

    #[test]
    fn toolbar_layout_is_centered_and_hit_testable() {
        let layout = toolbar_layout(WINDOW_WIDTH);
        assert_eq!(layout.bar.left, WINDOW_WIDTH - layout.bar.right);
        assert_eq!(layout.bar.top, TOOLBAR_TOP);
        assert_eq!(layout.bar.bottom - layout.bar.top, TOOLBAR_HEIGHT);
        assert_eq!(layout.buttons.len(), 7);
        for pair in layout.buttons.windows(2) {
            assert!(
                pair[0].1.right <= pair[1].1.left,
                "toolbar buttons must not overlap"
            );
        }
        let (button, rect) = layout.buttons[0];
        assert_eq!(
            hit_toolbar_button(&layout, rect.left + 2, rect.top + 2),
            Some(button)
        );
        assert_eq!(hit_toolbar_button(&layout, -10, -10), None);
        assert_eq!(toolbar_label(ToolbarButton::Toggle, true), "|| 暂停");
        assert_eq!(toolbar_label(ToolbarButton::Toggle, false), "> 播放");
    }

    #[test]
    fn renderer_draws_visible_lyrics_toolbar_and_hit_backdrop() {
        let state = sample_state();
        let (width, height) = window_size(&state);
        let width_usize = width as usize;
        let mut renderer = Renderer::new(width, height, state.font_size).expect("创建渲染器失败");

        let primary_height = primary_line_height(state.font_size);
        let secondary_height = secondary_line_height(secondary_font_size(state.font_size));
        let top = lyrics_block_top(height, primary_height + secondary_height);

        let count_pixels = |frame: &[u8], region: (i32, i32, i32, i32), min_alpha: u8| {
            let (x0, y0, x1, y1) = region;
            let mut count = 0usize;
            for y in y0.max(0)..y1.min(height) {
                for x in x0.max(0)..x1.min(width) {
                    if pixel_at(frame, width_usize, x as usize, y as usize)[3] > min_alpha {
                        count += 1;
                    }
                }
            }
            count
        };

        // Hidden toolbar, unlocked: glyphs are visible and the blank panel is an alpha-1 hit backdrop.
        renderer.render(&state, 0.0, None);
        let primary_lit = count_pixels(
            renderer.main.bytes(),
            (0, top, width, top + primary_height),
            128,
        );
        assert!(
            primary_lit > 100,
            "主歌词区域应存在大量高不透明度像素，实际 {primary_lit}"
        );
        let secondary_lit = count_pixels(
            renderer.main.bytes(),
            (
                0,
                top + primary_height,
                width,
                top + primary_height + secondary_height,
            ),
            64,
        );
        assert!(
            secondary_lit > 20,
            "副歌词区域应存在可见像素，实际 {secondary_lit}"
        );
        let blank = (
            (width / 2) as usize,
            (height - 4) as usize,
        );
        assert_eq!(
            pixel_at(renderer.main.bytes(), width_usize, blank.0, blank.1),
            [0, 0, 0, 1],
            "未悬停时圆角底板空白处应为 alpha=1 的不可见命中像素"
        );
        assert_eq!(
            pixel_at(renderer.main.bytes(), width_usize, 0, 0),
            [0, 0, 0, 0],
            "圆角之外应保持完全透明"
        );

        // Hovered toolbar: glass panel and labels are visible.
        renderer.render(&state, 1.0, None);
        let layout = toolbar_layout(width);
        let toolbar_lit = count_pixels(
            renderer.main.bytes(),
            (
                layout.bar.left,
                layout.bar.top,
                layout.bar.right,
                layout.bar.bottom,
            ),
            64,
        );
        assert!(
            toolbar_lit > 100,
            "悬停时工具栏区域应存在可见像素，实际 {toolbar_lit}"
        );

        // Locked: no hit backdrop, blank pixels stay fully transparent.
        let mut locked = state.clone();
        locked.locked = true;
        renderer.render(&locked, 0.0, None);
        assert_eq!(
            pixel_at(renderer.main.bytes(), width_usize, blank.0, blank.1),
            [0, 0, 0, 0],
            "锁定时空白处应保持 alpha=0 以保持鼠标穿透"
        );
    }
}
