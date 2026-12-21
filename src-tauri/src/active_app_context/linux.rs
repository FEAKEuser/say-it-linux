//! Linux 前台应用上下文：
//! - KDE Wayland：活动窗口/窗口列表/焦点来自 KWin 脚本桥接；截图走 KWin ScreenShot2；
//!   选区读取在显式允许时走模拟复制 + 剪贴板；文本注入走 KDE fake input。
//! - wlroots Wayland（Sway/Hyprland）：通过 wlr-foreign-toplevel 读取活动窗口并可激活窗口。
//! - X11：窗口元信息、截图与窗口激活走 x11rb（EWMH）。

use std::path::PathBuf;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::{Duration, Instant};

use base64::Engine;
use image::RgbaImage;

use super::model::{
    ActivationTarget, ActiveAppContextExtractionMethod, AppIdentity, CaptureOptions, CaptureStatus,
    CapturedActiveAppContext, ContextSource, DEFAULT_MAX_CAPTURE_SIDE,
};
use super::normalize::{enforce_selection_budget, enforce_total_budget};
use super::ActiveAppContextProvider;
use crate::linux_native::{kwin, wlr};
use crate::providers::capabilities::OcrProvider;

pub(crate) struct LinuxActiveAppContextProvider;

fn hash_uuid(uuid: &str) -> isize {
    let mut hash: u64 = 0xcbf29ce484222325;
    for byte in uuid.as_bytes() {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x100000001b3);
    }
    let value = hash as isize;
    if value == 0 {
        1
    } else {
        value
    }
}

fn proc_process_name(pid: u32) -> Option<String> {
    if pid == 0 {
        return None;
    }
    let exe = std::fs::read_link(format!("/proc/{pid}/exe")).ok();
    if let Some(name) = exe
        .as_ref()
        .and_then(|path| path.file_name())
        .and_then(|name| name.to_str())
        .filter(|name| !name.is_empty())
    {
        return Some(name.to_string());
    }
    let comm = std::fs::read_to_string(format!("/proc/{pid}/comm")).ok()?;
    let trimmed = comm.trim();
    (!trimmed.is_empty()).then(|| trimmed.to_string())
}

fn desktop_display_name(desktop_file: &str) -> Option<String> {
    let desktop_file = desktop_file.trim();
    if desktop_file.is_empty() {
        return None;
    }
    let file_name = if desktop_file.ends_with(".desktop") {
        desktop_file.to_string()
    } else {
        format!("{desktop_file}.desktop")
    };
    let mut roots = Vec::new();
    if let Some(data_home) = std::env::var_os("XDG_DATA_HOME").filter(|value| !value.is_empty()) {
        roots.push(PathBuf::from(data_home));
    } else if let Some(home) = std::env::var_os("HOME").filter(|value| !value.is_empty()) {
        roots.push(PathBuf::from(home).join(".local/share"));
    }
    let data_dirs = std::env::var_os("XDG_DATA_DIRS")
        .filter(|value| !value.is_empty())
        .unwrap_or_else(|| "/usr/local/share:/usr/share".into());
    roots.extend(
        data_dirs
            .to_string_lossy()
            .split(':')
            .filter(|entry| !entry.is_empty())
            .map(PathBuf::from),
    );
    let paths = roots
        .into_iter()
        .map(|root| root.join("applications").join(&file_name));
    for path in paths {
        let Ok(content) = std::fs::read_to_string(&path) else {
            continue;
        };
        for line in content.lines() {
            if let Some(name) = line.strip_prefix("Name=") {
                let name = name.trim();
                if !name.is_empty() {
                    return Some(name.to_string());
                }
            }
        }
    }
    None
}

fn identity_from_parts(
    pid: u32,
    resource_class: &str,
    desktop_file: &str,
    caption: &str,
) -> AppIdentity {
    let process_name = proc_process_name(pid)
        .or_else(|| (!resource_class.trim().is_empty()).then(|| resource_class.trim().to_string()))
        .unwrap_or_default();
    let app_name = desktop_display_name(desktop_file)
        .or_else(|| {
            let class = resource_class.trim();
            (!class.is_empty()).then(|| class.to_string())
        })
        .unwrap_or_else(|| process_name.clone());
    let window_title = {
        let title = caption.trim();
        (!title.is_empty()).then(|| title.to_string())
    };
    AppIdentity {
        process_name,
        app_name,
        window_title,
    }
}

