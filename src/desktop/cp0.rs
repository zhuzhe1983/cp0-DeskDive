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
use std::fs::{self, File};
use std::io::Read;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::str::FromStr;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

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

pub struct Cp0Desktop {
    mode: ScreenMode,
    inner: Option<Arc<dyn DesktopBackend>>,
    seq: AtomicU64,
    history: Mutex<HashMap<u64, ObsSource>>,
}

impl Cp0Desktop {
    pub fn new(mode: ScreenMode, inner: Option<Arc<dyn DesktopBackend>>) -> Self {
        Self {
            mode,
            inner,
            seq: AtomicU64::new(0),
            history: Mutex::new(HashMap::new()),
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
                "mini-screen (/dev/fb0) is capture-only; pointer actions target the upper ext-screen".into(),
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

            let Some(inner) = &self.inner else {
                return Err(DesktopError::Unavailable(
                    "desktop input injection is unavailable without an active X11 display".into(),
                ));
            };
            match src {
                ObsSource::MiniOnly => Err(DesktopError::Unavailable(
                    "mini-screen (/dev/fb0) is capture-only; use ext-screen with X11 for desktop control".into(),
                )),
                ObsSource::ExtOnly { inner_id } => {
                    let Some(iid) = inner_id else {
                        return Err(DesktopError::Unavailable(
                            "extension framebuffer fallback is capture-only".into(),
                        ));
                    };
                    inner.apply(iid, primitive, cancellation_token).await
                }
                ObsSource::Dual { inner_id, geom } => {
                    let Some(iid) = inner_id else {
                        return Err(DesktopError::Unavailable(
                            "extension framebuffer fallback is capture-only".into(),
                        ));
                    };
                    let mapped = match primitive {
                        Primitive::Move { point } => Primitive::Move {
                            point: Self::map_dual_point(point, geom)?,
                        },
                        Primitive::Click {
                            point,
                            button,
                            count,
                        } => Primitive::Click {
                            point: Self::map_dual_point(point, geom)?,
                            button,
                            count,
                        },
                        Primitive::Drag { from, to, button } => Primitive::Drag {
                            from: Self::map_dual_point(from, geom)?,
                            to: Self::map_dual_point(to, geom)?,
                            button,
                        },
                        Primitive::Scroll { target, delta } => Primitive::Scroll {
                            target: Self::map_dual_point(target, geom)?,
                            delta,
                        },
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
        Capabilities {
            capture: true,
            capture_exclusion: true,
            input_injection: self.mode != ScreenMode::Mini && inner_caps.input_injection,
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
