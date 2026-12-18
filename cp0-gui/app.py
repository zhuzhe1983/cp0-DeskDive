#!/usr/bin/env python3
"""DeskDive CardputerZero 320x170 Framebuffer GUI & Guided LLM Key Setup.

Follows CardputerZero App Guidelines:
- Full-screen 320x170 GUI (Terminal=false) rendering directly to the detected LCD fbdev.
- Automatically guides users through LLM API key & routing configuration on first launch
  via either QR Code + ephemeral LAN Web Portal OR CardputerZero hardware keyboard
  (with full TCA8418 Sym keymap support).
- Runs real `deskdive doctor`, `deskdive run --text-only --headless`, and `deskdive mcp`.
- Navigation: F/Z/X/C + arrow keys, 4/5/6/7/8 aligned quick actions on non-text screens,
  short Esc = back one level, long Esc (>=0.75s) = clean exit to APPLaunch.
"""
from __future__ import annotations

import argparse
import os
import select
import signal
import subprocess
import sys
import threading
import time
from pathlib import Path

import numpy as np
from PIL import Image, ImageDraw

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))

from config_store import (  # noqa: E402
    DeskDiveStore,
    PROVIDERS,
    PROVIDER_MAP,
    find_deskdive_binary,
    mask_secret,
)
from i18n import LANG_LABELS, tr  # noqa: E402
from keymap import E, KeyAction, KeyboardDecoder, open_input_devices  # noqa: E402
from qrcode_gen import encode_qr  # noqa: E402
import ui_theme as T  # noqa: E402
from web_setup import WebSetupServer  # noqa: E402


def detect_internal_fb() -> str:
    env_fb = os.environ.get("LV_LINUX_FBDEV_DEVICE", "").strip()
    if env_fb and os.path.exists(env_fb):
        return env_fb
    fb_dir = Path("/sys/class/graphics")
    preferred: list[tuple[int, str]] = []
    if fb_dir.is_dir():
        for entry in sorted(fb_dir.glob("fb*")):
            if not entry.name[2:].isdigit():
                continue
            dev_path = f"/dev/{entry.name}"
            if not os.path.exists(dev_path):
                continue
            try:
                vsize = (entry / "virtual_size").read_text(encoding="utf-8").strip()
            except OSError:
                vsize = ""
            try:
                name = (entry / "name").read_text(encoding="utf-8").strip().lower()
            except OSError:
                name = ""
            if vsize == "320,170":
                prio = 0 if ("st7789" in name or "mipi-dbid" in name) else 1
                preferred.append((prio, dev_path))
    if preferred:
        preferred.sort()
        return preferred[0][1]
    for fallback in ("/dev/fb0", "/dev/fb1"):
        if os.path.exists(fallback):
            return fallback
    return "/dev/fb0"


class FramebufferOut:
    def __init__(self, fb_path: str | None = None) -> None:
        self.path = fb_path or detect_internal_fb()
        fb_name = os.path.basename(os.path.realpath(self.path))
        try:
            self.stride = int(Path(f"/sys/class/graphics/{fb_name}/stride").read_text().strip())
        except (OSError, ValueError):
            self.stride = T.W * 2
        self._fh = open(self.path, "r+b", buffering=0)

    def show(self, img: Image.Image) -> None:
        if img.size != (T.W, T.H):
            img = img.resize((T.W, T.H), Image.BILINEAR)
        arr = np.asarray(img.convert("RGB"), dtype=np.uint16)
        rgb565 = ((arr[..., 0] & 0xF8) << 8) | ((arr[..., 1] & 0xFC) << 3) | (arr[..., 2] >> 3)
        cols = self.stride // 2
        if cols == T.W:
            raw = rgb565.astype("<u2").tobytes()
        else:
            buf = np.zeros((T.H, cols), dtype="<u2")
            buf[:, : T.W] = rgb565
            raw = buf.tobytes()
        self._fh.seek(0)
        self._fh.write(raw)

    def close(self) -> None:
        try:
            self._fh.close()
        except OSError:
            pass