fn identity_from_a11y(app: crate::linux_native::a11y::FocusedApp) -> AppIdentity {
    let process_name = proc_process_name(app.process_id).unwrap_or_else(|| app.app_name.clone());
    let app_name = if app.app_name.trim().is_empty() {
        process_name.clone()
    } else {
        app.app_name
    };
    let window_title = {
        let title = app.window_title.trim();
        (!title.is_empty()).then(|| title.to_string())
    };
    AppIdentity {
        process_name,
        app_name,
        window_title,
    }
}

/// 无活动窗口桥接的 Wayland 会话里，从 AT-SPI 焦点事件取当前应用身份，供听写历史与按应用规则使用。
pub(crate) fn fallback_app_identity() -> Option<AppIdentity> {
    crate::linux_native::a11y::focused_app().map(identity_from_a11y)
}

/// 无活动窗口桥接的 Wayland 会话里，用焦点应用进程构造仅供上下文采集使用的目标；
/// 不用于窗口激活或注入，截图会走 portal 全屏兜底。
pub(crate) fn targetless_context_target() -> Option<ActivationTarget> {
    let app = crate::linux_native::a11y::focused_app()?;
    if app.process_id == 0 || app.process_id == std::process::id() {
        return None;
    }
    Some(ActivationTarget {
        window_handle: 0,
        process_id: app.process_id,
        cursor_position: None,
    })
}

fn kwin_window_for_target(target: ActivationTarget) -> Option<kwin::KWinWindow> {
    let snapshot = kwin::snapshot()?;
    if target.window_handle != 0 {
        if let Some(window) = snapshot
            .windows
            .iter()
            .find(|window| hash_uuid(&window.uuid) == target.window_handle)
        {
            return Some(window.clone());
        }
    }
    snapshot
        .windows
        .iter()
        .find(|window| window.pid == target.process_id)
        .cloned()
}

fn wlr_window_for_target(target: ActivationTarget) -> Option<wlr::WlrWindow> {
    let snapshot = wlr::snapshot()?;
    snapshot
        .windows
        .into_iter()
        .find(|window| target.window_handle != 0 && window.handle == target.window_handle)
}

fn kwin_active_window() -> Option<(String, kwin::KWinWindow)> {
    let snapshot = kwin::snapshot()?;
    let active = snapshot.active.clone()?;
    snapshot
        .windows
        .iter()
        .find(|window| window.uuid == active)
        .cloned()
        .map(|window| (active, window))
}

pub(crate) fn activation_target() -> Option<ActivationTarget> {
    if let Some((uuid, window)) = kwin_active_window() {
        return Some(ActivationTarget {
            window_handle: hash_uuid(&uuid),
            process_id: window.pid,
            cursor_position: kwin::cursor_position(),
        });
    }
    if let Some(snapshot) = wlr::snapshot() {
        if let Some(window) = snapshot.active {
            return Some(ActivationTarget {
                window_handle: window.handle,
                process_id: 0,
                cursor_position: crate::linux_native::input::cursor_location(),
            });
        }
    }
    x11_activation_target()
}

pub(crate) fn app_identity(target: ActivationTarget) -> Option<AppIdentity> {
    if kwin::available() {
        if let Some(window) = kwin_window_for_target(target) {
            return Some(identity_from_parts(
                window.pid,
                &window.resource_class,
                &window.desktop_file,
                &window.caption,
            ));
        }
    }
    if let Some(window) = wlr_window_for_target(target) {
        return Some(identity_from_parts(
            0,
            &window.app_id,
            &window.app_id,
            &window.title,
        ));
    }
    if target.window_handle == 0 {
        if let Some(app) = crate::linux_native::a11y::focused_app() {
            if target.process_id == 0 || app.process_id == target.process_id {
                return Some(identity_from_a11y(app));
            }
        }
    }
    x11_app_identity(target)
}

