//! Compact CardputerZero top-status-bar DeskDive HUD pill.
//!
//! Renders DeskDive's signature dark capsule + animated glowing status orb +
//! live phase label centered inside the top status bar of:
//!   1. The built-in 320x170 mini LCD (`/dev/fb0`, centered at x=106..196, y=2..18,
//!      right between the `ZERO` mark and the Wi-Fi/clock cluster).
//!   2. The Wayland extension display (`zwlr_layer_shell_v1` `Layer::Overlay`,
//!      104x18 centered at y=3..21, floating above fullscreen apps like Prokuon).
//!
//! Both surfaces honor `hide_for_capture()` / `restore_after_capture()` with
//! synchronous acknowledgements so screenshots sent to the LLM never include the
//! status pill, and cleanly restore the underlying screen on exit.

use std::fs::{File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant as StdInstant};

use futures::{FutureExt, StreamExt, stream};
use tiny_skia::{FillRule, Paint, PathBuilder, Pixmap, Stroke, Transform};
use tokio::sync::oneshot;

use super::*;
use crate::desktop::cp0::{FbInfo, detect_mini_fb};

const MINI_PILL_X: usize = 106;
const MINI_PILL_Y: usize = 2;
const MINI_PILL_W: u32 = 90;
const MINI_PILL_H: u32 = 16;

const EXT_PILL_W: u32 = 104;
const EXT_PILL_H: u32 = 18;
const EXT_PILL_TOP_MARGIN: i32 = 3;

const ANIM_TICK: Duration = Duration::from_millis(90);

/// Crisp 5x7 uppercase bitmap glyphs (5 columns, MSB=top bit 0..6? Stored as 7 rows of 5 bits).
fn glyph_5x7(ch: char) -> [u8; 7] {
    match ch.to_ascii_uppercase() {
        'A' => [0x0E, 0x11, 0x11, 0x1F, 0x11, 0x11, 0x11],
        'B' => [0x1E, 0x11, 0x11, 0x1E, 0x11, 0x11, 0x1E],
        'C' => [0x0E, 0x11, 0x10, 0x10, 0x10, 0x11, 0x0E],
        'D' => [0x1E, 0x11, 0x11, 0x11, 0x11, 0x11, 0x1E],
        'E' => [0x1F, 0x10, 0x10, 0x1E, 0x10, 0x10, 0x1F],
        'F' => [0x1F, 0x10, 0x10, 0x1E, 0x10, 0x10, 0x10],
        'G' => [0x0E, 0x11, 0x10, 0x17, 0x11, 0x11, 0x0F],
        'H' => [0x11, 0x11, 0x11, 0x1F, 0x11, 0x11, 0x11],
        'I' => [0x0E, 0x04, 0x04, 0x04, 0x04, 0x04, 0x0E],
        'J' => [0x07, 0x02, 0x02, 0x02, 0x12, 0x12, 0x0C],
        'K' => [0x11, 0x12, 0x14, 0x18, 0x14, 0x12, 0x11],
        'L' => [0x10, 0x10, 0x10, 0x10, 0x10, 0x10, 0x1F],
        'M' => [0x11, 0x1B, 0x15, 0x15, 0x11, 0x11, 0x11],
        'N' => [0x11, 0x19, 0x15, 0x13, 0x11, 0x11, 0x11],
        'O' => [0x0E, 0x11, 0x11, 0x11, 0x11, 0x11, 0x0E],
        'P' => [0x1E, 0x11, 0x11, 0x1E, 0x10, 0x10, 0x10],
        'Q' => [0x0E, 0x11, 0x11, 0x11, 0x15, 0x12, 0x0D],
        'R' => [0x1E, 0x11, 0x11, 0x1E, 0x14, 0x12, 0x11],
        'S' => [0x0F, 0x10, 0x10, 0x0E, 0x01, 0x01, 0x1E],
        'T' => [0x1F, 0x04, 0x04, 0x04, 0x04, 0x04, 0x04],
        'U' => [0x11, 0x11, 0x11, 0x11, 0x11, 0x11, 0x0E],
        'V' => [0x11, 0x11, 0x11, 0x11, 0x11, 0x0A, 0x04],
        'W' => [0x11, 0x11, 0x11, 0x15, 0x15, 0x1B, 0x11],
        'X' => [0x11, 0x11, 0x0A, 0x04, 0x0A, 0x11, 0x11],
        'Y' => [0x11, 0x11, 0x0A, 0x04, 0x04, 0x04, 0x04],
        'Z' => [0x1F, 0x01, 0x02, 0x04, 0x08, 0x10, 0x1F],
        '0' => [0x0E, 0x11, 0x13, 0x15, 0x19, 0x11, 0x0E],
        '1' => [0x04, 0x0C, 0x04, 0x04, 0x04, 0x04, 0x0E],
        '2' => [0x0E, 0x11, 0x01, 0x06, 0x08, 0x10, 0x1F],
        '3' => [0x1E, 0x01, 0x01, 0x0E, 0x01, 0x01, 0x1E],
        '4' => [0x02, 0x06, 0x0A, 0x12, 0x1F, 0x02, 0x02],
        '5' => [0x1F, 0x10, 0x10, 0x1E, 0x01, 0x01, 0x1E],
        '6' => [0x0E, 0x10, 0x10, 0x1E, 0x11, 0x11, 0x0E],
        '7' => [0x1F, 0x01, 0x02, 0x04, 0x08, 0x08, 0x08],
        '8' => [0x0E, 0x11, 0x11, 0x0E, 0x11, 0x11, 0x0E],
        '9' => [0x0E, 0x11, 0x11, 0x0F, 0x01, 0x01, 0x0E],
        '.' => [0x00, 0x00, 0x00, 0x00, 0x00, 0x06, 0x06],
        '-' => [0x00, 0x00, 0x00, 0x1F, 0x00, 0x00, 0x00],
        ':' => [0x00, 0x04, 0x04, 0x00, 0x04, 0x04, 0x00],
        _ => [0x00; 7],
    }
}

