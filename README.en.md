# SayIt Linux (说吧! Linux)

SayIt Linux is a Linux-focused fork of the open-source desktop voice tool [SayIt](https://github.com/henjicc/say-it), based on upstream **v2.2.12** and licensed under **GPL-3.0-only**.

- This repository: <https://github.com/FEAKEuser/say-it-linux>
- Upstream repository: <https://github.com/henjicc/say-it>
- License: GNU GPL v3.0 (see [LICENSE](LICENSE)).

## Relationship to upstream

- Upstream supports Windows and macOS and does not plan to support Linux. This fork is maintained independently for Linux. It has merged upstream v2.2.12 (tag `489b7a4e`) and the following 5 site/CI commits (through `3454db84`) via merge commit `a1366672`; upstream application changes will be synced as needed while Linux integration is maintained separately.
- All Windows and macOS build scripts, packaging configs, signing/notarization and CI jobs have been removed; only Linux (KDE Wayland first, X11 and xdg-desktop-portal fallbacks) is supported. The source tree still contains 154 `cfg(windows)` / `cfg(target_os = "macos")` branches and platform helpers, which were not cleaned up in this batch.
- Shared business logic, model catalog, plugin protocol and UI from upstream v2.2.12 are retained, with Linux-native integrations added (KGlobalAccel/KWin fake input, wlroots layer-shell native overlays, AT-SPI, PipeWire/PulseAudio, portals).
- The app identifier remains `com.henjicc.sayit` so the data directory (`~/.local/share/com.henjicc.sayit`) and existing settings/models remain compatible.

## Supported features

- Dictation with online providers and local `transcribe.cpp` (Vulkan/CPU) ASR; type-to-type text injection (default, no clipboard) or clipboard paste; selection rewrite and last-dictation editing.
- Local polishing via `sayit-llm` with automatic Vulkan detection on x86_64 Linux (`SAYIT_LLM_VULKAN=0/1` to override).
- Screen-aware assistant with KWin/wlroots/portal capture and built-in PP-OCR.
- Native Wayland overlays via `overlay-linux` (`wlr-layer-shell`) with WebView fallback.
- Global shortcuts: KGlobalAccel on KDE (default `Ctrl + Shift + Space`), `org.freedesktop.portal.GlobalShortcuts` on other Wayland compositors (supported by newer GNOME / xdg-desktop-portal; letters/digits/function keys and volume/play/track media keys are mapped), and Tauri global shortcuts on X11.
- Text injection: KWin `fake_input` on KDE Wayland, `org.freedesktop.portal.RemoteDesktop` on other Wayland compositors (one-time permission prompt, kept until the process exits), and enigo on X11.
- System audio and microphone: PipeWire (`pw-cat`) first with PulseAudio (`parec`/`pactl`) fallback; mute via `wpctl`/`pactl`; microphone via cpal/ALSA with system default; selecting a specific playback device uses `pw-play`/`paplay` targeting the sink.
- Live subtitles, subtitle editing/transcription, OBS browser source output and local model tooling.

## Feature gaps and reasons

| Feature | Status | Reason |
| --- | --- | --- |
| Built-in AI IME (Shuimu/TSF candidate bar) | Not implemented (settings entry removed) | TSF host is Windows-only; Linux integration is not implemented yet — Linux desktop fcitx5/IBus offer a plugin mechanism as a future path, not a platform limitation. |
| Apple Speech, macOS Vision OCR, Windows system OCR | Removed | Platform system APIs removed; Linux uses built-in PP-OCR and online/local ASR. |
| In-app auto-updater | Unavailable | Upstream manifests require upstream signing key and mirrors; this fork has no release channel. Linux startup no longer checks app updates; local model and plugin catalog refresh remain unchanged. Download releases manually from GitHub. |
| Spout2 subtitle output | Unavailable (no-op) | Windows-only; use OBS browser source or native subtitle overlay on Linux. |
| Final-draft observation | Not implemented | Reading text fields is feasible (the AT-SPI `Text` interface works on Wayland) but not implemented here: `linux_native/a11y.rs` only tracks focus/editable/password state and never reads `org.a11y.atspi.Text`, and `application/final_draft.rs` returns unsupported for every Linux path. Confirming a send needs global Return/click events; AT-SPI `DeviceEventListener` does not support Wayland and the core Wayland protocol does not deliver global input to apps, so only a "field cleared" heuristic remains, also not implemented. |
| System window materials (vibrancy/acrylic/Mica) | Unavailable | Not available on Linux; native overlays use software-drawn rounded surfaces. |
| Windows/macOS shortcuts (CapsLock dictation, Fn, Quartz filters) | N/A | CapsLock is a system lock on Linux; default is `Ctrl + Shift + Space`. |

Known Linux boundaries:

- KDE Wayland is tested; GNOME/portal paths are implemented but not fully verified on a GNOME session.
- X11 fallback is implemented but untested in an isolated X11 session.
- aarch64 build paths are kept but not cross-built/verified.
- Overlays need `wlr-layer-shell` (KWin works) and fall back to WebView otherwise.
- Mouse gestures and rapid-click detection are X11-only because Wayland never delivers global input to apps (AT-SPI `DeviceEventListener` is unsupported on Wayland, and KWin's `effects.mouseChanged` is visible only inside compositor effects, which have no D-Bus channel); on Wayland map a mouse button to a shortcut and use the global hotkey instead.
- Native overlays handle monitor hotplug and Scale/Mode changes (`src-tauri/crates/overlay-linux/src/host.rs` rebuilds output snapshots); the remaining limitation is that KWin's `workArea` only reports `activeScreen` and the work area is applied only to output index 0, so work-area accuracy after cross-monitor hotplug may still require restarting the app.
- System audio/mute relies on `pw-cat`/`pactl`/`parec`/`wpctl` (provided by PipeWire/PulseAudio packages); selecting a specific playback device uses `pw-play`/`paplay` targeting the sink; missing tools report an error without crashing.
- No AppImage is produced; RPM targets rpm-based distributions such as Fedora, DEB targets Debian/Ubuntu.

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
