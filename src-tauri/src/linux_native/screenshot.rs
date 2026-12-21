//! 非 KDE Wayland 截图回退：
//! - wlroots（Sway/Hyprland 等）：`zwlr_screencopy_manager_v1` 捕获当前输出；
//! - 其他 Wayland（GNOME 等）：`org.freedesktop.portal.Screenshot`（首次可能弹系统授权）。

use std::collections::HashMap;
use std::fs::File;
use std::io::Read;
use std::os::fd::{AsFd, FromRawFd};
use std::sync::atomic::{AtomicBool, Ordering};

use image::imageops::FilterType;
use image::RgbaImage;
use wayland_client::globals::{registry_queue_init, GlobalListContents};
use wayland_client::protocol::{wl_buffer, wl_output, wl_registry, wl_shm, wl_shm_pool};
use wayland_client::{delegate_noop, Connection, Dispatch, QueueHandle, WEnum};
use wayland_protocols_wlr::screencopy::v1::client::zwlr_screencopy_frame_v1::{
    self, ZwlrScreencopyFrameV1,
};
use wayland_protocols_wlr::screencopy::v1::client::zwlr_screencopy_manager_v1::ZwlrScreencopyManagerV1;

use super::portal::{
    call_request, interface_available, next_token, owned_str, portal_request_path, value_str,
};

static PORTAL_DENIED: AtomicBool = AtomicBool::new(false);

struct CapturedBuffer {
    file: File,
    buffer: wl_buffer::WlBuffer,
    width: u32,
    height: u32,
    y_invert: bool,
}

struct CaptureState {
    shm: wl_shm::WlShm,
    qh: QueueHandle<CaptureState>,
    buffer: Option<CapturedBuffer>,
    y_invert: bool,
    done: bool,
    failed: bool,
}

impl Dispatch<wl_registry::WlRegistry, GlobalListContents> for CaptureState {
    fn event(
        _state: &mut Self,
        _proxy: &wl_registry::WlRegistry,
        _event: wl_registry::Event,
        _data: &GlobalListContents,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
    ) {
    }
}

delegate_noop!(CaptureState: ignore wl_shm::WlShm);
delegate_noop!(CaptureState: ignore wl_shm_pool::WlShmPool);
delegate_noop!(CaptureState: ignore wl_buffer::WlBuffer);
delegate_noop!(CaptureState: ignore wl_output::WlOutput);
delegate_noop!(CaptureState: ignore ZwlrScreencopyManagerV1);

impl Dispatch<ZwlrScreencopyFrameV1, ()> for CaptureState {
    fn event(
        state: &mut Self,
        frame: &ZwlrScreencopyFrameV1,
        event: zwlr_screencopy_frame_v1::Event,
        _data: &(),
        _conn: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        match event {
            zwlr_screencopy_frame_v1::Event::Buffer {
                format,
                width,
                height,
                stride,
            } => {
                let WEnum::Value(format) = format else {
                    state.failed = true;
                    return;
                };
                if !matches!(format, wl_shm::Format::Argb8888 | wl_shm::Format::Xrgb8888) {
                    state.failed = true;
                    return;
                }
                let size = u64::from(stride) * u64::from(height);
                if width == 0 || height == 0 || stride < width * 4 || size > i32::MAX as u64 {
                    state.failed = true;
                    return;
                }
                let name = std::ffi::CString::new("sayit-screencopy").unwrap_or_default();
                let fd = unsafe { libc::memfd_create(name.as_ptr(), libc::MFD_CLOEXEC) };
                if fd < 0 {
                    state.failed = true;
                    return;
                }
                if unsafe { libc::ftruncate(fd, size as i64) } != 0 {
                    unsafe { libc::close(fd) };
                    state.failed = true;
                    return;
                }
                let file = unsafe { File::from_raw_fd(fd) };
                let pool = state
                    .shm
                    .create_pool(file.as_fd(), size as i32, qh, ());
                let buffer = pool.create_buffer(
                    0,
                    width as i32,
                    height as i32,
                    stride as i32,
                    format,
                    qh,
                    (),
                );
                pool.destroy();
                frame.copy(&buffer);
                state.buffer = Some(CapturedBuffer {
                    file,
                    buffer,
                    width,
                    height,
                    y_invert: state.y_invert,
                });
            }
            zwlr_screencopy_frame_v1::Event::Flags { flags } => {
                if let WEnum::Value(flags) = flags {
                    let y_invert = flags.contains(zwlr_screencopy_frame_v1::Flags::YInvert);
                    state.y_invert = y_invert;
                    if let Some(buffer) = state.buffer.as_mut() {
                        buffer.y_invert = y_invert;
                    }
                }
            }
            zwlr_screencopy_frame_v1::Event::Ready { .. } => {
                state.done = true;
            }
            zwlr_screencopy_frame_v1::Event::Failed => {
                state.failed = true;
                state.done = true;
            }
            _ => {}
        }
    }
}

