"""DeskDive configuration, secure ~/.config/deskdive/env store, and CLI runner.

Security & privacy contract:
- API keys are stored ONLY in ~/.config/deskdive/env (mode 0600, dir 0700).
- ~/.config/deskdive/config.toml references api_key_env variable names only,
  matching DeskDive's own routing schema (never writes literal keys to TOML).
- Unrelated lines and variables in ~/.config/deskdive/env are preserved.
- Secret values are never logged or printed in full; UI surfaces use mask_secret().
"""
from __future__ import annotations

import json
import os
import re
import shutil
import signal
import socket
import subprocess
import tempfile
import time
from dataclasses import dataclass, field
from pathlib import Path
from typing import Callable

from i18n import LANG_ORDER, detect_system_lang


@dataclass(frozen=True)
class ProviderSpec:
    id: str
    name: str
    short_name: str
    adapter: str
    env_var: str  # "" for keyless local providers such as Ollama
    default_model: str
    model_presets: tuple[str, ...]
    default_endpoint: str
    key_hint: str
    key_url: str
    desc_key: str
    supports_thinking: bool = False
    supports_voice: bool = False
    requires_endpoint: bool = False


PROVIDERS: tuple[ProviderSpec, ...] = (
    ProviderSpec(
        id="deepseek",
        name="DeepSeek",
        short_name="DeepSeek",
        adapter="deepseek-chat",
        env_var="DEEPSEEK_API_KEY",
        default_model="deepseek-chat",
        model_presets=("deepseek-chat", "deepseek-reasoner"),
        default_endpoint="https://api.deepseek.com",
        key_hint="sk-...",
        key_url="https://platform.deepseek.com/api_keys",
        desc_key="p_deepseek_desc",
        supports_thinking=True,
    ),
    ProviderSpec(
        id="gemini",
        name="Gemini Live",
        short_name="Gemini",
        adapter="gemini-live",
        env_var="GEMINI_API_KEY",
        default_model="gemini-4-live",
        model_presets=("gemini-4-live", "gemini-2.5-flash-native-audio-preview"),
        default_endpoint="wss://generativelanguage.googleapis.com",
        key_hint="AIza...",
        key_url="https://aistudio.google.com/apikey",
        desc_key="p_gemini_desc",
        supports_voice=True,
    ),
    ProviderSpec(
        id="openai",
        name="OpenAI",
        short_name="OpenAI",
        adapter="openai-compat",
        env_var="OPENAI_API_KEY",
        default_model="gpt-5.4-mini",
        model_presets=("gpt-5.4-mini", "gpt-4o-mini", "gpt-4.1-mini", "gpt-4o"),
        default_endpoint="https://api.openai.com/v1",
        key_hint="sk-...",
        key_url="https://platform.openai.com/api-keys",
        desc_key="p_openai_desc",
        supports_voice=True,
    ),
    ProviderSpec(
        id="anthropic",
        name="Anthropic Claude",
        short_name="Claude",
        adapter="anthropic",
        env_var="ANTHROPIC_API_KEY",
        default_model="claude-sonnet-4-5",
        model_presets=("claude-sonnet-4-5", "claude-haiku-4-5"),
        default_endpoint="https://api.anthropic.com/v1",
        key_hint="sk-ant-...",
        key_url="https://console.anthropic.com/settings/keys",
        desc_key="p_anthropic_desc",
    ),
    ProviderSpec(
        id="ollama",
        name="Ollama (Local/LAN)",
        short_name="Ollama",
        adapter="ollama",
        env_var="",
        default_model="llama3.2",
        model_presets=("llama3.2", "qwen2.5:3b", "qwen2.5vl:7b", "gemma3:4b"),
        default_endpoint="http://127.0.0.1:11434",
        key_hint="(No Key)",
        key_url="https://ollama.com",
        desc_key="p_ollama_desc",
        requires_endpoint=True,
    ),
    ProviderSpec(
        id="router",
        name="Custom / OpenRouter",
        short_name="Custom",
        adapter="openai-compat",
        env_var="DESKDIVE_ROUTER_KEY",
        default_model="openai/gpt-4o-mini",
        model_presets=(
            "openai/gpt-4o-mini",
            "deepseek/deepseek-chat",
            "anthropic/claude-sonnet-4",
            "qwen/qwen2.5-vl-72b-instruct",
        ),
        default_endpoint="https://openrouter.ai/api/v1",
        key_hint="sk-or-...",
        key_url="https://openrouter.ai/keys",
        desc_key="p_router_desc",
        requires_endpoint=True,
    ),
)

