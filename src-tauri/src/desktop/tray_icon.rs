//! 状态栏 / 托盘图标：只画「声推成字」主体，不带应用图标的蓝色底，与系统和其他应用的单色图标一致。
//! 源文件在 `icons/source/tray-*.svg`，用 `tauri icon -p` 渲染成 `icons/tray/` 下的 PNG。
use tauri::image::Image;
use tauri::tray::{TrayIcon, TrayIconBuilder};
use tauri::Runtime;

/// 托盘图标按桌面主题深浅选白色或黑色版本。
pub(crate) fn apply<R: Runtime>(builder: TrayIconBuilder<R>) -> tauri::Result<TrayIconBuilder<R>> {
    let light = tray_is_light();
    SHOWN_LIGHT.store(light, std::sync::atomic::Ordering::Relaxed);
    Ok(builder.icon(tray_icon_for_theme(light)?))
}

/// 当前托盘显示的是不是浅色主题版本。
static SHOWN_LIGHT: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// 用户切换了系统深浅色后，指针移到托盘图标上时换成对应版本。
pub(crate) fn refresh<R: Runtime>(tray: &TrayIcon<R>) {
    let light = tray_is_light();
    if SHOWN_LIGHT.swap(light, std::sync::atomic::Ordering::Relaxed) == light {
        return;
    }
    if let Err(error) = tray_icon_for_theme(light).and_then(|icon| tray.set_icon(Some(icon))) {
        eprintln!("[tray] 切换托盘图标失败: {error}");
    }
}

fn tray_icon_for_theme(light_taskbar: bool) -> tauri::Result<Image<'static>> {
    let bytes: &[u8] = if light_taskbar {
        include_bytes!("../../icons/tray/linux-light.png")
    } else {
        include_bytes!("../../icons/tray/linux-dark.png")
    };
    Image::from_bytes(bytes)
}

/// 托盘按桌面主题深浅选图标；读不到 xdg-desktop-portal 时按深色处理。
fn tray_is_light() -> bool {
    let Ok(conn) = zbus::blocking::Connection::session() else {
        return false;
    };
    let Ok(reply) = conn.call_method(
        Some("org.freedesktop.portal.Desktop"),
        "/org/freedesktop/portal/desktop",
        Some("org.freedesktop.portal.Settings"),
        "Read",
        &("org.freedesktop.appearance", "color-scheme"),
    ) else {
        return false;
    };
    let Ok(outer) = reply
        .body()
        .deserialize::<zbus::zvariant::OwnedValue>()
    else {
        return false;
    };
    let mut value: &zbus::zvariant::Value<'_> = &outer;
    while let zbus::zvariant::Value::Value(inner) = value {
        value = inner.as_ref();
    }
    matches!(value, zbus::zvariant::Value::U32(2))
}
