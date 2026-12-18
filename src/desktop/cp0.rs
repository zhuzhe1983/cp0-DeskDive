//! CardputerZero dual-screen capture backend (mini 320x170 fbdev + extension display).
//!
//! Supports three user-selectable capture targets:
//! - `mini`: capture only the built-in 320x170 LCD (`/dev/fb_lcd` / `/dev/fb0`).
//! - `ext`:  capture only the extension display (Wayland / X11, with fallback to
//!           Prokuon userspace framebuffer `/run/user/<uid>/prokuon-screen.fb`).
//! - `both`: capture both displays and stack them vertically (extension screen on
//!           top, built-in mini screen on bottom, matching the physical clamshell
//!           layout). Gracefully falls back to `mini` if no extension display is
//!           currently attached.

use std::collections::HashMap;
use std::fmt;
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Write};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::str::FromStr;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use clap::ValueEnum;
use futures::{FutureExt, StreamExt, stream};
use image::{Rgba, RgbaImage};
use serde::Deserialize;
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

use super::*;

pub const MINI_MONITOR_ID: &str = "mini-screen";
pub const EXT_MONITOR_ID: &str = "ext-screen";
const DUAL_DIVIDER_PX: u32 = 4;

#[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum)]
pub enum ScreenMode {
    /// Capture only the built-in 320x170 mini LCD (/dev/fb0).
    Mini,
    /// Capture only the extension display (Prokuon / Wayland / X11).
    Ext,
    /// Capture both extension display (top) and mini LCD (bottom) together.
    Both,
}

impl ScreenMode {
    pub fn id(self) -> &'static str {
        match self {
            Self::Mini => "mini",
            Self::Ext => "ext",
            Self::Both => "both",
        }
    }
}

impl fmt::Display for ScreenMode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.id())
    }
}

impl FromStr for ScreenMode {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.trim().to_ascii_lowercase().as_str() {
            "mini" | "lcd" | "small" | "fb0" => Ok(Self::Mini),
            "ext" | "extension" | "top" | "prokuon" | "desktop" => Ok(Self::Ext),
            "both" | "dual" | "all" => Ok(Self::Both),
            other => Err(format!(
                "unknown screen target '{other}' (expected mini, ext, or both)"
            )),
        }
    }
}

#[derive(Clone, Debug)]
pub struct FbInfo {
    pub path: PathBuf,
    pub width: u32,
    pub height: u32,
    pub stride: usize,
    pub bpp: u32,
}

#[derive(Debug, Default, Deserialize)]
struct Cp0GuiPrefs {
    capture_screen: Option<String>,
    status_hud: Option<bool>,
}

fn cp0_prefs_path() -> Option<PathBuf> {
    if let Some(xdg) = std::env::var_os("XDG_CONFIG_HOME").filter(|v| !v.is_empty()) {
        return Some(PathBuf::from(xdg).join("deskdive/cp0-gui.json"));
    }
    std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".config/deskdive/cp0-gui.json"))
}

fn load_cp0_prefs() -> Cp0GuiPrefs {
    let Some(path) = cp0_prefs_path() else {
        return Cp0GuiPrefs::default();
    };
    let Ok(raw) = fs::read_to_string(path) else {
        return Cp0GuiPrefs::default();
    };
    serde_json::from_str(&raw).unwrap_or_default()
}

fn parse_bool_env(name: &str) -> Option<bool> {
    let val = std::env::var(name).ok()?;
    match val.trim().to_ascii_lowercase().as_str() {
        "1" | "true" | "yes" | "on" => Some(true),
        "0" | "false" | "no" | "off" => Some(false),
        _ => None,
    }
}

fn read_fb_sysfs(fb_dev: &Path) -> Option<FbInfo> {
    let resolved = fs::canonicalize(fb_dev).unwrap_or_else(|_| fb_dev.to_path_buf());
    let name = resolved.file_name()?.to_str()?;
    if !name.starts_with("fb") || !name[2..].chars().all(|c| c.is_ascii_digit()) {
        return None;
    }
    let sys_dir = Path::new("/sys/class/graphics").join(name);
    let vsize = fs::read_to_string(sys_dir.join("virtual_size")).ok()?;
    let (w_str, h_str) = vsize.trim().split_once(',')?;
    let width: u32 = w_str.trim().parse().ok()?;
    let height: u32 = h_str.trim().parse().ok()?;
    let bpp: u32 = fs::read_to_string(sys_dir.join("bits_per_pixel"))
        .ok()
        .and_then(|s| s.trim().parse().ok())
        .unwrap_or(16);
    let stride: usize = fs::read_to_string(sys_dir.join("stride"))
        .ok()
        .and_then(|s| s.trim().parse().ok())
        .unwrap_or((width as usize) * ((bpp as usize) / 8).max(2));
    if width == 0 || height == 0 {
        return None;
    }
    Some(FbInfo {
        path: resolved,
        width,
        height,
        stride,
        bpp,
    })
}

/// Detect the built-in CardputerZero 320x170 mini LCD framebuffer.
pub fn detect_mini_fb() -> Option<FbInfo> {
    if let Ok(env_fb) = std::env::var("LV_LINUX_FBDEV_DEVICE") {
        let p = PathBuf::from(env_fb.trim());
        if p.exists()
            && let Some(info) = read_fb_sysfs(&p)
            && info.width == 320
            && info.height == 170
        {
            return Some(info);
        }
    }
    let fb_lcd = Path::new("/dev/fb_lcd");
    if fb_lcd.exists()
        && let Some(info) = read_fb_sysfs(fb_lcd)
        && info.width == 320
        && info.height == 170
    {
        return Some(info);
    }
    let entries = fs::read_dir("/sys/class/graphics").ok()?;
    let mut names: Vec<String> = entries
        .flatten()
        .filter_map(|e| e.file_name().into_string().ok())
        .filter(|n| n.starts_with("fb") && n[2..].chars().all(|c| c.is_ascii_digit()))
        .collect();
    names.sort();
    for name in names {
        let dev = PathBuf::from("/dev").join(&name);
        if let Some(info) = read_fb_sysfs(&dev)
            && info.width == 320
            && info.height == 170
            && info.bpp == 16
        {
            return Some(info);
        }
    }
    None
}

fn fb_has_nonzero_pixels(path: &Path, expected_bytes: usize) -> bool {
    let Ok(mut f) = File::open(path) else {
        return false;
    };
    let mut buf = vec![0u8; expected_bytes];
    if f.read_exact(&mut buf).is_err() {
        return false;
    }
    buf.iter().any(|&b| b != 0)
}