PROVIDER_MAP: dict[str, ProviderSpec] = {p.id: p for p in PROVIDERS}

SCREEN_MODES: tuple[str, ...] = ("both", "mini", "ext")

_ENV_LINE_RE = re.compile(r"^\s*(?:export\s+)?([A-Za-z_][A-Za-z0-9_]*)\s*=(.*)$")


def mask_secret(value: str | None) -> str:
    if not value:
        return ""
    s = value.strip()
    if len(s) <= 8:
        return "*" * max(4, len(s))
    return f"{s[:4]}...{s[-4:]}"


def _atomic_write_text(path: Path, content: str, mode: int = 0o600) -> None:
    path.parent.mkdir(parents=True, exist_ok=True)
    try:
        os.chmod(path.parent, 0o700)
    except OSError:
        pass
    fd, tmp_name = tempfile.mkstemp(prefix=".tmp-", dir=str(path.parent))
    try:
        with os.fdopen(fd, "w", encoding="utf-8") as fh:
            fh.write(content)
            fh.flush()
            os.fsync(fh.fileno())
        os.chmod(tmp_name, mode)
        os.replace(tmp_name, path)
    except Exception:
        try:
            os.unlink(tmp_name)
        except OSError:
            pass
        raise


def _quote_env_value(val: str) -> str:
    clean = val.replace("\r", "").replace("\n", "").strip()
    if not clean:
        return ""
    if any(ch in clean for ch in (" ", "\t", "#", "'", '"', "$", "`", "\\")):
        escaped = clean.replace("\\", "\\\\").replace('"', '\\"')
        return f'"{escaped}"'
    return clean


def _unquote_env_value(raw: str) -> str:
    s = raw.strip()
    if len(s) >= 2 and s[0] == s[-1] and s[0] in ('"', "'"):
        inner = s[1:-1]
        if s[0] == '"':
            inner = inner.replace('\\"', '"').replace("\\\\", "\\")
        return inner.strip()
    return s


def _toml_escape(value: str) -> str:
    return value.replace("\\", "\\\\").replace('"', '\\"').replace("\n", "").replace("\r", "")


def find_deskdive_binary() -> str:
    env_bin = os.environ.get("DESKDIVE_BIN", "").strip()
    if env_bin and os.path.isfile(env_bin) and os.access(env_bin, os.X_OK):
        return env_bin
    candidates = [
        "/usr/bin/deskdive",
        "/usr/share/APPLaunch/bin/deskdive",
        str(Path(__file__).resolve().parent.parent / "target" / "release" / "deskdive"),
        str(Path(__file__).resolve().parent.parent / "target" / "debug" / "deskdive"),
    ]
    for path in candidates:
        if os.path.isfile(path) and os.access(path, os.X_OK):
            return path
    found = shutil.which("deskdive")
    return found or "/usr/bin/deskdive"


def _unix_socket_alive(path: Path) -> bool:
    if not path.exists():
        return False
    s = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
    s.settimeout(0.25)
    try:
        s.connect(str(path))
        return True
    except OSError:
        return False
    finally:
        s.close()


def _compositor_env() -> dict[str, str]:
    """Read WAYLAND_DISPLAY / DISPLAY from a live desktop process (wf-panel-pi / labwc)."""
    out: dict[str, str] = {}
    proc_root = Path("/proc")
    if not proc_root.is_dir():
        return out
    try:
        for entry in proc_root.iterdir():
            if not entry.name.isdigit():
                continue
            try:
                comm = (entry / "comm").read_text(encoding="utf-8", errors="ignore").strip()
            except OSError:
                continue
            if comm not in ("wf-panel-pi", "labwc"):
                continue
            try:
                raw = (entry / "environ").read_bytes()
            except OSError:
                continue
            for item in raw.split(b"\0"):
                if b"=" not in item:
                    continue
                k, v = item.decode("utf-8", errors="ignore").split("=", 1)
                if k in ("WAYLAND_DISPLAY", "DISPLAY", "XAUTHORITY", "XDG_RUNTIME_DIR") and v:
                    out.setdefault(k, v)
            if "WAYLAND_DISPLAY" in out:
                break
    except OSError:
        pass
    return out