pub(crate) fn list_running_apps() -> Vec<AppIdentity> {
    if kwin::available() {
        if let Some(snapshot) = kwin::snapshot() {
            let mut seen = std::collections::HashSet::new();
            let mut apps = Vec::new();
            for window in snapshot.windows {
                if window.skip_taskbar {
                    continue;
                }
                let identity = identity_from_parts(
                    window.pid,
                    &window.resource_class,
                    &window.desktop_file,
                    &window.caption,
                );
                let key = if identity.process_name.is_empty() {
                    identity.app_name.to_lowercase()
                } else {
                    identity.process_name.to_lowercase()
                };
                if key.is_empty() || !seen.insert(key) {
                    continue;
                }
                apps.push(identity);
            }
            return apps;
        }
    }
    if let Some(snapshot) = wlr::snapshot() {
        let mut seen = std::collections::HashSet::new();
        let mut apps = Vec::new();
        for window in snapshot.windows {
            if window.minimized {
                continue;
            }
            let identity = identity_from_parts(0, &window.app_id, &window.app_id, &window.title);
            let key = if identity.process_name.is_empty() {
                identity.app_name.to_lowercase()
            } else {
                identity.process_name.to_lowercase()
            };
            if key.is_empty() || !seen.insert(key) {
                continue;
            }
            apps.push(identity);
        }
        return apps;
    }
    x11_list_running_apps()
}

pub(crate) fn activate_target(target: ActivationTarget) -> Result<(), String> {
    if kwin::available() {
        let snapshot = kwin::snapshot().ok_or_else(|| "无法读取 KWin 窗口列表".to_string())?;
        let window = snapshot
            .windows
            .iter()
            .find(|window| {
                hash_uuid(&window.uuid) == target.window_handle && window.pid == target.process_id
            })
            .ok_or_else(|| "原目标窗口已关闭".to_string())?;
        let uuid = window.uuid.clone();
        kwin::activate_window(&uuid)?;
        let deadline = Instant::now() + Duration::from_millis(500);
        while Instant::now() < deadline {
            if let Some(snapshot) = kwin::snapshot() {
                if snapshot.active.as_deref() == Some(uuid.as_str()) {
                    return Ok(());
                }
            }
            std::thread::sleep(Duration::from_millis(25));
        }
        return Err("激活原目标窗口超时".into());
    }
    if wlr_window_for_target(target).is_some() {
        wlr::activate_window(target.window_handle)?;
        return Ok(());
    }
    x11_activate_target(target)
}

pub(crate) fn baseline_context(
    target: ActivationTarget,
    blocked_apps: &[String],
    method: ActiveAppContextExtractionMethod,
) -> CapturedActiveAppContext {
    let identity = app_identity(target).unwrap_or_default();
    let bundle_id = kwin_window_for_target(target)
        .map(|window| window.desktop_file)
        .or_else(|| wlr_window_for_target(target).map(|window| window.app_id))
        .filter(|value| !value.is_empty());
    let mut context = CapturedActiveAppContext {
        capture_method: method,
        app_name: identity.app_name,
        process_name: identity.process_name,
        process_id: target.process_id,
        window_title: identity.window_title,
        ..Default::default()
    };
    if super::model::is_blocked_app_identity_with_bundle(
        &context.process_name,
        &context.app_name,
        bundle_id.as_deref(),
        blocked_apps,
    ) {
        context.status = CaptureStatus::Blocked;
    }
    context
}

pub(crate) fn capture_window_screenshot_data_url(
    target: ActivationTarget,
    blocked_apps: &[String],
    max_side: u32,
) -> Result<Option<String>, String> {
    let context = baseline_context(target, blocked_apps, ActiveAppContextExtractionMethod::Ocr);
    if context.status == CaptureStatus::Blocked {
        return Ok(None);
    }
    let image = capture_target_image(target, true, max_side)?;
    let png = encode_png(&image)?;
    Ok(Some(format!(
        "data:image/png;base64,{}",
        base64::engine::general_purpose::STANDARD.encode(&png)
    )))
}

