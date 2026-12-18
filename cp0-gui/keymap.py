"""CardputerZero TCA8418 + standard evdev keyboard decoder with Esc short/long tracking."""
from __future__ import annotations

import os
import re
import time
from dataclasses import dataclass
from pathlib import Path

try:
    import evdev
    from evdev import ecodes as E
except ImportError:  # Allow importing on macOS host for unit/preview tests
    evdev = None  # type: ignore[assignment]

    class _DummyE:
        EV_KEY = 1
        KEY_ESC = 1
        KEY_BACKSPACE = 14
        KEY_TAB = 15
        KEY_ENTER = 28
        KEY_KPENTER = 96
        KEY_SPACE = 57
        KEY_LEFTSHIFT = 42
        KEY_RIGHTSHIFT = 54
        KEY_CAPSLOCK = 58
        KEY_LEFTCTRL = 29
        KEY_RIGHTCTRL = 97
        KEY_LEFTALT = 56
        KEY_RIGHTALT = 100
        KEY_UP = 103
        KEY_DOWN = 108
        KEY_LEFT = 105
        KEY_RIGHT = 106
        KEY_DELETE = 111
        KEY_HOME = 102
        KEY_1 = 2
        KEY_2 = 3
        KEY_3 = 4
        KEY_4 = 5
        KEY_5 = 6
        KEY_6 = 7
        KEY_7 = 8
        KEY_8 = 9
        KEY_9 = 10
        KEY_0 = 11
        KEY_MINUS = 12
        KEY_EQUAL = 13
        KEY_LEFTBRACE = 26
        KEY_RIGHTBRACE = 27
        KEY_SEMICOLON = 39
        KEY_APOSTROPHE = 40
        KEY_GRAVE = 41
        KEY_BACKSLASH = 43
        KEY_COMMA = 51
        KEY_DOT = 52
        KEY_SLASH = 53
        KEY_Q = 16
        KEY_W = 17
        KEY_E = 18
        KEY_R = 19
        KEY_T = 20
        KEY_Y = 21
        KEY_U = 22
        KEY_I = 23
        KEY_O = 24
        KEY_P = 25
        KEY_A = 30
        KEY_S = 31
        KEY_D = 32
        KEY_F = 33
        KEY_G = 34
        KEY_H = 35
        KEY_J = 36
        KEY_K = 37
        KEY_L = 38
        KEY_Z = 44
        KEY_X = 45
        KEY_C = 46
        KEY_V = 47
        KEY_B = 48
        KEY_N = 49
        KEY_M = 50

    E = _DummyE()  # type: ignore[assignment]


KEYSYM_TO_CHAR: dict[str, str] = {
    "exclam": "!",
    "at": "@",
    "numbersign": "#",
    "dollar": "$",
    "percent": "%",
    "asciicircum": "^",
    "ampersand": "&",
    "asterisk": "*",
    "parenleft": "(",
    "parenright": ")",
    "asciitilde": "~",
    "grave": "`",
    "underscore": "_",
    "minus": "-",
    "plus": "+",
    "equal": "=",
    "bracketleft": "[",
    "bracketright": "]",
    "braceleft": "{",
    "braceright": "}",
    "semicolon": ";",
    "colon": ":",
    "apostrophe": "'",
    "quotedbl": '"',
    "less": "<",
    "greater": ">",
    "backslash": "\\",
    "bar": "|",
    "comma": ",",
    "period": ".",
    "slash": "/",
    "question": "?",
}

# Exact fallback matching /usr/share/keymaps/tca8418_keypad_m5stack_keymap.map
DEFAULT_TCA8418_MAP: dict[int, str] = {
    26: "!", 27: "@", 39: "#", 40: "$", 41: "%", 43: "^",
    51: "&", 52: "*", 53: "(", 94: ")",
    55: "~", 69: "`", 70: "_", 71: "-", 72: "+", 73: "=",
    74: "[", 75: "]", 76: "{", 77: "}",
    79: ";", 80: ":", 81: "'", 82: '"', 83: "<", 85: ">", 86: "\\", 89: "|",
    90: ",", 91: ".", 92: "/", 93: "?",
    # Legacy kernel TCA8418 codes
    183: "!", 184: "@", 185: "#", 186: "$", 187: "%", 188: "^",
    189: "&", 190: "*", 191: "(", 192: ")",
    193: "~", 194: "`", 195: "+", 196: "-", 197: "/", 198: "\\",
    199: "{", 200: "}", 201: "[", 202: "]", 203: "|", 204: "=",
    205: ":", 206: ";", 207: "_", 208: "?", 209: "<", 210: ">",
    211: "'", 212: '"', 213: ".",
}