def detect_display_env() -> dict[str, str]:
    """Build a child-process environment with live Wayland/X11 sockets discovered."""
    env = dict(os.environ)
    comp = _compositor_env()
    uid = os.getuid()
    runtime = env.get("XDG_RUNTIME_DIR") or comp.get("XDG_RUNTIME_DIR") or f"/run/user/{uid}"
    if os.path.isdir(runtime):
        env["XDG_RUNTIME_DIR"] = runtime

    # Discover reachable Wayland display socket (prefer live compositor env over stale sockets).
    cur_wl = env.get("WAYLAND_DISPLAY", "").strip()
    comp_wl = comp.get("WAYLAND_DISPLAY", "").strip()
    if comp_wl and _unix_socket_alive(Path(runtime) / comp_wl):
        env["WAYLAND_DISPLAY"] = comp_wl
    elif not cur_wl or not _unix_socket_alive(Path(runtime) / cur_wl):
        found_wl = ""
        if os.path.isdir(runtime):
            for name in sorted(os.listdir(runtime)):
                if name.startswith("wayland-") and not name.endswith(".lock"):
                    if _unix_socket_alive(Path(runtime) / name):
                        found_wl = name
                        break
        if found_wl:
            env["WAYLAND_DISPLAY"] = found_wl
        else:
            env.pop("WAYLAND_DISPLAY", None)

    # Discover reachable X11/XWayland socket if current DISPLAY is unset or stale.
    cur_x = env.get("DISPLAY", "").strip()
    comp_x = comp.get("DISPLAY", "").strip()
    if comp_x.startswith(":") and comp_x[1:].split(".")[0].isdigit():
        num = comp_x[1:].split(".")[0]
        if _unix_socket_alive(Path(f"/tmp/.X11-unix/X{num}")):
            env["DISPLAY"] = comp_x
            if comp.get("XAUTHORITY"):
                env.setdefault("XAUTHORITY", comp["XAUTHORITY"])
            cur_x = comp_x
    x_alive = False
    if cur_x.startswith(":"):
        num = cur_x[1:].split(".")[0]
        if num.isdigit():
            x_alive = _unix_socket_alive(Path(f"/tmp/.X11-unix/X{num}"))
    if not x_alive:
        found_x = ""
        xdir = Path("/tmp/.X11-unix")
        if xdir.is_dir():
            for p in sorted(xdir.glob("X*")):
                suffix = p.name[1:]
                if suffix.isdigit() and _unix_socket_alive(p):
                    found_x = f":{suffix}"
                    break
        if found_x:
            env["DISPLAY"] = found_x
        else:
            env.pop("DISPLAY", None)

    return env


def _is_rfc1918(ip: str) -> bool:
    parts = ip.split(".")
    if len(parts) != 4:
        return False
    try:
        a, b = int(parts[0]), int(parts[1])
    except ValueError:
        return False
    return a == 10 or (a == 192 and b == 168) or (a == 172 and 16 <= b <= 31)


def detect_lan_ips() -> list[str]:
    raw: list[str] = []
    # Method 1: hostname -I (lists actual interface addresses on Linux)
    try:
        r = subprocess.run(["hostname", "-I"], capture_output=True, text=True, timeout=2)
        for token in r.stdout.split():
            if ":" not in token and not token.startswith("127.") and token not in raw:
                raw.append(token)
    except Exception:
        pass
    # Method 2: UDP route probe fallback (does not transmit packets)
    try:
        s = socket.socket(socket.AF_INET, socket.SOCK_DGRAM)
        s.connect(("8.8.8.8", 80))
        ip = s.getsockname()[0]
        s.close()
        if ip and not ip.startswith("127.") and ip not in raw:
            raw.append(ip)
    except OSError:
        pass
    # Prefer real RFC1918 LAN addresses over TUN/proxy ranges like 198.18.x.x
    raw.sort(key=lambda x: (0 if _is_rfc1918(x) else 1))
    return raw