/// Detect a live RGB565 fallback framebuffer for the Prokuon 320x240 extension screen
/// (used when Wayland/X11 is unavailable, e.g., in SPI userspace mode).
pub fn detect_ext_fb() -> Option<FbInfo> {
    let runtime_dir = runtime_dir_path();
    let shm_fb = runtime_dir.join("prokuon-screen.fb");
    let expected = 320 * 240 * 2;
    if shm_fb.is_file() && fb_has_nonzero_pixels(&shm_fb, expected) {
        return Some(FbInfo {
            path: shm_fb,
            width: 320,
            height: 240,
            stride: 320 * 2,
            bpp: 16,
        });
    }
    let fb_prokuon = Path::new("/dev/fb_prokuon");
    if fb_prokuon.exists()
        && let Some(info) = read_fb_sysfs(fb_prokuon)
        && info.bpp == 16
        && fb_has_nonzero_pixels(&info.path, info.stride * info.height as usize)
    {
        return Some(info);
    }
    None
}

pub fn runtime_dir_path() -> PathBuf {
    if let Ok(rt) = std::env::var("XDG_RUNTIME_DIR")
        && !rt.trim().is_empty()
    {
        return PathBuf::from(rt);
    }
    #[cfg(feature = "wayland")]
    let uid = unsafe { libc::geteuid() };
    #[cfg(not(feature = "wayland"))]
    let uid = 1000u32;
    PathBuf::from(format!("/run/user/{uid}"))
}

/// Discover a live Wayland compositor socket even when running over SSH or APPLaunch.
pub fn discover_wayland_socket() -> Option<(PathBuf, String)> {
    let runtime = runtime_dir_path();
    if let Ok(cur) = std::env::var("WAYLAND_DISPLAY") {
        let cur = cur.trim();
        if !cur.is_empty() {
            let p = if Path::new(cur).is_absolute() {
                PathBuf::from(cur)
            } else {
                runtime.join(cur)
            };
            if UnixStream::connect(&p).is_ok() {
                return Some((runtime, cur.to_string()));
            }
        }
    }
    // Check live compositor process environment (labwc / wf-panel-pi) first so we pick
    // the real active compositor socket when stale wayland-0/wayland-1 files exist.
    if let Ok(entries) = fs::read_dir("/proc") {
        for entry in entries.flatten() {
            let fname = entry.file_name();
            let Some(pid) = fname.to_str() else {
                continue;
            };
            if !pid.chars().all(|c| c.is_ascii_digit()) {
                continue;
            }
            let comm = fs::read_to_string(entry.path().join("comm")).unwrap_or_default();
            let comm = comm.trim();
            if comm != "wf-panel-pi" && comm != "labwc" {
                continue;
            }
            if let Ok(raw) = fs::read(entry.path().join("environ")) {
                for kv in raw.split(|&b| b == 0) {
                    if let Ok(s) = std::str::from_utf8(kv)
                        && let Some(val) = s.strip_prefix("WAYLAND_DISPLAY=")
                        && !val.is_empty()
                    {
                        let p = runtime.join(val);
                        if UnixStream::connect(&p).is_ok() {
                            return Some((runtime, val.to_string()));
                        }
                    }
                }
            }
        }
    }
    // Fallback: scan wayland-* sockets in XDG_RUNTIME_DIR.
    let mut candidates: Vec<String> = fs::read_dir(&runtime)
        .ok()?
        .flatten()
        .filter_map(|e| e.file_name().into_string().ok())
        .filter(|n| n.starts_with("wayland-") && !n.ends_with(".lock"))
        .collect();
    candidates.sort();
    for name in candidates {
        if UnixStream::connect(runtime.join(&name)).is_ok() {
            return Some((runtime, name));
        }
    }
    None
}

pub fn is_cardputerzero() -> bool {
    detect_mini_fb().is_some()
}

/// Resolve the active CardputerZero screen capture target, or `None` on non-CP0 Linux hosts.
pub fn resolve_screen_mode(cli: Option<ScreenMode>) -> Option<ScreenMode> {
    if let Some(m) = cli {
        return Some(m);
    }
    for env_key in ["DESKDIVE_SCREEN", "DESKDIVE_CP0_SCREEN"] {
        if let Ok(val) = std::env::var(env_key)
            && let Ok(parsed) = val.parse::<ScreenMode>()
        {
            return Some(parsed);
        }
    }
    if !is_cardputerzero() {
        return None;
    }
    let prefs = load_cp0_prefs();
    if let Some(raw) = prefs.capture_screen
        && let Ok(parsed) = raw.parse::<ScreenMode>()
    {
        return Some(parsed);
    }
    Some(ScreenMode::Both)
}

/// Resolve whether the compact top status-bar HUD pill should be shown on CardputerZero.
pub fn resolve_status_hud(cli_override: Option<bool>) -> bool {
    if let Some(v) = cli_override {
        return v;
    }
    if let Some(v) = parse_bool_env("DESKDIVE_CP0_HUD") {
        return v;
    }
    if !is_cardputerzero() {
        return false;
    }
    load_cp0_prefs().status_hud.unwrap_or(true)
}

/// Decode a little-endian 16-bit RGB565 framebuffer directly into an `RgbaImage`.
pub fn capture_fb_rgb565(fb: &FbInfo) -> Result<RgbaImage, DesktopError> {
    let total_bytes = fb.stride * (fb.height as usize);
    let mut buf = vec![0u8; total_bytes];
    let mut file = File::open(&fb.path).map_err(|e| {
        DesktopError::Unavailable(format!("cannot read {}: {e}", fb.path.display()))
    })?;
    file.read_exact(&mut buf).map_err(|e| {
        DesktopError::Backend(format!("short read from {}: {e}", fb.path.display()))
    })?;

    let mut img = RgbaImage::new(fb.width, fb.height);
    for y in 0..fb.height {
        let row_off = (y as usize) * fb.stride;
        for x in 0..fb.width {
            let off = row_off + (x as usize) * 2;
            let px = u16::from_le_bytes([buf[off], buf[off + 1]]);
            let r = (((px >> 11) & 0x1f) as u32 * 255 / 31) as u8;
            let g = (((px >> 5) & 0x3f) as u32 * 255 / 63) as u8;
            let b = ((px & 0x1f) as u32 * 255 / 31) as u8;
            img.put_pixel(x, y, Rgba([r, g, b, 255]));
        }
    }
    Ok(img)
}