fn pill_label(state: &PillState, phase: Option<HudPhase>) -> &'static str {
    match state {
        PillState::Ready => "DESKDIVE",
        PillState::Listening => "DD VOICE",
        PillState::Editing => "DD INPUT",
        PillState::Paused => "DD PAUSE",
        PillState::Reviewing(_) => "DD CHECK",
        PillState::Terminated => "DD STOP",
        PillState::Running => match phase {
            Some(HudPhase::Locating) => "DD LOOK",
            Some(HudPhase::Moving) => "DD MOVE",
            Some(HudPhase::Clicking) => "DD CLICK",
            Some(HudPhase::Dragging) => "DD DRAG",
            Some(HudPhase::Scrolling) => "DD SCROLL",
            Some(HudPhase::Typing) => "DD TYPE",
            Some(HudPhase::Checking) => "DD CHECK",
            Some(HudPhase::Thinking) | None => "DD THINK",
        },
    }
}

fn orb_rgb(state: &PillState) -> (u8, u8, u8) {
    match state {
        PillState::Running => (34, 197, 94),                   // DeskDive emerald green
        PillState::Listening | PillState::Editing => (217, 78, 40), // DeskDive orange
        PillState::Reviewing(_) | PillState::Paused => (229, 154, 43), // Amber
        PillState::Ready => (214, 211, 203),                   // Silver ink
        PillState::Terminated => (113, 117, 126),              // Muted gray
    }
}

fn is_animated(state: &PillState) -> bool {
    matches!(
        state,
        PillState::Running | PillState::Listening | PillState::Reviewing(_) | PillState::Editing
    )
}

fn rounded_rect_path(x: f32, y: f32, w: f32, h: f32, r: f32) -> Option<tiny_skia::Path> {
    let r = r.min(w * 0.5).min(h * 0.5);
    let mut pb = PathBuilder::new();
    pb.move_to(x + r, y);
    pb.line_to(x + w - r, y);
    pb.quad_to(x + w, y, x + w, y + r);
    pb.line_to(x + w, y + h - r);
    pb.quad_to(x + w, y + h, x + w - r, y + h);
    pb.line_to(x + r, y + h);
    pb.quad_to(x, y + h, x, y + h - r);
    pb.line_to(x, y + r);
    pb.quad_to(x, y, x + r, y);
    pb.close();
    pb.finish()
}

