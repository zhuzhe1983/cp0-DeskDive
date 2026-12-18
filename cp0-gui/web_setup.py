"""Ephemeral LAN Web Setup server for pasting LLM API keys into DeskDive.

Starts ONLY while the user opens the QR / Web Setup screen and shuts down
immediately when leaving the screen or exiting the app. Protected by a random
per-session 6-character PIN token.
"""
from __future__ import annotations

import html
import json
import secrets
import threading
from http import HTTPStatus
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from typing import Callable
from urllib.parse import parse_qs, urlparse

from config_store import DeskDiveStore, PROVIDER_MAP, detect_lan_ips

_PIN_ALPHABET = "ABCDEFGHJKLMNPQRSTUVWXYZ23456789"


def _make_pin(length: int = 6) -> str:
    return "".join(secrets.choice(_PIN_ALPHABET) for _ in range(length))


_HTML_TEMPLATE = """<!doctype html>
<html lang="zh-CN">
<head>
<meta charset="utf-8">
<meta name="viewport" content="width=device-width,initial-scale=1">
<title>DeskDive · CardputerZero LLM Setup</title>
<style>
  :root {
    --bg: #111214; --card: #1b1e24; --line: #2d333f;
    --ink: #f2f4f8; --muted: #98a2b3; --accent: #d94e28;
    --accent2: #f06a42; --ok: #3ad17a; --warn: #f5b742; --err: #f26363;
  }
  * { box-sizing: border-box; }
  body {
    margin: 0; padding: 18px 14px 40px;
    background: var(--bg); color: var(--ink);
    font-family: -apple-system, BlinkMacSystemFont, "Segoe UI", "Noto Sans CJK SC", sans-serif;
    line-height: 1.5;
  }
  .wrap { max-width: 560px; margin: 0 auto; }
  .head {
    display: flex; align-items: center; justify-content: space-between;
    gap: 10px; margin-bottom: 14px;
  }
  .brand { display: flex; align-items: center; gap: 10px; }
  .logo {
    width: 34px; height: 34px; border-radius: 8px;
    background: #1b1e24; border: 1px solid var(--line);
    display: grid; place-items: center;
  }
  .title { font-size: 18px; font-weight: 700; letter-spacing: .2px; }
  .sub { font-size: 12px; color: var(--muted); }
  .lang-btn {
    background: var(--card); color: var(--ink); border: 1px solid var(--line);
    border-radius: 8px; padding: 6px 10px; font-size: 12px; cursor: pointer;
  }
  .card {
    background: var(--card); border: 1px solid var(--line);
    border-radius: 12px; padding: 14px; margin-bottom: 12px;
  }
  .grid {
    display: grid; grid-template-columns: repeat(2, minmax(0, 1fr)); gap: 8px;
  }
  .pbtn {
    text-align: left; background: #14171c; color: var(--ink);
    border: 1px solid var(--line); border-radius: 10px; padding: 10px;
    cursor: pointer; transition: border-color .15s, background .15s;
  }
  .pbtn.sel { border-color: var(--accent); background: #241915; }
  .pname { font-weight: 700; font-size: 14px; display: flex; justify-content: space-between; align-items: center; }
  .pmeta { font-size: 11px; color: var(--muted); margin-top: 3px; word-break: break-all; }
  .badge {
    font-size: 10px; padding: 2px 6px; border-radius: 999px; font-weight: 700;
  }
  .b-ok { background: rgba(58,209,122,.16); color: var(--ok); }
  .b-warn { background: rgba(245,183,66,.16); color: var(--warn); }
  label { display: block; font-size: 12px; color: var(--muted); margin: 10px 0 4px; }
  input[type=text], input[type=password], select {
    width: 100%; background: #101216; color: var(--ink);
    border: 1px solid var(--line); border-radius: 8px; padding: 10px 11px;
    font-size: 14px; font-family: ui-monospace, SFMono-Regular, Menlo, monospace;
  }
  input:focus { outline: none; border-color: var(--accent); }
  .row { display: flex; gap: 8px; align-items: center; margin-top: 10px; flex-wrap: wrap; }
  .btn {
    flex: 1; min-width: 120px; border: 0; border-radius: 9px; padding: 11px 14px;
    font-weight: 700; font-size: 14px; cursor: pointer;
  }
  .btn-primary { background: var(--accent); color: #fff; }
  .btn-primary:hover { background: var(--accent2); }
  .btn-sec { background: #262b34; color: var(--ink); border: 1px solid var(--line); }
  .btn-danger { background: #361b1d; color: var(--err); border: 1px solid #592629; flex: 0 0 auto; }
  .chk { display: flex; align-items: center; gap: 8px; font-size: 13px; margin-top: 10px; }
  .hint { font-size: 12px; color: var(--muted); margin-top: 6px; }
  .hint a { color: var(--accent2); text-decoration: none; }
  .status {
    margin-top: 10px; padding: 10px 12px; border-radius: 8px; font-size: 13px;
    display: none;
  }
  .status.ok { display: block; background: rgba(58,209,122,.14); border: 1px solid rgba(58,209,122,.35); color: var(--ok); }
  .status.err { display: block; background: rgba(242,99,99,.14); border: 1px solid rgba(242,99,99,.35); color: var(--err); }
  .checks { font-family: ui-monospace, SFMono-Regular, Menlo, monospace; font-size: 12px; margin-top: 8px; }
  .ck { padding: 4px 0; border-bottom: 1px solid rgba(255,255,255,.06); display: flex; gap: 8px; }
  .ck-ok { color: var(--ok); } .ck-bad { color: var(--warn); }
</style>
</head>
<body>
<div class="wrap">
  <div class="head">
    <div class="brand">
      <div class="logo">
        <svg viewBox="0 0 32 32" width="22" height="22">
          <polygon points="4,17 17,4 25,28 14,20" fill="#d94e28"/>
          <polygon points="17,4 25,28 14,20" fill="#b43918"/>
        </svg>
      </div>
      <div>
        <div class="title">DeskDive · CardputerZero</div>
        <div class="sub" id="sub">Configure LLM API Keys &amp; Routing</div>
      </div>
    </div>
    <button class="lang-btn" id="langBtn" onclick="toggleLang()">中文 / EN</button>
  </div>

  <div class="card">
    <div style="font-size:13px;font-weight:700;margin-bottom:8px" id="step1Lbl">1. Choose LLM Provider</div>
    <div class="grid" id="provGrid"></div>
  </div>

  <div class="card" id="formCard">
    <div style="font-size:13px;font-weight:700" id="step2Lbl">2. API Key &amp; Model Settings</div>
    <div id="keyBlock">
      <label id="keyLbl" for="apiKey">API Key</label>
      <input id="apiKey" type="password" autocomplete="off" spellcheck="false" placeholder="sk-...">
      <div class="hint" id="keyMeta"></div>
    </div>
    <label id="modelLbl" for="modelInput">Model</label>
    <input id="modelInput" type="text" autocomplete="off" spellcheck="false">
    <div class="hint" id="presetLinks"></div>

    <label id="epLbl" for="epInput">Endpoint URL</label>
    <input id="epInput" type="text" autocomplete="off" spellcheck="false">

    <label class="chk" id="thinkWrap" style="display:none">
      <input id="thinkChk" type="checkbox"> <span id="thinkTxt">Enable Low Thinking Mode</span>
    </label>
    <label class="chk" id="voiceWrap" style="display:none">
      <input id="voiceChk" type="checkbox"> <span id="voiceTxt">Enable Live Voice Audio</span>
    </label>
    <label class="chk">
      <input id="actChk" type="checkbox" checked> <span id="actTxt">Set as active DeskDive brain</span>
    </label>

    <label id="scrLbl" for="screenSel">Capture Screen (CardputerZero)</label>
    <select id="screenSel">
      <option value="both" id="optBoth">Both Screens (Ext + Mini)</option>
      <option value="mini" id="optMini">Mini LCD Only (320x170)</option>
      <option value="ext" id="optExt">Extension Screen Only</option>
    </select>
    <label class="chk">
      <input id="hudChk" type="checkbox" checked> <span id="hudTxt">Show DeskDive pill in top status bar</span>
    </label>

    <div class="row">
      <button class="btn btn-primary" id="saveBtn" onclick="saveConfig()">Save to CardputerZero</button>
      <button class="btn btn-sec" id="agentBtn" onclick="toggleAgent()">Start Voice Listening</button>
      <button class="btn btn-sec" id="docBtn" onclick="runDoctor()">Run Doctor</button>
      <button class="btn btn-danger" id="clrBtn" onclick="clearKey()" style="display:none">Clear Key</button>
    </div>
    <div class="status" id="statusBox"></div>
  </div>

  <div class="card" id="docCard" style="display:none">
    <div style="font-size:13px;font-weight:700" id="docTitle">deskdive doctor</div>
    <div class="checks" id="docList"></div>
  </div>
</div>

<script>
const TOKEN = __TOKEN_JSON__;
const INITIAL_PROVIDER = __INIT_PROVIDER_JSON__;
let state = null;
let selectedId = INITIAL_PROVIDER;
let uiLang = __INIT_LANG_JSON__;

const I18N = {
  "zh-CN": {
    sub: "安全写入 ~/.config/deskdive/env (0600)",
    step1: "1. 选择 LLM 模型服务商",
    step2: "2. 填写 API Key 与模型参数",
    model: "模型名称 (Model)",
    ep: "接口地址 (Endpoint URL)",
    think: "开启低档深度思考 (thinking = true)",
    voice: "开启语音输入 (OpenAI STT / Gemini Live)",
    act: "设为当前默认主力模型",
    scr: "截屏发送目标 (CardputerZero 双屏)",
    optBoth: "双屏一起发（扩展屏 + 小屏幕）",
    optMini: "仅发内置小屏幕 (320×170)",
    optExt: "仅发扩展屏 (Prokuon / Wayland)",
    hud: "操作时在屏幕状态栏中间显示 DeskDive 状态栏",
    save: "保存到 CardputerZero",
    startAgent: "启动语音监听",
    stopAgent: "停止语音监听 (运行中)",
    agentStarted: "DeskDive 语音监听已启动！状态栏已亮起橙灯。",
    agentStopped: "DeskDive 语音监听已停止。",
    doc: "运行环境诊断",
    clr: "清除 Key",
    ready: "已配",
    empty: "待配Key",
    local: "免密",
    saved: "已保存到 CardputerZero！设备屏幕已同步刷新。",
    cleared: "已清除该服务商的 API Key。",
    leaveBlank: "留空则保留已保存的 Key",
    getKey: "获取 Key：",
    presets: "常用模型：",
    checking: "正在运行 deskdive doctor...",
  },
  "en": {
    sub: "Saved locally to ~/.config/deskdive/env (0600)",
    step1: "1. Choose LLM Provider",
    step2: "2. API Key & Model Settings",
    model: "Model Name",
    ep: "Endpoint URL",
    think: "Enable Low Thinking Mode",
    voice: "Enable Voice Input (OpenAI STT / Gemini Live)",
    act: "Set as active default brain",
    scr: "Capture Screen Target (CardputerZero)",
    optBoth: "Both Screens (Extension + Mini LCD)",
    optMini: "Mini LCD Only (320x170)",
    optExt: "Extension Screen Only",
    hud: "Show DeskDive status pill in top status bar",
    save: "Save to CardputerZero",
    startAgent: "Start Voice Listening",
    stopAgent: "Stop Listening (LIVE)",
    agentStarted: "DeskDive voice listening started!",
    agentStopped: "DeskDive listener stopped.",
    doc: "Run Doctor",
    clr: "Clear Key",
    ready: "READY",
    empty: "KEY?",
    local: "LOCAL",
    saved: "Saved to CardputerZero! LCD updated.",
    cleared: "Cleared stored API key.",
    leaveBlank: "Leave blank to keep existing key",
    getKey: "Get API key: ",
    presets: "Presets: ",
    checking: "Running deskdive doctor...",
  }
};

function t(k) { return (I18N[uiLang] || I18N["en"])[k] || k; }

function toggleLang() {
  uiLang = (uiLang === "zh-CN") ? "en" : "zh-CN";
  applyText();
  if (state) render();
}

function applyText() {
  document.getElementById("sub").textContent = t("sub");
  document.getElementById("step1Lbl").textContent = t("step1");
  document.getElementById("step2Lbl").textContent = t("step2");
  document.getElementById("modelLbl").textContent = t("model");
  document.getElementById("epLbl").textContent = t("ep");
  document.getElementById("thinkTxt").textContent = t("think");
  document.getElementById("voiceTxt").textContent = t("voice");
  document.getElementById("actTxt").textContent = t("act");
  document.getElementById("scrLbl").textContent = t("scr");
  document.getElementById("optBoth").textContent = t("optBoth");
  document.getElementById("optMini").textContent = t("optMini");
  document.getElementById("optExt").textContent = t("optExt");
  document.getElementById("hudTxt").textContent = t("hud");
  document.getElementById("saveBtn").textContent = t("save");
  document.getElementById("docBtn").textContent = t("doc");
  document.getElementById("clrBtn").textContent = t("clr");
}

async function api(path, opts) {
  const res = await fetch(path + (path.includes("?") ? "&" : "?") + "t=" + encodeURIComponent(TOKEN), opts);
  const data = await res.json();
  if (!res.ok) throw new Error(data.error || ("HTTP " + res.status));
  return data;
}

async function loadState() {
  state = await api("/api/status");
  if (!selectedId) selectedId = state.active_provider || "deepseek";
  applyText();
  render();
}

function selectProvider(id) {
  selectedId = id;
  document.getElementById("apiKey").value = "";
  hideStatus();
  render();
}

function render() {
  const grid = document.getElementById("provGrid");
  grid.innerHTML = "";
  for (const p of state.providers) {
    const btn = document.createElement("button");
    btn.className = "pbtn" + (p.id === selectedId ? " sel" : "");
    btn.onclick = () => selectProvider(p.id);
    const badgeCls = p.key_present ? "b-ok" : "b-warn";
    const badgeTxt = !p.env_var ? (p.key_present ? t("ready") : t("local")) : (p.key_present ? t("ready") : t("empty"));
    const dot = p.active ? "● " : "";
    btn.innerHTML = `<div class="pname"><span>${dot}${p.name}</span><span class="badge ${badgeCls}">${badgeTxt}</span></div>`
      + `<div class="pmeta">${p.model}${p.key_masked ? " · " + p.key_masked : ""}</div>`;
    grid.appendChild(btn);
  }
  const cur = state.providers.find(x => x.id === selectedId) || state.providers[0];
  document.getElementById("keyBlock").style.display = cur.env_var ? "block" : "none";
  document.getElementById("keyLbl").textContent = cur.env_var ? `${cur.env_var} (${cur.name})` : "";
  const keyInput = document.getElementById("apiKey");
  keyInput.placeholder = cur.key_present ? `${cur.key_masked} (${t("leaveBlank")})` : cur.key_hint;
  document.getElementById("keyMeta").innerHTML = cur.env_var
    ? `${t("getKey")}<a href="${cur.key_url}" target="_blank" rel="noreferrer">${cur.key_url}</a>` : "";
  document.getElementById("modelInput").value = cur.model;
  document.getElementById("epInput").value = cur.endpoint;
  document.getElementById("thinkWrap").style.display = cur.supports_thinking ? "flex" : "none";
  document.getElementById("thinkChk").checked = !!cur.thinking;
  document.getElementById("voiceWrap").style.display = cur.supports_voice ? "flex" : "none";
  document.getElementById("voiceChk").checked = !!cur.voice;
  document.getElementById("clrBtn").style.display = (cur.env_var && cur.key_present) ? "inline-block" : "none";
  document.getElementById("screenSel").value = state.capture_screen || "both";
  document.getElementById("hudChk").checked = state.status_hud !== false;
  const ab = document.getElementById("agentBtn");
  ab.textContent = state.agent_running ? t("stopAgent") : t("startAgent");
  ab.style.borderColor = state.agent_running ? "var(--accent)" : "var(--line)";

  const pl = document.getElementById("presetLinks");
  pl.innerHTML = t("presets") + cur.model_presets.map(m =>
    `<a href="#" onclick="document.getElementById('modelInput').value='${m}';return false;" style="margin-right:8px">${m}</a>`
  ).join("");
}

function showStatus(msg, ok) {
  const box = document.getElementById("statusBox");
  box.textContent = msg;
  box.className = "status " + (ok ? "ok" : "err");
}
function hideStatus() {
  const box = document.getElementById("statusBox");
  box.className = "status";
}

async function saveConfig() {
  const cur = state.providers.find(x => x.id === selectedId);
  const body = {
    provider_id: selectedId,
    api_key: document.getElementById("apiKey").value,
    model: document.getElementById("modelInput").value,
    endpoint: document.getElementById("epInput").value,
    thinking: document.getElementById("thinkChk").checked,
    voice: document.getElementById("voiceChk").checked,
    activate: document.getElementById("actChk").checked,
    capture_screen: document.getElementById("screenSel").value,
    status_hud: document.getElementById("hudChk").checked,
  };
  try {
    state = await api("/api/save", {
      method: "POST",
      headers: { "Content-Type": "application/json" },
      body: JSON.stringify(body),
    });
    document.getElementById("apiKey").value = "";
    render();
    showStatus(t("saved"), true);
  } catch (e) {
    showStatus(e.message, false);
  }
}

async function clearKey() {
  try {
    state = await api("/api/clear", {
      method: "POST",
      headers: { "Content-Type": "application/json" },
      body: JSON.stringify({ provider_id: selectedId }),
    });
    render();
    showStatus(t("cleared"), true);
  } catch (e) {
    showStatus(e.message, false);
  }
}

async function toggleAgent() {
  const want = !(state && state.agent_running);
  try {
    state = await api("/api/agent", {
      method: "POST",
      headers: { "Content-Type": "application/json" },
      body: JSON.stringify({ action: want ? "start" : "stop" }),
    });
    render();
    showStatus(want ? t("agentStarted") : t("agentStopped"), true);
  } catch (e) {
    showStatus(e.message, false);
  }
}

async function runDoctor() {
  document.getElementById("docCard").style.display = "block";
  document.getElementById("docList").textContent = t("checking");
  try {
    const res = await api("/api/doctor", { method: "POST" });
    const list = document.getElementById("docList");
    list.innerHTML = "";
    for (const c of (res.checks || [])) {
      const div = document.createElement("div");
      div.className = "ck";
      div.innerHTML = `<span class="${c.ok ? "ck-ok" : "ck-bad"}">${c.ok ? "[OK]" : "[--]"}</span>`
        + `<span><strong>${c.name}</strong> ${c.detail}</span>`;
      list.appendChild(div);
    }
  } catch (e) {
    document.getElementById("docList").textContent = e.message;
  }
}

loadState();
</script>
</body>
</html>
"""