#[derive(Clone, Copy, Debug)]
struct DualGeometry {
    total: Rect,
    ext: Rect,
    mini: Rect,
}

/// Stack extension screen (top) and mini LCD (bottom) vertically in physical clamshell layout.
fn composite_dual_frame(
    ext: &RgbaImage,
    mini: &RgbaImage,
) -> (RgbaImage, Vec<MonitorInfo>, DualGeometry) {
    let total_w = ext.width().max(mini.width());
    let total_h = ext.height() + DUAL_DIVIDER_PX + mini.height();
    let mut canvas = RgbaImage::from_pixel(total_w, total_h, Rgba([17, 18, 20, 255]));

    let ext_x = (total_w - ext.width()) / 2;
    let mini_x = (total_w - mini.width()) / 2;
    let mini_y = ext.height() + DUAL_DIVIDER_PX;

    image::imageops::overlay(&mut canvas, ext, i64::from(ext_x), 0);

    // Clean 4px dark divider strip between upper extension screen and lower mini screen.
    for dy in 0..DUAL_DIVIDER_PX {
        let color = if dy == 1 || dy == 2 {
            Rgba([46, 50, 58, 255])
        } else {
            Rgba([20, 22, 26, 255])
        };
        for x in 0..total_w {
            canvas.put_pixel(x, ext.height() + dy, color);
        }
    }

    image::imageops::overlay(&mut canvas, mini, i64::from(mini_x), i64::from(mini_y));

    let ext_rect = Rect {
        x: ext_x as i32,
        y: 0,
        width: ext.width(),
        height: ext.height(),
    };
    let mini_rect = Rect {
        x: mini_x as i32,
        y: mini_y as i32,
        width: mini.width(),
        height: mini.height(),
    };
    let monitors = vec![
        MonitorInfo {
            id: EXT_MONITOR_ID.to_string(),
            bounds: ext_rect,
            scale_factor: 1.0,
            primary: true,
        },
        MonitorInfo {
            id: MINI_MONITOR_ID.to_string(),
            bounds: mini_rect,
            scale_factor: 1.0,
            primary: false,
        },
    ];
    let geom = DualGeometry {
        total: Rect {
            x: 0,
            y: 0,
            width: total_w,
            height: total_h,
        },
        ext: ext_rect,
        mini: mini_rect,
    };
    (canvas, monitors, geom)
}

fn downscale_if_needed(frame: RgbaImage, max_size: Option<(u32, u32)>) -> Result<RgbaImage, DesktopError> {
    let Some((mw, mh)) = max_size else {
        return Ok(frame);
    };
    if mw == 0 || mh == 0 {
        return Err(DesktopError::InvalidInput(format!("max_size {mw}x{mh}")));
    }
    if frame.width() <= mw && frame.height() <= mh {
        return Ok(frame);
    }
    let scale = (f64::from(mw) / f64::from(frame.width()))
        .min(f64::from(mh) / f64::from(frame.height()));
    let nw = (f64::from(frame.width()) * scale).round().max(1.0) as u32;
    let nh = (f64::from(frame.height()) * scale).round().max(1.0) as u32;
    Ok(image::imageops::resize(
        &frame,
        nw,
        nh,
        image::imageops::FilterType::Triangle,
    ))
}

#[derive(Clone, Copy, Debug)]
enum ObsSource {
    MiniOnly,
    ExtOnly { inner_id: Option<u64> },
    Dual { inner_id: Option<u64>, geom: DualGeometry },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum DualFocus {
    Mini,
    Ext,
}

// ---------------------------------------------------------------------------
// CardputerZero internal keyboard (`/dev/input/cardputer-zero-internal`) evdev
// injection so DeskDive can directly control APPLaunch, lock screen, and all
// mini-screen apps (Z/C browse, sequential Tab then Enter unlock, Enter open, Esc back, text).
// ---------------------------------------------------------------------------

const EV_SYN: u16 = 0x00;
const EV_KEY: u16 = 0x01;
const SYN_REPORT: u16 = 0x00;

const KEY_ESC: u16 = 1;
const KEY_1: u16 = 2;
const KEY_2: u16 = 3;
const KEY_3: u16 = 4;
const KEY_4: u16 = 5;
const KEY_5: u16 = 6;
const KEY_6: u16 = 7;
const KEY_7: u16 = 8;
const KEY_8: u16 = 9;
const KEY_9: u16 = 10;
const KEY_0: u16 = 11;
const KEY_MINUS: u16 = 12;
const KEY_EQUAL: u16 = 13;
const KEY_BACKSPACE: u16 = 14;
const KEY_TAB: u16 = 15;
const KEY_Q: u16 = 16;
const KEY_W: u16 = 17;
const KEY_E: u16 = 18;
const KEY_R: u16 = 19;
const KEY_T: u16 = 20;
const KEY_Y: u16 = 21;
const KEY_U: u16 = 22;
const KEY_I: u16 = 23;
const KEY_O: u16 = 24;
const KEY_P: u16 = 25;
const KEY_LEFTBRACE: u16 = 26;
const KEY_RIGHTBRACE: u16 = 27;
const KEY_ENTER: u16 = 28;
const KEY_LEFTCTRL: u16 = 29;
const KEY_A: u16 = 30;
const KEY_S: u16 = 31;
const KEY_D: u16 = 32;
const KEY_F: u16 = 33;
const KEY_G: u16 = 34;
const KEY_H: u16 = 35;
const KEY_J: u16 = 36;
const KEY_K: u16 = 37;
const KEY_L: u16 = 38;
const KEY_SEMICOLON: u16 = 39;
const KEY_APOSTROPHE: u16 = 40;
const KEY_GRAVE: u16 = 41;
const KEY_LEFTSHIFT: u16 = 42;
const KEY_BACKSLASH: u16 = 43;
const KEY_Z: u16 = 44;
const KEY_X: u16 = 45;
const KEY_C: u16 = 46;
const KEY_V: u16 = 47;
const KEY_B: u16 = 48;
const KEY_N: u16 = 49;
const KEY_M: u16 = 50;
const KEY_COMMA: u16 = 51;
const KEY_DOT: u16 = 52;
const KEY_SLASH: u16 = 53;
const KEY_LEFTALT: u16 = 56;
const KEY_SPACE: u16 = 57;
const KEY_F1: u16 = 59;
const KEY_F11: u16 = 87;
const KEY_F12: u16 = 88;
const KEY_HOME: u16 = 102;
const KEY_UP: u16 = 103;
const KEY_PAGEUP: u16 = 104;
const KEY_LEFT: u16 = 105;
const KEY_RIGHT: u16 = 106;
const KEY_END: u16 = 107;
const KEY_DOWN: u16 = 108;
const KEY_PAGEDOWN: u16 = 109;
const KEY_INSERT: u16 = 110;
const KEY_DELETE: u16 = 111;
const KEY_LEFTMETA: u16 = 125;

/// Locate CardputerZero's internal hardware keyboard evdev node (`tca8418c`).
pub fn discover_cp0_keyboard() -> Option<PathBuf> {
    let symlink = PathBuf::from("/dev/input/cardputer-zero-internal");
    if symlink.exists() {
        return Some(symlink);
    }
    let entries = fs::read_dir("/sys/class/input").ok()?;
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name_str) = name.to_str() else {
            continue;
        };
        if !name_str.starts_with("event") {
            continue;
        }
        let dev_name = fs::read_to_string(entry.path().join("device/name")).unwrap_or_default();
        if dev_name.trim().to_ascii_lowercase().contains("tca8418") {
            let dev = PathBuf::from("/dev/input").join(name_str);
            if dev.exists() {
                return Some(dev);
            }
        }
    }
    None
}

