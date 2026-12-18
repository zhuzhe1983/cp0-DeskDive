# Application Store Publish Record — DeskDive

**[DeskDive · 商店首发 PR #1764](https://github.com/CardputerZero/packages/pull/1764) 已通过安装包与全库元数据自动校验（0 错误、0 警告）。** 按新应用首发政策等待真机演示视频和维护者审核，商店尚未上架。首发分享码为 `DIVE`，后续更新请沿用。

Portal: <https://dev.cardputer.cc/#/upload>

## Package

- Debian package path: `dist/deskdive_0.3.0-m5stack1_arm64.deb` (4,208,372 bytes / 4.0 MB)
- Package: `deskdive`
- Complete Debian version (including revision): `0.3.0-m5stack1`
- Package SHA-256: `7a64992ff5161563cf7c9397bb85541e6e7efa6ebc442b87e0e4540d0e59ad12`
- Native Rust binary SHA-256 (`/usr/bin/deskdive`): `1197f9185b1c1587b473a36bfd28f15dc513c9527492d810cdbc69975dd81317`
- GUI wrapper SHA-256 (`/usr/share/APPLaunch/bin/deskdive-gui`): `ddf574eae342eaa548ce0c8db29796623c4f15766fa6292c3bd3beba06f1d106`
- Architecture: `arm64`
- Maintainer: `Zhu Zhe <1917345+zhuzhe1983@users.noreply.github.com>`
- APPLaunch desktop path: `/usr/share/APPLaunch/applications/deskdive.desktop`
- Entry executable: `/usr/share/APPLaunch/bin/deskdive-gui`
- Files: 22 regular files under `/usr/bin/deskdive`, `/usr/share/APPLaunch/**`, and `/usr/share/doc/deskdive/**` (1 ARM64 ELF binary, zero root services)

## Source and Ownership

- Public source repository: <https://github.com/zhuzhe1983/cp0-DeskDive>
- Upstream project: <https://github.com/lymvista/DeskDive> (`v0.3.0`, `MIT OR Apache-2.0`)
- Source commit / integration branch: `4adf60f1c0a9c658d990673bb2f913e95f07c3d8` (`main`)
- Buffer release asset: [deskdive_0.3.0-m5stack1_arm64.deb](https://github.com/zhuzhe1983/packages/releases/download/czdev-buffer/deskdive_0.3.0-m5stack1_arm64.deb) (asset ID `901358423`, size 4,205,840 bytes, GitHub digest `sha256:dab7478309e4b0f17a615964a493f580a1dfbc83d53e3ab3691c35663152980f`)
- Expected GitHub uploader/owner: `zhuzhe1983`
- Hide uploader email: `true` (GitHub noreply address used in Debian control, git commits, and release manifest)

## Listing

- Application name: `DeskDive`
- One-line summary: `Native Rust AI desktop agent with guided LLM API key setup & MCP server.`
- Categories: `AI`, `Development`
- Author: `Zhu Zhe` (`zhuzhe1983`)
- License: `MIT OR Apache-2.0` (packaged at `/usr/share/doc/deskdive/copyright`, `LICENSE-MIT`, `LICENSE-APACHE`, `NOTICE`, and `THIRD_PARTY_LICENSES/`)
- Four-character share code: `DIVE` (verified unique across all 416 packages in `CardputerZero/packages:main`)
- Seven explicit permission booleans: `camera=false`, `microphone=true`, `imu=false`, `network=true`, `additional_hardware=false`, `background_service=false`, `external_display=true`
- Locales: English (default), Simplified Chinese (`zh-CN`), Japanese (`ja`) — both store listing metadata and in-app 320×170 UI support all three languages.

## Assets

- 256 × 256 source icon: `share/images/deskdive.png` (SHA-256 `9327b528cfb4101827a0d3abdb41a0d73c6395736ff63d2aaaa42af73f8d4230`)
- Icon packaged in `.deb`: `/usr/share/APPLaunch/share/images/deskdive.png` (identical SHA-256)
- Screenshots (all 5 are clean 320 × 170 native `/dev/fb0` captures from real CardputerZero running `deskdive 0.3.0-m5stack1`, checked free of private IPs and real credentials):
  1. `store/screenshots/01-wizard-provider.png` (`121c8ea300891371e14ad48ba2cee08eee85e589a7fefe6f6423de385bf64f28`) — Guided Setup Wizard Step 1/3 (Choose LLM Provider)
  2. `store/screenshots/02-wizard-key.png` (`080de128bbf6b9b25c362c6f04bfa9da54061e4d4a92ad3987aa700557f5918e`) — Guided Setup Wizard Step 2/3 (Configure API Key via QR Web or Keyboard)
  3. `store/screenshots/03-verify-doctor.png` (`efd27e11a1500e752d6fa5881c259c547c429f3dde5478a37c1160c3ccf41678`) — Guided Setup Wizard Step 3/3 (Live `deskdive doctor` verification)
  4. `store/screenshots/04-home-ready.png` (`310cdfc1820d6b53ac2fffa45fc4e8f034735d03ea874c51ef4cc73397d5aa31`) — DeskDive Home Hub (`READY` status with synthetic masked test key)
  5. `store/screenshots/05-mcp-config.png` (`522e0a42a479d3f2a89374aa8ca752b78502025f9186d9254efcd65f470addfb`) — MCP Stdio Config viewer (`deskdive mcp --print-config`)

## Device Delivery

- Target device: CardputerZero Debian GNU/Linux 13 (trixie) `aarch64` (`192.168.199.179`, GLIBC 2.41, `/dev/fb0` `panel-mipi-dbid` 320×170 RGB565, `/dev/input/event3` `tca8418c`)
- Timestamped backup paths on device: `/home/pi/backups/deskdive-20261218-171351`, `/home/pi/backups/deskdive-20261218-172124`, `/home/pi/backups/deskdive-20261218-173412`, `/home/pi/backups/deskdive-20261218-200152`, `/home/pi/backups/deskdive-20261218-200754`, `/home/pi/backups/deskdive-20261218-200927`, `/home/pi/backups/deskdive-20261218-215858`, `/home/pi/backups/deskdive-20261218-222110`
- Previous installed version: `0.3.0-m5stack1` (initial build)
- Verified installed version and checksums: `0.3.0-m5stack1`, `/usr/bin/deskdive` SHA-256 `1197f9185b1c1587b473a36bfd28f15dc513c9527492d810cdbc69975dd81317`, `/usr/share/APPLaunch/bin/deskdive-gui` SHA-256 `ddf574eae342eaa548ce0c8db29796623c4f15766fa6292c3bd3beba06f1d106`
- APPLaunch service scope / process UID / active state: `user` / UID `1000` (`pi`) / `active`
- Real-device verification:
  - Launched directly from `APPLaunch` carousel (with DeskDive icon verified).
  - Verified 3-step Guided LLM Key Setup Wizard on first run.
  - Verified real `/dev/fb0` QR code decoding (`CIDetectorTypeQRCode`) and live LAN HTTP setup portal saving to `~/.config/deskdive/env` (`0600`) & `~/.config/deskdive/config.toml` (`0600`) with instant LCD confirmation.
  - Verified on-device keyboard entry with CardputerZero TCA8418 symbol keycodes (`-`, `_`, Shift, Backspace, Tab show/mask toggle).
  - Verified progressive two-stage `deskdive doctor --json` (fast key/routing/endpoint/audio checks + full Wayland/XWayland X11 capture & input injection diagnostics).
  - Verified trilingual UI switching (`English`, `日本語`, `简体中文`) with regional Noto CJK SC/JP & DejaVu Sans & JetBrains Mono rendering (zero missing glyphs).
  - Verified dual-screen capture target selector (`--screen mini|ext|both`, GUI Home setting, Web Setup): verified `mini` (320×170 `/dev/fb0`), `ext` (320×240 Wayland `grim`), and `both` (320×414 vertical clamshell composite) via both MCP `desktop_observe` and live OpenAI `gpt-4o-mini` vision.
  - Verified compact DeskDive top status-bar HUD pill on both screens simultaneously (`/dev/fb0` mini status bar center `x=106..196, y=2..18` and Wayland `zwlr_layer_shell_v1` `Layer::Overlay` `exclusive_zone=-1` `104×18` centered at `y=3..21` above fullscreen Prokuon), with verified capture exclusion and 100% clean pixel restoration on exit.
  - Verified live PipeWire voice listening (`pw-cat --record` 16kHz from ES8389 mic with 280ms ADC wake-up transient skip, OpenAI `gpt-4o-mini-transcribe` STT, `deskdive run --daemon` with SIGTERM graceful cleanup, and GUI/Web start-stop switch showing live orange `DD VOICE` status-bar pill).
  - Verified short `Esc` back navigation and long `Esc` clean exit back to `APPLaunch` with zero lingering processes.

## Preflight

- [x] `.deb` exists and can be parsed.
- [x] Control fields contain Package, Version, Architecture, and Maintainer.
- [x] Architecture is `arm64` with one verified AArch64 ELF binary (`/usr/bin/deskdive`).
- [x] APPLaunch `.desktop`, executable wrapper, and 256×256 PNG icon exist inside the package.
- [x] Package name, display name, and share code (`DIVE`) verified unique against `CardputerZero/packages:main`.
- [x] Listing copy, locales, categories, and all seven explicit permission booleans reviewed.
- [x] 5 clean 320 × 170 real-device PNG screenshots verified.
- [x] Filename and control version agree (`deskdive_0.3.0-m5stack1_arm64.deb`).
- [x] Local `prepublish_check.py`, `install_path_policy.py`, and `store_meta_policy.py` passed with 0 errors and 0 warnings.
- [x] Real-device deployment, backup, `APPLaunch.service`, checksums, and framebuffer launch/exit verified.
- [x] No credentials, tokens, or private IPs are embedded in the package or store screenshots.
- [x] User explicitly authorized publication to `https://dev.cardputer.cc/`.

## Submission Result

- Status: `PR created & CI validation passed — awaiting physical-device video & maintainer review`
- Submitted at: `2026-12-18T09:39:13+00:00`
- Submission type: New app (first release)
- PR route: Contributor fork (`zhuzhe1983:publish/deskdive-0.3.0-m5stack1-1797586746`, commit `74beec0f8b838408ede2090406bbd51a5cb361d3`) -> `CardputerZero/packages:main`
- Pull request URL: <https://github.com/CardputerZero/packages/pull/1764>
- Actions URL: <https://github.com/CardputerZero/packages/actions/runs/50268287131/job/155043824400>
- Validation report: **✅ Package Validation Passed** (0 blocking errors, 0 advisory warnings; 22 files, 1 arm64 ELF binary, 3.9 MB download / 13.2 MB installed, SHA-256 verified)
- Metadata `published_at` / `updated_at`: `2026-12-18T09:39:13+00:00` (submission timestamp; update after merge/deployment if adjusted)

## Review Evidence

1. **Pending physical-device demo video.** 请在真机上从 APPLaunch 打开 `DeskDive`，演示 3 步 LLM Key 配置向导（选择模型 -> 扫码/键盘配置界面 -> 环境校验或主界面切换），最后长按 `Esc` 退出回到 APPLaunch，并将手机拍摄的简短视频发到 [PR #1764 评论区](https://github.com/CardputerZero/packages/pull/1764#issuecomment-new)。
2. **Pending maintainer review & merge.** TODO record video comment URL, merge commit/time, and live global/China catalog verification after approval.
