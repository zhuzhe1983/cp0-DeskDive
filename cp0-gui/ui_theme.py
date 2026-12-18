"""DeskDive brand visual theme, regional font loader, and 320x170 UI primitives."""
from __future__ import annotations

import os
from PIL import Image, ImageDraw, ImageFont

W, H = 320, 170

# Exact CardputerZero 320x170 physical key alignment centers for keys 4, 5, 6, 7, 8
SOFT_X = (48, 104, 160, 216, 272)
SOFT_KEYS = ("4", "5", "6", "7", "8")

# DeskDive palette (#111214 obsidian + #D94E28 ember orange)
BG = (17, 18, 20)
SURFACE = (26, 29, 36)
SURFACE_ALT = (33, 37, 46)
FOCUS_BG = (48, 28, 22)
BORDER = (52, 58, 70)
ACCENT = (217, 78, 40)
ACCENT_HI = (242, 108, 68)
ACCENT_DARK = (168, 52, 22)
GREEN = (58, 209, 122)
GREEN_BG = (19, 45, 31)
AMBER = (245, 183, 66)
AMBER_BG = (52, 39, 16)
RED = (242, 99, 99)
RED_BG = (56, 22, 24)
CYAN = (76, 194, 255)
TEXT = (242, 244, 248)
MUTED = (152, 162, 179)

# System font discovery paths (CardputerZero Debian + macOS dev fallback)
_DEJAVU_REG = [
    "/usr/share/fonts/truetype/dejavu/DejaVuSans.ttf",
    "/usr/share/APPLaunch/share/font/DejaVuSans.ttf",
    "/System/Library/Fonts/Supplemental/Arial.ttf",
]
_DEJAVU_BOLD = [
    "/usr/share/fonts/truetype/dejavu/DejaVuSans-Bold.ttf",
    "/usr/share/fonts/truetype/dejavu/DejaVuSans.ttf",
    "/usr/share/APPLaunch/share/font/DejaVuSans.ttf",
    "/System/Library/Fonts/Supplemental/Arial Bold.ttf",
]
_MONO_REG = [
    "/usr/share/APPLaunch/share/font/JetBrainsMono-Regular.ttf",
    "/usr/share/fonts/truetype/jetbrains-mono/JetBrainsMono-Regular.ttf",
    "/usr/share/fonts/truetype/dejavu/DejaVuSansMono.ttf",
    "/usr/share/APPLaunch/share/font/DejaVuSansMono.ttf",
    "/System/Library/Fonts/Menlo.ttc",
]
_MONO_BOLD = [
    "/usr/share/APPLaunch/share/font/JetBrainsMono-Bold.ttf",
    "/usr/share/fonts/truetype/dejavu/DejaVuSansMono-Bold.ttf",
    "/usr/share/APPLaunch/share/font/JetBrainsMono-Regular.ttf",
    "/usr/share/fonts/truetype/dejavu/DejaVuSansMono.ttf",
    "/System/Library/Fonts/Menlo.ttc",
]
_NOTO_CJK_REG = [
    "/usr/share/fonts/opentype/noto/NotoSansCJK-Regular.ttc",
    "/usr/share/APPLaunch/share/font/NotoSansCJK-Regular.ttc",
]
_NOTO_CJK_BOLD = [
    "/usr/share/fonts/opentype/noto/NotoSansCJK-Bold.ttc",
    "/usr/share/fonts/opentype/noto/NotoSansCJK-Regular.ttc",
    "/usr/share/APPLaunch/share/font/NotoSansCJK-Regular.ttc",
]
_MAC_CJK_FALLBACK = {
    "zh-CN": [
        "/System/Library/Fonts/PingFang.ttc",
        "/System/Library/Fonts/STHeiti Medium.ttc",
        "/System/Library/Fonts/Hiragino Sans GB.ttc",
    ],
    "ja": [
        "/System/Library/Fonts/ヒラギノ角ゴシック W3.ttc",
        "/System/Library/Fonts/Hiragino Sans GB.ttc",
        "/System/Library/Fonts/PingFang.ttc",
    ],
}

_TTC_INDEX_CACHE: dict[tuple[str, str], int | None] = {}
_FONT_CACHE: dict[tuple[str, int, bool, bool], ImageFont.FreeTypeFont] = {}