pub fn cp0_keyboard_writable() -> bool {
    discover_cp0_keyboard()
        .and_then(|p| OpenOptions::new().write(true).open(p).ok())
        .is_some()
}

fn encode_input_event(kind: u16, code: u16, value: i32) -> Vec<u8> {
    let dur = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default();
    let sec = dur.as_secs() as isize;
    let usec = dur.subsec_micros() as isize;
    let mut buf = Vec::with_capacity(std::mem::size_of::<isize>() * 2 + 8);
    buf.extend_from_slice(&sec.to_ne_bytes());
    buf.extend_from_slice(&usec.to_ne_bytes());
    buf.extend_from_slice(&kind.to_ne_bytes());
    buf.extend_from_slice(&code.to_ne_bytes());
    buf.extend_from_slice(&value.to_ne_bytes());
    buf
}

fn write_evkey(file: &mut File, code: u16, value: i32) -> Result<(), DesktopError> {
    let ev = encode_input_event(EV_KEY, code, value);
    let syn = encode_input_event(EV_SYN, SYN_REPORT, 0);
    file.write_all(&ev)
        .and_then(|()| file.write_all(&syn))
        .map_err(|e| DesktopError::Backend(format!("evdev key injection failed: {e}")))
}

fn key_name_to_evdev(name: &str) -> Option<(u16, bool)> {
    let trimmed = name.trim();
    if trimmed.len() == 1 {
        let ch = trimmed.chars().next().unwrap();
        return ascii_char_to_evdev(ch);
    }
    let lower = trimmed.to_ascii_lowercase();
    let code = match lower.as_str() {
        "esc" | "escape" => KEY_ESC,
        "enter" | "return" | "ok" => KEY_ENTER,
        "tab" => KEY_TAB,
        "space" | "spacebar" => KEY_SPACE,
        "backspace" | "bksp" => KEY_BACKSPACE,
        "delete" | "del" => KEY_DELETE,
        "insert" | "ins" => KEY_INSERT,
        "home" => KEY_HOME,
        "end" => KEY_END,
        "pageup" | "page_up" | "pgup" => KEY_PAGEUP,
        "pagedown" | "page_down" | "pgdn" => KEY_PAGEDOWN,
        "left" | "arrowleft" => KEY_LEFT,
        "right" | "arrowright" => KEY_RIGHT,
        "up" | "arrowup" => KEY_UP,
        "down" | "arrowdown" => KEY_DOWN,
        "ctrl" | "control" | "lctrl" => KEY_LEFTCTRL,
        "shift" | "lshift" => KEY_LEFTSHIFT,
        "alt" | "option" | "lalt" => KEY_LEFTALT,
        "meta" | "super" | "cmd" | "command" | "win" => KEY_LEFTMETA,
        "f11" => KEY_F11,
        "f12" => KEY_F12,
        other => {
            if let Some(num) = other.strip_prefix('f').and_then(|n| n.parse::<u16>().ok())
                && (1..=10).contains(&num)
            {
                KEY_F1 + (num - 1)
            } else {
                return None;
            }
        }
    };
    Some((code, false))
}

fn ascii_char_to_evdev(ch: char) -> Option<(u16, bool)> {
    let pair = match ch {
        'a' => (KEY_A, false),
        'b' => (KEY_B, false),
        'c' => (KEY_C, false),
        'd' => (KEY_D, false),
        'e' => (KEY_E, false),
        'f' => (KEY_F, false),
        'g' => (KEY_G, false),
        'h' => (KEY_H, false),
        'i' => (KEY_I, false),
        'j' => (KEY_J, false),
        'k' => (KEY_K, false),
        'l' => (KEY_L, false),
        'm' => (KEY_M, false),
        'n' => (KEY_N, false),
        'o' => (KEY_O, false),
        'p' => (KEY_P, false),
        'q' => (KEY_Q, false),
        'r' => (KEY_R, false),
        's' => (KEY_S, false),
        't' => (KEY_T, false),
        'u' => (KEY_U, false),
        'v' => (KEY_V, false),
        'w' => (KEY_W, false),
        'x' => (KEY_X, false),
        'y' => (KEY_Y, false),
        'z' => (KEY_Z, false),
        'A'..='Z' => {
            let (code, _) = ascii_char_to_evdev(ch.to_ascii_lowercase())?;
            (code, true)
        }
        '1' => (KEY_1, false),
        '2' => (KEY_2, false),
        '3' => (KEY_3, false),
        '4' => (KEY_4, false),
        '5' => (KEY_5, false),
        '6' => (KEY_6, false),
        '7' => (KEY_7, false),
        '8' => (KEY_8, false),
        '9' => (KEY_9, false),
        '0' => (KEY_0, false),
        '!' => (KEY_1, true),
        '@' => (KEY_2, true),
        '#' => (KEY_3, true),
        '$' => (KEY_4, true),
        '%' => (KEY_5, true),
        '^' => (KEY_6, true),
        '&' => (KEY_7, true),
        '*' => (KEY_8, true),
        '(' => (KEY_9, true),
        ')' => (KEY_0, true),
        '-' => (KEY_MINUS, false),
        '_' => (KEY_MINUS, true),
        '=' => (KEY_EQUAL, false),
        '+' => (KEY_EQUAL, true),
        '[' => (KEY_LEFTBRACE, false),
        '{' => (KEY_LEFTBRACE, true),
        ']' => (KEY_RIGHTBRACE, false),
        '}' => (KEY_RIGHTBRACE, true),
        '\\' => (KEY_BACKSLASH, false),
        '|' => (KEY_BACKSLASH, true),
        ';' => (KEY_SEMICOLON, false),
        ':' => (KEY_SEMICOLON, true),
        '\'' => (KEY_APOSTROPHE, false),
        '"' => (KEY_APOSTROPHE, true),
        '`' => (KEY_GRAVE, false),
        '~' => (KEY_GRAVE, true),
        ',' => (KEY_COMMA, false),
        '<' => (KEY_COMMA, true),
        '.' => (KEY_DOT, false),
        '>' => (KEY_DOT, true),
        '/' => (KEY_SLASH, false),
        '?' => (KEY_SLASH, true),
        ' ' => (KEY_SPACE, false),
        '\n' | '\r' => (KEY_ENTER, false),
        '\t' => (KEY_TAB, false),
        _ => return None,
    };
    Some(pair)
}