/// Render DeskDive's compact top-bar HUD capsule in premultiplied RGBA (`tiny_skia::Pixmap`).
pub fn render_compact_pill(
    width: u32,
    height: u32,
    state: &PillState,
    phase: Option<HudPhase>,
    pulse: f32, // 0.0..=1.0
) -> Pixmap {
    let mut pm = Pixmap::new(width, height).expect("non-zero compact pill size");
    let (w, h) = (width as f32, height as f32);
    let radius = h * 0.5;
    let (or, og, ob) = orb_rgb(state);
    let active = is_animated(state);

    // Capsule dark body + subtle rim (matching DeskDive render.rs DARK/RIM palette).
    if let Some(bg) = rounded_rect_path(0.5, 0.5, w - 1.0, h - 1.0, radius) {
        let mut fill_paint = Paint::default();
        fill_paint.set_color_rgba8(20, 21, 24, 246);
        fill_paint.anti_alias = true;
        pm.fill_path(
            &bg,
            &fill_paint,
            FillRule::Winding,
            Transform::identity(),
            None,
        );

        let mut rim_paint = Paint::default();
        if active {
            // Subtle colored rim pulse while operating.
            let mix = 0.22 + 0.18 * pulse;
            let rr = (47.0 * (1.0 - mix) + f32::from(or) * mix) as u8;
            let rg = (50.0 * (1.0 - mix) + f32::from(og) * mix) as u8;
            let rb = (56.0 * (1.0 - mix) + f32::from(ob) * mix) as u8;
            rim_paint.set_color_rgba8(rr, rg, rb, 240);
        } else {
            rim_paint.set_color_rgba8(54, 58, 66, 230);
        }
        rim_paint.anti_alias = true;
        let stroke = Stroke {
            width: 1.0,
            ..Default::default()
        };
        pm.stroke_path(&bg, &rim_paint, &stroke, Transform::identity(), None);
    }

    // Glowing orb on the left side of the capsule.
    let cx = (height as f32 * 0.56).max(9.0);
    let cy = h * 0.5;
    let halo_r = if active { 4.8 + 1.3 * pulse } else { 4.5 };
    let halo_a = if active {
        (52.0 + 48.0 * pulse) as u8
    } else {
        42
    };
    if let Some(halo) = PathBuilder::from_circle(cx, cy, halo_r) {
        let mut hp = Paint::default();
        hp.set_color_rgba8(or, og, ob, halo_a);
        hp.anti_alias = true;
        pm.fill_path(&halo, &hp, FillRule::Winding, Transform::identity(), None);
    }
    if let Some(core) = PathBuilder::from_circle(cx, cy, 3.0) {
        let mut cp = Paint::default();
        cp.set_color_rgba8(or, og, ob, 255);
        cp.anti_alias = true;
        pm.fill_path(&core, &cp, FillRule::Winding, Transform::identity(), None);
    }
    if let Some(spec) = PathBuilder::from_circle(cx - 0.9, cy - 0.9, 0.9) {
        let mut sp = Paint::default();
        sp.set_color_rgba8(255, 255, 255, 145);
        sp.anti_alias = true;
        pm.fill_path(&spec, &sp, FillRule::Winding, Transform::identity(), None);
    }

    // Crisp 5x7 pixel status label to the right of the orb.
    let label = pill_label(state, phase);
    let text_w = (label.len() as i32 * 6 - 1).max(0);
    let left_pad = (cx + 7.5).ceil() as i32;
    let right_limit = width as i32 - 5;
    let avail = (right_limit - left_pad).max(0);
    let start_x = left_pad + ((avail - text_w).max(0)) / 2;
    let start_y = (height as i32 - 7) / 2;

    let dst = pm.data_mut();
    let pw = width as i32;
    let ph = height as i32;
    let ink = [244u8, 241u8, 234u8, 255u8];
    for (ci, ch) in label.chars().enumerate() {
        let rows = glyph_5x7(ch);
        let gx = start_x + (ci as i32) * 6;
        for (ry, &bits) in rows.iter().enumerate() {
            let py = start_y + ry as i32;
            if py < 0 || py >= ph {
                continue;
            }
            for rx in 0..5 {
                if (bits & (1 << (4 - rx))) != 0 {
                    let px = gx + rx;
                    if px >= left_pad && px < right_limit && px >= 0 && px < pw {
                        let idx = ((py * pw + px) * 4) as usize;
                        dst[idx..idx + 4].copy_from_slice(&ink);
                    }
                }
            }
        }
    }

    // Subtle animated scan-bar shimmer along bottom inner edge when actively operating.
    if active && width >= 30 {
        let bar_y = (height - 2) as usize;
        let span = (width as f32 - 22.0).max(8.0);
        let center = 11.0 + span * pulse;
        for x in 10..(width as usize - 10) {
            let dist = (x as f32 - center).abs();
            if dist < 9.0 {
                let k = (1.0 - dist / 9.0) * 0.72;
                let idx = (bar_y * width as usize + x) * 4;
                dst[idx] = (f32::from(dst[idx]) * (1.0 - k) + f32::from(or) * k) as u8;
                dst[idx + 1] = (f32::from(dst[idx + 1]) * (1.0 - k) + f32::from(og) * k) as u8;
                dst[idx + 2] = (f32::from(dst[idx + 2]) * (1.0 - k) + f32::from(ob) * k) as u8;
                dst[idx + 3] = 255;
            }
        }
    }

    pm
}

fn rgb888_to_565(r: u8, g: u8, b: u8) -> u16 {
    ((u16::from(r) & 0xF8) << 8) | ((u16::from(g) & 0xFC) << 3) | (u16::from(b) >> 3)
}

fn rgb565_to_888(px: u16) -> (u8, u8, u8) {
    let r = (((px >> 11) & 0x1F) as u32 * 255 / 31) as u8;
    let g = (((px >> 5) & 0x3F) as u32 * 255 / 63) as u8;
    let b = ((px & 0x1F) as u32 * 255 / 31) as u8;
    (r, g, b)
}

/// Direct `/dev/fb0` mini-screen top-status-bar pill with automatic pixel backup & restore.
struct FbStatusBar {
    fb: FbInfo,
    file: File,
    x: usize,
    y: usize,
    w: usize,
    h: usize,
    saved_bg: Option<Vec<u16>>,
    orb_sentinel: Option<(usize, u16)>,
    visible: bool,
}

impl FbStatusBar {
    fn open() -> Option<Self> {
        let fb = detect_mini_fb()?;
        if fb.bpp != 16 || fb.width < 320 || fb.height < 170 {
            return None;
        }
        let file = OpenOptions::new().read(true).write(true).open(&fb.path).ok()?;
        Some(Self {
            fb,
            file,
            x: MINI_PILL_X,
            y: MINI_PILL_Y,
            w: MINI_PILL_W as usize,
            h: MINI_PILL_H as usize,
            saved_bg: None,
            orb_sentinel: None,
            visible: false,
        })
    }