impl ActiveAppContextProvider for LinuxActiveAppContextProvider {
    fn capture(
        &self,
        target: ActivationTarget,
        blocked_apps: &[String],
        options: CaptureOptions,
        cancelled: &Arc<std::sync::atomic::AtomicBool>,
    ) -> CapturedActiveAppContext {
        let started = Instant::now();
        let mut context = baseline_context(target, blocked_apps, options.method);
        if context.status == CaptureStatus::Blocked {
            context.elapsed_ms = started.elapsed().as_millis() as u64;
            return context;
        }
        if cancelled.load(Ordering::Acquire) || Instant::now() >= options.deadline {
            context.status = CaptureStatus::TimedOut;
            context.elapsed_ms = started.elapsed().as_millis() as u64;
            return context;
        }

        context.status = match options.method {
            ActiveAppContextExtractionMethod::NativeText => {
                capture_native_text(&mut context, target, &options)
            }
            ActiveAppContextExtractionMethod::Ocr => {
                capture_ocr(&mut context, target, &options, cancelled)
            }
        };
        if options.selection_only {
            enforce_selection_budget(&mut context, options.max_chars);
        } else {
            enforce_total_budget(&mut context, options.max_chars);
        }
        context.elapsed_ms = started.elapsed().as_millis() as u64;
        context
    }
}

fn capture_native_text(
    context: &mut CapturedActiveAppContext,
    target: ActivationTarget,
    options: &CaptureOptions,
) -> CaptureStatus {
    if options.selection_only {
        if !options.copy_selection {
            return CaptureStatus::Empty;
        }
        match copy_selected_text(options) {
            Ok(Some(text)) => {
                let trimmed = text.trim();
                if trimmed.is_empty() {
                    return CaptureStatus::Empty;
                }
                context.selected_text = Some(text);
                context.source = Some(ContextSource::ClipboardDeep);
                let _ = target;
                CaptureStatus::Captured
            }
            Ok(None) => CaptureStatus::Empty,
            Err(error) => {
                context.diagnostics.push(error);
                CaptureStatus::Empty
            }
        }
    } else if context.use_metadata_fallback("当前平台仅读取应用与窗口信息。") {
        CaptureStatus::Captured
    } else {
        CaptureStatus::Empty
    }
}

fn copy_selected_text(options: &CaptureOptions) -> Result<Option<String>, String> {
    let previous = crate::linux_native::clipboard::read_text().ok().flatten();
    let sentinel = format!("sayit-copy-sentinel-{}", uuid::Uuid::new_v4());
    let _ = crate::linux_native::clipboard::write_text(&sentinel);
    if let Err(error) = crate::linux_native::input::copy_shortcut() {
        if let Some(previous) = previous {
            let _ = crate::linux_native::clipboard::write_text(&previous);
        }
        return Err(error);
    }
    let deadline = options
        .deadline
        .min(Instant::now() + Duration::from_millis(450));
    let mut selected = None;
    while Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(25));
        if let Ok(Some(text)) = crate::linux_native::clipboard::read_text() {
            if text != sentinel {
                selected = Some(text);
                break;
            }
        }
    }
    if let Some(previous) = previous {
        let _ = crate::linux_native::clipboard::write_text(&previous);
    } else {
        let _ = crate::linux_native::clipboard::clear();
    }
    Ok(selected)
}