class DeskDiveApp:
    """State machine & 320x170 renderer for DeskDive on CardputerZero."""

    def __init__(self, *, headless_preview: bool = False) -> None:
        self.store = DeskDiveStore()
        self.decoder = KeyboardDecoder()
        self.fb: FramebufferOut | None = None if headless_preview else FramebufferOut()
        self.inputs = [] if headless_preview else open_input_devices()
        self.running = True
        self._lock = threading.Lock()
        self._dirty = True

        # Navigation stack & top-level screen state
        # Screens: "hub", "wizard1", "wizard2", "wizard3", "provider", "qr", "editor", "chat", "mcp"
        self.hub_tab = 0  # 0: Home, 1: Models, 2: Doctor
        self.hub_sel = [0, 0, 0]
        self.hub_scroll = [0, 0, 0]

        self.screen = "hub"
        self.return_screen = "hub"

        # Guided Setup Wizard state
        self.wiz_provider = self.store.active_provider
        self.wiz1_sel = max(0, [p.id for p in PROVIDERS].index(self.wiz_provider))
        self.wiz2_sel = 0
        self.wiz3_scroll = 0

        # Provider detail state
        self.detail_provider = self.store.active_provider
        self.detail_sel = 0
        self.detail_scroll = 0

        # QR / Web setup server state
        self.web_server: WebSetupServer | None = None
        self.qr_img: Image.Image | None = None
        self.qr_saved_flash = False

        # Text editor state
        self.edit_title = ""
        self.edit_buf = ""
        self.edit_secret = False
        self.edit_reveal = False
        self.edit_max_len = 256
        self.edit_callback = None

        # Doctor diagnostics state
        self.doctor_loading = False
        self.doctor_report: dict | None = None
        self.doctor_scroll = 0

        # MCP config state
        self.mcp_lines: list[str] = []
        self.mcp_scroll = 0

        # Quick Prompt / Chat Test state
        self.chat_sel = 0
        self.chat_mode = "pick"  # "pick" or "result"
        self.chat_running = False
        self.chat_prompt = ""
        self.chat_output = ""
        self.chat_status = ""
        self.chat_scroll = 0
        self._chat_proc: subprocess.Popen[str] | None = None

        # Toast overlay
        self.toast_msg = ""
        self.toast_until = 0.0

        # Auto-enter Guided LLM Key Setup Wizard on first run if no provider is configured
        if not headless_preview and not self.store.has_any_configured_provider():
            self.enter_wizard(from_first_run=True)

    @property
    def lang(self) -> str:
        return self.store.lang

    def t(self, key: str, **kwargs: object) -> str:
        return tr(self.lang, key, **kwargs)

    def mark_dirty(self) -> None:
        self._dirty = True

    def toast(self, msg: str, dur: float = 2.2) -> None:
        self.toast_msg = msg
        self.toast_until = time.monotonic() + dur
        self._dirty = True

    @property
    def is_text_mode(self) -> bool:
        return self.screen == "editor"

    # -- Screen transitions --------------------------------------------------
    def enter_wizard(self, *, from_first_run: bool = False) -> None:
        self._stop_web_server()
        self.wiz_provider = self.store.active_provider
        self.wiz1_sel = [p.id for p in PROVIDERS].index(self.wiz_provider)
        self.wiz2_sel = 0
        self.wiz3_scroll = 0
        self.screen = "wizard1"
        self.return_screen = "hub"
        self._dirty = True

    def enter_qr_setup(self, provider_id: str, return_to: str) -> None:
        self._stop_web_server()
        self.return_screen = return_to
        self.qr_saved_flash = False
        self.qr_img = None

        def _on_saved(saved_pid: str) -> None:
            with self._lock:
                self.wiz_provider = saved_pid
                self.detail_provider = saved_pid
                self.qr_saved_flash = True
                if self.screen != "qr":
                    self.toast(self.t("qr_saved"), dur=3.0)
                self._dirty = True

        srv = WebSetupServer(
            self.store,
            initial_provider=provider_id,
            on_saved=_on_saved,
        )
        srv.start()
        self.web_server = srv
        if srv.url:
            try:
                mat = encode_qr(srv.url, ecc="M")
                self.qr_img = T.render_qr_image(mat, max_px=106)
            except Exception:
                self.qr_img = None
        self.screen = "qr"
        self._dirty = True

    def _stop_web_server(self) -> None:
        if self.web_server is not None:
            self.web_server.stop()
            self.web_server = None
        self.qr_img = None

    def open_editor(
        self,
        *,
        title: str,
        initial: str,
        secret: bool,
        return_to: str,
        on_save,
        max_len: int = 256,
    ) -> None:
        self.edit_title = title
        self.edit_buf = initial
        self.edit_secret = secret
        self.edit_reveal = not secret
        self.edit_max_len = max_len
        self.edit_callback = on_save
        self.return_screen = return_to
        self.screen = "editor"
        self._dirty = True

    def start_doctor_async(self) -> None:
        if self.doctor_loading:
            return
        self.doctor_loading = True
        self._dirty = True

        def _worker() -> None:
            try:
                # Stage 1: fast keys + routing + endpoint + audio check (~0.2-3s)
                fast_report = self.store.run_doctor(probe_display=False)
                with self._lock:
                    self.doctor_report = fast_report
                    self.doctor_loading = False
                    self._dirty = True
                # Stage 2: enrich with live Wayland/X11 desktop capture diagnostics
                full_report = self.store.run_doctor(probe_display=True)
                if full_report.get("checks") and len(full_report["checks"]) >= len(fast_report.get("checks") or []):
                    with self._lock:
                        self.doctor_report = full_report
                        self._dirty = True
            except Exception as exc:
                with self._lock:
                    self.doctor_report = {
                        "status": "error",
                        "checks": [{"name": "doctor", "ok": False, "detail": str(exc)[:100]}],
                    }
                    self.doctor_loading = False
                    self._dirty = True

        threading.Thread(target=_worker, name="deskdive-doctor", daemon=True).start()

    def open_mcp_view(self) -> None:
        raw = self.store.get_mcp_config()
        self.mcp_lines = raw.splitlines()
        self.mcp_scroll = 0
        self.return_screen = "hub"
        self.screen = "mcp"
        self._dirty = True

    def open_chat(self) -> None:
        self.chat_mode = "pick"
        self.chat_sel = 0
        self.chat_scroll = 0
        self.return_screen = "hub"
        self.screen = "chat"
        self._dirty = True

    def _cancel_chat_proc(self) -> None:
        proc = self._chat_proc
        if proc is not None and proc.poll() is None:
            try:
                proc.terminate()
            except OSError:
                pass
        self._chat_proc = None
        self.chat_running = False

    def run_chat_prompt(self, prompt: str) -> None:
        pid = self.store.active_provider
        spec = PROVIDER_MAP[pid]
        if not self.store.is_provider_ready(pid):
            self.toast(self.t("chat_need_key", provider=spec.short_name), dur=2.5)
            return
        self._cancel_chat_proc()
        self.chat_mode = "result"
        self.chat_prompt = prompt
        self.chat_output = ""
        self.chat_status = self.t("chat_running", provider=spec.short_name, model=self.store.providers[pid].model)
        self.chat_running = True
        self.chat_scroll = 0
        self._dirty = True

        def _worker() -> None:
            err_lines: list[str] = []
            try:
                proc = self.store.spawn_prompt(prompt, headless=True)
                with self._lock:
                    self._chat_proc = proc

                def _read_stderr() -> None:
                    assert proc.stderr is not None
                    for line in proc.stderr:
                        s = line.strip()
                        if s:
                            err_lines.append(s)

                t_err = threading.Thread(target=_read_stderr, daemon=True)
                t_err.start()

                assert proc.stdout is not None
                while True:
                    chunk = proc.stdout.read(32)
                    if not chunk:
                        break
                    with self._lock:
                        self.chat_output += chunk
                        self._dirty = True

                rc = proc.wait(timeout=10)
                t_err.join(timeout=1.0)
                with self._lock:
                    self._chat_proc = None
                    self.chat_running = False
                    if rc == 0 and self.chat_output.strip():
                        self.chat_status = self.t("chat_done")
                    else:
                        detail = err_lines[-1] if err_lines else f"exit {rc}"
                        if not self.chat_output.strip():
                            self.chat_output = detail
                        self.chat_status = self.t("chat_err")
                    self._dirty = True
            except Exception as exc:
                with self._lock:
                    self._chat_proc = None
                    self.chat_running = False
                    self.chat_output = str(exc)
                    self.chat_status = self.t("chat_err")
                    self._dirty = True

        threading.Thread(target=_worker, name="deskdive-chat", daemon=True).start()

    def _screen_mode_label(self, mode: str) -> str:
        return self.t(f"screen_{mode}") if mode in ("both", "mini", "ext") else self.t("screen_both")

    # -- Menu data builders --------------------------------------------------
    def _home_items(self) -> list[dict]:
        live = self.store.is_agent_running()
        items: list[dict] = []
        if self.store.is_provider_ready(self.store.active_provider):
            items.append(
                {
                    "id": "agent",
                    "label": self.t("home_agent_stop") if live else self.t("home_agent_start"),
                    "val": self.t("home_agent_stop_val") if live else self.t("home_agent_start_val"),
                    "col": T.ACCENT_HI if live else T.GREEN,
                }
            )
        items.extend(
            [
                {"id": "chat", "label": self.t("home_chat"), "val": self.t("home_chat_val"), "col": T.CYAN},
                {
                    "id": "screen",
                    "label": self.t("home_screen"),
                    "val": self._screen_mode_label(self.store.capture_screen),
                    "col": T.CYAN,
                },
                {
                    "id": "hud",
                    "label": self.t("home_hud"),
                    "val": self.t("on") if self.store.status_hud else self.t("off"),
                    "col": T.GREEN if self.store.status_hud else T.MUTED,
                },
                {"id": "qr", "label": self.t("home_qr"), "val": self.t("home_qr_val"), "col": T.GREEN},
                {"id": "wizard", "label": self.t("home_wizard"), "val": self.t("home_wizard_val"), "col": T.ACCENT_HI},
                {"id": "doctor", "label": self.t("home_doctor"), "val": self.t("home_doctor_val"), "col": T.AMBER},
                {"id": "lang", "label": self.t("home_lang"), "val": LANG_LABELS[self.lang], "col": T.TEXT},
            ]
        )
        return items

    def _wiz2_items(self) -> list[dict]:
        spec = PROVIDER_MAP[self.wiz_provider]
        ps = self.store.providers[self.wiz_provider]
        items: list[dict] = []
        if spec.env_var:
            items.append({"id": "qr", "label": self.t("wiz_method_qr"), "val": "QR >", "col": T.GREEN})
            items.append({"id": "kbd", "label": self.t("wiz_method_kbd"), "val": "Key >", "col": T.CYAN})
        items.append({"id": "model", "label": self.t("wiz_method_model"), "val": ps.model, "col": T.TEXT})
        if spec.requires_endpoint or spec.id in ("ollama", "router"):
            items.append({"id": "endpoint", "label": self.t("wiz_method_endpoint"), "val": ps.endpoint, "col": T.AMBER})
        if spec.supports_thinking:
            items.append({"id": "thinking", "label": self.t("prov_thinking"), "val": self.t("on") if ps.thinking else self.t("off"), "col": T.AMBER})
        if spec.supports_voice:
            items.append({"id": "voice", "label": self.t("prov_voice"), "val": self.t("on") if ps.voice else self.t("off"), "col": T.CYAN})
        items.append({"id": "next", "label": self.t("wiz_method_next"), "val": ">>>", "col": T.ACCENT_HI})
        return items

    def _detail_items(self) -> list[dict]:
        pid = self.detail_provider
        spec = PROVIDER_MAP[pid]
        ps = self.store.providers[pid]
        is_act = self.store.active_provider == pid
        items: list[dict] = [
            {
                "id": "activate",
                "label": self.t("prov_active_now") if is_act else self.t("prov_activate"),
                "val": "●" if is_act else "OK",
                "col": T.GREEN if is_act else T.ACCENT_HI,
            }
        ]
        if spec.env_var:
            mk = self.store.masked_key(pid)
            items.append({"id": "qr", "label": self.t("prov_key_qr"), "val": "QR >", "col": T.GREEN})
            items.append({"id": "kbd", "label": self.t("prov_key_kbd"), "val": mk or self.t("badge_unset"), "col": T.CYAN if mk else T.AMBER})
        items.append({"id": "model", "label": self.t("prov_model"), "val": ps.model, "col": T.TEXT})
        items.append({"id": "endpoint", "label": self.t("prov_endpoint"), "val": ps.endpoint.replace("https://", "").replace("http://", ""), "col": T.MUTED})
        if spec.supports_thinking:
            items.append({"id": "thinking", "label": self.t("prov_thinking"), "val": self.t("on") if ps.thinking else self.t("off"), "col": T.AMBER})
        if spec.supports_voice:
            items.append({"id": "voice", "label": self.t("prov_voice"), "val": self.t("on") if ps.voice else self.t("off"), "col": T.CYAN})
        if spec.env_var and self.store.is_provider_ready(pid):
            items.append({"id": "clear", "label": self.t("prov_clear_key"), "val": "DEL", "col": T.RED})
        return items

    # -- Input handling ------------------------------------------------------
    def handle_action(self, act: KeyAction) -> None:
        if act.kind == "EXIT":
            self._cancel_chat_proc()
            self._stop_web_server()
            self.running = False
            return

        if self.screen == "editor":
            self._handle_editor(act)
        elif self.screen == "qr":
            self._handle_qr(act)
        elif self.screen == "wizard1":
            self._handle_wizard1(act)
        elif self.screen == "wizard2":
            self._handle_wizard2(act)
        elif self.screen == "wizard3":
            self._handle_wizard3(act)
        elif self.screen == "provider":
            self._handle_provider_detail(act)
        elif self.screen == "chat":
            self._handle_chat(act)
        elif self.screen == "mcp":
            self._handle_mcp(act)
        else:
            self._handle_hub(act)

    def _handle_hub(self, act: KeyAction) -> None:
        if act.kind == "BACK":
            if self.hub_tab != 0:
                self.hub_tab = 0
                self._dirty = True
            else:
                self.toast(self.t("toast_esc_hint"), dur=1.6)
            return
        if act.kind == "QUICK" and act.value == "4":
            self.running = False
            return
        if act.kind == "TAB" or (act.kind == "QUICK" and act.value == "8"):
            self.hub_tab = (self.hub_tab + 1) % 3
            if self.hub_tab == 2 and self.doctor_report is None:
                self.start_doctor_async()
            self._dirty = True
            return

        if self.hub_tab == 0:
            items = self._home_items()
            if act.kind == "NAV" and act.value == "UP" or (act.kind == "QUICK" and act.value == "5"):
                self.hub_sel[0] = (self.hub_sel[0] - 1) % len(items)
                self._dirty = True
            elif act.kind == "NAV" and act.value == "DOWN" or (act.kind == "QUICK" and act.value == "6"):
                self.hub_sel[0] = (self.hub_sel[0] + 1) % len(items)
                self._dirty = True
            elif act.kind == "NAV" and act.value in ("LEFT", "RIGHT"):
                cur_id = items[self.hub_sel[0]]["id"]
                if cur_id == "lang":
                    nxt = self.store.cycle_lang()
                    self.toast(self.t("toast_lang", name=LANG_LABELS[nxt]))
                elif cur_id == "screen":
                    nxt = self.store.cycle_capture_screen(1 if act.value == "RIGHT" else -1)
                    self.toast(self.t("toast_screen", mode=self._screen_mode_label(nxt)))
                elif cur_id == "hud":
                    on = self.store.toggle_status_hud()
                    self.toast(self.t("toast_hud", state=self.t("on") if on else self.t("off")))
                else:
                    self.hub_tab = (self.hub_tab + (1 if act.value == "RIGHT" else -1)) % 3
                    if self.hub_tab == 2 and self.doctor_report is None:
                        self.start_doctor_async()
                    self._dirty = True
            elif act.kind == "OK" or (act.kind == "QUICK" and act.value == "7"):
                chosen = items[self.hub_sel[0]]["id"]
                if chosen == "agent":
                    if self.store.is_agent_running():
                        self.store.stop_agent()
                        self.toast(self.t("toast_agent_off"))
                    else:
                        ok, detail = self.store.start_agent()
                        if ok:
                            self.toast(self.t("toast_agent_on"), dur=2.6)
                        else:
                            self.toast(self.t("toast_agent_err", err=detail[:28]), dur=3.0)
                    self._dirty = True
                elif chosen == "wizard":
                    self.enter_wizard()
                elif chosen == "qr":
                    self.enter_qr_setup(self.store.active_provider, "hub")
                elif chosen == "chat":
                    self.open_chat()
                elif chosen == "screen":
                    nxt = self.store.cycle_capture_screen(1)
                    if self.store.is_agent_running():
                        self.store.start_agent()
                    self.toast(self.t("toast_screen", mode=self._screen_mode_label(nxt)))
                elif chosen == "hud":
                    on = self.store.toggle_status_hud()
                    if self.store.is_agent_running():
                        self.store.start_agent()
                    self.toast(self.t("toast_hud", state=self.t("on") if on else self.t("off")))
                elif chosen == "doctor":
                    self.hub_tab = 2
                    self.start_doctor_async()
                    self._dirty = True
                elif chosen == "lang":
                    nxt = self.store.cycle_lang()
                    self.toast(self.t("toast_lang", name=LANG_LABELS[nxt]))
        elif self.hub_tab == 1:
            n = len(PROVIDERS)
            if act.kind == "NAV" and act.value == "UP" or (act.kind == "QUICK" and act.value == "5"):
                self.hub_sel[1] = (self.hub_sel[1] - 1) % n
                self._dirty = True
            elif act.kind == "NAV" and act.value == "DOWN" or (act.kind == "QUICK" and act.value == "6"):
                self.hub_sel[1] = (self.hub_sel[1] + 1) % n
                self._dirty = True
            elif act.kind == "NAV" and act.value in ("LEFT", "RIGHT"):
                self.hub_tab = (self.hub_tab + (1 if act.value == "RIGHT" else -1)) % 3
                if self.hub_tab == 2 and self.doctor_report is None:
                    self.start_doctor_async()
                self._dirty = True
            elif act.kind == "OK" or (act.kind == "QUICK" and act.value == "7"):
                self.detail_provider = PROVIDERS[self.hub_sel[1]].id
                self.detail_sel = 0
                self.detail_scroll = 0
                self.return_screen = "hub"
                self.screen = "provider"
                self._dirty = True
        else:
            checks = (self.doctor_report or {}).get("checks") or []
            max_scroll = max(0, len(checks) - 5)
            if act.kind == "NAV" and act.value == "UP" or (act.kind == "QUICK" and act.value == "5"):
                self.doctor_scroll = max(0, self.doctor_scroll - 1)
                self._dirty = True
            elif act.kind == "NAV" and act.value == "DOWN" or (act.kind == "QUICK" and act.value == "6"):
                self.doctor_scroll = min(max_scroll, self.doctor_scroll + 1)
                self._dirty = True
            elif act.kind == "NAV" and act.value == "LEFT":
                self.hub_tab = 1
                self._dirty = True
            elif act.kind == "NAV" and act.value == "RIGHT":
                self.open_mcp_view()
            elif act.kind == "OK":
                self.open_mcp_view()
            elif act.kind == "QUICK" and act.value == "7":
                self.doctor_scroll = 0
                self.start_doctor_async()

    def _handle_wizard1(self, act: KeyAction) -> None:
        n = len(PROVIDERS)
        if act.kind == "BACK" or (act.kind == "QUICK" and act.value == "4"):
            self.screen = "hub"
            self._dirty = True
            return
        if act.kind == "NAV" and act.value == "UP" or (act.kind == "QUICK" and act.value == "5"):
            self.wiz1_sel = (self.wiz1_sel - 1) % n
            self._dirty = True
        elif act.kind == "NAV" and act.value == "DOWN" or (act.kind == "QUICK" and act.value == "6"):
            self.wiz1_sel = (self.wiz1_sel + 1) % n
            self._dirty = True
        elif act.kind == "OK" or (act.kind == "QUICK" and act.value == "7"):
            self.wiz_provider = PROVIDERS[self.wiz1_sel].id
            self.wiz2_sel = 0
            self.screen = "wizard2"
            self._dirty = True
        elif act.kind == "QUICK" and act.value == "8":
            self.screen = "hub"
            self._dirty = True

    def _handle_wizard2(self, act: KeyAction) -> None:
        items = self._wiz2_items()
        spec = PROVIDER_MAP[self.wiz_provider]
        ps = self.store.providers[self.wiz_provider]

        if act.kind == "BACK" or (act.kind == "QUICK" and act.value == "4"):
            self.screen = "wizard1"
            self._dirty = True
            return
        if act.kind == "NAV" and act.value == "UP" or (act.kind == "QUICK" and act.value == "5"):
            self.wiz2_sel = (self.wiz2_sel - 1) % len(items)
            self._dirty = True
        elif act.kind == "NAV" and act.value == "DOWN" or (act.kind == "QUICK" and act.value == "6"):
            self.wiz2_sel = (self.wiz2_sel + 1) % len(items)
            self._dirty = True
        elif act.kind == "QUICK" and act.value == "8":
            self._finish_wizard_step2()
        elif act.kind == "OK" or (act.kind == "QUICK" and act.value == "7"):
            chosen = items[self.wiz2_sel]["id"]
            if chosen == "qr":
                self.enter_qr_setup(self.wiz_provider, "wizard2")
            elif chosen == "kbd":
                cur_val = self.store.get_key(spec.env_var)

                def _save_key(text: str) -> None:
                    self.store.configure_provider(self.wiz_provider, api_key=text, activate=True)
                    self.toast(self.t("toast_saved"))

                self.open_editor(
                    title=f"{spec.env_var}",
                    initial=cur_val,
                    secret=True,
                    return_to="wizard2",
                    on_save=_save_key,
                )
            elif chosen == "model":
                def _save_model(text: str) -> None:
                    if text.strip():
                        self.store.configure_provider(self.wiz_provider, model=text.strip(), activate=True)
                        self.toast(self.t("toast_saved"))

                self.open_editor(
                    title=f"{spec.short_name} Model",
                    initial=ps.model,
                    secret=False,
                    return_to="wizard2",
                    on_save=_save_model,
                    max_len=96,
                )
            elif chosen == "endpoint":
                def _save_ep(text: str) -> None:
                    if text.strip():
                        self.store.configure_provider(self.wiz_provider, endpoint=text.strip(), activate=True)
                        self.toast(self.t("toast_saved"))

                self.open_editor(
                    title=f"{spec.short_name} URL",
                    initial=ps.endpoint,
                    secret=False,
                    return_to="wizard2",
                    on_save=_save_ep,
                    max_len=160,
                )
            elif chosen == "thinking":
                self.store.configure_provider(self.wiz_provider, thinking=not ps.thinking, activate=True)
                self._dirty = True
            elif chosen == "voice":
                self.store.configure_provider(self.wiz_provider, voice=not ps.voice, activate=True)
                self._dirty = True
            elif chosen == "next":
                self._finish_wizard_step2()

    def _finish_wizard_step2(self) -> None:
        self.store.configure_provider(self.wiz_provider, activate=True)
        self.wiz3_scroll = 0
        self.doctor_report = None
        self.screen = "wizard3"
        self.start_doctor_async()
        self._dirty = True

    def _handle_wizard3(self, act: KeyAction) -> None:
        checks = (self.doctor_report or {}).get("checks") or []
        max_scroll = max(0, len(checks) - 4)
        if act.kind == "BACK" or (act.kind == "QUICK" and act.value == "4"):
            self.screen = "wizard2"
            self._dirty = True
            return
        if act.kind == "NAV" and act.value == "UP" or (act.kind == "QUICK" and act.value == "5"):
            self.wiz3_scroll = max(0, self.wiz3_scroll - 1)
            self._dirty = True
        elif act.kind == "NAV" and act.value == "DOWN" or (act.kind == "QUICK" and act.value == "6"):
            self.wiz3_scroll = min(max_scroll, self.wiz3_scroll + 1)
            self._dirty = True
        elif act.kind == "QUICK" and act.value == "7":
            self.wiz3_scroll = 0
            self.start_doctor_async()
        elif act.kind == "OK" or (act.kind == "QUICK" and act.value == "8"):
            self.hub_tab = 0
            self.screen = "hub"
            self._dirty = True

    def _handle_provider_detail(self, act: KeyAction) -> None:
        items = self._detail_items()
        pid = self.detail_provider
        spec = PROVIDER_MAP[pid]
        ps = self.store.providers[pid]

        if act.kind == "BACK" or (act.kind == "QUICK" and act.value == "4"):
            self.screen = "hub"
            self._dirty = True
            return
        if act.kind == "NAV" and act.value == "UP" or (act.kind == "QUICK" and act.value == "5"):
            self.detail_sel = (self.detail_sel - 1) % len(items)
            self._dirty = True
        elif act.kind == "NAV" and act.value == "DOWN" or (act.kind == "QUICK" and act.value == "6"):
            self.detail_sel = (self.detail_sel + 1) % len(items)
            self._dirty = True
        elif act.kind == "NAV" and act.value in ("LEFT", "RIGHT"):
            chosen = items[self.detail_sel]["id"]
            if chosen == "model" and spec.model_presets:
                presets = list(spec.model_presets)
                ci = presets.index(ps.model) if ps.model in presets else -1
                nxt = presets[(ci + (1 if act.value == "RIGHT" else -1)) % len(presets)]
                self.store.configure_provider(pid, model=nxt, activate=(self.store.active_provider == pid))
                self.toast(f"Model: {nxt}", dur=1.4)
            elif chosen == "thinking":
                self.store.configure_provider(pid, thinking=not ps.thinking, activate=(self.store.active_provider == pid))
                self._dirty = True
            elif chosen == "voice":
                self.store.configure_provider(pid, voice=not ps.voice, activate=(self.store.active_provider == pid))
                self._dirty = True
        elif act.kind == "OK" or (act.kind == "QUICK" and act.value == "7"):
            chosen = items[self.detail_sel]["id"]
            if chosen == "activate":
                self.store.configure_provider(pid, activate=True)
                self.toast(self.t("toast_activated", provider=spec.short_name))
            elif chosen == "qr":
                self.enter_qr_setup(pid, "provider")
            elif chosen == "kbd":
                cur_val = self.store.get_key(spec.env_var)

                def _save_k(text: str) -> None:
                    self.store.configure_provider(pid, api_key=text, activate=True)
                    self.toast(self.t("toast_saved"))

                self.open_editor(
                    title=spec.env_var,
                    initial=cur_val,
                    secret=True,
                    return_to="provider",
                    on_save=_save_k,
                )
            elif chosen == "model":
                def _save_m(text: str) -> None:
                    if text.strip():
                        self.store.configure_provider(pid, model=text.strip(), activate=(self.store.active_provider == pid))
                        self.toast(self.t("toast_saved"))

                self.open_editor(
                    title=f"{spec.short_name} Model",
                    initial=ps.model,
                    secret=False,
                    return_to="provider",
                    on_save=_save_m,
                    max_len=96,
                )
            elif chosen == "endpoint":
                def _save_e(text: str) -> None:
                    if text.strip():
                        self.store.configure_provider(pid, endpoint=text.strip(), activate=(self.store.active_provider == pid))
                        self.toast(self.t("toast_saved"))

                self.open_editor(
                    title=f"{spec.short_name} URL",
                    initial=ps.endpoint,
                    secret=False,
                    return_to="provider",
                    on_save=_save_e,
                    max_len=160,
                )
            elif chosen == "thinking":
                self.store.configure_provider(pid, thinking=not ps.thinking, activate=(self.store.active_provider == pid))
                self._dirty = True
            elif chosen == "voice":
                self.store.configure_provider(pid, voice=not ps.voice, activate=(self.store.active_provider == pid))
                self._dirty = True
            elif chosen == "clear":
                self.store.clear_key(spec.env_var)
                self.store.save_all()
                self.detail_sel = max(0, self.detail_sel - 1)
                self.toast(self.t("toast_cleared", env=spec.env_var))

    def _handle_qr(self, act: KeyAction) -> None:
        if act.kind == "BACK" or (act.kind == "QUICK" and act.value == "4"):
            self._stop_web_server()
            self.screen = self.return_screen
            self._dirty = True
            return
        if act.kind == "OK" or (act.kind == "QUICK" and act.value == "8"):
            self._stop_web_server()
            if self.return_screen == "wizard2":
                self._finish_wizard_step2()
            else:
                self.screen = self.return_screen
                self._dirty = True
        elif act.kind == "QUICK" and act.value == "7":
            # Re-check IP / regenerate QR
            target = self.web_server.initial_provider if self.web_server else self.store.active_provider
            self.enter_qr_setup(target, self.return_screen)

    def _handle_editor(self, act: KeyAction) -> None:
        if act.kind == "BACK":
            self.screen = self.return_screen
            self._dirty = True
            return
        if act.kind == "TAB" and self.edit_secret:
            self.edit_reveal = not self.edit_reveal
            self._dirty = True
            return
        if act.kind == "BACKSPACE":
            if self.edit_buf:
                self.edit_buf = self.edit_buf[:-1]
                self._dirty = True
            return
        if act.kind == "OK":
            cb = self.edit_callback
            val = self.edit_buf
            self.screen = self.return_screen
            self._dirty = True
            if cb is not None:
                cb(val)
            return
        if act.kind == "CHAR":
            if len(self.edit_buf) < self.edit_max_len:
                self.edit_buf += act.value
                self._dirty = True

    def _handle_chat(self, act: KeyAction) -> None:
        if act.kind == "BACK" or (act.kind == "QUICK" and act.value == "4"):
            if self.chat_mode == "result":
                self._cancel_chat_proc()
                self.chat_mode = "pick"
                self._dirty = True
            else:
                self.screen = "hub"
                self._dirty = True
            return
        if self.chat_mode == "pick":
            prompts = [self.t("chat_p1"), self.t("chat_p2"), self.t("chat_p3")]
            if act.kind == "NAV" and act.value == "UP" or (act.kind == "QUICK" and act.value == "5"):
                self.chat_sel = (self.chat_sel - 1) % len(prompts)
                self._dirty = True
            elif act.kind == "NAV" and act.value == "DOWN" or (act.kind == "QUICK" and act.value == "6"):
                self.chat_sel = (self.chat_sel + 1) % len(prompts)
                self._dirty = True
            elif act.kind == "OK" or (act.kind == "QUICK" and act.value == "7"):
                if self.chat_sel == 2:
                    def _run_custom(text: str) -> None:
                        if text.strip():
                            self.run_chat_prompt(text.strip())

                    self.open_editor(
                        title=self.t("chat_title"),
                        initial="",
                        secret=False,
                        return_to="chat",
                        on_save=_run_custom,
                        max_len=180,
                    )
                else:
                    self.run_chat_prompt(prompts[self.chat_sel])
        else:
            if act.kind == "NAV" and act.value == "UP" or (act.kind == "QUICK" and act.value == "5"):
                self.chat_scroll = max(0, self.chat_scroll - 1)
                self._dirty = True
            elif act.kind == "NAV" and act.value == "DOWN" or (act.kind == "QUICK" and act.value == "6"):
                self.chat_scroll += 1
                self._dirty = True
            elif act.kind == "QUICK" and act.value == "7":
                self.chat_mode = "pick"
                self._dirty = True

    def _handle_mcp(self, act: KeyAction) -> None:
        max_sc = max(0, len(self.mcp_lines) - 6)
        if act.kind == "BACK" or (act.kind == "QUICK" and act.value in ("4", "8")):
            self.screen = "hub"
            self._dirty = True
            return
        if act.kind == "NAV" and act.value == "UP" or (act.kind == "QUICK" and act.value == "5"):
            self.mcp_scroll = max(0, self.mcp_scroll - 1)
            self._dirty = True
        elif act.kind == "NAV" and act.value == "DOWN" or (act.kind == "QUICK" and act.value == "6"):
            self.mcp_scroll = min(max_sc, self.mcp_scroll + 1)
            self._dirty = True

    # -- Rendering -----------------------------------------------------------
    def render(self) -> Image.Image:
        img = Image.new("RGB", (T.W, T.H), T.BG)
        draw = ImageDraw.Draw(img)

        if self.screen == "wizard1":
            self._render_wizard1(draw)
        elif self.screen == "wizard2":
            self._render_wizard2(draw)
        elif self.screen == "wizard3":
            self._render_wizard3(draw)
        elif self.screen == "provider":
            self._render_provider_detail(draw)
        elif self.screen == "qr":
            self._render_qr(img, draw)
        elif self.screen == "editor":
            self._render_editor(draw)
        elif self.screen == "chat":
            self._render_chat(draw)
        elif self.screen == "mcp":
            self._render_mcp(draw)
        else:
            self._render_hub(draw)

        if self.toast_msg and time.monotonic() < self.toast_until:
            T.draw_toast(draw, self.toast_msg, self.lang)
        return img

    def _render_list(
        self,
        draw: ImageDraw.ImageDraw,
        items: list[dict],
        sel: int,
        scroll: int,
        *,
        y_start: int,
        max_rows: int,
        row_h: int = 20,
    ) -> int:
        if not items:
            return 0
        sel = max(0, min(sel, len(items) - 1))
        if sel < scroll:
            scroll = sel
        elif sel >= scroll + max_rows:
            scroll = sel - max_rows + 1

        y = y_start
        for i in range(scroll, min(len(items), scroll + max_rows)):
            it = items[i]
            active = i == sel
            if active:
                draw.rounded_rectangle([6, y, T.W - 7, y + row_h - 1], radius=4, fill=T.FOCUS_BG, outline=T.ACCENT)
            fl = T.get_font(self.lang, 12, bold=active)
            val_str = str(it.get("val", ""))
            is_mono_val = val_str.isascii() and any(c in val_str for c in (".", "/", ":", "-", "*"))
            fv = T.get_font(self.lang, 11, bold=active, mono=is_mono_val)
            val_max = 128
            shown_val = T.truncate_text(draw, val_str, fv, val_max) if val_str else ""
            vw = int(T.text_width(draw, shown_val, fv)) if shown_val else 0
            lbl_max = T.W - 26 - (vw + 8 if vw else 0)
            shown_lbl = T.truncate_text(draw, str(it["label"]), fl, max(60, lbl_max))
            draw.text((12, y + 2), shown_lbl, font=fl, fill=T.TEXT if active else (212, 218, 228))
            if shown_val:
                draw.text((T.W - 12 - vw, y + 3), shown_val, font=fv, fill=it.get("col", T.ACCENT_HI))
            y += row_h + 1

        if len(items) > max_rows:
            bar_h = max_rows * (row_h + 1) - 2
            thumb_h = max(12, int(bar_h * max_rows / len(items)))
            thumb_y = y_start + int((bar_h - thumb_h) * scroll / max(1, len(items) - max_rows))
            draw.rectangle([T.W - 3, thumb_y, T.W - 1, thumb_y + thumb_h], fill=T.ACCENT)
        return scroll

    def _render_hub(self, draw: ImageDraw.ImageDraw) -> None:
        # Top tab bar
        draw.rectangle([0, 0, T.W - 1, 23], fill=T.SURFACE)
        draw.line([0, 23, T.W - 1, 23], fill=T.BORDER)
        T.draw_dart_mark(draw, 6, 5, 13)

        tabs = [self.t("tab_home"), self.t("tab_models"), self.t("tab_doctor")]
        tx = 24
        for idx, name in enumerate(tabs):
            f = T.get_font(self.lang, 12, bold=(idx == self.hub_tab))
            tw = int(T.text_width(draw, name, f))
            if idx == self.hub_tab:
                draw.rounded_rectangle([tx - 4, 3, tx + tw + 5, 20], radius=4, fill=T.FOCUS_BG, outline=T.ACCENT)
                draw.text((tx + 1, 3), name, font=f, fill=T.TEXT)
            else:
                draw.text((tx + 1, 3), name, font=f, fill=T.MUTED)
            tx += tw + 13

        ready = self.store.is_provider_ready(self.store.active_provider)
        live = self.store.is_agent_running()
        if live:
            b_lbl, b_fg, b_bg = self.t("badge_live"), T.ACCENT_HI, T.FOCUS_BG
        elif ready:
            b_lbl, b_fg, b_bg = self.t("badge_ready"), T.GREEN, T.GREEN_BG
        else:
            b_lbl, b_fg, b_bg = self.t("badge_need_key"), T.AMBER, T.AMBER_BG
        T.draw_badge(
            draw,
            T.W - 5,
            4,
            b_lbl,
            self.lang,
            fg=b_fg,
            bg=b_bg,
        )

        if self.hub_tab == 0:
            self._render_home_tab(draw)
        elif self.hub_tab == 1:
            self._render_models_tab(draw)
        else:
            self._render_doctor_tab(draw)

    def _render_home_tab(self, draw: ImageDraw.ImageDraw) -> None:
        pid = self.store.active_provider
        spec = PROVIDER_MAP[pid]
        ps = self.store.providers[pid]
        ready = self.store.is_provider_ready(pid)
        live = self.store.is_agent_running()

        # Active model summary card (y=26..61)
        draw.rounded_rectangle([6, 26, T.W - 6, 61], radius=5, fill=T.SURFACE, outline=T.ACCENT_HI if live else (T.ACCENT if ready else T.AMBER))
        if ready:
            f_top = T.get_font(self.lang, 12, bold=True)
            f_sub = T.get_font(self.lang, 11, mono=(not live))
            top_txt = f"{spec.name} · {ps.model}"
            draw.text((12, 29), T.truncate_text(draw, top_txt, f_top, T.W - 30), font=f_top, fill=T.TEXT)
            if live:
                reply = self.store.agent_last_reply()
                sub_txt = reply if reply else self.t("home_agent_live_sub")
                draw.text((12, 45), T.truncate_text(draw, sub_txt, f_sub, T.W - 30), font=f_sub, fill=T.GREEN if reply else T.ACCENT_HI)
            else:
                if spec.env_var:
                    mk = self.store.masked_key(pid)
                    sub_txt = f"{spec.env_var}: {mk}"
                else:
                    sub_txt = ps.endpoint
                draw.text((12, 45), T.truncate_text(draw, sub_txt, f_sub, T.W - 30), font=f_sub, fill=T.GREEN)
        else:
            f_top = T.get_font(self.lang, 12, bold=True)
            f_sub = T.get_font(self.lang, 11)
            draw.text((12, 29), T.truncate_text(draw, self.t("home_unconfigured"), f_top, T.W - 28), font=f_top, fill=T.AMBER)
            draw.text((12, 45), T.truncate_text(draw, self.t("home_unconfigured_sub"), f_sub, T.W - 28), font=f_sub, fill=T.MUTED)

        items = self._home_items()
        self.hub_scroll[0] = self._render_list(
            draw, items, self.hub_sel[0], self.hub_scroll[0], y_start=65, max_rows=3, row_h=24
        )
        T.draw_quick_bar(
            draw,
            (self.t("sk_exit"), self.t("sk_up"), self.t("sk_down"), self.t("sk_ok"), self.t("sk_tab")),
            self.lang,
        )

    def _render_models_tab(self, draw: ImageDraw.ImageDraw) -> None:
        items = []
        for p in PROVIDERS:
            ready = self.store.is_provider_ready(p.id)
            active = p.id == self.store.active_provider
            prefix = "● " if active else "  "
            if not p.env_var:
                badge = self.t("badge_ready") if ready else self.t("badge_nokey")
                col = T.GREEN if ready else T.CYAN
            else:
                badge = self.store.masked_key(p.id) if ready else self.t("badge_unset")
                col = T.GREEN if ready else T.AMBER
            items.append({"id": p.id, "label": f"{prefix}{p.name}", "val": badge, "col": col})

        self.hub_scroll[1] = self._render_list(
            draw, items, self.hub_sel[1], self.hub_scroll[1], y_start=27, max_rows=5, row_h=22
        )
        T.draw_quick_bar(
            draw,
            (self.t("sk_exit"), self.t("sk_up"), self.t("sk_down"), self.t("sk_ok"), self.t("sk_tab")),
            self.lang,
        )

    @staticmethod
    def _sort_doctor_checks(checks: list[dict]) -> list[dict]:
        def _rank(c: dict) -> tuple[int, int]:
            name = str(c.get("name") or "")
            ok = bool(c.get("ok"))
            if name.startswith("Model"):
                return (0, 0)
            if "KEY" in name:
                return (1, 0 if ok else 1)
            if name.startswith("CardputerZero"):
                return (2, 0 if ok else 1)
            if name.startswith(("http://", "https://", "wss://", "ws://")):
                return (3, 0 if ok else 1)
            if name in ("Display session", "Input injection", "X11 capture", "arecord", "aplay") or name.startswith("Monitor "):
                return (4, 0 if ok else 1)
            if name.startswith("engine/") or name == "nvidia-smi":
                return (6, 0)
            return (5, 0 if ok else 1)

        return sorted(checks, key=_rank)

    def _render_doctor_tab(self, draw: ImageDraw.ImageDraw) -> None:
        if self.doctor_loading:
            f = T.get_font(self.lang, 12, bold=True)
            draw.text((14, 68), self.t("doc_running"), font=f, fill=T.ACCENT_HI)
        elif not self.doctor_report:
            f = T.get_font(self.lang, 12)
            draw.text((14, 68), self.t("doc_empty"), font=f, fill=T.MUTED)
        else:
            checks = self._sort_doctor_checks(self.doctor_report.get("checks") or [])
            visible = checks[self.doctor_scroll : self.doctor_scroll + 5]
            y = 27
            fk = T.get_font(self.lang, 11, bold=True, mono=True)
            fv = T.get_font(self.lang, 11)
            for ck in visible:
                ok = bool(ck.get("ok"))
                tag = "OK" if ok else "--"
                col = T.GREEN if ok else T.AMBER
                draw.rounded_rectangle([6, y, T.W - 8, y + 20], radius=3, fill=T.SURFACE)
                draw.text((10, y + 3), tag, font=fk, fill=col)
                name = str(ck.get("name") or "")
                detail = str(ck.get("detail") or "")
                line = f"{name}: {detail}"
                draw.text((32, y + 3), T.truncate_text(draw, line, fv, T.W - 44), font=fv, fill=T.TEXT if ok else T.MUTED)
                y += 22
            if len(checks) > 5:
                bar_h = 108
                th = max(14, int(bar_h * 5 / len(checks)))
                ty = 27 + int((bar_h - th) * self.doctor_scroll / max(1, len(checks) - 5))
                draw.rectangle([T.W - 3, ty, T.W - 1, ty + th], fill=T.ACCENT)

        T.draw_quick_bar(
            draw,
            (self.t("sk_exit"), self.t("sk_up"), self.t("sk_down"), self.t("sk_recheck"), self.t("sk_tab")),
            self.lang,
        )

    def _draw_wizard_steps(self, draw: ImageDraw.ImageDraw, step: int) -> None:
        # 3-segment step bar at y=25..27
        seg_w = (T.W - 20) // 3
        for idx in range(3):
            x0 = 6 + idx * (seg_w + 4)
            col = T.ACCENT if idx < step else T.BORDER
            draw.rectangle([x0, 26, x0 + seg_w, 28], fill=col)

    def _render_wizard1(self, draw: ImageDraw.ImageDraw) -> None:
        T.draw_header(draw, self.t("wiz_step1_h"), self.lang)
        self._draw_wizard_steps(draw, 1)

        items = []
        for p in PROVIDERS:
            ready = self.store.is_provider_ready(p.id)
            tag = self.t("badge_ready") if ready else (self.t("badge_nokey") if not p.env_var else p.key_hint)
            items.append({"id": p.id, "label": p.name, "val": tag, "col": T.GREEN if ready else T.MUTED})

        self._render_list(draw, items, self.wiz1_sel, max(0, self.wiz1_sel - 3), y_start=32, max_rows=4, row_h=21)

        # Description banner for highlighted provider (y=122..141)
        cur = PROVIDERS[self.wiz1_sel]
        f_desc = T.get_font(self.lang, 11)
        draw.rounded_rectangle([6, 121, T.W - 6, 140], radius=4, fill=T.SURFACE, outline=T.BORDER)
        draw.text((11, 123), T.truncate_text(draw, self.t(cur.desc_key), f_desc, T.W - 22), font=f_desc, fill=T.CYAN)

        T.draw_quick_bar(
            draw,
            (self.t("sk_back"), self.t("sk_up"), self.t("sk_down"), self.t("sk_next"), self.t("sk_skip")),
            self.lang,
        )

    def _render_wizard2(self, draw: ImageDraw.ImageDraw) -> None:
        spec = PROVIDER_MAP[self.wiz_provider]
        title_key = "wiz_step2_ollama_h" if not spec.env_var else "wiz_step2_h"
        ready = self.store.is_provider_ready(self.wiz_provider)
        T.draw_header(
            draw,
            self.t(title_key, provider=spec.short_name),
            self.lang,
            badge=(
                self.t("badge_ready") if ready else self.t("badge_need_key"),
                T.GREEN if ready else T.AMBER,
                T.GREEN_BG if ready else T.AMBER_BG,
            ),
        )
        self._draw_wizard_steps(draw, 2)

        # Status strip (y=31..50)
        draw.rounded_rectangle([6, 31, T.W - 6, 51], radius=4, fill=T.SURFACE, outline=T.BORDER)
        f_st = T.get_font(self.lang, 11, mono=True)
        if spec.env_var:
            mk = self.store.masked_key(self.wiz_provider)
            st_txt = f"{spec.env_var} = {mk or '(empty)'}"
        else:
            st_txt = f"{self.store.providers[self.wiz_provider].endpoint}"
        draw.text((11, 34), T.truncate_text(draw, st_txt, f_st, T.W - 22), font=f_st, fill=T.GREEN if ready else T.AMBER)

        items = self._wiz2_items()
        self._render_list(draw, items, self.wiz2_sel, max(0, self.wiz2_sel - 3), y_start=55, max_rows=4, row_h=21)

        T.draw_quick_bar(
            draw,
            (self.t("sk_back"), self.t("sk_up"), self.t("sk_down"), self.t("sk_ok"), self.t("sk_next")),
            self.lang,
        )

    def _render_wizard3(self, draw: ImageDraw.ImageDraw) -> None:
        T.draw_header(draw, self.t("wiz_step3_h"), self.lang)
        self._draw_wizard_steps(draw, 3)

        f_sub = T.get_font(self.lang, 11)
        draw.text((8, 32), T.truncate_text(draw, self.t("wiz_step3_done"), f_sub, T.W - 16), font=f_sub, fill=T.GREEN)

        if self.doctor_loading:
            draw.text((12, 74), self.t("wiz_step3_running"), font=T.get_font(self.lang, 12, bold=True), fill=T.ACCENT_HI)
        elif self.doctor_report:
            ordered = self._sort_doctor_checks(self.doctor_report.get("checks") or [])
            visible = ordered[self.wiz3_scroll : self.wiz3_scroll + 4]
            y = 50
            fk = T.get_font(self.lang, 11, bold=True, mono=True)
            fv = T.get_font(self.lang, 11)
            for ck in visible:
                ok = bool(ck.get("ok"))
                draw.rounded_rectangle([6, y, T.W - 8, y + 20], radius=3, fill=T.SURFACE)
                draw.text((10, y + 3), "OK" if ok else "--", font=fk, fill=T.GREEN if ok else T.AMBER)
                line = f"{ck.get('name')}: {ck.get('detail')}"
                draw.text((32, y + 3), T.truncate_text(draw, line, fv, T.W - 44), font=fv, fill=T.TEXT if ok else T.MUTED)
                y += 22

        T.draw_quick_bar(
            draw,
            (self.t("sk_back"), self.t("sk_up"), self.t("sk_down"), self.t("sk_recheck"), self.t("sk_done")),
            self.lang,
        )

    def _render_provider_detail(self, draw: ImageDraw.ImageDraw) -> None:
        pid = self.detail_provider
        spec = PROVIDER_MAP[pid]
        ready = self.store.is_provider_ready(pid)
        T.draw_header(
            draw,
            spec.name,
            self.lang,
            badge=(
                self.t("badge_ready") if ready else self.t("badge_need_key"),
                T.GREEN if ready else T.AMBER,
                T.GREEN_BG if ready else T.AMBER_BG,
            ),
        )
        items = self._detail_items()
        self.detail_scroll = self._render_list(
            draw, items, self.detail_sel, self.detail_scroll, y_start=27, max_rows=5, row_h=22
        )
        T.draw_quick_bar(
            draw,
            (self.t("sk_back"), self.t("sk_up"), self.t("sk_down"), self.t("sk_ok"), ""),
            self.lang,
        )

    def _render_qr(self, img: Image.Image, draw: ImageDraw.ImageDraw) -> None:
        srv = self.web_server
        target = srv.initial_provider if srv else self.store.active_provider
        spec = PROVIDER_MAP[target]
        T.draw_header(
            draw,
            self.t("qr_title"),
            self.lang,
            badge=(spec.short_name, T.ACCENT_HI, T.FOCUS_BG),
        )

        if srv and srv.url and self.qr_img is not None:
            qw, qh = self.qr_img.size
            qx = 10
            qy = 27 + max(0, (112 - qh) // 2)
            draw.rounded_rectangle([qx - 3, qy - 3, qx + qw + 2, qy + qh + 2], radius=4, fill=(255, 255, 255))
            img.paste(self.qr_img, (qx, qy))

            rx = qx + qw + 12
            rw = T.W - rx - 6
            f_lbl = T.get_font(self.lang, 11, bold=True)
            f_url = T.get_font(self.lang, 11, mono=True)
            f_pin = T.get_font(self.lang, 14, bold=True, mono=True)

            draw.text((rx, 29), T.truncate_text(draw, self.t("qr_waiting"), f_lbl, rw), font=f_lbl, fill=T.TEXT)
            draw.text((rx, 47), T.truncate_text(draw, srv.short_url, f_url, rw), font=f_url, fill=T.CYAN)
            if spec.env_var:
                draw.text((rx, 63), T.truncate_text(draw, spec.env_var, f_url, rw), font=f_url, fill=T.MUTED)

            # High-contrast PIN pill (draw localized label with UI font, ASCII PIN with mono)
            draw.rounded_rectangle([rx, 82, T.W - 8, 108], radius=5, fill=T.SURFACE, outline=T.ACCENT)
            pin_lbl = f"{self.t('qr_pin')}: "
            draw.text((rx + 7, 95), pin_lbl, font=f_lbl, fill=T.MUTED, anchor="lm")
            lbl_w = int(T.text_width(draw, pin_lbl, f_lbl))
            draw.text((rx + 7 + lbl_w, 95), srv.pin, font=f_pin, fill=T.ACCENT_HI, anchor="lm")

            # Live saved status
            if self.qr_saved_flash:
                draw.rounded_rectangle([rx, 114, T.W - 8, 136], radius=4, fill=T.GREEN_BG, outline=T.GREEN)
                draw.text((rx + 6, 125), T.truncate_text(draw, self.t("qr_saved"), f_lbl, rw - 12), font=f_lbl, fill=T.GREEN, anchor="lm")
            else:
                mk = self.store.masked_key(target)
                if mk:
                    draw.text((rx, 118), T.truncate_text(draw, mk, f_url, rw), font=f_url, fill=T.GREEN)
                else:
                    draw.text((rx, 118), T.truncate_text(draw, self.t("badge_need_key"), f_lbl, rw), font=f_lbl, fill=T.AMBER)
        else:
            f_h = T.get_font(self.lang, 13, bold=True)
            f_b = T.get_font(self.lang, 12)
            draw.rounded_rectangle([12, 40, T.W - 12, 122], radius=6, fill=T.SURFACE, outline=T.AMBER)
            draw.text((22, 54), self.t("qr_offline"), font=f_h, fill=T.AMBER)
            draw.text((22, 78), T.truncate_text(draw, self.t("qr_offline_hint"), f_b, T.W - 44), font=f_b, fill=T.TEXT)

        T.draw_quick_bar(
            draw,
            (self.t("sk_back"), "", "", self.t("sk_refresh"), self.t("sk_done")),
            self.lang,
        )

    def _render_editor(self, draw: ImageDraw.ImageDraw) -> None:
        # Text-entry screen: NO 4/5/6/7/8 quick-action bar; keep all keys printable!
        badges: list[str] = []
        if self.decoder.uppercase:
            badges.append(self.t("edit_shift"))
        if self.edit_secret:
            badges.append(self.t("edit_show") if self.edit_reveal else self.t("edit_hide"))
        badges.append(self.t("edit_len", n=len(self.edit_buf)))
        T.draw_header(
            draw,
            self.edit_title,
            self.lang,
            badge=(" ".join(badges), T.CYAN, T.SURFACE_ALT),
            show_logo=False,
        )

        # Input box (y=30..118)
        draw.rounded_rectangle([8, 30, T.W - 8, 122], radius=6, fill=T.SURFACE, outline=T.ACCENT)
        shown = self.edit_buf if (not self.edit_secret or self.edit_reveal) else ("*" * len(self.edit_buf))
        shown_with_cursor = shown + "_"
        f_mono = T.get_font(self.lang, 12, mono=True)
        # Wrap into 34-char rows and keep the tail visible for long API keys
        cols = 34
        chunks = [shown_with_cursor[i : i + cols] for i in range(0, len(shown_with_cursor), cols)] or ["_"]
        tail = chunks[-5:]
        y = 37
        for row in tail:
            draw.text((14, y), row, font=f_mono, fill=T.TEXT)
            y += 16

        # Subtle path / hint line above bottom bar
        f_note = T.get_font(self.lang, 11, mono=True)
        note = "-> ~/.config/deskdive/env (0600)" if self.edit_secret else "-> ~/.config/deskdive/config.toml"
        draw.text((10, 127), note, font=f_note, fill=T.MUTED)

        hint = self.t("edit_hint_secret") if self.edit_secret else self.t("edit_hint_text")
        T.draw_text_hint_bar(draw, hint, self.lang)

    def _render_chat(self, draw: ImageDraw.ImageDraw) -> None:
        pid = self.store.active_provider
        spec = PROVIDER_MAP[pid]
        T.draw_header(
            draw,
            self.t("chat_title"),
            self.lang,
            badge=(spec.short_name, T.CYAN, T.SURFACE_ALT),
        )
        if self.chat_mode == "pick":
            f_sub = T.get_font(self.lang, 11)
            draw.text((8, 28), T.truncate_text(draw, self.t("chat_pick"), f_sub, T.W - 16), font=f_sub, fill=T.MUTED)
            items = [
                {"id": "p1", "label": self.t("chat_p1"), "val": "1", "col": T.GREEN},
                {"id": "p2", "label": self.t("chat_p2"), "val": "2", "col": T.CYAN},
                {"id": "p3", "label": self.t("chat_p3"), "val": "Edit >", "col": T.ACCENT_HI},
            ]
            self._render_list(draw, items, self.chat_sel, 0, y_start=48, max_rows=3, row_h=26)
            T.draw_quick_bar(
                draw,
                (self.t("sk_back"), self.t("sk_up"), self.t("sk_down"), self.t("sk_ask"), ""),
                self.lang,
            )
        else:
            f_st = T.get_font(self.lang, 11, bold=True)
            st_col = T.ACCENT_HI if self.chat_running else (T.GREEN if self.chat_status == self.t("chat_done") else T.RED)
            draw.text((8, 26), T.truncate_text(draw, self.chat_status, f_st, T.W - 16), font=f_st, fill=st_col)
            draw.rounded_rectangle([6, 43, T.W - 6, 139], radius=5, fill=T.SURFACE, outline=T.BORDER)
            f_body = T.get_font(self.lang, 12)
            lines = T.wrap_text(draw, self.chat_output or "...", f_body, T.W - 22)
            max_sc = max(0, len(lines) - 5)
            self.chat_scroll = min(self.chat_scroll, max_sc)
            y = 48
            for ln in lines[self.chat_scroll : self.chat_scroll + 5]:
                draw.text((11, y), ln, font=f_body, fill=T.TEXT)
                y += 17
            T.draw_quick_bar(
                draw,
                (self.t("sk_back"), self.t("sk_up"), self.t("sk_down"), self.t("sk_ask"), ""),
                self.lang,
            )

    def _render_mcp(self, draw: ImageDraw.ImageDraw) -> None:
        T.draw_header(draw, self.t("mcp_title"), self.lang, badge=("stdio", T.GREEN, T.GREEN_BG))
        f_hint = T.get_font(self.lang, 11)
        draw.text((8, 26), T.truncate_text(draw, self.t("mcp_hint"), f_hint, T.W - 16), font=f_hint, fill=T.MUTED)
        draw.rounded_rectangle([6, 43, T.W - 6, 139], radius=5, fill=T.SURFACE, outline=T.BORDER)
        f_code = T.get_font(self.lang, 11, mono=True)
        y = 48
        for ln in self.mcp_lines[self.mcp_scroll : self.mcp_scroll + 6]:
            draw.text((10, y), T.truncate_text(draw, ln, f_code, T.W - 20), font=f_code, fill=T.CYAN)
            y += 15
        T.draw_quick_bar(
            draw,
            (self.t("sk_back"), self.t("sk_up"), self.t("sk_down"), "", self.t("sk_doc")),
            self.lang,
        )

    # -- Main event loop -----------------------------------------------------
    def run(self) -> None:
        assert self.fb is not None
        last_agent_poll = 0.0
        last_agent_sig: tuple[bool, str] | None = None
        try:
            while self.running:
                now = time.monotonic()
                with self._lock:
                    for act in self.decoder.poll_timers(now):
                        self.handle_action(act)
                    if not self.running:
                        break
                    if self.screen == "hub" and self.hub_tab == 0 and now - last_agent_poll >= 1.0:
                        last_agent_poll = now
                        sig = (self.store.is_agent_running(), self.store.agent_last_reply())
                        if last_agent_sig is not None and sig != last_agent_sig:
                            self._dirty = True
                        last_agent_sig = sig
                    if self.toast_msg and now >= self.toast_until:
                        self.toast_msg = ""
                        self._dirty = True
                    if self._dirty:
                        frame = self.render()
                        self._dirty = False
                    else:
                        frame = None

                if frame is not None:
                    self.fb.show(frame)

                if self.inputs:
                    fds = [dev for dev, _ in self.inputs]
                    ready, _, _ = select.select(fds, [], [], 0.08)
                    for dev in ready:
                        is_tca = next((flag for d, flag in self.inputs if d is dev), True)
                        try:
                            for ev in dev.read():
                                if ev.type == E.EV_KEY:
                                    with self._lock:
                                        actions = self.decoder.decode(
                                            ev.code,
                                            ev.value,
                                            text_mode=self.is_text_mode,
                                            is_tca_device=is_tca,
                                        )
                                        for act in actions:
                                            self.handle_action(act)
                        except OSError:
                            pass
                else:
                    time.sleep(0.1)
        finally:
            self._cancel_chat_proc()
            self._stop_web_server()
            self.fb.close()
            for dev, _ in self.inputs:
                try:
                    dev.close()
                except OSError:
                    pass


def render_preview_set(out_dir: Path, lang: str = "zh-CN") -> None:
    """Headless layout preview renderer for development checks (not for Store shots)."""
    out_dir.mkdir(parents=True, exist_ok=True)
    app = DeskDiveApp(headless_preview=True)
    app.store.set_lang(lang)

    # 1. Wizard step 1
    app.screen = "wizard1"
    app.wiz1_sel = 0
    app.render().save(out_dir / "01-wizard-provider.png")

    # 2. Wizard step 2
    app.wiz_provider = "deepseek"
    app.wiz2_sel = 0
    app.screen = "wizard2"
    app.render().save(out_dir / "02-wizard-key.png")

    # 3. QR Web setup preview
    app.enter_qr_setup("deepseek", "wizard2")
    app.render().save(out_dir / "03-qr-web.png")
    app._stop_web_server()

    # 4. Keyboard editor preview
    app.open_editor(title="DEEPSEEK_API_KEY", initial="sk-demo1234567890", secret=True, return_to="wizard2", on_save=None)
    app.edit_reveal = True
    app.render().save(out_dir / "04-keyboard-editor.png")

    # 5. Home hub preview
    app.screen = "hub"
    app.hub_tab = 0
    app.render().save(out_dir / "05-home.png")

    # 6. Models tab preview
    app.hub_tab = 1
    app.render().save(out_dir / "06-models.png")

    print(f"Saved preview frames to {out_dir}")


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description="DeskDive CardputerZero GUI")
    parser.add_argument("--preview-dir", type=Path, help="Render headless preview PNGs and exit")
    parser.add_argument("--lang", default="zh-CN", help="Language for --preview-dir")
    args = parser.parse_args(argv)

    if args.preview_dir:
        render_preview_set(args.preview_dir, lang=args.lang)
        return 0

    app = DeskDiveApp()

    def _stop(_sig: int, _frame: object) -> None:
        app.running = False

    signal.signal(signal.SIGINT, _stop)
    signal.signal(signal.SIGTERM, _stop)
    app.run()
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