    fn read_rect(&mut self) -> Option<Vec<u16>> {
        let mut out = vec![0u16; self.w * self.h];
        let mut row_bytes = vec![0u8; self.w * 2];
        for row in 0..self.h {
            let offset = ((self.y + row) * self.fb.stride + self.x * 2) as u64;
            if self.file.seek(SeekFrom::Start(offset)).is_err()
                || self.file.read_exact(&mut row_bytes).is_err()
            {
                return None;
            }
            for col in 0..self.w {
                out[row * self.w + col] =
                    u16::from_le_bytes([row_bytes[col * 2], row_bytes[col * 2 + 1]]);
            }
        }
        Some(out)
    }

    fn write_rect(&mut self, pixels: &[u16]) {
        let mut row_bytes = vec![0u8; self.w * 2];
        for row in 0..self.h {
            for col in 0..self.w {
                let le = pixels[row * self.w + col].to_le_bytes();
                row_bytes[col * 2] = le[0];
                row_bytes[col * 2 + 1] = le[1];
            }
            let offset = ((self.y + row) * self.fb.stride + self.x * 2) as u64;
            let _ = self.file.seek(SeekFrom::Start(offset));
            let _ = self.file.write_all(&row_bytes);
        }
    }

    fn draw(&mut self, state: &PillState, phase: Option<HudPhase>, pulse: f32) {
        // Refresh backing snapshot if we weren't visible OR if another app repainted fb0 over us.
        let need_snapshot = match (&self.saved_bg, self.orb_sentinel) {
            (None, _) => true,
            (Some(_), Some((idx, expected))) => self
                .read_rect()
                .is_some_and(|cur| cur.get(idx).copied() != Some(expected)),
            (Some(_), None) => true,
        };
        if need_snapshot {
            if let Some(bg) = self.read_rect() {
                self.saved_bg = Some(bg);
            } else {
                return;
            }
        }
        let Some(bg) = self.saved_bg.as_ref() else {
            return;
        };

        let pm = render_compact_pill(self.w as u32, self.h as u32, state, phase, pulse);
        let src = pm.data();
        let mut out = vec![0u16; self.w * self.h];
        for i in 0..(self.w * self.h) {
            let sa = src[i * 4 + 3] as u32;
            if sa == 0 {
                out[i] = bg[i];
            } else if sa == 255 {
                out[i] = rgb888_to_565(src[i * 4], src[i * 4 + 1], src[i * 4 + 2]);
            } else {
                // tiny-skia Pixmap is premultiplied RGBA.
                let (br, bgc, bb) = rgb565_to_888(bg[i]);
                let inv = 255 - sa;
                let r = (src[i * 4] as u32 + (br as u32 * inv + 127) / 255).min(255) as u8;
                let g = (src[i * 4 + 1] as u32 + (bgc as u32 * inv + 127) / 255).min(255) as u8;
                let b = (src[i * 4 + 2] as u32 + (bb as u32 * inv + 127) / 255).min(255) as u8;
                out[i] = rgb888_to_565(r, g, b);
            }
        }

        let sentinel_x = ((self.h as f32 * 0.56).max(9.0)).round() as usize;
        let sentinel_y = self.h / 2;
        let sentinel_idx = sentinel_y * self.w + sentinel_x.min(self.w - 1);
        self.orb_sentinel = Some((sentinel_idx, out[sentinel_idx]));
        self.write_rect(&out);
        self.visible = true;
    }

    fn hide(&mut self) {
        if self.visible
            && let Some(bg) = self.saved_bg.take()
        {
            // Only restore if our pill is still what's on screen (never clobber a newer app frame).
            let still_ours = match self.orb_sentinel {
                Some((idx, expected)) => self
                    .read_rect()
                    .is_some_and(|cur| cur.get(idx).copied() == Some(expected)),
                None => true,
            };
            if still_ours {
                self.write_rect(&bg);
            }
        }
        self.orb_sentinel = None;
        self.visible = false;
    }
}

impl Drop for FbStatusBar {
    fn drop(&mut self) {
        self.hide();
    }
}

// ---------------------------------------------------------------------------
// Wayland `zwlr_layer_shell_v1` top-center Overlay pill for extension screen
// ---------------------------------------------------------------------------

#[cfg(feature = "wayland")]
mod wayland_bar {
    use std::fs::{File, OpenOptions};
    use std::io::{Seek, SeekFrom, Write};
    use std::os::fd::AsFd;
    use std::os::unix::net::UnixStream;

    use wayland_client::protocol::{
        wl_buffer, wl_compositor, wl_region, wl_registry, wl_shm, wl_shm_pool, wl_surface,
    };
    use wayland_client::{Connection, Dispatch, EventQueue, QueueHandle};
    use wayland_protocols_wlr::layer_shell::v1::client::{
        zwlr_layer_shell_v1::{self, Layer, ZwlrLayerShellV1},
        zwlr_layer_surface_v1::{self, Anchor, KeyboardInteractivity, ZwlrLayerSurfaceV1},
    };