fn capture_ocr(
    context: &mut CapturedActiveAppContext,
    target: ActivationTarget,
    options: &CaptureOptions,
    cancelled: &Arc<std::sync::atomic::AtomicBool>,
) -> CaptureStatus {
    let capture_started = Instant::now();
    let max_side = options
        .max_capture_side_override
        .unwrap_or(DEFAULT_MAX_CAPTURE_SIDE);
    let image = match capture_target_image(target, false, max_side) {
        Ok(image) => image,
        Err(error) => {
            context.diagnostics.push(error);
            return CaptureStatus::Failed;
        }
    };
    context.screenshot_width = image.width();
    context.screenshot_height = image.height();
    context.screenshot_elapsed_ms = capture_started.elapsed().as_millis() as u64;
    let png = match encode_png(&image) {
        Ok(png) => png,
        Err(error) => {
            context.diagnostics.push(error);
            return CaptureStatus::Failed;
        }
    };
    if options.debug {
        context.screenshot_data_url = Some(format!(
            "data:image/png;base64,{}",
            base64::engine::general_purpose::STANDARD.encode(&png)
        ));
    }
    if cancelled.load(Ordering::Acquire) || Instant::now() >= options.deadline {
        return CaptureStatus::TimedOut;
    }
    let ocr_started = Instant::now();
    let blocks = match recognize_with_deadline(&options.ocr_provider, &png, options.deadline) {
        Ok(blocks) => blocks,
        Err(error) => {
            context.diagnostics.push(error.clone());
            let fallback = OcrProvider::default_local();
            match recognize_with_deadline(&fallback, &png, options.deadline) {
                Ok(blocks) => blocks,
                Err(fallback_error) => {
                    context
                        .diagnostics
                        .push(format!("本地 OCR 降级也失败：{fallback_error}"));
                    return if Instant::now() >= options.deadline {
                        CaptureStatus::TimedOut
                    } else {
                        CaptureStatus::Failed
                    };
                }
            }
        }
    };
    context.ocr_elapsed_ms = ocr_started.elapsed().as_millis() as u64;
    if cancelled.load(Ordering::Acquire) || Instant::now() >= options.deadline {
        return CaptureStatus::TimedOut;
    }
    let blocks = super::ocr_layout::finalize_blocks(blocks);
    context.ocr_text = blocks.iter().map(|block| block.text.clone()).collect();
    context.ocr_blocks = blocks;
    if context.ocr_text.is_empty() {
        context
            .diagnostics
            .push("窗口截图成功，但 OCR 没有识别到文字。".into());
        CaptureStatus::Empty
    } else {
        context.source = Some(ContextSource::Ocr);
        CaptureStatus::Captured
    }
}

fn recognize_with_deadline(
    provider: &OcrProvider,
    png: &[u8],
    deadline: Instant,
) -> Result<Vec<crate::ocr::OcrTextBlock>, String> {
    let remaining = deadline.saturating_duration_since(Instant::now());
    if remaining.is_zero() {
        return Err("OCR 任务已超时".into());
    }
    tauri::async_runtime::block_on(async {
        tokio::time::timeout(remaining, provider.recognize(png, "activeAppContext"))
            .await
            .map_err(|_| "OCR 任务已超时".to_string())?
    })
}

fn encode_png(image: &RgbaImage) -> Result<Vec<u8>, String> {
    let mut bytes = Vec::new();
    image::DynamicImage::ImageRgba8(image.clone())
        .write_to(
            &mut std::io::Cursor::new(&mut bytes),
            image::ImageFormat::Png,
        )
        .map_err(|error| format!("编码截图为 PNG 失败：{error}"))?;
    Ok(bytes)
}

fn capture_target_image(
    target: ActivationTarget,
    include_cursor: bool,
    max_side: u32,
) -> Result<RgbaImage, String> {
    if kwin::available() {
        let window =
            kwin_window_for_target(target).ok_or_else(|| "无法定位原目标窗口".to_string())?;
        let capture = kwin::capture_window(&window.uuid, include_cursor, max_side)?;
        return Ok(capture.image);
    }
    let wayland = std::env::var_os("WAYLAND_DISPLAY").is_some()
        || std::env::var("XDG_SESSION_TYPE").is_ok_and(|value| value == "wayland");
    let wlr_available = wayland
        && wlr::snapshot()
            .is_some_and(|snapshot| !snapshot.windows.is_empty());
    let mut errors = Vec::new();
    if wlr_available {
        match crate::linux_native::screenshot::capture_wlr(max_side) {
            Ok(image) => return Ok(image),
            Err(error) => errors.push(error),
        }
    }
    // 非 wlroots Wayland（GNOME XWayland 等）先试 X11，避免能直接拿到窗口截图的场景弹出 portal 授权。
    if !wlr_available {
        match x11_capture_window(target, max_side) {
            Ok(image) => return Ok(image),
            Err(error) => errors.push(error),
        }
    }
    if wayland {
        match crate::linux_native::screenshot::capture_portal(max_side) {
            Ok(image) => return Ok(image),
            Err(error) => errors.push(error),
        }
    }
    if wlr_available {
        match x11_capture_window(target, max_side) {
            Ok(image) => return Ok(image),
            Err(error) => errors.push(error),
        }
    }
    if errors.is_empty() {
        Err("无法获取窗口截图".into())
    } else {
        Err(errors.join("；"))
    }
}