def _find_ttc_face_index(ttc_path: str, target_family_substr: str) -> int | None:
    key = (ttc_path, target_family_substr)
    if key in _TTC_INDEX_CACHE:
        return _TTC_INDEX_CACHE[key]
    found: int | None = None
    if os.path.isfile(ttc_path):
        for idx in range(10):
            try:
                f = ImageFont.truetype(ttc_path, 12, index=idx)
                fam = (f.getname()[0] or "")
                if target_family_substr in fam:
                    found = idx
                    break
            except OSError:
                break
    _TTC_INDEX_CACHE[key] = found
    return found


def get_font(lang: str, size: int, *, bold: bool = False, mono: bool = False) -> ImageFont.FreeTypeFont:
    key = (lang, size, bold, mono)
    cached = _FONT_CACHE.get(key)
    if cached is not None:
        return cached

    font: ImageFont.FreeTypeFont | None = None
    if mono:
        for path in (_MONO_BOLD if bold else _MONO_REG):
            if os.path.isfile(path):
                try:
                    font = ImageFont.truetype(path, size)
                    break
                except OSError:
                    continue
    elif lang in ("zh-CN", "ja"):
        want = "CJK SC" if lang == "zh-CN" else "CJK JP"
        for ttc in (_NOTO_CJK_BOLD if bold else _NOTO_CJK_REG):
            if os.path.isfile(ttc):
                idx = _find_ttc_face_index(ttc, want)
                if idx is not None:
                    try:
                        font = ImageFont.truetype(ttc, size, index=idx)
                        break
                    except OSError:
                        continue
        if font is None:
            for path in _MAC_CJK_FALLBACK.get(lang, []):
                if os.path.isfile(path):
                    try:
                        font = ImageFont.truetype(path, size)
                        break
                    except OSError:
                        continue
    else:
        for path in (_DEJAVU_BOLD if bold else _DEJAVU_REG):
            if os.path.isfile(path):
                try:
                    font = ImageFont.truetype(path, size)
                    break
                except OSError:
                    continue

    if font is None:
        for path in _DEJAVU_REG + _MONO_REG:
            if os.path.isfile(path):
                try:
                    font = ImageFont.truetype(path, size)
                    break
                except OSError:
                    continue
    if font is None:
        font = ImageFont.load_default()  # type: ignore[assignment]

    _FONT_CACHE[key] = font
    return font


def text_width(draw: ImageDraw.ImageDraw, text: str, font: ImageFont.FreeTypeFont) -> float:
    return float(draw.textlength(text, font=font))


def truncate_text(
    draw: ImageDraw.ImageDraw,
    text: str,
    font: ImageFont.FreeTypeFont,
    max_width: float,
) -> str:
    if text_width(draw, text, font) <= max_width:
        return text
    ell = "..."
    lo, hi = 0, len(text)
    while lo < hi:
        mid = (lo + hi + 1) // 2
        if text_width(draw, text[:mid] + ell, font) <= max_width:
            lo = mid
        else:
            hi = mid - 1
    return (text[:lo] + ell) if lo > 0 else ell


def wrap_text(
    draw: ImageDraw.ImageDraw,
    text: str,
    font: ImageFont.FreeTypeFont,
    max_width: float,
) -> list[str]:
    lines: list[str] = []
    for raw_para in text.replace("\r\n", "\n").split("\n"):
        if not raw_para:
            lines.append("")
            continue
        cur = ""
        for ch in raw_para:
            cand = cur + ch
            if cur and text_width(draw, cand, font) > max_width:
                lines.append(cur)
                cur = ch
            else:
                cur = cand
        if cur:
            lines.append(cur)
    return lines or [""]


def draw_dart_mark(draw: ImageDraw.ImageDraw, x: int, y: int, size: int = 13) -> None:
    """Draw the iconic DeskDive reddish-orange folded origami dart mark."""
    s = size
    # Outer left/top wing
    p_left = (x, y + int(s * 0.54))
    p_top = (x + int(s * 0.56), y)
    p_bot = (x + int(s * 0.92), y + s)
    p_mid = (x + int(s * 0.44), y + int(s * 0.65))
    draw.polygon([p_left, p_top, p_mid], fill=ACCENT_HI)
    draw.polygon([p_top, p_bot, p_mid], fill=ACCENT)
    draw.polygon([p_left, p_mid, p_bot], fill=ACCENT_DARK)


