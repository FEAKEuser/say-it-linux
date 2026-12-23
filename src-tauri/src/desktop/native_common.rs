//! 原生窗口的平台分发：命令投递、动作回传、环境开关与外观。
//!
//! 一个窗口只需在主 crate 实现 `OverlaySpec`，再经这里的 `post` 投递命令。

use sayit_overlay_core::spec::OverlaySpec;
use sayit_overlay_core::window::PlacementAnchor;

/// SAYIT_NATIVE_<NAME>："0" 关闭，其它已设置值开启，未设置取平台默认。
/// Wayland + layer-shell 可用时默认启用原生宿主，否则回退 WebView。
pub(crate) fn native_window_enabled(var: &str) -> bool {
    native_overlay_start();
    let platform_default = sayit_overlay_linux::supported();
    let value = std::env::var_os(var);
    parse_switch(
        value.as_ref().map(|value| value.to_str().unwrap_or("")),
        platform_default,
    )
}

fn parse_switch(value: Option<&str>, platform_default: bool) -> bool {
    value.map_or(platform_default, |value| value != "0")
}

/// 可在任意线程调用；第一条命令创建窗口。
pub(crate) fn post<S: OverlaySpec>(command: S::Command) {
    sayit_overlay_linux::post::<S>(command);
}

/// 只在窗口已经创建时投递，不因为这条命令创建窗口。
pub(crate) fn post_if_started<S: OverlaySpec>(command: S::Command) {
    sayit_overlay_linux::post_if_started::<S>(command);
}

pub(crate) fn started<S: OverlaySpec>() -> bool {
    sayit_overlay_linux::started::<S>()
}

/// 应用启动时调用：注册 Linux 桌面光标与工作区提供者。
pub(crate) fn native_overlay_start() {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| {
        sayit_overlay_linux::set_cursor_provider(|| {
            let (x, y) = crate::linux_native::kwin::cursor_position()?;
            sayit_overlay_linux::logical_to_desktop(x, y)
        });
        sayit_overlay_linux::set_work_area_provider(|| crate::linux_native::kwin::work_area());
    });
    sayit_overlay_linux::start();
}

/// 供 `OverlaySpec::dispatch` 使用。
pub(crate) fn run_action(action: impl FnOnce() + Send + 'static) {
    action();
}

/// 同步主题外观到当前平台已启动及后续创建的原生悬浮窗。
pub(crate) fn native_overlay_set_look(look: sayit_overlay_core::look::Look) {
    sayit_overlay_linux::set_look(look);
}

/// 当前鼠标指针的 DesktopPx 坐标与所属屏幕 ID（macOS 混合缩放下消歧），与各原生悬浮窗的布局区同坐标系。
pub(crate) fn native_cursor_anchor() -> Option<PlacementAnchor> {
    #[cfg(windows)]
    {
        use windows::Win32::Foundation::POINT;
        use windows::Win32::UI::WindowsAndMessaging::GetCursorPos;
        let mut cursor = POINT::default();
        unsafe { GetCursorPos(&mut cursor) }.ok()?;
        Some(PlacementAnchor::new(cursor.x, cursor.y))
    }
    #[cfg(target_os = "macos")]
    {
        sayit_overlay_macos::cursor_anchor()
    }
    #[cfg(target_os = "linux")]
    {
        sayit_overlay_linux::cursor_px().map(|(x, y)| PlacementAnchor::new(x, y))
    }
    #[cfg(not(any(windows, target_os = "macos", target_os = "linux")))]
    {
        None
    }
}

/// 当前鼠标指针的 DesktopPx 坐标，与各原生悬浮窗的布局区同坐标系。
pub(crate) fn native_cursor_px() -> Option<(i32, i32)> {
    native_cursor_anchor().map(|anchor| anchor.px)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unset_switch_uses_platform_default() {
        assert!(parse_switch(None, true));
        assert!(!parse_switch(None, false));
    }

    #[test]
    fn only_exact_zero_disables_an_explicit_switch() {
        for default in [true, false] {
            assert!(!parse_switch(Some("0"), default));
            for value in ["", "1", "false", "off", "00", " 0", "0 "] {
                assert!(parse_switch(Some(value), default), "{value:?}");
            }
        }
    }
}