    use super::*;
    use crate::desktop::cp0::discover_wayland_socket;

    struct WlState {
        compositor: Option<wl_compositor::WlCompositor>,
        shm: Option<wl_shm::WlShm>,
        layer_shell: Option<ZwlrLayerShellV1>,
        pending_serial: Option<u32>,
        configured: bool,
        closed: bool,
    }

    impl Dispatch<wl_registry::WlRegistry, ()> for WlState {
        fn event(
            state: &mut Self,
            reg: &wl_registry::WlRegistry,
            event: wl_registry::Event,
            _: &(),
            _: &Connection,
            qh: &QueueHandle<Self>,
        ) {
            if let wl_registry::Event::Global {
                name,
                interface,
                version,
            } = event
            {
                match interface.as_str() {
                    "wl_compositor" => {
                        state.compositor =
                            Some(reg.bind::<wl_compositor::WlCompositor, _, _>(
                                name,
                                version.min(4),
                                qh,
                                (),
                            ));
                    }
                    "wl_shm" => {
                        state.shm = Some(reg.bind::<wl_shm::WlShm, _, _>(name, 1, qh, ()));
                    }
                    "zwlr_layer_shell_v1" => {
                        state.layer_shell =
                            Some(reg.bind::<ZwlrLayerShellV1, _, _>(name, version.min(4), qh, ()));
                    }
                    _ => {}
                }
            }
        }
    }

    impl Dispatch<wl_compositor::WlCompositor, ()> for WlState {
        fn event(
            _: &mut Self,
            _: &wl_compositor::WlCompositor,
            _: wl_compositor::Event,
            _: &(),
            _: &Connection,
            _: &QueueHandle<Self>,
        ) {
        }
    }

    impl Dispatch<wl_shm::WlShm, ()> for WlState {
        fn event(
            _: &mut Self,
            _: &wl_shm::WlShm,
            _: wl_shm::Event,
            _: &(),
            _: &Connection,
            _: &QueueHandle<Self>,
        ) {
        }
    }

    impl Dispatch<wl_shm_pool::WlShmPool, ()> for WlState {
        fn event(
            _: &mut Self,
            _: &wl_shm_pool::WlShmPool,
            _: wl_shm_pool::Event,
            _: &(),
            _: &Connection,
            _: &QueueHandle<Self>,
        ) {
        }
    }

    impl Dispatch<wl_buffer::WlBuffer, ()> for WlState {
        fn event(
            _: &mut Self,
            _: &wl_buffer::WlBuffer,
            _: wl_buffer::Event,
            _: &(),
            _: &Connection,
            _: &QueueHandle<Self>,
        ) {
        }
    }

    impl Dispatch<wl_surface::WlSurface, ()> for WlState {
        fn event(
            _: &mut Self,
            _: &wl_surface::WlSurface,
            _: wl_surface::Event,
            _: &(),
            _: &Connection,
            _: &QueueHandle<Self>,
        ) {
        }
    }

    impl Dispatch<wl_region::WlRegion, ()> for WlState {
        fn event(
            _: &mut Self,
            _: &wl_region::WlRegion,
            _: wl_region::Event,
            _: &(),
            _: &Connection,
            _: &QueueHandle<Self>,
        ) {
        }
    }

    impl Dispatch<ZwlrLayerShellV1, ()> for WlState {
        fn event(
            _: &mut Self,
            _: &ZwlrLayerShellV1,
            _: zwlr_layer_shell_v1::Event,
            _: &(),
            _: &Connection,
            _: &QueueHandle<Self>,
        ) {
        }
    }

    impl Dispatch<ZwlrLayerSurfaceV1, ()> for WlState {
        fn event(
            state: &mut Self,
            _ls: &ZwlrLayerSurfaceV1,
            event: zwlr_layer_surface_v1::Event,
            _: &(),
            _: &Connection,
            _: &QueueHandle<Self>,
        ) {
            match event {
                zwlr_layer_surface_v1::Event::Configure { serial, .. } => {
                    state.pending_serial = Some(serial);
                    state.configured = true;
                }
                zwlr_layer_surface_v1::Event::Closed => {
                    state.closed = true;
                }
                _ => {}
            }
        }
    }

    pub struct WaylandStatusBar {
        conn: Connection,
        queue: EventQueue<WlState>,
        state: WlState,
        surface: wl_surface::WlSurface,
        layer_surface: ZwlrLayerSurfaceV1,
        _pool: wl_shm_pool::WlShmPool,
        buffers: [wl_buffer::WlBuffer; 2],
        clear_buffer: wl_buffer::WlBuffer,
        shm_file: File,
        slot: usize,
        w: u32,
        h: u32,
        visible: bool,
    }

