//! CardputerZero floating DeskDive HUD overlay.
//!
//! Renders a crisp, DeskDive-style 2-row floating status card docked top-center
//! on both CardputerZero screens:
//!   1. Built-in 320x170 mini LCD (`/dev/fb0`, 288x44 at x=16..304, y=2..46)
//!      with live pixel backup/restore so app repaints are preserved cleanly.
//!   2. Wayland extension display (`zwlr_layer_shell_v1` `Layer::Overlay`,
//!      296x52 centered at y=4..56, click-through above fullscreen apps).
//!
//! Row 1 displays the animated glowing status orb, current DeskDive phase/state,
//! and voice context. Row 2 displays a high-contrast command tray showing the
//! **last executed command** (or live voice transcript) using `cosmic-text` with
//! full CJK + Latin system font support.
//!
//! Both surfaces honor `hide_for_capture()` / `restore_after_capture()` with
//! synchronous acknowledgements so screenshots sent to the LLM never include
//! the HUD, and cleanly restore the underlying screen on exit.

use std::collections::HashMap;
use std::fs::{File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant as StdInstant};

use cosmic_text::{
    Align, Attrs, Buffer, Color, Ellipsize, EllipsizeHeightLimit, Family, FontSystem, Metrics,
    Shaping, SwashCache, Weight, Wrap,
};
use futures::{FutureExt, StreamExt, stream};
use tiny_skia::{FillRule, Paint, PathBuilder, Pixmap, Stroke, Transform};
use tokio::sync::oneshot;

use super::*;
use crate::desktop::cp0::{FbInfo, detect_mini_fb};

const MINI_HUD_X: usize = 16;
const MINI_HUD_Y: usize = 22;
const MINI_HUD_W: u32 = 288;
const MINI_HUD_H: u32 = 44;

const EXT_HUD_W: u32 = 296;
const EXT_HUD_H: u32 = 52;
const EXT_HUD_TOP_MARGIN: i32 = 4;

const ANIM_TICK: Duration = Duration::from_millis(100);
const MINI_TOAST_DURATION: Duration = Duration::from_millis(2400);
const IDLE_PLACEHOLDER: &str = "等待语音或指令...";

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct HudDisplayState {
    pub last_user_cmd: Option<String>,
    pub last_action: Option<String>,
    pub live_partial: Option<String>,
    pub last_cmd_generation: u64,
}

impl HudDisplayState {
    fn on_present(&mut self, generation_id: u64, state: &PillState, command: Option<String>) {
        if *state != PillState::Listening {
            self.live_partial = None;
        }
        if let Some(cmd) = command.and_then(|c| clean_line(&c)) {
            let is_new_turn =
                generation_id != self.last_cmd_generation || self.last_user_cmd.as_deref() != Some(&cmd);
            self.last_user_cmd = Some(cmd);
            if is_new_turn {
                self.last_cmd_generation = generation_id;
                self.last_action = None;
            }
        }
        if let PillState::Reviewing(prompt) = state
            && let Some(summary) = clean_line(&prompt.summary)
        {
            self.last_action = Some(format!("待确认: {summary}"));
        }
    }

    fn on_action(&mut self, action: String) {
        if let Some(clean) = clean_line(&action) {
            self.last_action = Some(clean);
        }
    }

    fn on_partial(&mut self, text: String) {
        self.live_partial = clean_line(&text);
    }

    /// Returns `(primary_command_line, is_muted, top_right_meta_line)`.
    fn resolve_lines(&self, state: &PillState) -> (String, bool, String) {
        if *state == PillState::Listening
            && let Some(partial) = &self.live_partial
        {
            return (format!("识别中: {partial}"), false, "DeskDive".into());
        }
        if let Some(action) = &self.last_action {
            let meta = match &self.last_user_cmd {
                Some(user) if user != action => format!("语音: {user}"),
                _ => "DeskDive".into(),
            };
            return (action.clone(), false, meta);
        }
        if let Some(user) = &self.last_user_cmd {
            return (user.clone(), false, "DeskDive".into());
        }
        (IDLE_PLACEHOLDER.into(), true, "DeskDive".into())
    }
}

fn clean_line(raw: &str) -> Option<String> {
    let joined = raw.split_whitespace().collect::<Vec<_>>().join(" ");
    (!joined.is_empty()).then_some(joined)
}

