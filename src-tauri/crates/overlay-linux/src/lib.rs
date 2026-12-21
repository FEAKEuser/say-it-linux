//! 原生悬浮窗的 Linux 后端：Wayland layer-shell 窗口 + wl_shm 软件绘制，
//! 驱动 `sayit-overlay-core` 的模型，替代 Windows/macOS 的原生窗口宿主。

#![cfg(target_os = "linux")]

mod canvas;
mod host;
#[cfg(test)]
mod tests;
pub mod text;

pub use sayit_overlay_core as core;
pub use text::LinuxText;

use crate::core::spec::OverlaySpec;
use crate::host::{Factory, Host, WindowId};
use std::any::TypeId;
use std::collections::HashMap;
use std::sync::{LazyLock, Mutex};

static WINDOWS: LazyLock<Mutex<HashMap<TypeId, WindowId>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

fn register<S: OverlaySpec>() -> Option<WindowId> {
    let mut windows = WINDOWS.lock().expect("overlay registry poisoned");
    if let Some(id) = windows.get(&TypeId::of::<S>()) {
        return Some(*id);
    }
    if !host::ensure_started() {
        return None;
    }
    let id = WindowId(windows.len() as u32);
    let factory: Factory = Box::new(move |cx, qh, platform| {
        let dpi = platform
            .outputs
            .iter()
            .find(|o| o.key == platform.primary)
            .map(|o| o.dpi())
            .unwrap_or(96);
        let model = S::model::<LinuxText>(dpi, &cx.look);
        let host = Host::<S::Model<LinuxText>>::new(
            id,
            S::PLACEMENT,
            model,
            dpi,
            S::dispatch,
            qh.clone(),
            platform.clone(),
            S::FOCUSABLE,
            S::CLICK_THROUGH,
        );
        Box::new(host)
    });
    host::send_install(id, factory);
    windows.insert(TypeId::of::<S>(), id);
    Some(id)
}

/// 当前会话是否具备原生宿主条件（Wayland + layer-shell）；首次调用会连接合成器。
pub fn supported() -> bool {
    host::ensure_started()
}

/// 提前启动 overlay 线程（连接 Wayland、采集输出信息）。
pub fn start() {
    let _ = host::ensure_started();
}

/// 可在任意线程调用；第一条命令创建窗口。
pub fn post<S: OverlaySpec>(command: S::Command) {
    let Some(id) = register::<S>() else {
        return;
    };
    host::send_host_job(
        id,
        Box::new(move |host, cx| {
            host.as_any_mut()
                .downcast_mut::<Host<S::Model<LinuxText>>>()
                .expect("overlay host type")
                .apply_command(command, cx);
        }),
    );
}

/// 只在窗口已经创建时投递，不因为这条命令创建窗口。
pub fn post_if_started<S: OverlaySpec>(command: S::Command) {
    let id = WINDOWS
        .lock()
        .expect("overlay registry poisoned")
        .get(&TypeId::of::<S>())
        .copied();
    if let Some(id) = id {
        host::send_host_job(
            id,
            Box::new(move |host, cx| {
                host.as_any_mut()
                    .downcast_mut::<Host<S::Model<LinuxText>>>()
                    .expect("overlay host type")
                    .apply_command(command, cx);
            }),
        );
    }
}

/// 窗口是否已经注册。
pub fn started<S: OverlaySpec>() -> bool {
    WINDOWS
        .lock()
        .expect("overlay registry poisoned")
        .contains_key(&TypeId::of::<S>())
}

/// 同步主题外观到已启动及后续创建的原生悬浮窗。
pub fn set_look(look: core::look::Look) {
    host::set_look_global(look);
}

pub use host::{
    cursor_px, desktop_monitors, logical_to_desktop, reference_size, set_cursor_provider,
    set_work_area_provider, MonitorInfo,
};