fn read_buffer(buffer: &mut CapturedBuffer) -> Result<RgbaImage, String> {
    let stride = buffer.width.checked_mul(4).ok_or("截图尺寸过大")?;
    let size = u64::from(stride) * u64::from(buffer.height);
    if size > usize::MAX as u64 {
        return Err("截图尺寸过大".into());
    }
    let mut raw = vec![0u8; size as usize];
    use std::io::Seek;
    buffer
        .file
        .seek(std::io::SeekFrom::Start(0))
        .map_err(|error| format!("读取截图缓冲失败：{error}"))?;
    buffer
        .file
        .read_exact(&mut raw)
        .map_err(|error| format!("读取截图缓冲失败：{error}"))?;
    let mut rgba = Vec::with_capacity((buffer.width * buffer.height * 4) as usize);
    for y in 0..buffer.height as usize {
        let src_y = if buffer.y_invert {
            buffer.height as usize - 1 - y
        } else {
            y
        };
        let row = &raw[src_y * stride as usize..src_y * stride as usize + stride as usize];
        for pixel in row.chunks_exact(4) {
            // wl_shm Argb8888/Xrgb8888 在内存中的字节序是 B,G,R,A/X。
            rgba.extend_from_slice(&[pixel[2], pixel[1], pixel[0], 255]);
        }
    }
    buffer.buffer.destroy();
    RgbaImage::from_raw(buffer.width, buffer.height, rgba)
        .ok_or_else(|| "截图像素数据无效".to_string())
}

fn downscale_if_needed(image: RgbaImage, max_side: u32) -> RgbaImage {
    if max_side == 0 || image.width().max(image.height()) <= max_side {
        return image;
    }
    let scale = max_side as f64 / f64::from(image.width().max(image.height()));
    let width = ((f64::from(image.width()) * scale).round() as u32).max(1);
    let height = ((f64::from(image.height()) * scale).round() as u32).max(1);
    image::imageops::resize(&image, width, height, FilterType::Triangle)
}

/// wlroots `zwlr_screencopy_manager_v1` 截取第一个输出。
pub(crate) fn capture_wlr(max_side: u32) -> Result<RgbaImage, String> {
    let conn =
        Connection::connect_to_env().map_err(|error| format!("连接 Wayland 失败：{error}"))?;
    let (globals, mut queue) = registry_queue_init::<CaptureState>(&conn)
        .map_err(|error| format!("读取 Wayland globals 失败：{error}"))?;
    let qh = queue.handle();
    let manager = globals
        .bind::<ZwlrScreencopyManagerV1, _, _>(&qh, 1..=3, ())
        .map_err(|error| format!("当前合成器不支持 wlr-screencopy：{error}"))?;
    let shm = globals
        .bind::<wl_shm::WlShm, _, _>(&qh, 1..=1, ())
        .map_err(|error| format!("合成器未提供 wl_shm：{error}"))?;
    let output_global = globals
        .contents()
        .clone_list()
        .into_iter()
        .find(|global| global.interface == "wl_output")
        .ok_or_else(|| "没有可用的 Wayland 输出".to_string())?;
    let output: wl_output::WlOutput =
        globals
            .registry()
            .bind(output_global.name, output_global.version.min(4), &qh, ());
    let mut state = CaptureState {
        shm,
        qh,
        buffer: None,
        y_invert: false,
        done: false,
        failed: false,
    };
    let _ = queue.roundtrip(&mut state);
    let frame = manager.capture_output(0, &output, &state.qh, ());
    for _ in 0..3 {
        if state.done {
            break;
        }
        queue
            .roundtrip(&mut state)
            .map_err(|error| format!("等待截图失败：{error}"))?;
    }
    let _ = frame;
    if state.failed || !state.done {
        return Err("wlroots 截图失败".into());
    }
    let mut buffer = state
        .buffer
        .take()
        .ok_or_else(|| "wlroots 截图未返回缓冲".to_string())?;
    let image = read_buffer(&mut buffer)?;
    frame.destroy();
    manager.destroy();
    Ok(downscale_if_needed(image, max_side))
}