_PIN_GATE_HTML = """<!doctype html>
<html><head><meta charset="utf-8"><meta name="viewport" content="width=device-width,initial-scale=1">
<title>DeskDive Setup PIN</title>
<style>
  body { background:#111214; color:#f2f4f8; font-family:system-ui,sans-serif; display:grid; place-items:center; min-height:90vh; margin:0; }
  form { background:#1b1e24; border:1px solid #2d333f; border-radius:12px; padding:22px; width:min(340px,92vw); }
  input { width:100%; box-sizing:border-box; padding:11px; border-radius:8px; border:1px solid #2d333f; background:#101216; color:#fff; font-size:18px; letter-spacing:4px; text-transform:uppercase; text-align:center; }
  button { width:100%; margin-top:12px; padding:11px; border:0; border-radius:8px; background:#d94e28; color:#fff; font-weight:700; font-size:15px; cursor:pointer; }
</style></head>
<body><form method="GET" action="/">
  <h3 style="margin-top:0">DeskDive Setup PIN</h3>
  <p style="color:#98a2b3;font-size:13px">Enter the 6-character PIN shown on CardputerZero LCD:</p>
  <input name="t" maxlength="8" autofocus required placeholder="PIN">
  <button type="submit">Continue</button>
</form></body></html>
"""