fn open_cp0_keyboard() -> Result<File, DesktopError> {
    let path = discover_cp0_keyboard().ok_or_else(|| {
        DesktopError::Unavailable(
            "CardputerZero internal keyboard (/dev/input/cardputer-zero-internal) not found".into(),
        )
    })?;
    OpenOptions::new().write(true).open(&path).map_err(|e| {
        DesktopError::Unavailable(format!(
            "cannot open {} for key injection ({e}); ensure user is in 'input' group",
            path.display()
        ))
    })
}

fn sleep_cancellable(ms: u64, token: &CancellationToken) -> bool {
    let mut rem = ms;
    while rem > 0 {
        if token.is_cancelled() {
            return false;
        }
        let step = rem.min(40);
        std::thread::sleep(Duration::from_millis(step));
        rem -= step;
    }
    !token.is_cancelled()
}

fn tap_evkey(file: &mut File, code: u16, hold_ms: u64, token: &CancellationToken) -> Result<(), DesktopError> {
    write_evkey(file, code, 1)?;
    let _ = sleep_cancellable(hold_ms, token);
    write_evkey(file, code, 0)?;
    if token.is_cancelled() {
        return Err(DesktopError::Cancelled);
    }
    Ok(())
}

pub fn inject_cp0_chord(chord: &[String], token: &CancellationToken) -> Result<(), DesktopError> {
    if chord.is_empty() {
        return Err(DesktopError::InvalidInput("empty key chord".into()));
    }
    let mut file = open_cp0_keyboard()?;
    let mut codes = Vec::with_capacity(chord.len() + 1);
    for key in chord {
        let (code, shift) = key_name_to_evdev(key).ok_or_else(|| {
            DesktopError::InvalidInput(format!("unsupported CardputerZero key '{key}'"))
        })?;
        if shift && !codes.contains(&KEY_LEFTSHIFT) {
            codes.push(KEY_LEFTSHIFT);
        }
        codes.push(code);
    }
    for &code in &codes {
        write_evkey(&mut file, code, 1)?;
    }
    let ok = sleep_cancellable(50, token);
    for &code in codes.iter().rev() {
        let _ = write_evkey(&mut file, code, 0);
    }
    if !ok {
        return Err(DesktopError::Cancelled);
    }
    Ok(())
}

pub fn inject_cp0_text(text: &str, token: &CancellationToken) -> Result<(), DesktopError> {
    let mut file = open_cp0_keyboard()?;
    for ch in text.chars() {
        if token.is_cancelled() {
            return Err(DesktopError::Cancelled);
        }
        let Some((code, shift)) = ascii_char_to_evdev(ch) else {
            continue;
        };
        if shift {
            write_evkey(&mut file, KEY_LEFTSHIFT, 1)?;
        }
        write_evkey(&mut file, code, 1)?;
        let ok = sleep_cancellable(25, token);
        let _ = write_evkey(&mut file, code, 0);
        if shift {
            let _ = write_evkey(&mut file, KEY_LEFTSHIFT, 0);
        }
        if !ok {
            return Err(DesktopError::Cancelled);
        }
        if !sleep_cancellable(25, token) {
            return Err(DesktopError::Cancelled);
        }
    }
    Ok(())
}

fn parse_step_count(target: &str) -> u32 {
    target
        .trim()
        .parse::<u32>()
        .ok()
        .unwrap_or(1)
        .clamp(1, 12)
}