fn status_label(state: &PillState, phase: Option<HudPhase>) -> &'static str {
    match state {
        PillState::Ready => "待机中",
        PillState::Listening => "监听中",
        PillState::Editing => "输入指令",
        PillState::Paused => "已暂停",
        PillState::Reviewing(_) => "待确认",
        PillState::Terminated => "已停止",
        PillState::Running => match phase {
            Some(HudPhase::Locating) => "定位中",
            Some(HudPhase::Moving) => "移动中",
            Some(HudPhase::Clicking) => "点击中",
            Some(HudPhase::Dragging) => "拖拽中",
            Some(HudPhase::Scrolling) => "滚动中",
            Some(HudPhase::Typing) => "输入中",
            Some(HudPhase::Checking) => "检查中",
            Some(HudPhase::Thinking) | None => "思考中",
        },
    }
}

fn orb_rgb(state: &PillState) -> (u8, u8, u8) {
    match state {
        PillState::Running => (34, 197, 94),                        // DeskDive emerald green
        PillState::Listening | PillState::Editing => (217, 78, 40), // DeskDive orange
        PillState::Reviewing(_) | PillState::Paused => (229, 154, 43), // Amber
        PillState::Ready => (214, 211, 203),                        // Silver ink
        PillState::Terminated => (113, 117, 126),                   // Muted gray
    }
}

fn is_animated(state: &PillState) -> bool {
    matches!(
        state,
        PillState::Running | PillState::Listening | PillState::Reviewing(_) | PillState::Editing
    )
}