fn decode_file_uri(uri: &str) -> Option<String> {
    let rest = uri.strip_prefix("file://")?;
    let path = if rest.starts_with('/') {
        rest.to_string()
    } else {
        let (_, path) = rest.split_once('/')?;
        format!("/{path}")
    };
    let bytes = path.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'%' && index + 2 < bytes.len() {
            let hex = std::str::from_utf8(&bytes[index + 1..index + 3]).ok()?;
            if let Ok(value) = u8::from_str_radix(hex, 16) {
                out.push(value);
                index += 3;
                continue;
            }
        }
        out.push(bytes[index]);
        index += 1;
    }
    String::from_utf8(out).ok()
}

/// `org.freedesktop.portal.Screenshot` 回退（GNOME 等无 wlr-screencopy 的合成器）。
pub(crate) fn capture_portal(max_side: u32) -> Result<RgbaImage, String> {
    if PORTAL_DENIED.load(Ordering::Relaxed) {
        return Err("已拒绝截图授权，本次会话不再请求桌面截图".into());
    }
    if !interface_available("org.freedesktop.portal.Screenshot") {
        return Err("当前桌面不支持 xdg-desktop-portal Screenshot".into());
    }
    let conn = zbus::blocking::Connection::session()
        .map_err(|error| format!("连接 D-Bus 失败：{error}"))?;
    let token = next_token("screenshot");
    let path = portal_request_path(&conn, &token);
    let mut options: HashMap<String, zbus::zvariant::OwnedValue> = HashMap::new();
    options.insert("handle_token".into(), owned_str(token));
    options.insert("interactive".into(), zbus::zvariant::OwnedValue::from(false));
    let results = match call_request(
        &conn,
        "org.freedesktop.portal.Screenshot",
        "Screenshot",
        &path,
        &("", options),
    ) {
        Ok(results) => results,
        Err(error) => {
            if error.contains("response=1") || error.contains("取消") || error.contains("拒绝") {
                PORTAL_DENIED.store(true, Ordering::Relaxed);
            }
            return Err(error);
        }
    };
    let uri = results
        .get("uri")
        .and_then(value_str)
        .ok_or_else(|| "portal 截图结果缺少 uri".to_string())?;
    let file_path = decode_file_uri(&uri).ok_or_else(|| "portal 截图 uri 无效".to_string())?;
    let bytes = std::fs::read(&file_path).map_err(|error| format!("读取桌面截图失败：{error}"))?;
    let _ = std::fs::remove_file(&file_path);
    let image = image::load_from_memory(&bytes).map_err(|error| format!("解码桌面截图失败：{error}"))?;
    Ok(downscale_if_needed(image.to_rgba8(), max_side))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decodes_portal_file_uri_with_escapes() {
        assert_eq!(
            decode_file_uri("file:///tmp/sayit%20shot.png").as_deref(),
            Some("/tmp/sayit shot.png")
        );
        assert_eq!(decode_file_uri("https://example.com/a.png"), None);
    }
}