// ---------- X11 兜底（x11rb，纯 Rust） ----------

mod x11 {
    use super::*;
    use x11rb::connection::Connection;
    use x11rb::protocol::xproto::{
        Atom, AtomEnum, ClientMessageData, ClientMessageEvent, ConnectionExt as _, EventMask,
        ImageFormat, Window,
    };

    fn intern(conn: &impl Connection, name: &str) -> Result<Atom, String> {
        conn.intern_atom(false, name.as_bytes())
            .map_err(|error| format!("X11 intern_atom 失败：{error}"))?
            .reply()
            .map(|reply| reply.atom)
            .map_err(|error| format!("X11 intern_atom 回复失败：{error}"))
    }

    fn root_window(conn: &impl Connection) -> Result<Window, String> {
        let screen = conn.setup().roots.first().ok_or("X11 没有可用屏幕")?;
        Ok(screen.root)
    }

    fn get_property(
        conn: &impl Connection,
        window: Window,
        property: Atom,
        type_: Atom,
    ) -> Result<Option<Vec<u8>>, String> {
        let reply = conn
            .get_property(false, window, property, type_, 0, u32::MAX)
            .map_err(|error| format!("X11 get_property 失败：{error}"))?
            .reply()
            .map_err(|error| format!("X11 get_property 回复失败：{error}"))?;
        if reply.value.is_empty() {
            Ok(None)
        } else {
            Ok(Some(reply.value))
        }
    }

    fn window_pid(conn: &impl Connection, window: Window, atom_pid: Atom) -> u32 {
        get_property(conn, window, atom_pid, AtomEnum::CARDINAL.into())
            .ok()
            .flatten()
            .and_then(|bytes| {
                bytes
                    .get(..4)
                    .map(|chunk| u32::from_ne_bytes(chunk.try_into().unwrap()))
            })
            .unwrap_or(0)
    }

    fn window_class(conn: &impl Connection, window: Window) -> Option<(String, String)> {
        let bytes = get_property(
            conn,
            window,
            AtomEnum::WM_CLASS.into(),
            AtomEnum::STRING.into(),
        )
        .ok()
        .flatten()?;
        let mut parts = bytes
            .split(|byte| *byte == 0)
            .filter(|part| !part.is_empty())
            .map(|part| String::from_utf8_lossy(part).into_owned());
        let instance = parts.next().unwrap_or_default();
        let class = parts.next().unwrap_or_default();
        Some((instance, class))
    }

    fn window_title(
        conn: &impl Connection,
        window: Window,
        atom_net_wm_name: Atom,
        atom_utf8_string: Atom,
    ) -> Option<String> {
        if let Ok(Some(bytes)) = get_property(conn, window, atom_net_wm_name, atom_utf8_string) {
            return Some(String::from_utf8_lossy(&bytes).into_owned());
        }
        get_property(
            conn,
            window,
            AtomEnum::WM_NAME.into(),
            AtomEnum::STRING.into(),
        )
        .ok()
        .flatten()
        .map(|bytes| String::from_utf8_lossy(&bytes).into_owned())
    }

    pub(super) fn activation_target() -> Option<ActivationTarget> {
        let (conn, _) = x11rb::connect(None).ok()?;
        let root = root_window(&conn).ok()?;
        let atom_active = intern(&conn, "_NET_ACTIVE_WINDOW").ok()?;
        let atom_pid = intern(&conn, "_NET_WM_PID").ok()?;
        let active = get_property(&conn, root, atom_active, AtomEnum::WINDOW.into())
            .ok()
            .flatten()
            .and_then(|bytes| {
                bytes
                    .get(..4)
                    .map(|chunk| u32::from_ne_bytes(chunk.try_into().unwrap()))
            })
            .filter(|window| *window != 0)?;
        let pid = window_pid(&conn, active, atom_pid);
        let pointer = conn.query_pointer(root).ok()?.reply().ok()?;
        Some(ActivationTarget {
            window_handle: active as isize,
            process_id: pid,
            cursor_position: Some((pointer.root_x as i32, pointer.root_y as i32)),
        })
    }