class WebSetupServer:
    """Managed background HTTP server for LAN LLM key entry."""

    def __init__(
        self,
        store: DeskDiveStore,
        *,
        initial_provider: str = "deepseek",
        on_saved: Callable[[str], None] | None = None,
        preferred_port: int = 8766,
    ) -> None:
        self.store = store
        self.initial_provider = initial_provider if initial_provider in PROVIDER_MAP else store.active_provider
        self.on_saved = on_saved
        self.preferred_port = preferred_port
        self.pin = _make_pin(6)
        self.port = 0
        self.ips: list[str] = []
        self._httpd: ThreadingHTTPServer | None = None
        self._thread: threading.Thread | None = None
        self._lock = threading.Lock()
        self.last_saved_provider: str = ""

    @property
    def primary_ip(self) -> str:
        return self.ips[0] if self.ips else ""

    @property
    def url(self) -> str:
        if not self.primary_ip or not self.port:
            return ""
        return f"http://{self.primary_ip}:{self.port}/?t={self.pin}"

    @property
    def short_url(self) -> str:
        if not self.primary_ip or not self.port:
            return ""
        return f"http://{self.primary_ip}:{self.port}"

    def start(self) -> bool:
        if self._httpd is not None:
            return True
        self.ips = detect_lan_ips()
        parent = self

        class Handler(BaseHTTPRequestHandler):
            def log_message(self, format: str, *args: object) -> None:  # noqa: A002
                # Never log URLs containing ephemeral tokens or client traffic
                return

            def _token_ok(self) -> bool:
                parsed = urlparse(self.path)
                q = parse_qs(parsed.query)
                tok = (q.get("t") or [""])[0].strip().upper()
                return bool(tok) and secrets.compare_digest(tok, parent.pin)

            def _send_json(self, payload: dict, status: int = 200) -> None:
                raw = json.dumps(payload, ensure_ascii=False).encode("utf-8")
                self.send_response(status)
                self.send_header("Content-Type", "application/json; charset=utf-8")
                self.send_header("Cache-Control", "no-store")
                self.send_header("Content-Length", str(len(raw)))
                self.end_headers()
                self.wfile.write(raw)

            def _send_html(self, body: str, status: int = 200) -> None:
                raw = body.encode("utf-8")
                self.send_response(status)
                self.send_header("Content-Type", "text/html; charset=utf-8")
                self.send_header("Cache-Control", "no-store")
                self.send_header("Content-Length", str(len(raw)))
                self.end_headers()
                self.wfile.write(raw)

            def do_GET(self) -> None:  # noqa: N802
                parsed = urlparse(self.path)
                if parsed.path in ("/", "/index.html"):
                    if not self._token_ok():
                        self._send_html(_PIN_GATE_HTML, HTTPStatus.OK)
                        return
                    init_lang = "zh-CN" if parent.store.lang == "zh-CN" else "en"
                    page = (
                        _HTML_TEMPLATE.replace("__TOKEN_JSON__", json.dumps(parent.pin))
                        .replace("__INIT_PROVIDER_JSON__", json.dumps(parent.initial_provider))
                        .replace("__INIT_LANG_JSON__", json.dumps(init_lang))
                    )
                    self._send_html(page, HTTPStatus.OK)
                    return
                if parsed.path == "/api/status":
                    if not self._token_ok():
                        self._send_json({"error": "Invalid or missing PIN"}, HTTPStatus.UNAUTHORIZED)
                        return
                    with parent._lock:
                        self._send_json(parent.store.summary_dict())
                    return
                self._send_html(f"Not Found: {html.escape(parsed.path)}", HTTPStatus.NOT_FOUND)

            def do_POST(self) -> None:  # noqa: N802
                if not self._token_ok():
                    self._send_json({"error": "Invalid or missing PIN"}, HTTPStatus.UNAUTHORIZED)
                    return
                parsed = urlparse(self.path)
                length = min(65536, int(self.headers.get("Content-Length") or "0"))
                raw = self.rfile.read(length) if length > 0 else b"{}"
                try:
                    data = json.loads(raw.decode("utf-8") or "{}")
                except Exception:
                    self._send_json({"error": "Invalid JSON body"}, HTTPStatus.BAD_REQUEST)
                    return

                if parsed.path == "/api/save":
                    pid = str(data.get("provider_id") or "")
                    if pid not in PROVIDER_MAP:
                        self._send_json({"error": f"Unknown provider: {pid}"}, HTTPStatus.BAD_REQUEST)
                        return
                    try:
                        with parent._lock:
                            api_key = data.get("api_key")
                            api_key_str = str(api_key).strip() if api_key is not None else ""
                            parent.store.configure_provider(
                                pid,
                                api_key=(api_key_str if api_key_str else None),
                                model=str(data.get("model") or ""),
                                endpoint=str(data.get("endpoint") or ""),
                                thinking=bool(data.get("thinking", False)),
                                voice=bool(data.get("voice", True)),
                                activate=bool(data.get("activate", True)),
                            )
                            if "capture_screen" in data:
                                parent.store.set_capture_screen(str(data.get("capture_screen") or "both"))
                            if "status_hud" in data:
                                parent.store.set_status_hud(bool(data.get("status_hud", True)))
                            parent.last_saved_provider = pid
                            summary = parent.store.summary_dict()
                        if parent.on_saved:
                            parent.on_saved(pid)
                        self._send_json(summary)
                    except Exception as exc:
                        self._send_json({"error": str(exc)}, HTTPStatus.BAD_REQUEST)
                    return

                if parsed.path == "/api/clear":
                    pid = str(data.get("provider_id") or "")
                    if pid not in PROVIDER_MAP:
                        self._send_json({"error": f"Unknown provider: {pid}"}, HTTPStatus.BAD_REQUEST)
                        return
                    with parent._lock:
                        spec = PROVIDER_MAP[pid]
                        if spec.env_var:
                            parent.store.clear_key(spec.env_var)
                        parent.store.save_all()
                        summary = parent.store.summary_dict()
                    if parent.on_saved:
                        parent.on_saved(pid)
                    self._send_json(summary)
                    return

                if parsed.path == "/api/agent":
                    act = str(data.get("action") or "").strip().lower()
                    with parent._lock:
                        if act == "stop":
                            parent.store.stop_agent()
                            summary = parent.store.summary_dict()
                        else:
                            ok, err = parent.store.start_agent()
                            if not ok:
                                self._send_json({"error": err}, HTTPStatus.BAD_REQUEST)
                                return
                            summary = parent.store.summary_dict()
                    if parent.on_saved:
                        parent.on_saved(parent.store.active_provider)
                    self._send_json(summary)
                    return

                if parsed.path == "/api/doctor":
                    report = parent.store.run_doctor()
                    self._send_json(report)
                    return

                self._send_json({"error": "Not found"}, HTTPStatus.NOT_FOUND)

        class ReusableServer(ThreadingHTTPServer):
            allow_reuse_address = True
            daemon_threads = True

        for port in (self.preferred_port, 0):
            try:
                self._httpd = ReusableServer(("0.0.0.0", port), Handler)
                self.port = int(self._httpd.server_address[1])
                break
            except OSError:
                continue
        if self._httpd is None:
            return False

        self._thread = threading.Thread(
            target=self._httpd.serve_forever,
            kwargs={"poll_interval": 0.2},
            name="deskdive-web-setup",
            daemon=True,
        )
        self._thread.start()
        return True

    def stop(self) -> None:
        if self._httpd is not None:
            try:
                self._httpd.shutdown()
                self._httpd.server_close()
            except Exception:
                pass
            self._httpd = None
        self._thread = None