STD_CHARS: dict[int, tuple[str, str]] = {}
for _ch in "abcdefghijklmnopqrstuvwxyz":
    STD_CHARS[getattr(E, f"KEY_{_ch.upper()}")] = (_ch, _ch.upper())
for _d, _s in zip("1234567890", "!@#$%^&*()"):
    STD_CHARS[getattr(E, f"KEY_{_d}")] = (_d, _s)
STD_CHARS.update(
    {
        E.KEY_SPACE: (" ", " "),
        E.KEY_MINUS: ("-", "_"),
        E.KEY_EQUAL: ("=", "+"),
        E.KEY_LEFTBRACE: ("[", "{"),
        E.KEY_RIGHTBRACE: ("]", "}"),
        E.KEY_BACKSLASH: ("\\", "|"),
        E.KEY_SEMICOLON: (";", ":"),
        E.KEY_APOSTROPHE: ("'", '"'),
        E.KEY_GRAVE: ("`", "~"),
        E.KEY_COMMA: (",", "<"),
        E.KEY_DOT: (".", ">"),
        E.KEY_SLASH: ("/", "?"),
    }
)


def load_tca8418_keymap(path: str | None = None) -> dict[int, str]:
    table = dict(DEFAULT_TCA8418_MAP)
    map_path = path or os.environ.get(
        "LV_LINUX_KEYBOARD_MAP", "/usr/share/keymaps/tca8418_keypad_m5stack_keymap.map"
    )
    p = Path(map_path)
    if not p.is_file():
        return table
    try:
        for raw in p.read_text(encoding="utf-8", errors="ignore").splitlines():
            line = raw.split("#", 1)[0].strip()
            m = re.match(r"^keycode\s+(\d+)\s*=\s*([A-Za-z0-9_]+)", line)
            if m:
                code = int(m.group(1))
                sym = m.group(2)
                if sym in KEYSYM_TO_CHAR:
                    table[code] = KEYSYM_TO_CHAR[sym]
    except OSError:
        pass
    return table


@dataclass(frozen=True)
class KeyAction:
    kind: str  # "NAV", "QUICK", "CHAR", "BACKSPACE", "DELETE", "OK", "BACK", "EXIT", "TAB"
    value: str = ""