    pub(super) fn app_identity(target: ActivationTarget) -> Option<AppIdentity> {
        let (conn, _) = x11rb::connect(None).ok()?;
        let window = target.window_handle as u32;
        if window == 0 {
            return None;
        }
        let atom_pid = intern(&conn, "_NET_WM_PID").ok()?;
        let atom_net_wm_name = intern(&conn, "_NET_WM_NAME").ok()?;
        let atom_utf8_string = intern(&conn, "UTF8_STRING").ok()?;
        let pid = window_pid(&conn, window, atom_pid);
        let (instance, class) = window_class(&conn, window).unwrap_or_default();
        let title =
            window_title(&conn, window, atom_net_wm_name, atom_utf8_string).unwrap_or_default();
        let resource_class = if !class.is_empty() { class } else { instance };
        Some(identity_from_parts(pid, &resource_class, "", &title))
    }

    pub(super) fn list_running_apps() -> Vec<AppIdentity> {
        let Ok((conn, _)) = x11rb::connect(None) else {
            return Vec::new();
        };
        let Ok(root) = root_window(&conn) else {
            return Vec::new();
        };
        let Ok(atom_client_list) = intern(&conn, "_NET_CLIENT_LIST") else {
            return Vec::new();
        };
        let Ok(atom_pid) = intern(&conn, "_NET_WM_PID") else {
            return Vec::new();
        };
        let Ok(atom_net_wm_name) = intern(&conn, "_NET_WM_NAME") else {
            return Vec::new();
        };
        let Ok(atom_utf8_string) = intern(&conn, "UTF8_STRING") else {
            return Vec::new();
        };
        let Some(bytes) = get_property(&conn, root, atom_client_list, AtomEnum::WINDOW.into())
            .ok()
            .flatten()
        else {
            return Vec::new();
        };
        let mut seen = std::collections::HashSet::new();
        let mut apps = Vec::new();
        for window in bytes
            .chunks_exact(4)
            .filter_map(|chunk| u32::from_ne_bytes(chunk.try_into().unwrap()).checked_sub(0))
        {
            let pid = window_pid(&conn, window, atom_pid);
            if pid == 0 {
                continue;
            }
            let (instance, class) = window_class(&conn, window).unwrap_or_default();
            let title =
                window_title(&conn, window, atom_net_wm_name, atom_utf8_string).unwrap_or_default();
            let resource_class = if !class.is_empty() { class } else { instance };
            let identity = identity_from_parts(pid, &resource_class, "", &title);
            let key = if identity.process_name.is_empty() {
                identity.app_name.to_lowercase()
            } else {
                identity.process_name.to_lowercase()
            };
            if key.is_empty() || !seen.insert(key) {
                continue;
            }
            apps.push(identity);
        }
        apps
    }

    pub(super) fn activate_target(target: ActivationTarget) -> Result<(), String> {
        let (conn, _) = x11rb::connect(None).map_err(|error| format!("连接 X11 失败：{error}"))?;
        let root = root_window(&conn)?;
        let window = target.window_handle as u32;
        if window == 0 {
            return Err("原目标窗口无效".into());
        }
        let atom_active =
            intern(&conn, "_NET_ACTIVE_WINDOW").map_err(|error| format!("{error}"))?;
        let data = ClientMessageData::from([1u32, 0, 0, 0, 0]);
        let event = ClientMessageEvent::new(32, window, atom_active, data);
        conn.send_event(
            false,
            root,
            EventMask::SUBSTRUCTURE_REDIRECT | EventMask::SUBSTRUCTURE_NOTIFY,
            event,
        )
        .map_err(|error| format!("发送激活窗口事件失败：{error}"))?;
        conn.flush()
            .map_err(|error| format!("刷新 X11 连接失败：{error}"))?;
        Ok(())
    }