/// Execute a CardputerZero-native hardware semantic action directly via
/// `/dev/input/cardputer-zero-internal` (APPLaunch, lock screen, mini-screen apps).
pub async fn execute_cp0_semantic(
    intent: &str,
    target: &str,
    token: CancellationToken,
) -> Result<(), DesktopError> {
    let intent = intent.to_ascii_lowercase();
    let target = target.trim().to_owned();
    tokio::task::spawn_blocking(move || match intent.as_str() {
        "cp0_app_left" => {
            let steps = parse_step_count(&target);
            let mut file = open_cp0_keyboard()?;
            for i in 0..steps {
                tap_evkey(&mut file, KEY_Z, 50, &token)?;
                if i + 1 < steps && !sleep_cancellable(140, &token) {
                    return Err(DesktopError::Cancelled);
                }
            }
            let _ = sleep_cancellable(160, &token);
            Ok(())
        }
        "cp0_app_right" => {
            let steps = parse_step_count(&target);
            let mut file = open_cp0_keyboard()?;
            for i in 0..steps {
                tap_evkey(&mut file, KEY_C, 50, &token)?;
                if i + 1 < steps && !sleep_cancellable(140, &token) {
                    return Err(DesktopError::Cancelled);
                }
            }
            let _ = sleep_cancellable(160, &token);
            Ok(())
        }
        "cp0_unlock" => {
            // CardputerZero APPLaunch lockscreen sequence:
            // "Press TAB to unlock" -> "Press ENTER to unlock" -> unlock.
            let mut file = open_cp0_keyboard()?;
            tap_evkey(&mut file, KEY_TAB, 55, &token)?;
            if !sleep_cancellable(280, &token) {
                return Err(DesktopError::Cancelled);
            }
            tap_evkey(&mut file, KEY_ENTER, 55, &token)?;
            let _ = sleep_cancellable(260, &token);
            Ok(())
        }
        "cp0_lock" => {
            // CardputerZero APPLaunch lock sequence: "Hold TAB for 3s to lock".
            let mut file = open_cp0_keyboard()?;
            tap_evkey(&mut file, KEY_TAB, 3250, &token)?;
            let _ = sleep_cancellable(250, &token);
            Ok(())
        }
        "cp0_enter" => {
            let mut file = open_cp0_keyboard()?;
            tap_evkey(&mut file, KEY_ENTER, 55, &token)?;
            let _ = sleep_cancellable(220, &token);
            Ok(())
        }
        "cp0_back" => {
            let mut file = open_cp0_keyboard()?;
            tap_evkey(&mut file, KEY_ESC, 55, &token)?;
            let _ = sleep_cancellable(200, &token);
            Ok(())
        }
        "cp0_home" => {
            // APPLaunch force home: hold ESC for 3s.
            let mut file = open_cp0_keyboard()?;
            tap_evkey(&mut file, KEY_ESC, 3250, &token)?;
            let _ = sleep_cancellable(250, &token);
            Ok(())
        }
        "cp0_menu" => {
            // CardputerZero mini-LCD bottom softkey bar maps left-to-right items 1..5
            // directly to hardware number keys 4, 5, 6, 7, 8.
            let code = match target.as_str() {
                "4" => KEY_4,
                "5" => KEY_5,
                "6" => KEY_6,
                "7" => KEY_7,
                "8" => KEY_8,
                other => {
                    return Err(DesktopError::InvalidInput(format!(
                        "cp0_menu expects hardware key \"4\"..\"8\" (1st..5th bottom menu item), got '{other}'"
                    )));
                }
            };
            let mut file = open_cp0_keyboard()?;
            tap_evkey(&mut file, code, 55, &token)?;
            let _ = sleep_cancellable(200, &token);
            Ok(())
        }
        "cp0_key" => {
            let parts: Vec<String> = target
                .split('+')
                .map(|s| s.trim().to_owned())
                .filter(|s| !s.is_empty())
                .collect();
            inject_cp0_chord(&parts, &token)?;
            let _ = sleep_cancellable(140, &token);
            Ok(())
        }
        "cp0_text" => {
            inject_cp0_text(&target, &token)?;
            let _ = sleep_cancellable(140, &token);
            Ok(())
        }
        _ => Err(DesktopError::InvalidInput(format!(
            "unsupported CardputerZero intent '{intent}'"
        ))),
    })
    .await
    .map_err(|e| DesktopError::Backend(format!("cp0 input worker failed: {e}")))?
}

fn is_cp0_nav_chord(chord: &[String]) -> bool {
    chord.len() == 1
        && matches!(
            chord[0].trim().to_ascii_lowercase().as_str(),
            "z" | "c" | "tab" | "enter" | "return" | "esc" | "escape" | "up" | "down" | "left" | "right"
        )
}

pub struct Cp0Desktop {
    mode: ScreenMode,
    inner: Option<Arc<dyn DesktopBackend>>,
    seq: AtomicU64,
    history: Mutex<HashMap<u64, ObsSource>>,
    last_focus: Mutex<DualFocus>,
}

impl Cp0Desktop {
    pub fn new(mode: ScreenMode, inner: Option<Arc<dyn DesktopBackend>>) -> Self {
        let initial_focus = match mode {
            ScreenMode::Mini => DualFocus::Mini,
            ScreenMode::Ext => DualFocus::Ext,
            ScreenMode::Both => {
                if inner.as_ref().is_some_and(|d| d.capabilities().input_injection) {
                    DualFocus::Ext
                } else {
                    DualFocus::Mini
                }
            }
        };
        Self {
            mode,
            inner,
            seq: AtomicU64::new(0),
            history: Mutex::new(HashMap::new()),
            last_focus: Mutex::new(initial_focus),
        }
    }

    pub fn mode(&self) -> ScreenMode {
        self.mode
    }

    fn record_obs(&self, src: ObsSource) -> u64 {
        let id = self.seq.fetch_add(1, Ordering::Relaxed) + 1;
        let mut h = self.history.lock().unwrap();
        if h.len() > 24 {
            let min_keep = id.saturating_sub(16);
            h.retain(|&k, _| k >= min_keep);
        }
        h.insert(id, src);
        id
    }

    async fn capture_ext_raw(&self) -> Result<(RgbaImage, Option<Observation>), DesktopError> {
        if let Some(inner) = &self.inner
            && inner.capabilities().capture
        {
            match inner.observe(CaptureRequest::default()).await {
                Ok(obs) => return Ok(((*obs.frame).clone(), Some(obs))),
                Err(err) => {
                    tracing::warn!("extension desktop capture failed ({err}); trying Wayland/Prokuon fallback");
                }
            }
        }
        // Auto-discover live Wayland compositor (e.g. labwc on Prokuon SPI-2) when invoked
        // from SSH or APPLaunch without WAYLAND_DISPLAY exported.
        if let Some((runtime, wl_name)) = discover_wayland_socket() {
            let output = tokio::task::spawn_blocking(move || {
                std::process::Command::new("grim")
                    .args(["-t", "png", "-"])
                    .env("XDG_RUNTIME_DIR", &runtime)
                    .env("WAYLAND_DISPLAY", &wl_name)
                    .output()
            })
            .await
            .map_err(|e| DesktopError::Backend(format!("grim join failed: {e}")))?;
            if let Ok(out) = output
                && out.status.success()
                && !out.stdout.is_empty()
                && let Ok(img) =
                    image::load_from_memory_with_format(&out.stdout, image::ImageFormat::Png)
            {
                return Ok((img.into_rgba8(), None));
            }
        }
        if let Some(fb) = detect_ext_fb() {
            let img = capture_fb_rgb565(&fb)?;
            return Ok((img, None));
        }
        Err(DesktopError::Unavailable(
            "extension display is not reachable (no active Wayland/X11 or Prokuon framebuffer)".into(),
        ))
    }

    fn capture_mini_raw(&self) -> Result<RgbaImage, DesktopError> {
        let fb = detect_mini_fb().ok_or_else(|| {
            DesktopError::Unavailable("CardputerZero 320x170 mini screen (/dev/fb0) not found".into())
        })?;
        capture_fb_rgb565(&fb)
    }