    impl WaylandStatusBar {
        pub fn connect() -> Option<Self> {
            let (runtime, display_name) = discover_wayland_socket()?;
            let sock_path = if std::path::Path::new(&display_name).is_absolute() {
                PathBuf::from(&display_name)
            } else {
                runtime.join(&display_name)
            };
            let stream = UnixStream::connect(&sock_path).ok()?;
            let conn = Connection::from_socket(stream).ok()?;
            let mut queue = conn.new_event_queue::<WlState>();
            let qh = queue.handle();
            let mut state = WlState {
                compositor: None,
                shm: None,
                layer_shell: None,
                pending_serial: None,
                configured: false,
                closed: false,
            };
            let _registry = conn.display().get_registry(&qh, ());
            queue.roundtrip(&mut state).ok()?;

            let compositor = state.compositor.clone()?;
            let shm = state.shm.clone()?;
            let layer_shell = state.layer_shell.clone()?;

            let w = EXT_PILL_W;
            let h = EXT_PILL_H;
            let stride = (w * 4) as i32;
            let frame_bytes = (stride as usize) * (h as usize);
            // 3 slots: 2 ping-pong active frames + 1 permanently all-zero transparent buffer for instant hide.
            let total_bytes = frame_bytes * 3;

            // Create an unlinked shared memory backing file in XDG_RUNTIME_DIR.
            let shm_path = runtime.join(format!("deskdive-hud-{}.shm", uuid::Uuid::new_v4()));
            let shm_file = OpenOptions::new()
                .read(true)
                .write(true)
                .create_new(true)
                .open(&shm_path)
                .ok()?;
            let _ = std::fs::remove_file(&shm_path);
            shm_file.set_len(total_bytes as u64).ok()?;

            let pool = shm.create_pool(shm_file.as_fd(), total_bytes as i32, &qh, ());
            let buf0 = pool.create_buffer(
                0,
                w as i32,
                h as i32,
                stride,
                wl_shm::Format::Argb8888,
                &qh,
                (),
            );
            let buf1 = pool.create_buffer(
                frame_bytes as i32,
                w as i32,
                h as i32,
                stride,
                wl_shm::Format::Argb8888,
                &qh,
                (),
            );
            let clear_buffer = pool.create_buffer(
                (frame_bytes * 2) as i32,
                w as i32,
                h as i32,
                stride,
                wl_shm::Format::Argb8888,
                &qh,
                (),
            );

            let surface = compositor.create_surface(&qh, ());
            // Empty input region makes the status pill 100% click-through.
            let empty_region = compositor.create_region(&qh, ());
            surface.set_input_region(Some(&empty_region));
            empty_region.destroy();

            let layer_surface = layer_shell.get_layer_surface(
                &surface,
                None,
                Layer::Overlay,
                "deskdive-hud".to_string(),
                &qh,
                (),
            );
            layer_surface.set_size(w, h);
            layer_surface.set_anchor(Anchor::Top);
            layer_surface.set_margin(EXT_PILL_TOP_MARGIN, 0, 0, 0);
            // -1 tells wlr-layer-shell compositors (labwc) to ignore panel exclusive zones
            // so the pill docks inside the true top status bar (y=3..21) even when wf-panel-pi runs.
            layer_surface.set_exclusive_zone(-1);
            layer_surface.set_keyboard_interactivity(KeyboardInteractivity::None);
            surface.commit();

            // Complete initial configure handshake.
            for _ in 0..3 {
                if queue.roundtrip(&mut state).is_err() {
                    return None;
                }
                if state.configured || state.closed {
                    break;
                }
            }
            if !state.configured || state.closed {
                return None;
            }
            if let Some(serial) = state.pending_serial.take() {
                layer_surface.ack_configure(serial);
            }
            // Start mapped with the fully transparent clear buffer so hide/restore never re-triggers configure.
            surface.attach(Some(&clear_buffer), 0, 0);
            surface.damage_buffer(0, 0, w as i32, h as i32);
            surface.commit();
            let _ = queue.roundtrip(&mut state);

            Some(Self {
                conn,
                queue,
                state,
                surface,
                layer_surface,
                _pool: pool,
                buffers: [buf0, buf1],
                clear_buffer,
                shm_file,
                slot: 0,
                w,
                h,
                visible: false,
            })
        }

        fn ack_pending(&mut self) {
            let _ = self.queue.dispatch_pending(&mut self.state);
            if let Some(serial) = self.state.pending_serial.take() {
                self.layer_surface.ack_configure(serial);
            }
        }

        pub fn draw(&mut self, state: &PillState, phase: Option<HudPhase>, pulse: f32) {
            if self.state.closed {
                return;
            }
            let pm = render_compact_pill(self.w, self.h, state, phase, pulse);
            let src = pm.data();
            let frame_bytes = (self.w as usize) * (self.h as usize) * 4;
            let mut bgra = vec![0u8; frame_bytes];
            for (s, d) in src.chunks_exact(4).zip(bgra.chunks_exact_mut(4)) {
                // Wayland ARGB8888 on little-endian is [B, G, R, A] premultiplied.
                d[0] = s[2];
                d[1] = s[1];
                d[2] = s[0];
                d[3] = s[3];
            }
            let offset = (self.slot * frame_bytes) as u64;
            if self.shm_file.seek(SeekFrom::Start(offset)).is_err()
                || self.shm_file.write_all(&bgra).is_err()
            {
                return;
            }
            self.ack_pending();
            let buf = &self.buffers[self.slot];
            self.slot = 1 - self.slot;
            self.surface.attach(Some(buf), 0, 0);
            self.surface.damage_buffer(0, 0, self.w as i32, self.h as i32);
            self.surface.commit();
            let _ = self.conn.flush();
            let _ = self.queue.dispatch_pending(&mut self.state);
            self.visible = true;
        }

