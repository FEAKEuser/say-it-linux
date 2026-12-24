# Wayland 下拿不到全局鼠标与键盘事件的边界

## 结论

Wayland 会话里，普通应用进程**无法**监听全局鼠标按键与全局键盘事件，鼠标手势、连点触发、回车/点击式的「发送确认」都只能退回 X11，或改成不需要全局监听的做法。KDE 的合成器内部确实能拿到这些事件，但没有可用的通道把它们送到应用进程。

## 依据

- Wayland 核心协议：客户端只有获得焦点（或指针位于其表面）时才收到指针事件，协议不含「旁观全局输入」的概念。
- AT-SPI `org.a11y.atspi.DeviceEventListener`（`RegisterKeystrokeListener` 的接口）文档原文：*"This interface is not supported on Wayland and should not be used for new code."*；`org.a11y.atspi.Event.Keyboard` 只有 `Modifiers` 一个信号，没有逐键事件。读文本的 `org.a11y.atspi.Text`（`GetText` / `CharacterCount` / `CaretOffset` / `GetSelection`）在 Wayland 正常，所以「读焦点文本框」可用，「知道用户按了回车」不可用。
- KWin 6.8 源码 `src/effect/effecthandler.cpp`：`EffectsHandler` 无条件连接 `InputRedirection::globalPointerChanged`、`pointerButtonStateChanged`、`keyboardModifiersChanged` 并发出 `mouseChanged(pos, oldpos, buttons, oldbuttons, modifiers, oldmodifiers)`。KWin 脚本 API 文档里「要先 `startMousePolling`」是 5.x 遗留说法，6.8 已无该方法。
- KWin 的 `effects.mouseChanged` 只在**脚本化 effect** 里可见。脚本（`/Scripting loadScript`）有 `callDBus` 但没有鼠标事件；脚本化 effect 有鼠标事件但**没有** `callDBus`（KWin 日志：`main.js:2: error: callDBus is not defined`），`org.kde.kwin` 的 QML 模块也不导出 D-Bus。能同时拿到事件并通信的只有 C++ 插件，而 `src/plugin.h` 明写 *"a binary extension must be recompiled with every new KWin release."*，不适合随发行版分发。
- 门户路线同样不可行：`org.freedesktop.portal.InputCapture` 是**独占接管**（"events ... are sent directly to the application instead of being used to update the pointer position on-screen"），靠指针屏障触发并需要用户授权弹窗，做不了被动监听；`GlobalShortcuts` 只接受 XDG shortcuts 触发串（键盘），不能绑鼠标按钮。

## 实测记录

KWin 6.8.4 / Qt 6.11.2 / Wayland：

1. 安装一个 `KWin/Effect` 包（`X-Plasma-API: javascript`，`contents/code/main.js`），在 `effects.mouseChanged` 里判断按键状态变化，用 `kpackagetool6 --type KWin/Effect --install` 安装、`org.kde.kwin.Effects.loadEffect` 加载。
2. 左键点击不触发、中键点击触发（用「中键时让 effect 自行 `unloadEffect`，再用 `isEffectLoaded` 读状态」观测，避免依赖被过滤的 `print` 日志）——说明全局按键状态确实可达脚本化 effect。
3. **在 `mouseChanged` 回调里调用 `unloadEffect` 直接让 KWin 崩溃重启**（journal 出现 `KCrash`、`KWIN_RESTART_COUNT=1`），并把当时运行的应用一起带崩（`Gdk-Message: Error reading events from display: Broken pipe`）。以后即使要写 effect，也不要在信号回调里改 effect 生命周期。
4. 探针已用 `kpackagetool6 --type KWin/Effect --remove` 卸载，`listOfEffects` 无残留。

## 对我们的影响

- `src-tauri/src/desktop/mouse_gesture.rs` 在 Wayland 下直接返回不支持，错误文案改为「用鼠标按键映射快捷键 + 全局热键」的替代路径。
- `src-tauri/src/application/final_draft.rs` 的观察端口（`ValueChanged` / `FocusChanged` / `ReturnPressed` / `Clicked`）在 Wayland 上只能实现前两类事件；「已发送」只能靠「字段被清空」的启发式，不能靠回车或点击。

## 排错提示

应用里所有走会话总线的功能（KWin 桥接、KGlobalAccel、MPRIS）都依赖 `DBUS_SESSION_BUS_ADDRESS` 指向 `/run/user/<uid>/bus`。如果该变量被指到 `/run/user/<uid>/at-spi/bus`，`org.kde.KWin` 会报 `ServiceUnknown: The name is not activatable`，AT-SPI 的 `org.a11y.Bus` 查询也会失败；用 `env | grep DBUS` 与 `busctl --address unix:path=/run/user/$(id -u)/bus list | grep -i kwin` 可以区分「环境变量错了」和「KWin 真的没跑」。