@dataclass
class ProviderSettings:
    model: str
    endpoint: str
    thinking: bool = False
    voice: bool = True


@dataclass
class DeskDiveStore:
    config_dir: Path = field(default_factory=lambda: Path.home() / ".config" / "deskdive")
    active_provider: str = "deepseek"
    lang_override: str = ""
    ollama_configured: bool = False
    capture_screen: str = "both"
    status_hud: bool = True
    providers: dict[str, ProviderSettings] = field(default_factory=dict)

    def __post_init__(self) -> None:
        self.env_path = self.config_dir / "env"
        self.toml_path = self.config_dir / "config.toml"
        self.gui_state_path = self.config_dir / "cp0-gui.json"
        for spec in PROVIDERS:
            self.providers[spec.id] = ProviderSettings(
                model=spec.default_model,
                endpoint=spec.default_endpoint,
                thinking=False,
                voice=spec.supports_voice,
            )
        self.load()

    @property
    def lang(self) -> str:
        if self.lang_override in LANG_ORDER:
            return self.lang_override
        return detect_system_lang()

    def set_lang(self, lang: str) -> None:
        self.lang_override = lang if lang in LANG_ORDER else ""
        self.save_gui_state()

    def cycle_lang(self) -> str:
        cur = self.lang
        idx = (LANG_ORDER.index(cur) + 1) % len(LANG_ORDER)
        nxt = LANG_ORDER[idx]
        self.set_lang(nxt)
        return nxt

    def set_capture_screen(self, mode: str) -> str:
        clean = mode.strip().lower()
        if clean not in SCREEN_MODES:
            clean = "both"
        self.capture_screen = clean
        self.save_gui_state()
        return self.capture_screen

    def cycle_capture_screen(self, delta: int = 1) -> str:
        cur = self.capture_screen if self.capture_screen in SCREEN_MODES else "both"
        idx = (SCREEN_MODES.index(cur) + delta) % len(SCREEN_MODES)
        return self.set_capture_screen(SCREEN_MODES[idx])

    def set_status_hud(self, enabled: bool) -> bool:
        self.status_hud = bool(enabled)
        self.save_gui_state()
        return self.status_hud

    def toggle_status_hud(self) -> bool:
        return self.set_status_hud(not self.status_hud)

    # -- Load / Save ~/.config/deskdive/env ----------------------------------
    def read_env_map(self) -> dict[str, str]:
        result: dict[str, str] = {}
        if not self.env_path.is_file():
            return result
        try:
            for line in self.env_path.read_text(encoding="utf-8", errors="ignore").splitlines():
                m = _ENV_LINE_RE.match(line)
                if not m:
                    continue
                key = m.group(1).strip()
                val = _unquote_env_value(m.group(2))
                if val:
                    result[key] = val
        except OSError:
            pass
        return result

    def get_key(self, env_var: str) -> str:
        if not env_var:
            return ""
        # Check ~/.config/deskdive/env first, then inherited process env.
        val = self.read_env_map().get(env_var, "")
        if val:
            return val
        return os.environ.get(env_var, "").strip()

    def key_source(self, env_var: str) -> str:
        if not env_var:
            return "none"
        if self.read_env_map().get(env_var):
            return "file"
        if os.environ.get(env_var, "").strip():
            return "env"
        return "missing"

    def set_key(self, env_var: str, value: str) -> None:
        if not env_var or not re.fullmatch(r"[A-Za-z_][A-Za-z0-9_]*", env_var):
            raise ValueError(f"Invalid env var name: {env_var!r}")
        clean = value.strip()
        lines: list[str] = []
        if self.env_path.is_file():
            try:
                lines = self.env_path.read_text(encoding="utf-8", errors="ignore").splitlines()
            except OSError:
                lines = []

        out: list[str] = []
        replaced = False
        for line in lines:
            m = _ENV_LINE_RE.match(line)
            if m and m.group(1).strip() == env_var:
                if clean and not replaced:
                    out.append(f"{env_var}={_quote_env_value(clean)}")
                    replaced = True
                # If clearing (clean == "") or duplicate entry, omit the old line.
                continue
            out.append(line)

        if clean and not replaced:
            if not out:
                out.append("# DeskDive API keys (managed by CardputerZero DeskDive GUI)")
            out.append(f"{env_var}={_quote_env_value(clean)}")

        content = "\n".join(out).rstrip() + ("\n" if out else "")
        _atomic_write_text(self.env_path, content, mode=0o600)

    def clear_key(self, env_var: str) -> None:
        if env_var:
            self.set_key(env_var, "")

    def is_provider_ready(self, provider_id: str) -> bool:
        spec = PROVIDER_MAP[provider_id]
        if not spec.env_var:
            return self.ollama_configured
        return bool(self.get_key(spec.env_var))

    def has_any_configured_provider(self) -> bool:
        return any(self.is_provider_ready(p.id) for p in PROVIDERS)

    def masked_key(self, provider_id: str) -> str:
        spec = PROVIDER_MAP[provider_id]
        if not spec.env_var:
            return self.providers[provider_id].endpoint
        return mask_secret(self.get_key(spec.env_var))

    # -- Load / Save GUI state & ~/.config/deskdive/config.toml --------------
    def load(self) -> None:
        if self.gui_state_path.is_file():
            try:
                data = json.loads(self.gui_state_path.read_text(encoding="utf-8"))
                ap = data.get("active_provider")
                if ap in PROVIDER_MAP:
                    self.active_provider = ap
                lo = data.get("lang_override", "")
                if isinstance(lo, str):
                    self.lang_override = lo
                self.ollama_configured = bool(data.get("ollama_configured", False))
                cs = str(data.get("capture_screen") or "").strip().lower()
                if cs in SCREEN_MODES:
                    self.capture_screen = cs
                if "status_hud" in data:
                    self.status_hud = bool(data.get("status_hud", True))
                pdata = data.get("providers", {})
                if isinstance(pdata, dict):
                    for pid, ps in pdata.items():
                        if pid in self.providers and isinstance(ps, dict):
                            cur = self.providers[pid]
                            self.providers[pid] = ProviderSettings(
                                model=str(ps.get("model") or cur.model),
                                endpoint=str(ps.get("endpoint") or cur.endpoint),
                                thinking=bool(ps.get("thinking", cur.thinking)),
                                voice=bool(ps.get("voice", cur.voice)),
                            )
            except Exception:
                pass
        else:
            # Infer initial active provider from already-existing env keys if any.
            for pid in ("deepseek", "gemini", "openai", "anthropic", "router"):
                if self.is_provider_ready(pid):
                    self.active_provider = pid
                    break

    def save_gui_state(self) -> None:
        payload = {
            "active_provider": self.active_provider,
            "lang_override": self.lang_override,
            "ollama_configured": self.ollama_configured,
            "capture_screen": self.capture_screen,
            "status_hud": self.status_hud,
            "providers": {
                pid: {
                    "model": ps.model,
                    "endpoint": ps.endpoint,
                    "thinking": ps.thinking,
                    "voice": ps.voice,
                }
                for pid, ps in self.providers.items()
            },
        }
        _atomic_write_text(
            self.gui_state_path,
            json.dumps(payload, ensure_ascii=False, indent=2) + "\n",
            mode=0o600,
        )

    def active_speech_mode(self) -> str:
        """Return effective DeskDive speech route: 'passthrough', 'openai_stt', or 'disabled'."""
        spec = PROVIDER_MAP[self.active_provider]
        ps = self.providers[self.active_provider]
        if spec.id == "gemini" and ps.voice:
            return "passthrough"
        if spec.id == "openai" and ps.voice and self.is_provider_ready("openai"):
            return "openai_stt"
        if self.providers["openai"].voice and self.is_provider_ready("openai") and ps.voice:
            return "openai_stt"
        return "disabled"

    def render_config_toml(self) -> str:
        spec = PROVIDER_MAP[self.active_provider]
        speech = self.active_speech_mode()

        lines = [
            "# Generated by DeskDive CardputerZero GUI",
            "# API keys stay in ~/.config/deskdive/env (never stored in TOML).",
            "[routing]",
            f'speech = "{speech}"',
            f'brain = "{spec.id}"',
            'motor = "direct"',
            'verify = "os"',
            "",
        ]

        # Emit the active profile plus any other configured profiles for convenience.
        ordered_ids = [self.active_provider] + [
            p.id for p in PROVIDERS if p.id != self.active_provider and self.is_provider_ready(p.id)
        ]
        for pid in ordered_ids:
            p = PROVIDER_MAP[pid]
            s = self.providers[pid]
            lines.append(f"[profiles.{p.id}]")
            lines.append(f'adapter = "{_toml_escape(p.adapter)}"')
            if s.model.strip():
                lines.append(f'model = "{_toml_escape(s.model.strip())}"')
            ep = s.endpoint.strip()
            if ep and (p.requires_endpoint or ep != p.default_endpoint):
                lines.append(f'endpoint = "{_toml_escape(ep)}"')
            if p.env_var:
                lines.append(f'api_key_env = "{p.env_var}"')
            if p.supports_thinking:
                lines.append(f"thinking = {'true' if s.thinking else 'false'}")
                if s.thinking:
                    lines.append('reasoning_effort = "low"')
            lines.append("")

        if speech == "openai_stt":
            oa = self.providers["openai"]
            lines.append("[profiles.openai_stt]")
            lines.append('adapter = "openai-transcribe"')
            lines.append('model = "gpt-4o-mini-transcribe"')
            oa_ep = oa.endpoint.strip()
            if oa_ep and oa_ep != PROVIDER_MAP["openai"].default_endpoint:
                lines.append(f'endpoint = "{_toml_escape(oa_ep)}"')
            lines.append('api_key_env = "OPENAI_API_KEY"')
            lines.append("")

        return "\n".join(lines).rstrip() + "\n"

    def save_all(self) -> None:
        self.save_gui_state()
        _atomic_write_text(self.toml_path, self.render_config_toml(), mode=0o600)

    def configure_provider(
        self,
        provider_id: str,
        *,
        api_key: str | None = None,
        model: str | None = None,
        endpoint: str | None = None,
        thinking: bool | None = None,
        voice: bool | None = None,
        activate: bool = True,
    ) -> None:
        spec = PROVIDER_MAP[provider_id]
        cur = self.providers[provider_id]
        if model is not None and model.strip():
            cur.model = model.strip()
        if endpoint is not None and endpoint.strip():
            cur.endpoint = endpoint.strip()
        if thinking is not None:
            cur.thinking = bool(thinking)
        if voice is not None:
            cur.voice = bool(voice)
        if api_key is not None and spec.env_var:
            if api_key.strip():
                self.set_key(spec.env_var, api_key.strip())
        if provider_id == "ollama":
            self.ollama_configured = True
        if activate:
            self.active_provider = provider_id
        self.save_all()

    # -- DeskDive CLI integration -------------------------------------------
    def run_doctor(self, *, probe_display: bool = True) -> dict:
        binary = find_deskdive_binary()
        cmd = [binary, "doctor", "--json"]
        if self.toml_path.is_file():
            cmd = [binary, "--config", str(self.toml_path), "doctor", "--json"]
        if probe_display:
            env = detect_display_env()
        else:
            env = {
                k: v
                for k, v in os.environ.items()
                if k not in ("DISPLAY", "WAYLAND_DISPLAY", "XDG_SESSION_TYPE")
            }
        try:
            proc = subprocess.run(
                cmd,
                stdin=subprocess.DEVNULL,
                capture_output=True,
                text=True,
                timeout=12,
                env=env,
            )
            raw = proc.stdout.strip()
            if raw:
                data = json.loads(raw)
                data["_binary"] = binary
                data["_rc"] = proc.returncode
                data["_probed_display"] = probe_display
                return data
            return {
                "status": "error",
                "checks": [
                    {
                        "name": "deskdive doctor",
                        "ok": False,
                        "detail": (proc.stderr.strip() or f"exit {proc.returncode}")[:120],
                        "fix": None,
                    }
                ],
                "next_steps": [],
                "_binary": binary,
                "_rc": proc.returncode,
                "_probed_display": probe_display,
            }
        except Exception as exc:
            return {
                "status": "error",
                "checks": [
                    {
                        "name": "deskdive binary",
                        "ok": False,
                        "detail": str(exc)[:120],
                        "fix": None,
                    }
                ],
                "next_steps": [],
                "_binary": binary,
                "_rc": -1,
                "_probed_display": probe_display,
            }

    def get_mcp_config(self) -> str:
        binary = find_deskdive_binary()
        cmd = [binary, "--screen", self.capture_screen]
        cmd.append("--status-hud" if self.status_hud else "--no-status-hud")
        if self.toml_path.is_file():
            cmd.extend(["--config", str(self.toml_path)])
        cmd.extend(["mcp", "--print-config"])
        try:
            proc = subprocess.run(cmd, capture_output=True, text=True, timeout=5)
            if proc.returncode == 0 and proc.stdout.strip():
                return proc.stdout.strip()
        except Exception:
            pass
        return json.dumps(
            {
                "mcp": {
                    "servers": {
                        "deskdive": {
                            "type": "local",
                            "command": [binary, "mcp", "--screen", self.capture_screen],
                        }
                    }
                }
            },
            indent=2,
        )

    def spawn_prompt(self, prompt: str, *, headless: bool = True) -> subprocess.Popen[str]:
        binary = find_deskdive_binary()
        if not self.toml_path.is_file():
            self.save_all()
        cmd = [
            binary,
            "--config",
            str(self.toml_path),
            "--screen",
            self.capture_screen,
            "--status-hud" if self.status_hud else "--no-status-hud",
            "run",
            "--text-only",
        ]
        if headless:
            cmd.append("--headless")
        cmd.extend(["--prompt", prompt])
        env = detect_display_env()
        env.setdefault("RUST_LOG", "deskdive::voice=info,deskdive=warn")
        return subprocess.Popen(
            cmd,
            stdin=subprocess.DEVNULL,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            text=True,
            bufsize=1,
            env=env,
        )

    # -- User-session DeskDive background voice/agent daemon -----------------
    def _runtime_dir(self) -> Path:
        rt = os.environ.get("XDG_RUNTIME_DIR") or f"/run/user/{os.getuid()}"
        p = Path(rt)
        return p if p.is_dir() else Path(tempfile.gettempdir())

    @property
    def agent_pid_path(self) -> Path:
        return self._runtime_dir() / "deskdive-agent.pid"

    @property
    def agent_log_path(self) -> Path:
        return self._runtime_dir() / "deskdive-agent.log"

    def _pid_is_deskdive_agent(self, pid: int) -> bool:
        if pid <= 1:
            return False
        try:
            cmdline = Path(f"/proc/{pid}/cmdline").read_bytes().decode("utf-8", errors="ignore")
        except OSError:
            return False
        return "deskdive" in cmdline and "run" in cmdline and "--daemon" in cmdline

    def agent_pid(self) -> int | None:
        if self.agent_pid_path.is_file():
            try:
                pid = int(self.agent_pid_path.read_text(encoding="utf-8").strip())
                if self._pid_is_deskdive_agent(pid):
                    return pid
            except Exception:
                pass
            try:
                self.agent_pid_path.unlink(missing_ok=True)
            except OSError:
                pass
        proc_root = Path("/proc")
        if proc_root.is_dir():
            my_uid = os.getuid()
            for entry in proc_root.iterdir():
                if not entry.name.isdigit():
                    continue
                try:
                    if entry.stat().st_uid != my_uid:
                        continue
                except OSError:
                    continue
                pid = int(entry.name)
                if self._pid_is_deskdive_agent(pid):
                    return pid
        return None

    def is_agent_running(self) -> bool:
        return self.agent_pid() is not None

    def agent_last_status(self) -> str:
        if not self.agent_log_path.is_file():
            return ""
        try:
            lines = [
                ln.strip()
                for ln in self.agent_log_path.read_text(encoding="utf-8", errors="ignore").splitlines()
                if ln.strip()
            ]
            return lines[-1] if lines else ""
        except OSError:
            return ""

    def agent_last_reply(self) -> str:
        if not self.agent_log_path.is_file():
            return ""
        skip = {"Ready", "Listening", "Running", "Paused", "Editing", "Reviewing", "Terminated"}
        try:
            lines = [
                ln.strip()
                for ln in self.agent_log_path.read_text(encoding="utf-8", errors="ignore").splitlines()
                if ln.strip()
            ]
            for ln in reversed(lines):
                if ln in skip or ln.startswith("Type a command,") or ln.startswith("WARN ") or ln.startswith("INFO deskdive:"):
                    continue
                if " [voice] " in ln:
                    return "🎤 " + ln.split(" [voice] ", 1)[1].strip()
                if " [action] " in ln:
                    return "▸ " + ln.split(" [action] ", 1)[1].strip()
                if ln.startswith("INFO "):
                    continue
                return ln
        except OSError:
            pass
        return ""

    def stop_agent(self) -> bool:
        pid = self.agent_pid()
        if pid is None:
            try:
                self.agent_pid_path.unlink(missing_ok=True)
            except OSError:
                pass
            return False
        try:
            os.kill(pid, signal.SIGTERM)
        except ProcessLookupError:
            pass
        except OSError:
            return False
        deadline = time.monotonic() + 2.5
        while time.monotonic() < deadline:
            if not self._pid_is_deskdive_agent(pid):
                break
            time.sleep(0.08)
        if self._pid_is_deskdive_agent(pid):
            try:
                os.kill(pid, signal.SIGKILL)
            except OSError:
                pass
        try:
            self.agent_pid_path.unlink(missing_ok=True)
        except OSError:
            pass
        return True

    def start_agent(self) -> tuple[bool, str]:
        if not self.is_provider_ready(self.active_provider):
            return False, "Active provider API key missing"
        self.save_all()
        self.stop_agent()

        binary = find_deskdive_binary()
        speech = self.active_speech_mode()
        cmd = [
            binary,
            "--config",
            str(self.toml_path),
            "--screen",
            self.capture_screen,
            "--status-hud" if self.status_hud else "--no-status-hud",
            "run",
            "--daemon",
        ]
        if speech == "disabled":
            cmd.append("--text-only")

        env = detect_display_env()
        env.setdefault("RUST_LOG", "deskdive::voice=info,deskdive=warn")
        log_path = self.agent_log_path
        try:
            log_fh = open(log_path, "wb")
            os.chmod(log_path, 0o600)
        except OSError as exc:
            return False, str(exc)

        try:
            proc = subprocess.Popen(
                cmd,
                stdin=subprocess.DEVNULL,
                stdout=log_fh,
                stderr=subprocess.STDOUT,
                start_new_session=True,
                env=env,
            )
        except OSError as exc:
            log_fh.close()
            return False, str(exc)
        finally:
            log_fh.close()

        try:
            _atomic_write_text(self.agent_pid_path, f"{proc.pid}\n", mode=0o600)
        except OSError:
            pass

        time.sleep(0.7)
        if proc.poll() is not None:
            err = self.agent_last_status() or f"exited with code {proc.returncode}"
            try:
                self.agent_pid_path.unlink(missing_ok=True)
            except OSError:
                pass
            return False, err
        return True, speech

    def summary_dict(self) -> dict:
        """Redacted snapshot safe for Web UI JSON responses (never contains full keys)."""
        items = []
        for p in PROVIDERS:
            s = self.providers[p.id]
            items.append(
                {
                    "id": p.id,
                    "name": p.name,
                    "adapter": p.adapter,
                    "env_var": p.env_var,
                    "key_present": self.is_provider_ready(p.id),
                    "key_masked": self.masked_key(p.id) if p.env_var else "",
                    "key_hint": p.key_hint,
                    "key_url": p.key_url,
                    "model": s.model,
                    "model_presets": list(p.model_presets),
                    "endpoint": s.endpoint,
                    "default_endpoint": p.default_endpoint,
                    "supports_thinking": p.supports_thinking,
                    "thinking": s.thinking,
                    "supports_voice": p.supports_voice,
                    "voice": s.voice,
                    "requires_endpoint": p.requires_endpoint,
                    "active": (p.id == self.active_provider),
                }
            )
        return {
            "active_provider": self.active_provider,
            "lang": self.lang,
            "capture_screen": self.capture_screen,
            "status_hud": self.status_hud,
            "speech_mode": self.active_speech_mode(),
            "agent_running": self.is_agent_running(),
            "agent_status": self.agent_last_status(),
            "env_path": str(self.env_path),
            "toml_path": str(self.toml_path),
            "providers": items,
        }