        pub fn hide(&mut self) {
            if !self.visible || self.state.closed {
                return;
            }
            self.ack_pending();
            // Swap to the 100%-transparent buffer instead of unmapping, avoiding layer-shell
            // reconfigure races while leaving zero visible pixels on screen or in captures.
            self.surface.attach(Some(&self.clear_buffer), 0, 0);
            self.surface.damage_buffer(0, 0, self.w as i32, self.h as i32);
            self.surface.commit();
            let _ = self.queue.roundtrip(&mut self.state);
            self.visible = false;
        }
    }

    impl Drop for WaylandStatusBar {
        fn drop(&mut self) {
            self.hide();
            self.layer_surface.destroy();
            self.surface.destroy();
            let _ = self.conn.flush();
        }
    }
}

enum Cmd {
    Present {
        state: PillState,
        ack: oneshot::Sender<()>,
    },
    Phase(Option<HudPhase>),
    Hide {
        ack: oneshot::Sender<()>,
    },
    Restore {
        ack: oneshot::Sender<()>,
    },
    Shutdown,
}

fn worker_loop(rx: Receiver<Cmd>, enable_mini: bool, enable_ext: bool) {
    let mut fb = if enable_mini { FbStatusBar::open() } else { None };
    #[cfg(feature = "wayland")]
    let mut wl = if enable_ext {
        wayland_bar::WaylandStatusBar::connect()
    } else {
        None
    };
    #[cfg(not(feature = "wayland"))]
    let _ = enable_ext;

    let mut state = PillState::Terminated;
    let mut phase: Option<HudPhase> = None;
    let mut hidden_for_capture = false;
    let started = StdInstant::now();

    let pulse_now = |t0: StdInstant| -> f32 {
        let secs = t0.elapsed().as_secs_f32();
        0.5 + 0.5 * (secs * 4.4).sin()
    };

    let render_all = |fb: &mut Option<FbStatusBar>,
                      #[cfg(feature = "wayland")] wl: &mut Option<wayland_bar::WaylandStatusBar>,
                      state: &PillState,
                      phase: Option<HudPhase>,
                      hidden: bool| {
        if hidden || *state == PillState::Terminated {
            if let Some(b) = fb.as_mut() {
                b.hide();
            }
            #[cfg(feature = "wayland")]
            if let Some(w) = wl.as_mut() {
                w.hide();
            }
            return;
        }
        let pulse = pulse_now(started);
        if let Some(b) = fb.as_mut() {
            b.draw(state, phase, pulse);
        }
        #[cfg(feature = "wayland")]
        if let Some(w) = wl.as_mut() {
            w.draw(state, phase, pulse);
        }
    };

    loop {
        let timeout = if !hidden_for_capture && state != PillState::Terminated {
            ANIM_TICK
        } else {
            Duration::from_secs(1)
        };
        match rx.recv_timeout(timeout) {
            Ok(Cmd::Present { state: next, ack }) => {
                if next != PillState::Running {
                    phase = None;
                }
                state = next;
                render_all(
                    &mut fb,
                    #[cfg(feature = "wayland")]
                    &mut wl,
                    &state,
                    phase,
                    hidden_for_capture,
                );
                let _ = ack.send(());
            }
            Ok(Cmd::Phase(next_phase)) => {
                phase = next_phase;
                render_all(
                    &mut fb,
                    #[cfg(feature = "wayland")]
                    &mut wl,
                    &state,
                    phase,
                    hidden_for_capture,
                );
            }
            Ok(Cmd::Hide { ack }) => {
                hidden_for_capture = true;
                if let Some(b) = fb.as_mut() {
                    b.hide();
                }
                #[cfg(feature = "wayland")]
                if let Some(w) = wl.as_mut() {
                    w.hide();
                }
                // Give compositor/fb a brief beat to settle before capture reads pixels.
                thread::sleep(Duration::from_millis(8));
                let _ = ack.send(());
            }
            Ok(Cmd::Restore { ack }) => {
                hidden_for_capture = false;
                render_all(
                    &mut fb,
                    #[cfg(feature = "wayland")]
                    &mut wl,
                    &state,
                    phase,
                    hidden_for_capture,
                );
                let _ = ack.send(());
            }
            Ok(Cmd::Shutdown) | Err(RecvTimeoutError::Disconnected) => break,
            Err(RecvTimeoutError::Timeout) => {
                if !hidden_for_capture && state != PillState::Terminated {
                    render_all(
                        &mut fb,
                        #[cfg(feature = "wayland")]
                        &mut wl,
                        &state,
                        phase,
                        hidden_for_capture,
                    );
                }
            }
        }
    }

    if let Some(b) = fb.as_mut() {
        b.hide();
    }
    #[cfg(feature = "wayland")]
    if let Some(w) = wl.as_mut() {
        w.hide();
    }
}