    fn map_dual_point(point: NormPoint, geom: DualGeometry) -> Result<NormPoint, DesktopError> {
        let px = point.x.clamp(0.0, 1.0) * f64::from(geom.total.width.saturating_sub(1));
        let py = point.y.clamp(0.0, 1.0) * f64::from(geom.total.height.saturating_sub(1));
        let ex0 = f64::from(geom.ext.x);
        let ey0 = f64::from(geom.ext.y);
        let ex1 = ex0 + f64::from(geom.ext.width);
        let ey1 = ey0 + f64::from(geom.ext.height);
        if px >= ex0 && px < ex1 && py >= ey0 && py < ey1 {
            let nx = ((px - ex0) / f64::from(geom.ext.width.saturating_sub(1).max(1))).clamp(0.0, 1.0);
            let ny = ((py - ey0) / f64::from(geom.ext.height.saturating_sub(1).max(1))).clamp(0.0, 1.0);
            return Ok(NormPoint { x: nx, y: ny });
        }
        let my0 = f64::from(geom.mini.y);
        if py >= my0 {
            return Err(DesktopError::Unavailable(
                "CardputerZero mini LCD (bottom half) has no mouse pointer; use semantic_action cp0_app_left (Z), cp0_app_right (C), cp0_enter (Enter), cp0_back (Esc), cp0_home (hold Esc 3s), cp0_menu (keys 4..8), or cp0_unlock (press Tab first, then Enter)".into(),
            ));
        }
        Err(DesktopError::InvalidInput(
            "pointer target landed in the divider gap between ext-screen and mini-screen".into(),
        ))
    }
}

