# SayIt Linux (说吧! Linux)

SayIt Linux is a Linux-focused fork of the open-source desktop voice tool [SayIt](https://github.com/henjicc/say-it), based on upstream **v2.2.12** and licensed under **GPL-3.0-only**.

- This repository: <https://github.com/FEAKEuser/say-it-linux>
- Upstream repository: <https://github.com/henjicc/say-it>
- License: GNU GPL v3.0 (see [LICENSE](LICENSE)).

## Relationship to upstream

- Upstream supports Windows and macOS and does not plan to support Linux. This fork is maintained independently for Linux and no longer targets upstream merges.
- All Windows and macOS platform implementations, build scripts, packaging configs and CI jobs have been removed; only Linux (KDE Wayland first, X11 and xdg-desktop-portal fallbacks) is supported.
- Shared business logic, model catalog, plugin protocol and UI from upstream v2.2.12 are retained, with Linux-native integrations added (KGlobalAccel/KWin fake input, wlroots layer-shell native overlays, AT-SPI, PipeWire/PulseAudio, portals).
- The app identifier remains `com.henjicc.sayit` so the data directory (`~/.local/share/com.henjicc.sayit`) and existing settings/models remain compatible.

## Supported features

- Dictation with online providers and local `transcribe.cpp` (Vulkan/CPU) ASR; type-to-type text injection (default, no clipboard) or clipboard paste; selection rewrite and last-dictation editing.
- Local polishing via `sayit-llm` with automatic Vulkan detection on x86_64 Linux (`SAYIT_LLM_VULKAN=0/1` to override).
- Screen-aware assistant with KWin/wlroots/portal capture and built-in PP-OCR.
- Native Wayland overlays via `overlay-linux` (`wlr-layer-shell`) with WebView fallback.
- Global shortcuts via KGlobalAccel (default `Ctrl + Shift + Space`), portal RemoteDesktop on other Wayland compositors, and Tauri global shortcuts on X11.
- System audio capture via PipeWire (`pw-cat`) or PulseAudio (`parec`/`pactl`), mute via `wpctl`/`pactl`, microphone via cpal/ALSA.
- Live subtitles, subtitle editing/transcription, OBS browser source output and local model tooling.

## Feature gaps and reasons

| Feature | Status | Reason |
| --- | --- | --- |
| Built-in AI IME (Shuimu/TSF candidate bar) | Removed | Windows-only TSF host/installer; no equivalent Linux system IME shell. |
| Apple Speech, macOS Vision OCR, Windows system OCR | Removed | Platform system APIs removed; Linux uses built-in PP-OCR and online/local ASR. |
| In-app auto-updater | Unavailable | Upstream manifests require upstream signing key and mirrors; download releases manually from GitHub. |
| Spout2 subtitle output | Unavailable (no-op) | Windows-only; use OBS browser source or native subtitle overlay on Linux. |
| Final-draft observation | Unavailable | Reading the text field works (AT-SPI `Text` is available on Wayland), but confirming a send needs global Return/click events: AT-SPI `DeviceEventListener` is documented as unsupported on Wayland and the core Wayland protocol delivers no global input to apps, so only a "field cleared" heuristic remains, not implemented. |
| System window materials (vibrancy/acrylic/Mica) | Unavailable | Not available on Linux; native overlays use software-drawn rounded surfaces. |
| Windows/macOS shortcuts (CapsLock dictation, Fn, Quartz filters) | N/A | CapsLock is a system lock on Linux; default is `Ctrl + Shift + Space`. |

Known Linux boundaries: KDE Wayland is tested; GNOME/portal paths are implemented but not fully verified on a GNOME session; X11 fallback is implemented but untested in an isolated X11 session; aarch64 build paths are kept but not cross-built/verified; overlays need `wlr-layer-shell` (KWin works) and fall back to WebView otherwise; monitor hotplug/scale changes require restart; mouse gestures and rapid-click detection are X11-only because Wayland never delivers global input to apps (AT-SPI `DeviceEventListener` is unsupported on Wayland, and KWin's `effects.mouseChanged` is visible only inside compositor effects, which have no D-Bus channel) — on Wayland map a mouse button to a shortcut and use the global hotkey instead; external audio tools (`pw-cat`/`pactl`/`parec`/`wpctl`) are required for system audio/mute; no AppImage is produced.

## Build

Requirements: Node.js 22+, stable Rust, Tauri 2 Linux dependencies, optional Vulkan toolchain for local GPU inference.

Fedora:

```bash
sudo dnf install -y webkit2gtk4.1-devel gtk3-devel libappindicator-gtk3-devel \
  librsvg2-devel alsa-lib-devel opus-devel vulkan-loader-devel glslc spirv-headers-devel \
  rpm-build patchelf
npm ci
npm run tauri:dev
```

Ubuntu / Debian:

```bash
sudo apt-get install -y libwebkit2gtk-4.1-dev libgtk-3-dev libayatana-appindicator3-dev \
  librsvg2-dev libasound2-dev libopus-dev libvulkan-dev glslc spirv-headers \
  rpm patchelf
npm ci
npm run tauri:dev
```

Build RPM/DEB packages:

```bash
npm run tauri:build -- --bundles rpm,deb
# outputs: src-tauri/target/release/bundle/{rpm,deb}/
```

## Credits

Thanks to upstream author [痕继痕迹](https://github.com/henjicc) and contributors. All Linux modifications remain GPL-3.0-only.