fn rounded_rect_path(x: f32, y: f32, w: f32, h: f32, r: f32) -> Option<tiny_skia::Path> {
    if w <= 0.0 || h <= 0.0 {
        return None;
    }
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

#[derive(Hash, PartialEq, Eq)]
struct TextCacheKey {
    width: u32,
    height: u32,
    status: &'static str,
    meta: String,
    cmd: String,
    cmd_muted: bool,
}

/// Persistent `cosmic-text` renderer with cached text overlays so pulse animation
/// frames reuse shaped text and stay lightweight on Raspberry Pi Zero 2 W.
pub struct CardRenderer {
    fonts: FontSystem,
    swash: SwashCache,
    text_layers: HashMap<TextCacheKey, Pixmap>,
}

impl Default for CardRenderer {
    fn default() -> Self {
        Self::new()
    }
}

impl CardRenderer {
    pub fn new() -> Self {
        let fonts = Self::load_fonts();
        Self {
            fonts,
            swash: SwashCache::new(),
            text_layers: HashMap::new(),
        }
    }

    /// Load a minimal Sans + CJK font set on CardputerZero so HUD startup takes
    /// <100ms instead of scanning every system font (which also keeps RAM low on
    /// Raspberry Pi Zero 2 W and avoids serif fallback on SemiBold Chinese glyphs).
    fn load_fonts() -> FontSystem {
        let mut db = cosmic_text::fontdb::Database::new();
        let mut loaded_cjk = false;

        for latin in [
            "/usr/share/fonts/truetype/dejavu/DejaVuSans.ttf",
            "/usr/share/fonts/truetype/dejavu/DejaVuSans-Bold.ttf",
        ] {
            if std::path::Path::new(latin).is_file() {
                let _ = db.load_font_file(latin);
            }
        }
        // Prefer clean modern Noto Sans CJK (Regular + Bold); fall back to lightweight Droid Sans Fallback.
        for cjk in [
            "/usr/share/fonts/opentype/noto/NotoSansCJK-Regular.ttc",
            "/usr/share/fonts/opentype/noto/NotoSansCJK-Bold.ttc",
        ] {
            if std::path::Path::new(cjk).is_file() && db.load_font_file(cjk).is_ok() {
                loaded_cjk = true;
            }
        }
        if !loaded_cjk {
            let fallback = "/usr/share/fonts/truetype/droid/DroidSansFallbackFull.ttf";
            if std::path::Path::new(fallback).is_file() && db.load_font_file(fallback).is_ok() {
                loaded_cjk = true;
            }
        }

        if loaded_cjk && !db.is_empty() {
            db.set_sans_serif_family("Noto Sans CJK SC");
            FontSystem::new_with_locale_and_db("zh-CN".into(), db)
        } else {
            FontSystem::new()
        }
    }

    fn draw_text_line(
        &mut self,
        pm: &mut Pixmap,
        x: i32,
        y: i32,
        w: u32,
        h: u32,
        text: &str,
        color: Color,
        font_size: f32,
        weight: Weight,
        align: Align,
    ) {
        if w == 0 || h == 0 || text.is_empty() {
            return;
        }
        let mut buffer = Buffer::new_empty(Metrics::new(font_size, h as f32));
        buffer.set_size(Some(w as f32), Some(h as f32));
        buffer.set_wrap(Wrap::None);
        buffer.set_ellipsize(Ellipsize::End(EllipsizeHeightLimit::Lines(1)));
        buffer.set_text(
            text.lines().next().unwrap_or_default(),
            &Attrs::new().family(Family::SansSerif).weight(weight),
            Shaping::Advanced,
            Some(align),
        );
        buffer.shape_until_scroll(&mut self.fonts, false);

        let (pw, ph) = (pm.width() as i32, pm.height() as i32);
        let dst = pm.data_mut();
        buffer.draw(&mut self.fonts, &mut self.swash, color, |gx, gy, gw, gh, c| {
            let ca = u32::from(c.a());
            if ca == 0 {
                return;
            }
            for py in gy..gy + gh as i32 {
                let dy = y + py;
                if py < 0 || py >= h as i32 || dy < 0 || dy >= ph {
                    continue;
                }
                for px in gx..gx + gw as i32 {
                    let dx = x + px;
                    if px < 0 || px >= w as i32 || dx < 0 || dx >= pw {
                        continue;
                    }
                    let idx = 4 * (dy as usize * pw as usize + dx as usize);
                    // Premultiplied source-over into tiny-skia Pixmap.
                    let sr = (u32::from(c.r()) * ca + 127) / 255;
                    let sg = (u32::from(c.g()) * ca + 127) / 255;
                    let sb = (u32::from(c.b()) * ca + 127) / 255;
                    let inv = 255 - ca;
                    dst[idx] = (sr + (u32::from(dst[idx]) * inv + 127) / 255).min(255) as u8;
                    dst[idx + 1] =
                        (sg + (u32::from(dst[idx + 1]) * inv + 127) / 255).min(255) as u8;
                    dst[idx + 2] =
                        (sb + (u32::from(dst[idx + 2]) * inv + 127) / 255).min(255) as u8;
                    dst[idx + 3] =
                        (ca + (u32::from(dst[idx + 3]) * inv + 127) / 255).min(255) as u8;
                }
            }
        });
    }

    fn text_layer(
        &mut self,
        width: u32,
        height: u32,
        status: &'static str,
        meta: &str,
        cmd: &str,
        cmd_muted: bool,
    ) -> &Pixmap {
        let key = TextCacheKey {
            width,
            height,
            status,
            meta: meta.to_string(),
            cmd: cmd.to_string(),
            cmd_muted,
        };
        if !self.text_layers.contains_key(&key) {
            if self.text_layers.len() >= 6 {
                self.text_layers.clear();
            }
            let compact = height <= 46;
            let header_y = if compact { 2 } else { 3 };
            let header_h = if compact { 17 } else { 19 };
            let tray_x = if compact { 7 } else { 8 };
            let tray_y = if compact { 20 } else { 24 };
            let tray_w = width.saturating_sub(tray_x * 2);
            let tray_h = height.saturating_sub(tray_y + if compact { 4 } else { 5 });

            let mut layer = Pixmap::new(width, height).expect("non-zero HUD size");
            let status_size = if compact { 11.5 } else { 12.5 };
            let meta_size = if compact { 10.0 } else { 10.5 };
            let cmd_size = if compact { 11.5 } else { 12.5 };

            // Row 1 left: bold live status label.
            let status_x = if compact { 25 } else { 27 };
            let status_w = if compact { 72 } else { 80 };
            self.draw_text_line(
                &mut layer,
                status_x,
                header_y,
                status_w,
                header_h,
                status,
                Color::rgb(244, 241, 234),
                status_size,
                Weight::BOLD,
                Align::Left,
            );

            // Row 1 right: DeskDive brand or voice context when Row 2 shows an action.
            let meta_x = status_x + status_w as i32 + 4;
            let meta_w = (width as i32 - meta_x - if compact { 8 } else { 10 }).max(0) as u32;
            let meta_color = if meta == "DeskDive" {
                Color::rgb(130, 136, 148)
            } else {
                Color::rgb(184, 190, 200)
            };
            self.draw_text_line(
                &mut layer,
                meta_x,
                header_y + 1,
                meta_w,
                header_h.saturating_sub(1),
                meta,
                meta_color,
                meta_size,
                Weight::NORMAL,
                Align::Right,
            );

            // Row 2: last executed command inside the inner dark tray.
            let cmd_color = if cmd_muted {
                Color::rgb(142, 148, 160)
            } else {
                Color::rgb(246, 244, 238)
            };
            self.draw_text_line(
                &mut layer,
                tray_x as i32 + 11,
                tray_y as i32 + if compact { 1 } else { 0 },
                tray_w.saturating_sub(17),
                tray_h,
                cmd,
                cmd_color,
                cmd_size,
                Weight::NORMAL,
                Align::Left,
            );

            self.text_layers.insert(key, layer);
            return self
                .text_layers
                .get(&TextCacheKey {
                    width,
                    height,
                    status,
                    meta: meta.to_string(),
                    cmd: cmd.to_string(),
                    cmd_muted,
                })
                .unwrap();
        }
        self.text_layers.get(&key).unwrap()
    }

    /// Render DeskDive's 2-row floating HUD card in premultiplied RGBA (`tiny_skia::Pixmap`).
    pub fn render_card(
        &mut self,
        width: u32,
        height: u32,
        state: &PillState,
        phase: Option<HudPhase>,
        display: &HudDisplayState,
        pulse: f32,
    ) -> Pixmap {
        let mut pm = Pixmap::new(width, height).expect("non-zero HUD size");
        let (w, h) = (width as f32, height as f32);
        let compact = height <= 46;
        let radius = if compact { 10.0 } else { 12.0 };
        let (or, og, ob) = orb_rgb(state);
        let active = is_animated(state);

        // Outer dark glass card + subtle colored rim.
        if let Some(bg) = rounded_rect_path(0.5, 0.5, w - 1.0, h - 1.0, radius) {
            let mut fill_paint = Paint::default();
            fill_paint.set_color_rgba8(18, 20, 25, 246);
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
                let mix = 0.28 + 0.22 * pulse;
                let rr = (50.0 * (1.0 - mix) + f32::from(or) * mix) as u8;
                let rg = (54.0 * (1.0 - mix) + f32::from(og) * mix) as u8;
                let rb = (62.0 * (1.0 - mix) + f32::from(ob) * mix) as u8;
                rim_paint.set_color_rgba8(rr, rg, rb, 242);
            } else {
                rim_paint.set_color_rgba8(60, 65, 76, 232);
            }
            rim_paint.anti_alias = true;
            let stroke = Stroke {
                width: 1.25,
                ..Default::default()
            };
            pm.stroke_path(&bg, &rim_paint, &stroke, Transform::identity(), None);
        }

        // Row 1 glowing status orb.
        let cx = if compact { 14.5 } else { 15.5 };
        let cy = if compact { 11.0 } else { 12.5 };
        let halo_r = if active { 5.4 + 1.6 * pulse } else { 5.0 };
        let halo_a = if active {
            (54.0 + 52.0 * pulse) as u8
        } else {
            42
        };
        if let Some(halo) = PathBuilder::from_circle(cx, cy, halo_r) {
            let mut hp = Paint::default();
            hp.set_color_rgba8(or, og, ob, halo_a);
            hp.anti_alias = true;
            pm.fill_path(&halo, &hp, FillRule::Winding, Transform::identity(), None);
        }
        if let Some(core) = PathBuilder::from_circle(cx, cy, if compact { 3.5 } else { 3.9 }) {
            let mut cp = Paint::default();
            cp.set_color_rgba8(or, og, ob, 255);
            cp.anti_alias = true;
            pm.fill_path(&core, &cp, FillRule::Winding, Transform::identity(), None);
        }
        if let Some(spec) = PathBuilder::from_circle(cx - 1.0, cy - 1.0, 1.0) {
            let mut sp = Paint::default();
            sp.set_color_rgba8(255, 255, 255, 160);
            sp.anti_alias = true;
            pm.fill_path(&spec, &sp, FillRule::Winding, Transform::identity(), None);
        }

        // Row 2 inner command tray.
        let tray_x = if compact { 7.0 } else { 8.0 };
        let tray_y = if compact { 20.0 } else { 24.0 };
        let tray_w = (w - tray_x * 2.0).max(20.0);
        let tray_h = (h - tray_y - if compact { 4.0 } else { 5.0 }).max(14.0);
        let tray_r = if compact { 5.5 } else { 6.5 };
        if let Some(tray) = rounded_rect_path(tray_x, tray_y, tray_w, tray_h, tray_r) {
            let mut tp = Paint::default();
            tp.set_color_rgba8(31, 34, 42, 250);
            tp.anti_alias = true;
            pm.fill_path(&tray, &tp, FillRule::Winding, Transform::identity(), None);

            let mut ts = Paint::default();
            if *state == PillState::Running {
                ts.set_color_rgba8(or, og, ob, 95);
            } else {
                ts.set_color_rgba8(52, 57, 68, 200);
            }
            ts.anti_alias = true;
            pm.stroke_path(
                &tray,
                &ts,
                &Stroke {
                    width: 1.0,
                    ..Default::default()
                },
                Transform::identity(),
                None,
            );
        }

        // Colored accent indicator bar inside the left edge of the command tray.
        let (cmd, cmd_muted, meta) = display.resolve_lines(state);
        if let Some(bar) =
            rounded_rect_path(tray_x + 4.0, tray_y + 3.5, 2.6, (tray_h - 7.0).max(4.0), 1.3)
        {
            let mut bp = Paint::default();
            if cmd_muted {
                bp.set_color_rgba8(96, 102, 114, 210);
            } else {
                bp.set_color_rgba8(or, og, ob, 240);
            }
            bp.anti_alias = true;
            pm.fill_path(&bar, &bp, FillRule::Winding, Transform::identity(), None);
        }

        // Composite cached CJK/Latin text layer over the card.
        let status = status_label(state, phase);
        let text_pm = self.text_layer(width, height, status, &meta, &cmd, cmd_muted);
        let src = text_pm.data();
        let dst = pm.data_mut();
        for (s, d) in src.chunks_exact(4).zip(dst.chunks_exact_mut(4)) {
            let sa = u32::from(s[3]);
            if sa == 0 {
                continue;
            }
            if sa == 255 {
                d.copy_from_slice(s);
            } else {
                let inv = 255 - sa;
                d[0] = (u32::from(s[0]) + (u32::from(d[0]) * inv + 127) / 255).min(255) as u8;
                d[1] = (u32::from(s[1]) + (u32::from(d[1]) * inv + 127) / 255).min(255) as u8;
                d[2] = (u32::from(s[2]) + (u32::from(d[2]) * inv + 127) / 255).min(255) as u8;
                d[3] = (sa + (u32::from(d[3]) * inv + 127) / 255).min(255) as u8;
            }
        }

        // Subtle animated scan shimmer along bottom inner edge when actively operating.
        if active && width >= 40 {
            let bar_y = (height - 2) as usize;
            let span = (width as f32 - 36.0).max(16.0);
            let center = 18.0 + span * pulse;
            for x in 14..(width as usize - 14) {
                let dist = (x as f32 - center).abs();
                if dist < 18.0 {
                    let k = (1.0 - dist / 18.0) * 0.78;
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

/// Direct `/dev/fb0` mini-screen top-center floating HUD card with smart pixel backup & restore.
struct FbStatusBar {
    fb: FbInfo,
    file: File,
    x: usize,
    y: usize,
    w: usize,
    h: usize,
    saved_bg: Option<Vec<u16>>,
    sentinels: Vec<(usize, u16)>,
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
            x: MINI_HUD_X,
            y: MINI_HUD_Y,
            w: MINI_HUD_W as usize,
            h: MINI_HUD_H as usize,
            saved_bg: None,
            sentinels: Vec::new(),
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

    fn sentinels_match(&mut self) -> bool {
        if self.sentinels.is_empty() {
            return false;
        }
        let Some(cur) = self.read_rect() else {
            return false;
        };
        self.sentinels
            .iter()
            .all(|&(idx, expected)| cur.get(idx).copied() == Some(expected))
    }

    fn draw(
        &mut self,
        renderer: &mut CardRenderer,
        state: &PillState,
        phase: Option<HudPhase>,
        display: &HudDisplayState,
        pulse: f32,
    ) {
        // Refresh backing snapshot if we weren't visible OR if another app repainted fb0 over us.
        let need_snapshot = self.saved_bg.is_none() || !self.sentinels_match();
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

        let pm = renderer.render_card(self.w as u32, self.h as u32, state, phase, display, pulse);
        let src = pm.data();
        let mut out = vec![0u16; self.w * self.h];
        for i in 0..(self.w * self.h) {
            let sa = src[i * 4 + 3] as u32;
            if sa == 0 {
                out[i] = bg[i];
            } else if sa == 255 {
                out[i] = rgb888_to_565(src[i * 4], src[i * 4 + 1], src[i * 4 + 2]);
            } else {
                let (br, bgc, bb) = rgb565_to_888(bg[i]);
                let inv = 255 - sa;
                let r = (src[i * 4] as u32 + (br as u32 * inv + 127) / 255).min(255) as u8;
                let g = (src[i * 4 + 1] as u32 + (bgc as u32 * inv + 127) / 255).min(255) as u8;
                let b = (src[i * 4 + 2] as u32 + (bb as u32 * inv + 127) / 255).min(255) as u8;
                out[i] = rgb888_to_565(r, g, b);
            }
        }

        let orb_idx = 11 * self.w + 14;
        let tray_idx = (self.h - 8) * self.w + (self.w - 14);
        self.sentinels = vec![(orb_idx, out[orb_idx]), (tray_idx, out[tray_idx])];
        self.write_rect(&out);
        self.visible = true;
    }

    fn hide(&mut self) {
        if self.visible && self.saved_bg.is_some() {
            let still_ours = self.sentinels_match();
            if let Some(bg) = self.saved_bg.take()
                && still_ours
            {
                self.write_rect(&bg);
            }
        } else {
            self.saved_bg = None;
        }
        self.sentinels.clear();
        self.visible = false;
    }
}

impl Drop for FbStatusBar {
    fn drop(&mut self) {
        self.hide();
    }
}

// ---------------------------------------------------------------------------
// Wayland `zwlr_layer_shell_v1` top-center Overlay card for extension screen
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

            let w = EXT_HUD_W;
            let h = EXT_HUD_H;
            let stride = (w * 4) as i32;
            let frame_bytes = (stride as usize) * (h as usize);
            // 3 slots: 2 ping-pong active frames + 1 permanently all-zero transparent buffer for instant hide.
            let total_bytes = frame_bytes * 3;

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
            // Empty input region makes the floating HUD 100% click-through.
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
            layer_surface.set_margin(EXT_HUD_TOP_MARGIN, 0, 0, 0);
            layer_surface.set_exclusive_zone(-1);
            layer_surface.set_keyboard_interactivity(KeyboardInteractivity::None);
            surface.commit();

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

        pub fn draw(
            &mut self,
            renderer: &mut CardRenderer,
            state: &PillState,
            phase: Option<HudPhase>,
            display: &HudDisplayState,
            pulse: f32,
        ) {
            if self.state.closed {
                return;
            }
            let pm = renderer.render_card(self.w, self.h, state, phase, display, pulse);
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
        generation_id: u64,
        state: PillState,
        command: Option<String>,
        ack: oneshot::Sender<()>,
    },
    Phase(Option<HudPhase>),
    Action(String),
    Partial(String),
    Hide {
        ack: oneshot::Sender<()>,
    },
    Restore {
        ack: oneshot::Sender<()>,
    },
    Shutdown,
}

fn worker_loop(rx: Receiver<Cmd>, enable_mini: bool, enable_ext: bool) {
    let mut renderer = CardRenderer::new();
    // Connect the Wayland composited overlay FIRST. When the Wayland extension screen
    // is available, it composites DeskDive's floating HUD tear-free with zero flicker;
    // drawing directly onto raw `/dev/fb0` simultaneously would fight LVGL apps (APPLaunch,
    // Store, etc.) because `/dev/fb0` has no compositor. Only open `/dev/fb0` fallback when
    // Wayland overlay is unavailable (or explicitly forced via `DESKDIVE_HUD_MINI=1`).
    #[cfg(feature = "wayland")]
    let mut wl = if enable_ext {
        wayland_bar::WaylandStatusBar::connect()
    } else {
        None
    };
    #[cfg(not(feature = "wayland"))]
    let _ = enable_ext;

    let force_mini_fb = std::env::var("DESKDIVE_HUD_MINI")
        .ok()
        .is_some_and(|v| matches!(v.trim().to_ascii_lowercase().as_str(), "1" | "true" | "yes" | "on"));
    #[cfg(feature = "wayland")]
    let use_mini_fb = enable_mini && (wl.is_none() || force_mini_fb);
    #[cfg(not(feature = "wayland"))]
    let use_mini_fb = enable_mini || force_mini_fb;

    let mut fb = if use_mini_fb { FbStatusBar::open() } else { None };

    let mut state = PillState::Terminated;
    let mut phase: Option<HudPhase> = None;
    let mut display = HudDisplayState::default();
    let mut hidden_for_capture = false;
    let started = StdInstant::now();
    // In standalone `/dev/fb0` fallback mode, only display transiently during active turns
    // or for `MINI_TOAST_DURATION` after a command/state change, then restore `/dev/fb0`
    // cleanly so LVGL apps own the framebuffer without fighting or flickering.
    let mut fb_visible_until: Option<StdInstant> = None;

    let pulse_now = |t0: StdInstant| -> f32 {
        let secs = t0.elapsed().as_secs_f32();
        0.5 + 0.5 * (secs * 4.4).sin()
    };

    let render_all = |renderer: &mut CardRenderer,
                      fb: &mut Option<FbStatusBar>,
                      #[cfg(feature = "wayland")] wl: &mut Option<wayland_bar::WaylandStatusBar>,
                      state: &PillState,
                      phase: Option<HudPhase>,
                      display: &HudDisplayState,
                      hidden: bool,
                      fb_deadline: Option<StdInstant>,
                      fb_event_redraw: bool| {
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
        #[cfg(feature = "wayland")]
        if let Some(w) = wl.as_mut() {
            w.draw(renderer, state, phase, display, pulse);
        }
        if let Some(b) = fb.as_mut() {
            let fb_should_show = *state == PillState::Running
                || matches!(state, PillState::Reviewing(_) | PillState::Editing)
                || fb_deadline.is_some_and(|until| StdInstant::now() < until);
            if fb_should_show {
                // Only repaint `/dev/fb0` on real state/command updates (not every 100ms pulse
                // tick) so LVGL never fights with high-frequency direct framebuffer writes.
                if fb_event_redraw || !b.visible {
                    b.draw(renderer, state, phase, display, 0.5);
                }
            } else {
                b.hide();
            }
        }
    };

    loop {
        #[cfg(feature = "wayland")]
        let has_wl = wl.is_some();
        #[cfg(not(feature = "wayland"))]
        let has_wl = false;

        let timeout = if !hidden_for_capture && state != PillState::Terminated {
            if has_wl {
                ANIM_TICK
            } else if let Some(until) = fb_visible_until {
                until
                    .saturating_duration_since(StdInstant::now())
                    .clamp(Duration::from_millis(50), Duration::from_millis(500))
            } else {
                Duration::from_secs(1)
            }
        } else {
            Duration::from_secs(1)
        };
        match rx.recv_timeout(timeout) {
            Ok(Cmd::Present {
                generation_id,
                state: next,
                command,
                ack,
            }) => {
                if next != PillState::Running {
                    phase = None;
                }
                display.on_present(generation_id, &next, command);
                state = next;
                fb_visible_until = Some(StdInstant::now() + MINI_TOAST_DURATION);
                render_all(
                    &mut renderer,
                    &mut fb,
                    #[cfg(feature = "wayland")]
                    &mut wl,
                    &state,
                    phase,
                    &display,
                    hidden_for_capture,
                    fb_visible_until,
                    true,
                );
                let _ = ack.send(());
            }
            Ok(Cmd::Phase(next_phase)) => {
                phase = next_phase;
                fb_visible_until = Some(StdInstant::now() + MINI_TOAST_DURATION);
                render_all(
                    &mut renderer,
                    &mut fb,
                    #[cfg(feature = "wayland")]
                    &mut wl,
                    &state,
                    phase,
                    &display,
                    hidden_for_capture,
                    fb_visible_until,
                    true,
                );
            }
            Ok(Cmd::Action(action)) => {
                display.on_action(action);
                fb_visible_until = Some(StdInstant::now() + MINI_TOAST_DURATION);
                render_all(
                    &mut renderer,
                    &mut fb,
                    #[cfg(feature = "wayland")]
                    &mut wl,
                    &state,
                    phase,
                    &display,
                    hidden_for_capture,
                    fb_visible_until,
                    true,
                );
            }
            Ok(Cmd::Partial(text)) => {
                display.on_partial(text);
                fb_visible_until = Some(StdInstant::now() + MINI_TOAST_DURATION);
                render_all(
                    &mut renderer,
                    &mut fb,
                    #[cfg(feature = "wayland")]
                    &mut wl,
                    &state,
                    phase,
                    &display,
                    hidden_for_capture,
                    fb_visible_until,
                    true,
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
                thread::sleep(Duration::from_millis(8));
                let _ = ack.send(());
            }
            Ok(Cmd::Restore { ack }) => {
                hidden_for_capture = false;
                render_all(
                    &mut renderer,
                    &mut fb,
                    #[cfg(feature = "wayland")]
                    &mut wl,
                    &state,
                    phase,
                    &display,
                    hidden_for_capture,
                    fb_visible_until,
                    true,
                );
                let _ = ack.send(());
            }
            Ok(Cmd::Shutdown) | Err(RecvTimeoutError::Disconnected) => break,
            Err(RecvTimeoutError::Timeout) => {
                if !hidden_for_capture && state != PillState::Terminated {
                    if fb_visible_until.is_some_and(|until| StdInstant::now() >= until) {
                        fb_visible_until = None;
                    }
                    render_all(
                        &mut renderer,
                        &mut fb,
                        #[cfg(feature = "wayland")]
                        &mut wl,
                        &state,
                        phase,
                        &display,
                        hidden_for_capture,
                        fb_visible_until,
                        false,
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

/// Top-center DeskDive floating HUD overlay for CardputerZero (mini LCD + Wayland extension screen).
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

    fn present_with_context(
        &self,
        scene: Scene,
        generation_id: u64,
        command: Option<String>,
    ) -> BoxFuture<'_, Result<(), OverlayError>> {
        async move {
            let (ack_tx, ack_rx) = oneshot::channel();
            self.send(Cmd::Present {
                generation_id,
                state: scene.pill,
                command,
                ack: ack_tx,
            });
            let _ = ack_rx.await;
            Ok(())
        }
        .boxed()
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
    fn present_hud(
        &self,
        scene: Scene,
        context: HudContext,
    ) -> BoxFuture<'_, Result<(), OverlayError>> {
        self.generation.store(context.generation_id, Ordering::Relaxed);
        let command = context.command.map(|c| c.to_string());
        self.present_with_context(scene, context.generation_id, command)
    }

    fn invalidate_feedback(&self, generation_id: u64) {
        self.generation
            .store(generation_id.saturating_add(1), Ordering::Relaxed);
        self.send(Cmd::Phase(None));
    }

    fn feedback(&self, cue: HudCue) {
        if cue.generation_id < self.generation.load(Ordering::Relaxed) {
            return;
        }
        match cue.kind {
            HudCueKind::Phase(p) => self.send(Cmd::Phase(Some(p))),
            HudCueKind::Action(summary) => self.send(Cmd::Action(summary)),
            HudCueKind::Click { .. } => self.send(Cmd::Phase(Some(HudPhase::Clicking))),
            HudCueKind::Drag { .. } => self.send(Cmd::Phase(Some(HudPhase::Dragging))),
            HudCueKind::Shortcut(chord) => {
                self.send(Cmd::Phase(Some(HudPhase::Typing)));
                self.send(Cmd::Action(format!("按键 {chord}")));
            }
            HudCueKind::Target(_) => self.send(Cmd::Phase(Some(HudPhase::Locating))),
            HudCueKind::ActionFinished => self.send(Cmd::Phase(Some(HudPhase::Checking))),
            HudCueKind::Partial(text) => self.send(Cmd::Partial(text)),
        }
    }

    fn hud_diagnostics(&self) -> Option<(f32, CaptureStrategy)> {
        Some((1.0, CaptureStrategy::Hide))
    }

    fn present(&self, scene: Scene) -> BoxFuture<'_, Result<(), OverlayError>> {
        let gen_id = self.generation.load(Ordering::Relaxed);
        self.present_with_context(scene, gen_id, None)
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
    fn renders_mini_and_ext_cards_with_last_command() {
        let mut renderer = CardRenderer::new();
        let mut display = HudDisplayState::default();
        display.on_present(1, &PillState::Running, Some("重新输入百度网址".into()));
        display.on_action("输入 https://www.baidu.com".into());
        // Returning to Listening with command=None must preserve the last executed command.
        display.on_present(2, &PillState::Listening, None);

        let (cmd, muted, meta) = display.resolve_lines(&PillState::Listening);
        assert_eq!(cmd, "输入 https://www.baidu.com");
        assert!(!muted);
        assert_eq!(meta, "语音: 重新输入百度网址");

        let mini = renderer.render_card(
            MINI_HUD_W,
            MINI_HUD_H,
            &PillState::Listening,
            None,
            &display,
            0.5,
        );
        assert_eq!((mini.width(), mini.height()), (MINI_HUD_W, MINI_HUD_H));
        assert_eq!(mini.data()[3], 0);
        let center_idx = ((MINI_HUD_H / 2) * MINI_HUD_W + MINI_HUD_W / 2) as usize * 4;
        assert!(mini.data()[center_idx + 3] > 200);

        let ext = renderer.render_card(
            EXT_HUD_W,
            EXT_HUD_H,
            &PillState::Running,
            Some(HudPhase::Typing),
            &display,
            0.25,
        );
        assert_eq!((ext.width(), ext.height()), (EXT_HUD_W, EXT_HUD_H));
    }

    #[test]
    fn new_turn_command_replaces_previous_action_until_next_action() {
        let mut display = HudDisplayState::default();
        display.on_present(1, &PillState::Running, Some("打开百度".into()));
        display.on_action("按键 Enter".into());
        display.on_present(2, &PillState::Listening, None);
        assert_eq!(
            display.resolve_lines(&PillState::Listening).0,
            "按键 Enter"
        );

        display.on_present(3, &PillState::Running, Some("向下滚动".into()));
        assert_eq!(display.resolve_lines(&PillState::Running).0, "向下滚动");
    }
}