    pub(super) fn capture_window(
        target: ActivationTarget,
        max_side: u32,
    ) -> Result<RgbaImage, String> {
        let (conn, _) = x11rb::connect(None).map_err(|error| format!("连接 X11 失败：{error}"))?;
        let root = root_window(&conn)?;
        let window = target.window_handle as u32;
        if window == 0 {
            return Err("原目标窗口无效".into());
        }
        let geometry = conn
            .get_geometry(window)
            .map_err(|error| format!("读取窗口几何失败：{error}"))?
            .reply()
            .map_err(|error| format!("读取窗口几何失败：{error}"))?;
        let width = u32::from(geometry.width);
        let height = u32::from(geometry.height);
        if width == 0 || height == 0 {
            return Err("目标窗口尺寸为 0".into());
        }
        let translated = conn
            .translate_coordinates(window, root, 0, 0)
            .map_err(|error| format!("转换窗口坐标失败：{error}"))?
            .reply()
            .map_err(|error| format!("转换窗口坐标失败：{error}"))?;
        let x = i16::from(translated.dst_x).max(0) as i16;
        let y = i16::from(translated.dst_y).max(0) as i16;
        let reply = conn
            .get_image(
                ImageFormat::Z_PIXMAP,
                root,
                x,
                y,
                width as u16,
                height as u16,
                !0,
            )
            .map_err(|error| format!("截取屏幕区域失败：{error}"))?
            .reply()
            .map_err(|error| format!("截取屏幕区域失败：{error}"))?;
        let (bits_per_pixel, scanline_pad) = conn
            .setup()
            .pixmap_formats
            .iter()
            .find(|format| format.depth == reply.depth)
            .map(|format| {
                (
                    u32::from(format.bits_per_pixel),
                    u32::from(format.scanline_pad),
                )
            })
            .unwrap_or((32, 32));
        let row_bits = width * bits_per_pixel;
        let stride = ((row_bits + scanline_pad - 1) / scanline_pad * scanline_pad / 8) as usize;
        if bits_per_pixel != 32 {
            return Err(format!("不支持的 X11 像素格式：{bits_per_pixel} bpp"));
        }
        let mut rgba = Vec::with_capacity((width * height * 4) as usize);
        for row in 0..height as usize {
            let start = row * stride;
            let Some(line) = reply.data.get(start..start + width as usize * 4) else {
                return Err("X11 截图数据长度不足".into());
            };
            for pixel in line.chunks_exact(4) {
                rgba.extend_from_slice(&[pixel[2], pixel[1], pixel[0], 255]);
            }
        }
        let image = RgbaImage::from_raw(width, height, rgba)
            .ok_or_else(|| "构造 X11 截图图像失败".to_string())?;
        Ok(super::downscale(image, max_side))
    }
}

fn downscale(image: RgbaImage, max_side: u32) -> RgbaImage {
    if max_side == 0 {
        return image;
    }
    let (width, height) = image.dimensions();
    let long_side = width.max(height);
    if long_side <= max_side {
        return image;
    }
    let scale = max_side as f64 / long_side as f64;
    let new_width = (width as f64 * scale).round().max(1.0) as u32;
    let new_height = (height as f64 * scale).round().max(1.0) as u32;
    image::imageops::resize(
        &image,
        new_width,
        new_height,
        image::imageops::FilterType::Triangle,
    )
}

fn x11_activation_target() -> Option<ActivationTarget> {
    x11::activation_target()
}

fn x11_app_identity(target: ActivationTarget) -> Option<AppIdentity> {
    x11::app_identity(target)
}

fn x11_list_running_apps() -> Vec<AppIdentity> {
    x11::list_running_apps()
}

fn x11_activate_target(target: ActivationTarget) -> Result<(), String> {
    x11::activate_target(target)
}

fn x11_capture_window(target: ActivationTarget, max_side: u32) -> Result<RgbaImage, String> {
    x11::capture_window(target, max_side)
}