/// Top-center DeskDive status bar overlay for CardputerZero (mini LCD + Wayland extension screen).
pub struct Cp0StatusOverlay {
    tx: Mutex<Option<Sender<Cmd>>>,
    worker: Mutex<Option<JoinHandle<()>>>,
    generation: AtomicU64,
}

impl Cp0StatusOverlay {
    pub fn start(enable_mini: bool, enable_ext: bool) -> Arc<Self> {
        let (tx, rx) = mpsc::channel();
        let handle = thread::Builder::new()
            .name("deskdive-cp0-hud".into())
            .spawn(move || worker_loop(rx, enable_mini, enable_ext))
            .ok();
        Arc::new(Self {
            tx: Mutex::new(Some(tx)),
            worker: Mutex::new(handle),
            generation: AtomicU64::new(0),
        })
    }

    fn send(&self, cmd: Cmd) {
        if let Some(tx) = self.tx.lock().unwrap().as_ref() {
            let _ = tx.send(cmd);
        }
    }
}

impl Drop for Cp0StatusOverlay {
    fn drop(&mut self) {
        if let Some(tx) = self.tx.lock().unwrap().take() {
            let _ = tx.send(Cmd::Shutdown);
        }
        if let Some(handle) = self.worker.lock().unwrap().take() {
            let _ = handle.join();
        }
    }
}

impl Overlay for Cp0StatusOverlay {
    fn present_hud(&self, scene: Scene, context: HudContext) -> BoxFuture<'_, Result<(), OverlayError>> {
        self.generation.store(context.generation_id, Ordering::Relaxed);
        self.present(scene)
    }

    fn invalidate_feedback(&self, generation_id: u64) {
        self.generation.store(generation_id.saturating_add(1), Ordering::Relaxed);
        self.send(Cmd::Phase(None));
    }

    fn feedback(&self, cue: HudCue) {
        if cue.generation_id < self.generation.load(Ordering::Relaxed) {
            return;
        }
        match cue.kind {
            HudCueKind::Phase(p) => self.send(Cmd::Phase(Some(p))),
            HudCueKind::Click { .. } => self.send(Cmd::Phase(Some(HudPhase::Clicking))),
            HudCueKind::Drag { .. } => self.send(Cmd::Phase(Some(HudPhase::Dragging))),
            HudCueKind::Shortcut(_) => self.send(Cmd::Phase(Some(HudPhase::Typing))),
            HudCueKind::Target(_) => self.send(Cmd::Phase(Some(HudPhase::Locating))),
            HudCueKind::ActionFinished => self.send(Cmd::Phase(Some(HudPhase::Checking))),
            HudCueKind::Partial(_) => {}
        }
    }

    fn hud_diagnostics(&self) -> Option<(f32, CaptureStrategy)> {
        Some((1.0, CaptureStrategy::Hide))
    }

    fn present(&self, scene: Scene) -> BoxFuture<'_, Result<(), OverlayError>> {
        async move {
            let (ack_tx, ack_rx) = oneshot::channel();
            self.send(Cmd::Present {
                state: scene.pill,
                ack: ack_tx,
            });
            let _ = ack_rx.await;
            Ok(())
        }
        .boxed()
    }

    fn events(&self) -> BoxStream<'static, Result<OverlayEvent, OverlayError>> {
        stream::pending().boxed()
    }

    fn hide_for_capture(&self) -> BoxFuture<'_, Result<(), OverlayError>> {
        async move {
            let (ack_tx, ack_rx) = oneshot::channel();
            self.send(Cmd::Hide { ack: ack_tx });
            let _ = ack_rx.await;
            Ok(())
        }
        .boxed()
    }

    fn restore_after_capture(&self) -> BoxFuture<'_, Result<(), OverlayError>> {
        async move {
            let (ack_tx, ack_rx) = oneshot::channel();
            self.send(Cmd::Restore { ack: ack_tx });
            let _ = ack_rx.await;
            Ok(())
        }
        .boxed()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn renders_mini_and_ext_pills_with_opaque_body() {
        let mini = render_compact_pill(
            MINI_PILL_W,
            MINI_PILL_H,
            &PillState::Running,
            Some(HudPhase::Clicking),
            0.5,
        );
        assert_eq!((mini.width(), mini.height()), (MINI_PILL_W, MINI_PILL_H));
        // Center pixel must be filled (alpha > 200), corner (0,0) transparent.
        assert_eq!(mini.data()[3], 0);
        let center_idx = ((MINI_PILL_H / 2) * MINI_PILL_W + MINI_PILL_W / 2) as usize * 4;
        assert!(mini.data()[center_idx + 3] > 200);

        let ext = render_compact_pill(EXT_PILL_W, EXT_PILL_H, &PillState::Ready, None, 0.0);
        assert_eq!((ext.width(), ext.height()), (EXT_PILL_W, EXT_PILL_H));
    }
}