class KeyboardDecoder:
    """Decodes raw evdev key events respecting TCA8418 Sym keymap & Esc long-press."""

    ESC_LONG_PRESS_SEC = 0.75

    def __init__(self, tca_map: dict[int, str] | None = None) -> None:
        self.tca_map = tca_map if tca_map is not None else load_tca8418_keymap()
        self.shift_down = False
        self.caps_lock = False
        self.esc_pressed_at: float | None = None
        self.esc_long_fired = False

    @property
    def uppercase(self) -> bool:
        return self.shift_down ^ self.caps_lock

    def poll_timers(self, now: float | None = None) -> list[KeyAction]:
        now = time.monotonic() if now is None else now
        if (
            self.esc_pressed_at is not None
            and not self.esc_long_fired
            and (now - self.esc_pressed_at) >= self.ESC_LONG_PRESS_SEC
        ):
            self.esc_long_fired = True
            return [KeyAction("EXIT")]
        return []

    def decode(
        self,
        code: int,
        value: int,
        *,
        text_mode: bool,
        is_tca_device: bool = True,
        now: float | None = None,
    ) -> list[KeyAction]:
        now = time.monotonic() if now is None else now

        # Modifiers
        if code in (E.KEY_LEFTSHIFT, E.KEY_RIGHTSHIFT):
            self.shift_down = value > 0
            return []
        if code == E.KEY_CAPSLOCK:
            if value == 1:
                self.caps_lock = not self.caps_lock
            return []
        if code in (E.KEY_LEFTCTRL, E.KEY_RIGHTCTRL, E.KEY_LEFTALT, E.KEY_RIGHTALT):
            return []

        # Esc short press (on release) vs long press (held >= 0.75s)
        if code == E.KEY_ESC:
            if value == 1:
                self.esc_pressed_at = now
                self.esc_long_fired = False
            elif value == 2:
                return self.poll_timers(now)
            elif value == 0:
                fired = self.esc_long_fired
                was_down = self.esc_pressed_at is not None
                self.esc_pressed_at = None
                self.esc_long_fired = False
                if was_down and not fired:
                    return [KeyAction("BACK")]
            return []

        # Only trigger other keys on press (1) or repeat (2)
        if value not in (1, 2):
            return []

        if code in (E.KEY_ENTER, E.KEY_KPENTER):
            return [KeyAction("OK")]
        if code == E.KEY_TAB:
            return [KeyAction("TAB")]
        if code == E.KEY_BACKSPACE:
            return [KeyAction("BACKSPACE")]
        if code == E.KEY_DELETE:
            return [KeyAction("DELETE")]

        # Hardware arrow keys work in both modes
        if code == E.KEY_UP:
            return [KeyAction("NAV", "UP")]
        if code == E.KEY_DOWN:
            return [KeyAction("NAV", "DOWN")]
        if code == E.KEY_LEFT:
            return [KeyAction("NAV", "LEFT")]
        if code == E.KEY_RIGHT:
            return [KeyAction("NAV", "RIGHT")]

        if text_mode:
            # On CardputerZero TCA8418, Sym+key emits custom keycodes from the keymap
            if is_tca_device and code in self.tca_map:
                return [KeyAction("CHAR", self.tca_map[code])]
            if code in STD_CHARS:
                lo, hi = STD_CHARS[code]
                if lo.isalpha():
                    return [KeyAction("CHAR", hi if self.uppercase else lo)]
                return [KeyAction("CHAR", hi if self.shift_down else lo)]
            return []

        # Non-text navigation mode:
        # 4/5/6/7/8 quick-action bar
        quick_map = {
            E.KEY_4: "4",
            E.KEY_5: "5",
            E.KEY_6: "6",
            E.KEY_7: "7",
            E.KEY_8: "8",
        }
        if code in quick_map:
            return [KeyAction("QUICK", quick_map[code])]

        # F/Z/X/C compact directional cluster without Fn
        if code == E.KEY_F:
            return [KeyAction("NAV", "UP")]
        if code == E.KEY_Z:
            return [KeyAction("NAV", "LEFT")]
        if code == E.KEY_X:
            return [KeyAction("NAV", "DOWN")]
        if code == E.KEY_C:
            return [KeyAction("NAV", "RIGHT")]

        if code == E.KEY_SPACE:
            return [KeyAction("OK")]

        return []


def open_input_devices() -> list[tuple[object, bool]]:
    """Return list of (evdev.InputDevice, is_tca8418_device)."""
    if evdev is None:
        return []
    devices: list[tuple[object, bool]] = []
    seen: set[str] = set()
    preferred = [
        ("/dev/input/cardputer-zero-internal", True),
        ("/dev/input/by-path/platform-3f804000.i2c-event", True),
    ]
    for path, is_tca in preferred:
        if os.path.exists(path):
            real = os.path.realpath(path)
            if real not in seen:
                try:
                    dev = evdev.InputDevice(real)
                    devices.append((dev, is_tca))
                    seen.add(real)
                except OSError:
                    pass
    # Also attach any USB/Bluetooth keyboard if present
    for path in evdev.list_devices():
        real = os.path.realpath(path)
        if real in seen:
            continue
        try:
            dev = evdev.InputDevice(real)
            caps = dev.capabilities().get(E.EV_KEY, [])
            if E.KEY_ENTER in caps and E.KEY_A in caps:
                is_tca = "tca8418" in (dev.name or "").lower()
                devices.append((dev, is_tca))
                seen.add(real)
        except OSError:
            pass
    return devices
