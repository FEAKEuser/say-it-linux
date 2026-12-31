# 说吧! Linux（SayIt Linux）

SayIt Linux 是开源桌面语音工具 **「说吧! / SayIt」** 的 Linux 适配分支，基于上游 [henjicc/say-it](https://github.com/henjicc/say-it) **v2.2.12** 移植，保留 GPL-3.0 许可，聚焦 Linux 桌面（KDE Wayland 优先，X11 与 xdg-desktop-portal 回退）的听写、润色、字幕与助手体验。

- 本仓库：<https://github.com/FEAKEuser/say-it-linux>
- 上游仓库：<https://github.com/henjicc/say-it>
- 许可：GNU GPL v3.0（见 [LICENSE](LICENSE)）；上游作者版权与历史提交完整保留。

## 与原仓库的关系

- 上游项目主要支持 Windows 与 macOS，维护者目前不计划提供 Linux 支持；本仓库是独立维护的 Linux 分支。已通过合并提交 `a1366672` 引入上游 v2.2.12（tag `489b7a4e`）及之后 5 个官网/CI 提交（至 `3454db84`），后续按需同步上游的应用代码，Linux 适配代码单独维护。
- 本分支已**移除 Windows 与 macOS 的平台构建脚本、打包配置、签名公证与 CI 任务**，仅保留并维护 Linux 目标；不再提供 `.exe` / `.dmg` / NSIS / macOS 签名公证产物。源码中仍有 154 处 `cfg(windows)` / `cfg(target_os = "macos")` 分支与平台辅助代码，本批次未清理。
- 上游原有的跨平台业务逻辑、模型目录、插件协议与界面继续保留并跟随上游 v2.2.12；Linux 平台能力由本分支补充（KDE KGlobalAccel / KWin fake_input、Wayland layer-shell 原生浮层、AT-SPI、PipeWire/PulseAudio、xdg-desktop-portal 等）。
- 应用标识仍沿用 `com.henjicc.sayit`，数据目录（`~/.local/share/com.henjicc.sayit`）与已有配置/模型保持兼容。

## 已支持功能

- 语音听写：在线供应商（百炼、火山、硅基流动、Groq 等）与本地 `transcribe.cpp`（Vulkan/CPU，如 Qwen3-ASR）识别；支持逐字输入（默认，不写剪贴板）与剪贴板粘贴，支持选区改写与修改上一次听写。
- 本地整理与润色：`sayit-llm` 本地引擎，Linux x86_64 自动探测 Vulkan 并构建 GPU 版 sidecar；无 Vulkan 时回退 CPU（可用 `SAYIT_LLM_VULKAN=0/1` 强制）。
- 智能助手与看屏上下文：KDE Wayland 走 KWin 窗口/截图桥接，wlroots 走 screencopy，GNOME/其他桌面回退 xdg-desktop-portal；OCR 使用内置 PP-OCR。
- 原生浮层：Wayland（`wlr-layer-shell`）下听写指示器、悬浮球、字幕条、回答窗等使用 `overlay-linux` 原生宿主；不支持的合成器回退 WebView 窗口。
- 全局快捷键：KDE 走 KGlobalAccel（默认 `Ctrl + Shift + Space`，启动清理残留快捷键）；非 KDE Wayland 走 `org.freedesktop.portal.GlobalShortcuts`（较新的 GNOME / xdg-desktop-portal 提供支持；已映射字母/数字/功能键与音量、播放、切歌等媒体键）；X11 走 Tauri 全局快捷键。
- 文本注入：KDE Wayland 走 KWin `fake_input`，非 KDE Wayland 走 `org.freedesktop.portal.RemoteDesktop`（首次弹授权，权限保留到进程退出），X11 走 enigo。
- 系统音频与麦克风：PipeWire（`pw-cat`）优先、PulseAudio（`parec`/`pactl`）回退；静音使用 `wpctl`/`pactl`；麦克风设备走 cpal/ALSA，支持系统默认。
- 字幕与转写：实时字幕、字幕生成校对、会议/文件转写、OBS 浏览器源输出、本地模型对比与音频调校。

## 功能差距与原因

Linux 分支删除了 Windows/macOS 专属实现，以下能力与上游存在差距：

| 功能 | 状态 | 原因 |
| --- | --- | --- |
| 内置 AI 输入法（水杉 / TSF 候选条） | 未实现，设置入口已移除 | TSF 宿主仅 Windows 提供，Linux 侧尚未实现；Linux 桌面的 fcitx5/IBus 有输入法插件机制，可作后续接入方向，不是平台能力缺失。 |
| Apple 系统语音识别、macOS Vision OCR、Windows 系统 OCR | 已移除 | 依赖 macOS/Windows 系统 API；Linux 使用内置 PP-OCR 与在线/本地 ASR 模型。 |
| 应用内自动更新 | 不可用 | 上游更新清单依赖上游私钥签名与 CNB/GitHub 镜像；本分支无对应发布渠道。Linux 启动不再检查应用更新；本地模型与插件目录刷新保持不变。请在 GitHub Releases 手动下载新包。 |
| Spout2 字幕输出 | 不可用（保留空实现） | Spout2 为 Windows 专用；Linux 请使用 OBS 浏览器源或原生字幕条。 |
| 最终草稿观察（注入后追踪原输入框） | 未实现 | 读文本框在能力上可行（AT-SPI `Text` 接口在 Wayland 可用），但本分支尚未实现：`linux_native/a11y.rs` 只处理焦点/可编辑/密码态，没有读取 `org.a11y.atspi.Text` 的代码，`application/final_draft.rs` 在 Linux 全部返回不支持。确认「已发送」还需要全局回车或点击事件，AT-SPI `DeviceEventListener` 官方不支持 Wayland，核心 Wayland 协议也不向应用派发全局输入，只能退化为「字段被清空」启发式，同样未实现。 |
| 系统级窗口特效/材质 | 不可用 | macOS 毛玻璃、Windows Acrylic/Mica 等系统 API 在 Linux 不存在；原生浮层使用自绘圆角与阴影。 |
| Windows/macOS 快捷键（CapsLock 听写、Fn、Quartz 事件拦截等） | 不适用 | Linux 下 CapsLock 为系统大写锁定键，默认改用 `Ctrl + Shift + Space`，可在设置中修改；媒体键与音量键在 KDE 会话经 KGlobalAccel 注册。 |
| 平台原生构建与发布 | 已删除 | 本分支只维护 Linux RPM/DEB 构建与 GitHub Release 流程。 |

已知 Linux 环境边界：

- KDE Wayland 已实测；GNOME Wayland / 其他桌面依赖 xdg-desktop-portal，代码已实现但未在独立 GNOME 会话完整实测。
- X11 会话有 EWMH/enigo/WebView 回退路径，但未在当前机器实测独立 X11 会话。
- aarch64 构建路径与 sidecar 目标已保留，但未交叉构建或真机验证。
- 原生浮层依赖支持 `wlr-layer-shell` 的合成器（KWin 支持）；不支持时自动回退 WebView。
- 鼠标手势与连点检测需要读取全局鼠标事件，仅 X11 会话可用：Wayland 核心协议只向焦点/指针所在应用派发指针事件，AT-SPI `DeviceEventListener` 不支持 Wayland，KWin 的 `effects.mouseChanged` 虽能拿到全局按键但只在合成器内的 effect 里可见，脚本化 effect 没有 D-Bus 通道。Wayland 下设置页会提示不可用并提供替代方式：把鼠标按键映射成快捷键，再用全局热键触发听写。
- 原生浮层已处理显示器热插拔与 Scale/Mode 变化（`src-tauri/crates/overlay-linux/src/host.rs` 重建输出快照）；残留限制是 KWin 的 `workArea` 只推送 `activeScreen` 一个屏，多屏工作区只用于索引 0 的屏幕，跨屏热插拔后的工作区精度可能仍需重启刷新。
- 系统音频/静音依赖 `pw-cat`、`pactl`、`parec`、`wpctl` 等命令（由 PipeWire/PulseAudio 工具包提供）；选择具体播放设备时经 `pw-play` / `paplay` 指定 sink；缺失时对应功能报错但不会崩溃。
- 未提供 AppImage；RPM 面向 Fedora 等使用 rpm 的发行版，DEB 面向 Debian/Ubuntu。

## 构建与运行

依赖：Node.js 22+、Rust stable、Tauri 2 Linux 依赖、Vulkan 工具链（可选，用于本地推理 GPU）。

Fedora：

```bash
sudo dnf install -y webkit2gtk4.1-devel gtk3-devel libappindicator-gtk3-devel \
  librsvg2-devel alsa-lib-devel opus-devel vulkan-loader-devel glslc spirv-headers-devel \
  rpm-build patchelf
npm ci
npm run tauri:dev
```

Ubuntu / Debian：

```bash
sudo apt-get install -y libwebkit2gtk-4.1-dev libgtk-3-dev libayatana-appindicator3-dev \
  librsvg2-dev libasound2-dev libopus-dev libvulkan-dev glslc spirv-headers \
  rpm patchelf
npm ci
npm run tauri:dev
```

打包 RPM/DEB：

```bash
npm run tauri:build -- --bundles rpm,deb
# 产物在 src-tauri/target/release/bundle/{rpm,deb}/
```

本地整理引擎 `sayit-llm` 在 `npm run tauri:dev` / `tauri:build` 前自动构建；Linux 上检测到 `glslc`、Vulkan 头文件与 SPIRV-Headers 时启用 Vulkan，否则回退 CPU。可设置 `SAYIT_LLM_VULKAN=0` 强制 CPU 或 `SAYIT_LLM_VULKAN=1` 强制 Vulkan。

模型与插件可在应用内「模型与密钥」下载/安装，或从上游模型仓库获取兼容 `.sayit` 包。

## 测试

```bash
npm run typecheck
npm run test:ui
npm run test:scripts
npm run test:rust
npm run check:private
```

## 致谢与许可

感谢上游作者 [痕继痕迹](https://github.com/henjicc) 与所有贡献者；本项目基于 [henjicc/say-it](https://github.com/henjicc/say-it) 的 GPL-3.0 代码。Linux 适配修改同样以 GPL-3.0-only 发布。