impl DesktopBackend for Cp0Desktop {
    fn observe(&self, request: CaptureRequest) -> BoxFuture<'_, Result<Observation, DesktopError>> {
        async move {
            let effective = match request.monitor_id.as_deref() {
                Some(MINI_MONITOR_ID) => ScreenMode::Mini,
                Some(EXT_MONITOR_ID) => ScreenMode::Ext,
                _ => self.mode,
            };

            match effective {
                ScreenMode::Mini => {
                    let raw = self.capture_mini_raw()?;
                    let bounds = Rect {
                        x: 0,
                        y: 0,
                        width: raw.width(),
                        height: raw.height(),
                    };
                    let frame = downscale_if_needed(raw, request.max_size)?;
                    let obs_id = self.record_obs(ObsSource::MiniOnly);
                    Ok(Observation {
                        observation_id: obs_id,
                        captured_at: Instant::now(),
                        bounds,
                        frame: Arc::new(frame),
                        monitors: vec![MonitorInfo {
                            id: MINI_MONITOR_ID.to_string(),
                            bounds,
                            scale_factor: 1.0,
                            primary: true,
                        }],
                        active_window: None,
                        pointer: None,
                    })
                }
                ScreenMode::Ext => {
                    let (raw, inner_obs) = self.capture_ext_raw().await?;
                    let bounds = inner_obs.as_ref().map(|o| o.bounds).unwrap_or(Rect {
                        x: 0,
                        y: 0,
                        width: raw.width(),
                        height: raw.height(),
                    });
                    let frame = downscale_if_needed(raw, request.max_size)?;
                    let monitors = inner_obs.as_ref().map(|o| o.monitors.clone()).unwrap_or_else(|| {
                        vec![MonitorInfo {
                            id: EXT_MONITOR_ID.to_string(),
                            bounds,
                            scale_factor: 1.0,
                            primary: true,
                        }]
                    });
                    let obs_id = self.record_obs(ObsSource::ExtOnly {
                        inner_id: inner_obs.as_ref().map(|o| o.observation_id),
                    });
                    Ok(Observation {
                        observation_id: obs_id,
                        captured_at: Instant::now(),
                        bounds,
                        frame: Arc::new(frame),
                        monitors,
                        active_window: inner_obs.as_ref().and_then(|o| o.active_window.clone()),
                        pointer: inner_obs.and_then(|o| o.pointer),
                    })
                }
                ScreenMode::Both => {
                    let mini = self.capture_mini_raw()?;
                    match self.capture_ext_raw().await {
                        Ok((ext, inner_obs)) => {
                            let (stacked, monitors, geom) = composite_dual_frame(&ext, &mini);
                            let frame = downscale_if_needed(stacked, request.max_size)?;
                            let obs_id = self.record_obs(ObsSource::Dual {
                                inner_id: inner_obs.as_ref().map(|o| o.observation_id),
                                geom,
                            });
                            Ok(Observation {
                                observation_id: obs_id,
                                captured_at: Instant::now(),
                                bounds: geom.total,
                                frame: Arc::new(frame),
                                monitors,
                                active_window: inner_obs.as_ref().and_then(|o| o.active_window.clone()),
                                pointer: None,
                            })
                        }
                        Err(err) => {
                            // Extension display not attached: gracefully send mini screen alone.
                            tracing::info!("extension screen unavailable ({err}); capturing mini-screen only");
                            let bounds = Rect {
                                x: 0,
                                y: 0,
                                width: mini.width(),
                                height: mini.height(),
                            };
                            let frame = downscale_if_needed(mini, request.max_size)?;
                            let obs_id = self.record_obs(ObsSource::MiniOnly);
                            Ok(Observation {
                                observation_id: obs_id,
                                captured_at: Instant::now(),
                                bounds,
                                frame: Arc::new(frame),
                                monitors: vec![MonitorInfo {
                                    id: MINI_MONITOR_ID.to_string(),
                                    bounds,
                                    scale_factor: 1.0,
                                    primary: true,
                                }],
                                active_window: None,
                                pointer: None,
                            })
                        }
                    }
                }
            }
        }
        .boxed()
    }

    fn apply(
        &self,
        observation_id: u64,
        primitive: Primitive,
        cancellation_token: CancellationToken,
    ) -> BoxFuture<'_, Result<Receipt, DesktopError>> {
        async move {
            let src = *self
                .history
                .lock()
                .unwrap()
                .get(&observation_id)
                .ok_or(DesktopError::StaleObservation(observation_id))?;

            let apply_cp0_kbd = |prim: Primitive, token: CancellationToken| async move {
                let started_at = Instant::now();
                match prim {
                    Primitive::Key { chord } => {
                        tokio::task::spawn_blocking(move || inject_cp0_chord(&chord, &token))
                            .await
                            .map_err(|e| DesktopError::Backend(format!("evdev join: {e}")))??;
                    }
                    Primitive::Text(text) => {
                        tokio::task::spawn_blocking(move || inject_cp0_text(&text, &token))
                            .await
                            .map_err(|e| DesktopError::Backend(format!("evdev join: {e}")))??;
                    }
                    _ => {
                        return Err(DesktopError::Unavailable(
                            "CardputerZero mini LCD has no mouse pointer; use keyboard keys (z/c/Enter/Esc/Tab) or cp0_* semantic actions".into(),
                        ));
                    }
                }
                Ok(Receipt {
                    observation_id,
                    started_at,
                    completed_at: Instant::now(),
                })
            };

            match src {
                ObsSource::MiniOnly => {
                    *self.last_focus.lock().unwrap() = DualFocus::Mini;
                    apply_cp0_kbd(primitive, cancellation_token).await
                }
                ObsSource::ExtOnly { inner_id } => {
                    if let (Some(inner), Some(iid)) = (&self.inner, inner_id)
                        && inner.capabilities().input_injection
                    {
                        *self.last_focus.lock().unwrap() = DualFocus::Ext;
                        return inner.apply(iid, primitive, cancellation_token).await;
                    }
                    if matches!(primitive, Primitive::Key { .. } | Primitive::Text(_))
                        && cp0_keyboard_writable()
                    {
                        return apply_cp0_kbd(primitive, cancellation_token).await;
                    }
                    Err(DesktopError::Unavailable(
                        "extension display pointer injection is unavailable without X11/XWayland".into(),
                    ))
                }
                ObsSource::Dual { inner_id, geom } => {
                    let is_kbd = matches!(primitive, Primitive::Key { .. } | Primitive::Text(_));
                    let focus = *self.last_focus.lock().unwrap();
                    let inner_ok = self
                        .inner
                        .as_ref()
                        .is_some_and(|d| d.capabilities().input_injection)
                        && inner_id.is_some();
                    if is_kbd {
                        let prefer_mini = !inner_ok
                            || focus == DualFocus::Mini
                            || matches!(&primitive, Primitive::Key { chord } if is_cp0_nav_chord(chord) && focus != DualFocus::Ext);
                        if prefer_mini && cp0_keyboard_writable() {
                            return apply_cp0_kbd(primitive, cancellation_token).await;
                        }
                    }
                    let (Some(inner), Some(iid)) = (&self.inner, inner_id) else {
                        return Err(DesktopError::Unavailable(
                            "extension desktop input injection is unavailable; use cp0_* semantic actions for mini LCD".into(),
                        ));
                    };
                    let mapped = match primitive {
                        Primitive::Move { point } => {
                            let p = Self::map_dual_point(point, geom)?;
                            *self.last_focus.lock().unwrap() = DualFocus::Ext;
                            Primitive::Move { point: p }
                        }
                        Primitive::Click {
                            point,
                            button,
                            count,
                        } => {
                            let p = Self::map_dual_point(point, geom)?;
                            *self.last_focus.lock().unwrap() = DualFocus::Ext;
                            Primitive::Click {
                                point: p,
                                button,
                                count,
                            }
                        }
                        Primitive::Drag { from, to, button } => {
                            let f = Self::map_dual_point(from, geom)?;
                            let t = Self::map_dual_point(to, geom)?;
                            *self.last_focus.lock().unwrap() = DualFocus::Ext;
                            Primitive::Drag {
                                from: f,
                                to: t,
                                button,
                            }
                        }
                        Primitive::Scroll { target, delta } => {
                            let t = Self::map_dual_point(target, geom)?;
                            *self.last_focus.lock().unwrap() = DualFocus::Ext;
                            Primitive::Scroll { target: t, delta }
                        }
                        other => other,
                    };
                    inner.apply(iid, mapped, cancellation_token).await
                }
            }
        }
        .boxed()
    }

    fn events(&self) -> BoxStream<'static, Result<InputEvent, DesktopError>> {
        if let Some(inner) = &self.inner {
            inner.events()
        } else {
            stream::pending().boxed()
        }
    }

    fn release_all_inputs(&self) -> BoxFuture<'_, Result<(), DesktopError>> {
        async move {
            if let Some(inner) = &self.inner {
                inner.release_all_inputs().await
            } else {
                Ok(())
            }
        }
        .boxed()
    }

    fn capabilities(&self) -> Capabilities {
        let inner_caps = self.inner.as_ref().map(|d| d.capabilities()).unwrap_or_default();
        let cp0_kbd = cp0_keyboard_writable();
        Capabilities {
            capture: true,
            capture_exclusion: true,
            input_injection: cp0_kbd || (self.mode != ScreenMode::Mini && inner_caps.input_injection),
            physical_input_monitoring: inner_caps.physical_input_monitoring,
        }
    }

    fn capture_backend(&self) -> Option<&'static str> {
        match self.mode {
            ScreenMode::Mini => Some("cp0-fb0 (mini 320x170)"),
            ScreenMode::Ext => self
                .inner
                .as_ref()
                .and_then(|d| d.capture_backend())
                .or(Some("cp0-ext")),
            ScreenMode::Both => Some("cp0-dual (ext + mini)"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn screen_mode_roundtrip() {
        assert_eq!("mini".parse::<ScreenMode>().unwrap(), ScreenMode::Mini);
        assert_eq!("ext".parse::<ScreenMode>().unwrap(), ScreenMode::Ext);
        assert_eq!("both".parse::<ScreenMode>().unwrap(), ScreenMode::Both);
        assert_eq!(ScreenMode::Both.to_string(), "both");
    }

    #[test]
    fn dual_composite_stacks_ext_above_mini() {
        let ext = RgbaImage::from_pixel(320, 240, Rgba([10, 20, 30, 255]));
        let mini = RgbaImage::from_pixel(320, 170, Rgba([40, 50, 60, 255]));
        let (stacked, monitors, geom) = composite_dual_frame(&ext, &mini);
        assert_eq!(stacked.dimensions(), (320, 240 + DUAL_DIVIDER_PX + 170));
        assert_eq!(monitors.len(), 2);
        assert_eq!(monitors[0].id, EXT_MONITOR_ID);
        assert_eq!(monitors[1].id, MINI_MONITOR_ID);
        assert_eq!(geom.ext.y, 0);
        assert_eq!(geom.mini.y, (240 + DUAL_DIVIDER_PX) as i32);
        assert_eq!(stacked.get_pixel(5, 5), &Rgba([10, 20, 30, 255]));
        assert_eq!(stacked.get_pixel(5, 240 + DUAL_DIVIDER_PX + 5), &Rgba([40, 50, 60, 255]));
    }
}