def draw_badge(
    draw: ImageDraw.ImageDraw,
    x_right: int,
    y: int,
    label: str,
    lang: str,
    *,
    fg=GREEN,
    bg=GREEN_BG,
    font_size: int = 10,
) -> int:
    f = get_font(lang, font_size, bold=True)
    tw = int(text_width(draw, label, f))
    x0 = x_right - tw - 10
    draw.rounded_rectangle([x0, y, x_right, y + 15], radius=4, fill=bg, outline=fg)
    draw.text((x0 + 5, y + 8), label, font=f, fill=fg, anchor="lm")
    return x0


def draw_header(
    draw: ImageDraw.ImageDraw,
    title: str,
    lang: str,
    *,
    badge: tuple[str, tuple[int, int, int], tuple[int, int, int]] | None = None,
    show_logo: bool = True,
) -> None:
    draw.rectangle([0, 0, W - 1, 23], fill=SURFACE)
    draw.line([0, 23, W - 1, 23], fill=BORDER)
    tx = 7
    if show_logo:
        draw_dart_mark(draw, 7, 5, 13)
        tx = 24
    max_w = W - tx - 8
    if badge is not None:
        b_txt, b_fg, b_bg = badge
        bx0 = draw_badge(draw, W - 5, 4, b_txt, lang, fg=b_fg, bg=b_bg)
        max_w = bx0 - tx - 6
    f = get_font(lang, 12, bold=True)
    draw.text((tx, 4), truncate_text(draw, title, f, max_w), font=f, fill=TEXT)


def draw_quick_bar(
    draw: ImageDraw.ImageDraw,
    labels: tuple[str, str, str, str, str],
    lang: str,
) -> None:
    """CardputerZero 4/5/6/7/8 quick-action bar aligned to (48, 104, 160, 216, 272)."""
    y0 = 144
    draw.rectangle([0, y0, W - 1, H - 1], fill=(20, 22, 27))
    draw.line([0, y0, W - 1, y0], fill=BORDER)
    f = get_font(lang, 11, bold=True)
    lane_colors = (MUTED, CYAN, CYAN, ACCENT_HI, AMBER)
    for idx, (cx, lbl, col) in enumerate(zip(SOFT_X, labels, lane_colors)):
        if not lbl:
            continue
        shown = truncate_text(draw, lbl, f, 52)
        tw = text_width(draw, shown, f)
        draw.text((cx - tw / 2, y0 + 5), shown, font=f, fill=TEXT)
        # Downward physical-key indicator tick toward key 4/5/6/7/8
        draw.line([cx, H - 5, cx, H - 1], fill=col, width=2)
        draw.rectangle([cx - 8, H - 2, cx + 8, H - 1], fill=col)


def draw_text_hint_bar(draw: ImageDraw.ImageDraw, hint: str, lang: str) -> None:
    """Compact bottom hint bar used ONLY on text-entry screens (replaces 4/5/6/7/8)."""
    y0 = 146
    draw.rectangle([0, y0, W - 1, H - 1], fill=(20, 22, 27))
    draw.line([0, y0, W - 1, y0], fill=BORDER)
    f = get_font(lang, 11, bold=False)
    shown = truncate_text(draw, hint, f, W - 12)
    tw = text_width(draw, shown, f)
    draw.text(((W - tw) / 2, y0 + 5), shown, font=f, fill=MUTED)


def draw_toast(draw: ImageDraw.ImageDraw, msg: str, lang: str, y_bottom: int = 140) -> None:
    if not msg:
        return
    f = get_font(lang, 11, bold=True)
    shown = truncate_text(draw, msg, f, W - 28)
    tw = int(text_width(draw, shown, f))
    x0 = max(6, (W - tw) // 2 - 9)
    x1 = min(W - 6, x0 + tw + 18)
    y0 = y_bottom - 20
    draw.rounded_rectangle([x0, y0, x1, y_bottom], radius=5, fill=(38, 22, 18), outline=ACCENT)
    draw.text((x0 + 9, y0 + 3), shown, font=f, fill=TEXT)


def render_qr_image(matrix: list[list[bool]], max_px: int = 108) -> Image.Image:
    """Render a crisp integer-scaled QR code image with 2-module white quiet zone."""
    n = len(matrix)
    quiet = 2
    total = n + quiet * 2
    scale = max(2, max_px // total)
    side = total * scale
    img = Image.new("RGB", (side, side), (255, 255, 255))
    draw = ImageDraw.Draw(img)
    for r, row in enumerate(matrix):
        y0 = (r + quiet) * scale
        for c, dark in enumerate(row):
            if dark:
                x0 = (c + quiet) * scale
                draw.rectangle([x0, y0, x0 + scale - 1, y0 + scale - 1], fill=(12, 14, 18))
    return img
