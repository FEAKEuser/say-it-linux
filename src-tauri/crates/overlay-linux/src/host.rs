//! Linux 原生浮窗宿主：Wayland layer-shell 窗口 + wl_shm 软件缓冲 + tiny-skia 渲染。
//!
//! 与 macOS 宿主同构：命令经通道投递到唯一的 overlay 线程，模型、文本引擎与
//! Wayland 连接都在该线程上，避免跨线程共享状态。

use crate::canvas::LinuxCanvas;
use crate::text::LinuxText;
use sayit_overlay_core::geom::{Point, PxRect};
use sayit_overlay_core::look::Look;
use sayit_overlay_core::spec::Placement;
use sayit_overlay_core::window::{
    CursorShape, Cx, FrameClock, Key, KeyInput, Modifiers, Ops, OverlayModel, PointerEvent,
    PointerModel, PointerStep, WindowEvent, WindowOp, CURSOR_POLL_INTERVAL,
};
use std::any::Any;
use std::collections::{BTreeMap, HashMap, VecDeque};
use std::fs::File;
use std::os::fd::{AsFd, AsRawFd, FromRawFd};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, LazyLock, Mutex, OnceLock};
use std::time::{Duration, Instant};
use wayland_client::globals::{registry_queue_init, GlobalListContents};
use wayland_client::protocol::{
    wl_buffer, wl_compositor, wl_keyboard, wl_output, wl_pointer, wl_region, wl_registry, wl_seat,
    wl_shm, wl_shm_pool, wl_surface,
};
use wayland_client::{delegate_noop, Connection, Dispatch, EventQueue, Proxy, QueueHandle, WEnum};
use wayland_protocols::wp::cursor_shape::v1::client::{
    wp_cursor_shape_device_v1, wp_cursor_shape_manager_v1,
};
use wayland_protocols::wp::fractional_scale::v1::client::{
    wp_fractional_scale_manager_v1, wp_fractional_scale_v1,
};
use wayland_protocols::wp::viewporter::client::{wp_viewport, wp_viewporter};
use wayland_protocols::xdg::xdg_output::zv1::client::{zxdg_output_manager_v1, zxdg_output_v1};
use wayland_protocols_wlr::layer_shell::v1::client::{zwlr_layer_shell_v1, zwlr_layer_surface_v1};
use xkbcommon::xkb;

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct WindowId(pub u32);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct OutputKey(u32);

#[derive(Clone)]
pub(crate) struct OutputInfo {
    pub key: u32,
    pub output: wl_output::WlOutput,
    pub logical_x: f64,
    pub logical_y: f64,
    pub logical_w: f64,
    pub logical_h: f64,
    pub scale: f64,
}

impl OutputInfo {
    fn physical_rect(&self) -> PxRect {
        PxRect::new(
            (self.logical_x * self.scale).round() as i32,
            (self.logical_y * self.scale).round() as i32,
            (self.logical_w * self.scale).round() as i32,
            (self.logical_h * self.scale).round() as i32,
        )
    }
    pub(crate) fn dpi(&self) -> u32 {
        sayit_overlay_core::screen::dpi_for_scale(self.scale).clamp(24, 768)
    }
}

#[derive(Clone)]
pub(crate) struct Platform {
    pub compositor: wl_compositor::WlCompositor,
    pub shm: wl_shm::WlShm,
    pub layer_shell: zwlr_layer_shell_v1::ZwlrLayerShellV1,
    pub fractional_scale: Option<wp_fractional_scale_manager_v1::WpFractionalScaleManagerV1>,
    pub viewporter: Option<wp_viewporter::WpViewporter>,
    pub outputs: Vec<OutputInfo>,
    pub primary: u32,
}

struct OutputData {
    output: wl_output::WlOutput,
    _xdg: Option<zxdg_output_v1::ZxdgOutputV1>,
    logical_x: f64,
    logical_y: f64,
    logical_w: f64,
    logical_h: f64,
    wl_scale: i32,
    mode_w: i32,
    mode_h: i32,
    name: Option<String>,
}

impl OutputData {
    fn info(&self, key: u32) -> Option<OutputInfo> {
        if self.logical_w <= 0.0 || self.logical_h <= 0.0 {
            return None;
        }
        let scale = if self.mode_w > 0 && self.mode_h > 0 {
            let sx = f64::from(self.mode_w) / self.logical_w;
            let sy = f64::from(self.mode_h) / self.logical_h;
            if sx.is_finite() && sx > 0.25 && sx < 8.0 {
                sx.max(sy).clamp(0.25, 8.0)
            } else {
                f64::from(self.wl_scale.max(1))
            }
        } else {
            f64::from(self.wl_scale.max(1))
        };
        Some(OutputInfo {
            key,
            output: self.output.clone(),
            logical_x: self.logical_x,
            logical_y: self.logical_y,
            logical_w: self.logical_w,
            logical_h: self.logical_h,
            scale,
        })
    }
}

#[derive(Clone, Debug)]
enum PendingEvent {
    Configure {
        window: WindowId,
        serial: u32,
    },
    Closed {
        window: WindowId,
    },
    PreferredScale {
        window: WindowId,
        scale_120: u32,
    },
    PointerEnter {
        window: WindowId,
        x: f64,
        y: f64,
    },
    PointerLeave {
        window: WindowId,
    },
    PointerMotion {
        window: WindowId,
        x: f64,
        y: f64,
    },
    PointerButton {
        window: WindowId,
        button: u32,
        pressed: bool,
    },
    PointerAxis {
        window: WindowId,
        value: f64,
    },
    Key {
        window: WindowId,
        input: KeyInput,
    },
    Focus {
        window: WindowId,
        focused: bool,
    },
}

pub(crate) struct RenderCx<'a> {
    pub now: Instant,
    pub text: &'a LinuxText,
    pub look: Look,
    pub outputs: &'a [OutputInfo],
    pub primary: u32,
}

impl RenderCx<'_> {
    fn primary_output(&self) -> Option<&OutputInfo> {
        self.outputs
            .iter()
            .find(|o| o.key == self.primary)
            .or_else(|| self.outputs.first())
    }

    fn output_for_point(&self, x: i32, y: i32) -> Option<&OutputInfo> {
        self.outputs.iter().find(|o| {
            let r = o.physical_rect();
            x >= r.x && x < r.x + r.width && y >= r.y && y < r.y + r.height
        })
    }

    fn output_for_bounds(
        &self,
        bounds: PxRect,
        placement: Placement,
        hint: Option<u32>,
    ) -> Option<&OutputInfo> {
        if placement == Placement::FollowFocus {
            if let Some(cursor) = cursor_px() {
                if let Some(found) = self.output_for_point(cursor.0, cursor.1) {
                    return Some(found);
                }
            }
        }
        let cx = bounds.x + bounds.width / 2;
        let cy = bounds.y + bounds.height / 2;
        if let Some(found) = self.output_for_point(cx, cy) {
            return Some(found);
        }
        if let Some(key) = hint {
            if let Some(found) = self.outputs.iter().find(|o| o.key == key) {
                let rect = found.physical_rect();
                if bounds.x < rect.x + rect.width
                    && bounds.x + bounds.width > rect.x
                    && bounds.y < rect.y + rect.height
                    && bounds.y + bounds.height > rect.y
                {
                    return Some(found);
                }
            }
        }
        self.primary_output().or_else(|| self.outputs.first())
    }

    fn model_cx<'a>(
        &'a self,
        placement: Placement,
        dpi: u32,
        hint: Option<u32>,
    ) -> Cx<'a, LinuxText> {
        let screen = if placement == Placement::FollowFocus {
            cursor_px()
                .and_then(|(x, y)| self.output_for_point(x, y))
                .or_else(|| hint.and_then(|key| self.outputs.iter().find(|o| o.key == key)))
                .or_else(|| self.primary_output())
        } else {
            None
        };
        let (out_dpi, area) = match screen {
            Some(out) => {
                let full = out.physical_rect();
                let area = work_area_logical()
                    .map(|(x, y, w, h)| {
                        PxRect::new(
                            (f64::from(x) * out.scale).round() as i32,
                            (f64::from(y) * out.scale).round() as i32,
                            (f64::from(w) * out.scale).round() as i32,
                            (f64::from(h) * out.scale).round() as i32,
                        )
                    })
                    .filter(|wa| {
                        // 只采用与当前输出有交集的工作区（KWin 报告的是活动屏）。
                        wa.x < full.x + full.width
                            && wa.x + wa.width > full.x
                            && wa.y < full.y + full.height
                            && wa.y + wa.height > full.y
                    })
                    .unwrap_or(full);
                (out.dpi(), area)
            }
            None => (
                dpi,
                self.primary_output()
                    .map(|o| o.physical_rect())
                    .unwrap_or_default(),
            ),
        };
        Cx {
            now: self.now,
            dpi: out_dpi,
            area,
            text: self.text,
        }
    }
}

pub(crate) trait AnyHost {
    fn as_any_mut(&mut self) -> &mut dyn Any;
    fn deadline(&self) -> Option<Instant>;
    fn frame(&mut self, cx: &mut RenderCx);
    fn redraw(&mut self, cx: &mut RenderCx);
    fn outputs_changed(&mut self, cx: &mut RenderCx) {
        self.redraw(cx);
    }
    fn look(&mut self, cx: &mut RenderCx);
    fn pointer_event(&mut self, event: PointerEvent, cx: &mut RenderCx);
    fn key(&mut self, input: KeyInput, cx: &mut RenderCx);
    fn configure(&mut self, serial: u32, cx: &mut RenderCx);
    fn closed(&mut self, cx: &mut RenderCx);
    fn preferred_scale(&mut self, scale_120: u32, cx: &mut RenderCx);
    fn focus_changed(&mut self, focused: bool, cx: &mut RenderCx);
    fn cursor_shape(&self) -> CursorShape;
    fn surface_id(&self) -> Option<wayland_client::backend::ObjectId>;
    fn pointer_enter_at(&mut self, x: f64, y: f64, cx: &mut RenderCx);
    fn pointer_motion_at(&mut self, x: f64, y: f64, cx: &mut RenderCx);
    fn pointer_button_at(&mut self, button: u32, pressed: bool, cx: &mut RenderCx);
    fn pointer_axis_at(&mut self, value: f64, cx: &mut RenderCx);
}

pub(crate) type HostJob = Box<dyn FnOnce(&mut dyn AnyHost, &mut RenderCx) + Send>;
pub(crate) type Factory = Box<
    dyn FnOnce(&mut RenderCx, &QueueHandle<OverlayState>, &Platform) -> Box<dyn AnyHost> + Send,
>;

pub(crate) enum Message {
    Install(WindowId, Factory),
    Host(WindowId, HostJob),
    Look(Look),
}

struct ShmBuffer {
    buffer: wl_buffer::WlBuffer,
    mmap: memmap2::MmapMut,
    width: u32,
    height: u32,
    busy: Arc<AtomicBool>,
}

impl Drop for ShmBuffer {
    fn drop(&mut self) {
        if self.buffer.is_alive() {
            self.buffer.destroy();
        }
    }
}

struct SurfaceState {
    surface: wl_surface::WlSurface,
    layer_surface: zwlr_layer_surface_v1::ZwlrLayerSurfaceV1,
    fractional_scale: Option<wp_fractional_scale_v1::WpFractionalScaleV1>,
    viewport: Option<wp_viewport::WpViewport>,
    preferred_scale_120: Option<u32>,
    output_key: u32,
    configured: bool,
    logical_w: u32,
    logical_h: u32,
    margin: (i32, i32),
    buffers: Vec<ShmBuffer>,
}

#[derive(Clone, Copy)]
struct DragState {
    start_screen: (i32, i32),
    start_bounds: PxRect,
}

pub struct Host<M: OverlayModel<LinuxText> + 'static> {
    id: WindowId,
    placement: Placement,
    focusable: bool,
    interactive: bool,
    model: M,
    pointer: M::Pointer,
    action: fn(M::Action),
    qh: QueueHandle<OverlayState>,
    platform: Platform,
    dpi: u32,
    clock: FrameClock,
    cursor_poll_at: Option<Instant>,
    surface: Option<SurfaceState>,
    bounds: PxRect,
    visible: bool,
    drag: Option<DragState>,
    last_surface_pos: (f64, f64),
    last_pointer_screen: (i32, i32),
    left_down: bool,
    want_focus: bool,
    focused: bool,
}

impl<M: OverlayModel<LinuxText> + 'static> Host<M> {
    pub fn new(
        id: WindowId,
        placement: Placement,
        model: M,
        dpi: u32,
        action: fn(M::Action),
        qh: QueueHandle<OverlayState>,
        platform: Platform,
        focusable: bool,
        click_through: bool,
    ) -> Self {
        Self {
            id,
            placement,
            focusable,
            interactive: !click_through,
            model,
            pointer: M::Pointer::default(),
            action,
            qh,
            platform,
            dpi: dpi.clamp(24, 768),
            clock: FrameClock::new(),
            cursor_poll_at: None,
            surface: None,
            bounds: PxRect::default(),
            visible: false,
            drag: None,
            last_surface_pos: (0.0, 0.0),
            last_pointer_screen: (0, 0),
            left_down: false,
            want_focus: false,
            focused: false,
        }
    }

    fn pointer_scale(&self) -> f64 {
        if let Some(s) = &self.surface {
            if let Some(ps) = s.preferred_scale_120 {
                return f64::from(ps) / 120.0;
            }
        }
        self.current_scale_fallback()
    }

    fn current_scale_fallback(&self) -> f64 {
        self.platform
            .outputs
            .iter()
            .find(|o| o.key == self.platform.primary)
            .or_else(|| self.platform.outputs.first())
            .map(|o| o.scale)
            .unwrap_or(1.0)
    }

    fn client_point(&self, surface_x: f64, surface_y: f64) -> ((i32, i32), (i32, i32)) {
        let scale = self.pointer_scale();
        let client = (
            (surface_x * scale).round() as i32,
            (surface_y * scale).round() as i32,
        );
        let screen = (self.bounds.x + client.0, self.bounds.y + client.1);
        (client, screen)
    }

    fn sync_clock(&mut self, now: Instant) {
        let want_frames = self.model.wants_frames(now);
        self.clock.sync(want_frames);
        let wakeup = (!want_frames)
            .then(|| self.model.next_wakeup(now))
            .flatten();
        self.clock.sync_wakeup(wakeup);
        if self.model.wants_cursor_poll() {
            if self.cursor_poll_at.is_none() {
                self.cursor_poll_at = Some(now + CURSOR_POLL_INTERVAL);
            }
        } else {
            self.cursor_poll_at = None;
        }
    }

    pub(crate) fn apply_command(&mut self, command: M::Command, cx: &mut RenderCx) {
        let ops = {
            let model_cx = cx.model_cx(
                self.placement,
                self.dpi,
                self.surface.as_ref().map(|s| s.output_key),
            );
            self.model.apply(command, &model_cx)
        };
        self.execute(ops, cx);
    }

    fn execute(&mut self, ops: Ops<M::Action>, cx: &mut RenderCx) {
        for op in ops {
            match op {
                WindowOp::Redraw => self.redraw(cx),
                WindowOp::Hide => self.hide_surface(),
                WindowOp::RaiseTopmost => {
                    // layer-shell 已在 overlay 层；保持现有 surface，不重建以免闪烁。
                }
                WindowOp::SetBounds(bounds) => {
                    self.bounds = bounds;
                    self.reposition_surface(cx, true);
                }
                WindowOp::MoveTo { x, y } => {
                    self.bounds.x = x;
                    self.bounds.y = y;
                    self.reposition_surface(cx, false);
                }
                WindowOp::SetInteractive(value) => {
                    self.interactive = value;
                    self.apply_input_region();
                }
                WindowOp::TrackMouseLeave => {}
                WindowOp::BeginSystemDrag => self.begin_drag(),
                WindowOp::Focus => self.request_focus(),
                WindowOp::Action(action) => (self.action)(action),
            }
        }
        self.sync_clock(cx.now);
    }

    fn begin_drag(&mut self) {
        if self.drag.is_some() {
            return;
        }
        self.drag = Some(DragState {
            start_screen: self.last_pointer_screen,
            start_bounds: self.bounds,
        });
        // 与 macOS performWindowDrag 后补发 CaptureLost 对齐。
        let steps = {
            let hit = self.model.hit();
            self.pointer.event(PointerEvent::CaptureLost, &hit)
        };
        self.execute_pointer_steps(steps, None);
    }

    fn finish_drag(&mut self, cx: &mut RenderCx) {
        self.drag = None;
        let bounds = self.bounds;
        let ops = {
            let model_cx = cx.model_cx(
                self.placement,
                self.dpi,
                self.surface.as_ref().map(|s| s.output_key),
            );
            self.model
                .window_event(WindowEvent::SystemDragEnded { bounds }, &model_cx)
        };
        self.execute(ops, cx);
    }

    fn request_focus(&mut self) {
        if !self.focusable {
            return;
        }
        self.want_focus = true;
        if let Some(surf) = &self.surface {
            surf.layer_surface.set_keyboard_interactivity(
                zwlr_layer_surface_v1::KeyboardInteractivity::Exclusive,
            );
            surf.surface.commit();
        }
    }

    fn keyboard_interactivity(&self) -> zwlr_layer_surface_v1::KeyboardInteractivity {
        if !self.focusable {
            return zwlr_layer_surface_v1::KeyboardInteractivity::None;
        }
        if self.want_focus || self.focused {
            zwlr_layer_surface_v1::KeyboardInteractivity::Exclusive
        } else {
            zwlr_layer_surface_v1::KeyboardInteractivity::OnDemand
        }
    }

    fn hide_surface(&mut self) {
        self.destroy_surface();
        self.visible = false;
        self.want_focus = false;
        self.focused = false;
        self.drag = None;
    }

    fn destroy_surface(&mut self) {
        if let Some(surf) = self.surface.take() {
            if let Some(viewport) = &surf.viewport {
                if viewport.is_alive() {
                    viewport.destroy();
                }
            }
            if let Some(fs) = &surf.fractional_scale {
                if fs.is_alive() {
                    fs.destroy();
                }
            }
            if surf.layer_surface.is_alive() {
                if surf.layer_surface.version() >= 3 {
                    surf.layer_surface.destroy();
                } else {
                    surf.layer_surface.set_size(0, 0);
                    surf.surface.commit();
                }
            }
            if surf.surface.is_alive() {
                surf.surface.destroy();
            }
        }
    }

    fn create_surface(&mut self, output: &OutputInfo) {
        let surface = self.platform.compositor.create_surface(&self.qh, self.id);
        let fractional_scale = self
            .platform
            .fractional_scale
            .as_ref()
            .map(|mgr| mgr.get_fractional_scale(&surface, &self.qh, self.id));
        let viewport = self
            .platform
            .viewporter
            .as_ref()
            .map(|vp| vp.get_viewport(&surface, &self.qh, ()));
        let layer_surface = self.platform.layer_shell.get_layer_surface(
            &surface,
            Some(&output.output),
            zwlr_layer_shell_v1::Layer::Overlay,
            "sayit".to_string(),
            &self.qh,
            self.id,
        );
        self.surface = Some(SurfaceState {
            surface,
            layer_surface,
            fractional_scale,
            viewport,
            preferred_scale_120: None,
            output_key: output.key,
            configured: false,
            logical_w: 0,
            logical_h: 0,
            margin: (0, 0),
            buffers: Vec::new(),
        });
    }

    fn apply_input_region(&mut self) {
        let Some(surf) = self.surface.as_mut() else {
            return;
        };
        let region = self.platform.compositor.create_region(&self.qh, ());
        if self.interactive && surf.logical_w > 0 && surf.logical_h > 0 {
            region.add(0, 0, surf.logical_w as i32, surf.logical_h as i32);
        }
        surf.surface.set_input_region(Some(&region));
        region.destroy();
        surf.surface.commit();
    }

    fn apply_layer_geometry(&mut self, output: &OutputInfo, logical_w: u32, logical_h: u32) {
        let interactivity = self.keyboard_interactivity();
        let region = self.platform.compositor.create_region(&self.qh, ());
        if self.interactive && logical_w > 0 && logical_h > 0 {
            region.add(0, 0, logical_w as i32, logical_h as i32);
        }
        let Some(surf) = self.surface.as_mut() else {
            region.destroy();
            return;
        };
        let local_x = (f64::from(self.bounds.x) - output.logical_x * output.scale) / output.scale;
        let local_y = (f64::from(self.bounds.y) - output.logical_y * output.scale) / output.scale;
        let margin = (local_y.round() as i32, local_x.round() as i32);
        surf.surface.set_input_region(Some(&region));
        region.destroy();
        surf.layer_surface
            .set_anchor(zwlr_layer_surface_v1::Anchor::Top | zwlr_layer_surface_v1::Anchor::Left);
        surf.layer_surface.set_exclusive_zone(-1);
        surf.layer_surface.set_size(logical_w, logical_h);
        surf.layer_surface.set_margin(margin.0, 0, 0, margin.1);
        surf.layer_surface.set_keyboard_interactivity(interactivity);
        surf.logical_w = logical_w;
        surf.logical_h = logical_h;
        surf.margin = margin;
        surf.surface.commit();
    }

    fn reposition_surface(&mut self, cx: &mut RenderCx, allow_resize: bool) {
        let compositor = self.platform.compositor.clone();
        let qh = self.qh.clone();
        let interactive = self.interactive;
        let Some(surf) = self.surface.as_mut() else {
            return;
        };
        let Some(output) = cx
            .output_for_bounds(self.bounds, self.placement, Some(surf.output_key))
            .cloned()
        else {
            return;
        };
        if output.key != surf.output_key {
            self.destroy_surface();
            self.redraw_inner(cx);
            return;
        }
        let local_x = (f64::from(self.bounds.x) - output.logical_x * output.scale) / output.scale;
        let local_y = (f64::from(self.bounds.y) - output.logical_y * output.scale) / output.scale;
        let margin = (local_y.round() as i32, local_x.round() as i32);
        if allow_resize && surf.logical_w > 0 {
            let logical_w = ((self.bounds.width as f64) / output.scale).round().max(1.0) as u32;
            let logical_h = ((self.bounds.height as f64) / output.scale)
                .round()
                .max(1.0) as u32;
            if logical_w != surf.logical_w || logical_h != surf.logical_h {
                let region = compositor.create_region(&qh, ());
                if interactive {
                    region.add(0, 0, logical_w as i32, logical_h as i32);
                }
                surf.surface.set_input_region(Some(&region));
                region.destroy();
                surf.layer_surface.set_size(logical_w, logical_h);
                surf.layer_surface.set_margin(margin.0, 0, 0, margin.1);
                surf.logical_w = logical_w;
                surf.logical_h = logical_h;
                surf.margin = margin;
                surf.surface.commit();
                return;
            }
        }
        if surf.margin != margin {
            surf.layer_surface.set_margin(margin.0, 0, 0, margin.1);
            surf.margin = margin;
            surf.surface.commit();
        }
    }

    fn redraw_inner(&mut self, cx: &mut RenderCx) {
        let Some(spec) = ({
            let model_cx = cx.model_cx(
                self.placement,
                self.dpi,
                self.surface.as_ref().map(|s| s.output_key),
            );
            self.model.prepare_frame(&model_cx)
        }) else {
            self.hide_surface();
            return;
        };
        if !(24..=768).contains(&spec.dpi) || spec.bounds.width <= 0 || spec.bounds.height <= 0 {
            return;
        }
        let alpha = if spec.alpha.is_finite() {
            spec.alpha.clamp(0.0, 1.0)
        } else {
            0.0
        };
        self.bounds = spec.bounds;
        self.visible = true;
        let hint = self.surface.as_ref().map(|s| s.output_key);
        let Some(output) = cx
            .output_for_bounds(spec.bounds, self.placement, hint)
            .cloned()
        else {
            return;
        };
        let needs_new = match &self.surface {
            Some(s) => s.output_key != output.key,
            None => true,
        };
        if needs_new {
            self.destroy_surface();
            self.create_surface(&output);
        }
        let logical_w = ((spec.bounds.width as f64) / output.scale).round().max(1.0) as u32;
        let logical_h = ((spec.bounds.height as f64) / output.scale)
            .round()
            .max(1.0) as u32;
        let ps = self
            .surface
            .as_ref()
            .and_then(|s| s.preferred_scale_120)
            .map(|v| f64::from(v) / 120.0)
            .unwrap_or(output.scale);
        let buf_w = (f64::from(logical_w) * ps).round().max(1.0) as u32;
        let buf_h = (f64::from(logical_h) * ps).round().max(1.0) as u32;
        if buf_w == 0 || buf_h == 0 || buf_w > 8192 || buf_h > 8192 {
            return;
        }

        let configured = self.surface.as_ref().is_some_and(|s| s.configured);
        if !configured {
            self.apply_layer_geometry(&output, logical_w, logical_h);
            return;
        }
        let size_changed = self
            .surface
            .as_ref()
            .is_some_and(|s| s.logical_w != logical_w || s.logical_h != logical_h);
        if size_changed {
            self.apply_layer_geometry(&output, logical_w, logical_h);
            return;
        }
        // 尺寸未变：边距与缓冲在同一帧提交，避免只改边距触发额外 configure。
        {
            let local_x =
                (f64::from(self.bounds.x) - output.logical_x * output.scale) / output.scale;
            let local_y =
                (f64::from(self.bounds.y) - output.logical_y * output.scale) / output.scale;
            let margin = (local_y.round() as i32, local_x.round() as i32);
            let surf = self.surface.as_mut().expect("surface exists");
            if surf.margin != margin {
                surf.layer_surface.set_margin(margin.0, 0, 0, margin.1);
                surf.margin = margin;
            }
        }
        let Some(mut canvas) = LinuxCanvas::new(buf_w, buf_h, spec.dpi, cx.text) else {
            return;
        };
        self.model.draw(&mut canvas, cx.now);
        canvas.apply_opacity(alpha);
        let pixels = canvas.pixels();
        self.commit_pixels(buf_w, buf_h, pixels);
        self.sync_clock(cx.now);
    }

    fn commit_pixels(&mut self, width: u32, height: u32, pixels: &[u8]) {
        let Some(surf) = self.surface.as_mut() else {
            return;
        };
        let stride = width * 4;
        let size = stride as usize * height as usize;
        if size > i32::MAX as usize {
            return;
        }
        let mut index = surf.buffers.iter().position(|b| {
            b.width == width && b.height == height && !b.busy.load(Ordering::Acquire)
        });
        if index.is_none() {
            surf.buffers
                .retain(|b| b.width == width && b.height == height);
            index = surf
                .buffers
                .iter()
                .position(|b| !b.busy.load(Ordering::Acquire));
        }
        if index.is_none() && surf.buffers.len() < 3 {
            if let Some(buffer) = create_shm_buffer(&self.platform.shm, &self.qh, width, height) {
                surf.buffers.push(buffer);
                index = Some(surf.buffers.len() - 1);
            }
        }
        let Some(index) = index else {
            return;
        };
        let buffer = &mut surf.buffers[index];
        buffer.busy.store(true, Ordering::Release);
        write_pixels(&mut buffer.mmap, pixels);
        if let Some(viewport) = &surf.viewport {
            viewport.set_destination(surf.logical_w as i32, surf.logical_h as i32);
        } else {
            let ps = surf
                .preferred_scale_120
                .map(|v| f64::from(v) / 120.0)
                .unwrap_or(1.0);
            surf.surface.set_buffer_scale((ps.round() as i32).max(1));
        }
        surf.surface.attach(Some(&buffer.buffer), 0, 0);
        damage_surface(surf, width, height);
        surf.surface.commit();
    }

    fn dispatch_pointer(&mut self, event: PointerEvent, cx: &mut RenderCx) {
        if let Some(drag) = self.drag {
            match event {
                PointerEvent::Move { screen, .. } => {
                    let dx = screen.0 - drag.start_screen.0;
                    let dy = screen.1 - drag.start_screen.1;
                    let bounds = PxRect::new(
                        drag.start_bounds.x + dx,
                        drag.start_bounds.y + dy,
                        drag.start_bounds.width,
                        drag.start_bounds.height,
                    );
                    if bounds != self.bounds {
                        self.bounds = bounds;
                        self.reposition_surface(cx, false);
                        let ops = {
                            let model_cx = cx.model_cx(
                                self.placement,
                                self.dpi,
                                self.surface.as_ref().map(|s| s.output_key),
                            );
                            self.model.window_event(
                                WindowEvent::Moved {
                                    x: bounds.x,
                                    y: bounds.y,
                                },
                                &model_cx,
                            )
                        };
                        self.execute(ops, cx);
                    }
                    return;
                }
                PointerEvent::LeftUp { .. } => {
                    self.finish_drag(cx);
                    return;
                }
                _ => return,
            }
        }
        let steps = {
            let hit = self.model.hit();
            self.pointer.event(event, &hit)
        };
        self.execute_pointer_steps(steps, Some(cx));
    }

    fn execute_pointer_steps(
        &mut self,
        steps: Vec<PointerStep<M::Action, <M::Pointer as PointerModel>::Input>>,
        mut cx: Option<&mut RenderCx>,
    ) {
        for step in steps {
            match step {
                PointerStep::Op(op) => match op {
                    WindowOp::BeginSystemDrag => self.begin_drag(),
                    WindowOp::Action(action) => (self.action)(action),
                    WindowOp::TrackMouseLeave => {}
                    other => {
                        if let Some(cx) = cx.as_deref_mut() {
                            self.execute(vec![other], cx);
                        }
                    }
                },
                PointerStep::Model(input) => {
                    let ops = {
                        let Some(cx) = cx.as_deref() else {
                            continue;
                        };
                        let model_cx = cx.model_cx(
                            self.placement,
                            self.dpi,
                            self.surface.as_ref().map(|s| s.output_key),
                        );
                        self.model.input(input, &model_cx)
                    };
                    if let Some(cx) = cx.as_deref_mut() {
                        self.execute(ops, cx);
                    }
                }
            }
        }
    }

    fn surface_pointer_event(&mut self, event: PointerEvent, cx: &mut RenderCx) {
        if let PointerEvent::Move { client, screen } = event {
            self.last_pointer_screen = screen;
            let _ = client;
        }
        if let PointerEvent::LeftDown { screen, .. } = event {
            self.last_pointer_screen = screen;
            self.left_down = true;
        }
        if matches!(event, PointerEvent::LeftUp { .. }) {
            self.left_down = false;
        }
        self.dispatch_pointer(event, cx);
    }
}

fn damage_surface(surf: &mut SurfaceState, width: u32, height: u32) {
    if surf.surface.version() >= 4 {
        surf.surface
            .damage_buffer(0, 0, width as i32, height as i32);
    } else {
        let scale = surf
            .preferred_scale_120
            .map(|v| f64::from(v) / 120.0)
            .unwrap_or(1.0);
        let lw = (f64::from(width) / scale).ceil() as i32;
        let lh = (f64::from(height) / scale).ceil() as i32;
        surf.surface.damage(0, 0, lw, lh);
    }
}

fn write_pixels(mmap: &mut memmap2::MmapMut, rgba: &[u8]) {
    let len = mmap.len().min(rgba.len() / 4 * 4);
    for i in (0..len).step_by(4) {
        // tiny-skia 输出 RGBA；wl_shm Argb8888 在小端内存里是 B,G,R,A。
        mmap[i] = rgba[i + 2];
        mmap[i + 1] = rgba[i + 1];
        mmap[i + 2] = rgba[i];
        mmap[i + 3] = rgba[i + 3];
    }
}

fn create_shm_buffer(
    shm: &wl_shm::WlShm,
    qh: &QueueHandle<OverlayState>,
    width: u32,
    height: u32,
) -> Option<ShmBuffer> {
    let stride = width.checked_mul(4)?;
    let size = stride.checked_mul(height)?;
    if size == 0 || size > i32::MAX as u32 {
        return None;
    }
    let name = std::ffi::CString::new("sayit-overlay").ok()?;
    let fd = unsafe { libc::memfd_create(name.as_ptr(), libc::MFD_CLOEXEC) };
    if fd < 0 {
        return None;
    }
    if unsafe { libc::ftruncate(fd, i64::from(size)) } != 0 {
        unsafe { libc::close(fd) };
        return None;
    }
    let file = unsafe { File::from_raw_fd(fd) };
    let mmap = unsafe { memmap2::MmapMut::map_mut(&file).ok()? };
    let pool = shm.create_pool(file.as_fd(), size as i32, qh, ());
    let busy = Arc::new(AtomicBool::new(false));
    let buffer = pool.create_buffer(
        0,
        width as i32,
        height as i32,
        stride as i32,
        wl_shm::Format::Argb8888,
        qh,
        busy.clone(),
    );
    pool.destroy();
    Some(ShmBuffer {
        buffer,
        mmap,
        width,
        height,
        busy,
    })
}

impl<M: OverlayModel<LinuxText> + 'static> AnyHost for Host<M> {
    fn as_any_mut(&mut self) -> &mut dyn Any {
        self
    }
    fn deadline(&self) -> Option<Instant> {
        match (self.clock.next_deadline(), self.cursor_poll_at) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (a, b) => a.or(b),
        }
    }
    fn frame(&mut self, cx: &mut RenderCx) {
        if self.cursor_poll_at.is_some_and(|at| at <= cx.now) {
            self.cursor_poll_at = None;
            if let Some(screen) = cursor_px() {
                let ops = {
                    let model_cx = cx.model_cx(
                        self.placement,
                        self.dpi,
                        self.surface.as_ref().map(|s| s.output_key),
                    );
                    self.model.on_cursor_poll(screen, &model_cx)
                };
                self.execute(ops, cx);
            } else if self.model.wants_cursor_poll() {
                self.cursor_poll_at = Some(cx.now + CURSOR_POLL_INTERVAL);
            }
        }
        if self.clock.next_deadline().is_some_and(|d| d <= cx.now) {
            self.clock.clear_wakeup();
            let dt = self.clock.delta(cx.now);
            let ops = {
                let model_cx = cx.model_cx(
                    self.placement,
                    self.dpi,
                    self.surface.as_ref().map(|s| s.output_key),
                );
                self.model.on_frame(dt, &model_cx)
            };
            self.execute(ops, cx);
        }
    }
    fn redraw(&mut self, cx: &mut RenderCx) {
        self.redraw_inner(cx);
    }
    fn look(&mut self, cx: &mut RenderCx) {
        let ops = self.model.set_look(&cx.look);
        self.execute(ops, cx);
    }
    fn pointer_event(&mut self, event: PointerEvent, cx: &mut RenderCx) {
        self.surface_pointer_event(event, cx);
    }
    fn key(&mut self, input: KeyInput, cx: &mut RenderCx) {
        let ops = {
            let model_cx = cx.model_cx(
                self.placement,
                self.dpi,
                self.surface.as_ref().map(|s| s.output_key),
            );
            self.model.key(input, &model_cx)
        };
        self.execute(ops, cx);
    }
    fn configure(&mut self, serial: u32, cx: &mut RenderCx) {
        if let Some(surf) = self.surface.as_mut() {
            surf.layer_surface.ack_configure(serial);
            surf.configured = true;
        }
        self.redraw_inner(cx);
    }
    fn closed(&mut self, _cx: &mut RenderCx) {
        self.hide_surface();
    }
    fn preferred_scale(&mut self, scale_120: u32, cx: &mut RenderCx) {
        if let Some(surf) = self.surface.as_mut() {
            if surf.preferred_scale_120 != Some(scale_120) {
                surf.preferred_scale_120 = Some(scale_120);
                // 尺寸按新缩放重算：重新配置一次 layer surface。
                if surf.configured {
                    let w = surf.logical_w;
                    let h = surf.logical_h;
                    surf.layer_surface.set_size(w, h);
                    surf.surface.commit();
                }
            }
        }
        let _ = cx;
    }
    fn focus_changed(&mut self, focused: bool, cx: &mut RenderCx) {
        if !self.focusable {
            return;
        }
        if self.focused == focused {
            return;
        }
        self.focused = focused;
        if !focused {
            self.want_focus = false;
            if let Some(surf) = self.surface.as_ref() {
                if surf.layer_surface.version() >= 4 {
                    surf.layer_surface.set_keyboard_interactivity(
                        zwlr_layer_surface_v1::KeyboardInteractivity::OnDemand,
                    );
                    surf.surface.commit();
                }
            }
        }
        let ops = {
            let model_cx = cx.model_cx(
                self.placement,
                self.dpi,
                self.surface.as_ref().map(|s| s.output_key),
            );
            self.model
                .window_event(WindowEvent::Focus(focused), &model_cx)
        };
        self.execute(ops, cx);
    }
    fn cursor_shape(&self) -> CursorShape {
        let hit = self.model.hit();
        self.pointer.cursor(&hit)
    }
    fn surface_id(&self) -> Option<wayland_client::backend::ObjectId> {
        self.surface.as_ref().map(|s| s.surface.id())
    }
    fn pointer_enter_at(&mut self, x: f64, y: f64, cx: &mut RenderCx) {
        self.last_surface_pos = (x, y);
        let (client, screen) = self.client_point(x, y);
        self.surface_pointer_event(PointerEvent::Move { client, screen }, cx);
    }
    fn pointer_motion_at(&mut self, x: f64, y: f64, cx: &mut RenderCx) {
        self.last_surface_pos = (x, y);
        let (client, screen) = self.client_point(x, y);
        self.surface_pointer_event(PointerEvent::Move { client, screen }, cx);
    }
    fn pointer_button_at(&mut self, button: u32, pressed: bool, cx: &mut RenderCx) {
        let scale = self.pointer_scale();
        let client = (
            (self.last_surface_pos.0 * scale).round() as i32,
            (self.last_surface_pos.1 * scale).round() as i32,
        );
        let screen = (self.bounds.x + client.0, self.bounds.y + client.1);
        let event = match (button, pressed) {
            (0x110, true) => Some(PointerEvent::LeftDown { client, screen }),
            (0x110, false) => Some(PointerEvent::LeftUp { client }),
            (0x111, false) => Some(PointerEvent::RightUp { client }),
            _ => None,
        };
        if let Some(event) = event {
            self.surface_pointer_event(event, cx);
        }
    }
    fn pointer_axis_at(&mut self, value: f64, cx: &mut RenderCx) {
        let point = Point::new(
            self.last_surface_pos.0 as f32,
            self.last_surface_pos.1 as f32,
        );
        let ops = {
            let model_cx = cx.model_cx(
                self.placement,
                self.dpi,
                self.surface.as_ref().map(|s| s.output_key),
            );
            self.model.wheel(point, (-value / 15.0) as f32, &model_cx)
        };
        self.execute(ops, cx);
    }
}

// ---------------------------------------------------------------------------
// Wayland 状态与分发
// ---------------------------------------------------------------------------

pub(crate) struct OverlayState {
    qh: QueueHandle<OverlayState>,
    compositor: wl_compositor::WlCompositor,
    shm: wl_shm::WlShm,
    layer_shell: zwlr_layer_shell_v1::ZwlrLayerShellV1,
    fractional_scale: Option<wp_fractional_scale_manager_v1::WpFractionalScaleManagerV1>,
    viewporter: Option<wp_viewporter::WpViewporter>,
    cursor_shape_manager: Option<wp_cursor_shape_manager_v1::WpCursorShapeManagerV1>,
    cursor_device: Option<wp_cursor_shape_device_v1::WpCursorShapeDeviceV1>,
    seat: Option<wl_seat::WlSeat>,
    pointer: Option<wl_pointer::WlPointer>,
    keyboard: Option<wl_keyboard::WlKeyboard>,
    outputs: HashMap<u32, OutputData>,
    output_infos: Vec<OutputInfo>,
    primary: u32,
    xdg_output_manager: Option<zxdg_output_manager_v1::ZxdgOutputManagerV1>,
    outputs_dirty: bool,
    hosts: BTreeMap<WindowId, Box<dyn AnyHost>>,
    pending: VecDeque<PendingEvent>,
    pointer_focus: Option<WindowId>,
    pointer_enter_serial: u32,
    keyboard_focus: Option<WindowId>,
    xkb_context: xkb::Context,
    xkb_state: Option<xkb::State>,
    look: Look,
    text: LinuxText,
    surface_ids: HashMap<wayland_client::backend::ObjectId, WindowId>,
}

impl OverlayState {
    fn platform(&self) -> Platform {
        Platform {
            compositor: self.compositor.clone(),
            shm: self.shm.clone(),
            layer_shell: self.layer_shell.clone(),
            fractional_scale: self.fractional_scale.clone(),
            viewporter: self.viewporter.clone(),
            outputs: self.output_infos.clone(),
            primary: self.primary,
        }
    }

    fn ensure_pointer(&mut self) {
        if self.pointer.is_some() {
            return;
        }
        let Some(seat) = &self.seat else {
            return;
        };
        let pointer = seat.get_pointer(&self.qh, ());
        if let Some(manager) = &self.cursor_shape_manager {
            self.cursor_device = Some(manager.get_pointer(&pointer, &self.qh, ()));
        }
        self.pointer = Some(pointer);
    }

    fn ensure_keyboard(&mut self) {
        if self.keyboard.is_some() {
            return;
        }
        let Some(seat) = &self.seat else {
            return;
        };
        self.keyboard = Some(seat.get_keyboard(&self.qh, ()));
    }

    fn window_for_surface(&self, surface: &wl_surface::WlSurface) -> Option<WindowId> {
        self.surface_ids.get(&surface.id()).copied()
    }

    /// 输出列表或几何变化后刷新全局快照，并让所有已安装宿主按新显示器布局重排/重绘。
    fn refresh_outputs(&mut self) {
        if !self.outputs_dirty {
            return;
        }
        self.outputs_dirty = false;
        let mut keys: Vec<u32> = self.outputs.keys().copied().collect();
        keys.sort_unstable();
        let mut infos: Vec<OutputInfo> = keys
            .iter()
            .filter_map(|key| self.outputs.get(key).and_then(|data| data.info(*key)))
            .collect();
        if infos.is_empty() {
            return;
        }
        infos.sort_by(|a, b| {
            (a.logical_y, a.logical_x)
                .partial_cmp(&(b.logical_y, b.logical_x))
                .unwrap_or(std::cmp::Ordering::Equal)
        });
        self.primary = infos[0].key;
        let reference = infos
            .iter()
            .find(|o| o.key == self.primary)
            .map(|o| (o.logical_w, o.logical_h));
        if let Ok(mut slot) = REFERENCE.lock() {
            *slot = reference;
        }
        if let Ok(mut slot) = OUTPUT_SNAPSHOT.lock() {
            *slot = infos
                .iter()
                .map(|o| (o.logical_x, o.logical_y, o.logical_w, o.logical_h, o.scale))
                .collect();
        }
        self.output_infos = infos;
        let OverlayState {
            hosts,
            text,
            look,
            output_infos,
            primary,
            ..
        } = self;
        let mut cx = RenderCx {
            now: Instant::now(),
            text,
            look: *look,
            outputs: output_infos,
            primary: *primary,
        };
        for host in hosts.values_mut() {
            host.outputs_changed(&mut cx);
        }
    }

    fn process_pending(&mut self) {
        let OverlayState {
            hosts,
            pending,
            pointer_focus,
            pointer_enter_serial,
            keyboard_focus,
            text,
            look,
            output_infos,
            primary,
            cursor_device,
            surface_ids,
            ..
        } = self;
        macro_rules! apply_cursor {
            ($window:expr) => {
                if let Some(device) = cursor_device.as_ref() {
                    if let Some(host) = hosts.get(&$window) {
                        let shape = match host.cursor_shape() {
                            CursorShape::Arrow => wp_cursor_shape_device_v1::Shape::Default,
                            CursorShape::Move => wp_cursor_shape_device_v1::Shape::Move,
                            CursorShape::Hand => wp_cursor_shape_device_v1::Shape::Pointer,
                            CursorShape::Text => wp_cursor_shape_device_v1::Shape::Text,
                        };
                        device.set_shape(*pointer_enter_serial, shape);
                    }
                }
            };
        }
        macro_rules! cx {
            () => {
                RenderCx {
                    now: Instant::now(),
                    text,
                    look: *look,
                    outputs: output_infos,
                    primary: *primary,
                }
            };
        }
        while let Some(event) = pending.pop_front() {
            match event {
                PendingEvent::Configure { window, serial } => {
                    if let Some(host) = hosts.get_mut(&window) {
                        let mut cx = cx!();
                        host.configure(serial, &mut cx);
                    }
                }
                PendingEvent::Closed { window } => {
                    surface_ids.retain(|_, v| *v != window);
                    if let Some(host) = hosts.get_mut(&window) {
                        let mut cx = cx!();
                        host.closed(&mut cx);
                    }
                }
                PendingEvent::PreferredScale { window, scale_120 } => {
                    if let Some(host) = hosts.get_mut(&window) {
                        let mut cx = cx!();
                        host.preferred_scale(scale_120, &mut cx);
                    }
                }
                PendingEvent::Focus { window, focused } => {
                    if focused {
                        *keyboard_focus = Some(window);
                    } else if *keyboard_focus == Some(window) {
                        *keyboard_focus = None;
                    }
                    if let Some(host) = hosts.get_mut(&window) {
                        let mut cx = cx!();
                        host.focus_changed(focused, &mut cx);
                    }
                }
                PendingEvent::Key { window, input } => {
                    if let Some(host) = hosts.get_mut(&window) {
                        let mut cx = cx!();
                        host.key(input, &mut cx);
                    }
                }
                PendingEvent::PointerEnter { window, x, y } => {
                    *pointer_focus = Some(window);
                    if let Some(host) = hosts.get_mut(&window) {
                        let mut cx = cx!();
                        host.pointer_enter_at(x, y, &mut cx);
                    }
                    apply_cursor!(window);
                }
                PendingEvent::PointerLeave { window } => {
                    if *pointer_focus == Some(window) {
                        *pointer_focus = None;
                    }
                    if let Some(host) = hosts.get_mut(&window) {
                        let mut cx = cx!();
                        host.pointer_event(PointerEvent::Leave, &mut cx);
                    }
                }
                PendingEvent::PointerMotion { window, x, y } => {
                    if let Some(host) = hosts.get_mut(&window) {
                        let mut cx = cx!();
                        host.pointer_motion_at(x, y, &mut cx);
                    }
                    apply_cursor!(window);
                }
                PendingEvent::PointerButton {
                    window,
                    button,
                    pressed,
                } => {
                    if let Some(host) = hosts.get_mut(&window) {
                        let mut cx = cx!();
                        host.pointer_button_at(button, pressed, &mut cx);
                    }
                    apply_cursor!(window);
                }
                PendingEvent::PointerAxis { window, value } => {
                    if let Some(host) = hosts.get_mut(&window) {
                        let mut cx = cx!();
                        host.pointer_axis_at(value, &mut cx);
                    }
                }
            }
        }
    }

    fn run_deadlines(&mut self) {
        let OverlayState {
            hosts,
            text,
            look,
            output_infos,
            primary,
            ..
        } = self;
        let now = Instant::now();
        let due: Vec<WindowId> = hosts
            .iter()
            .filter(|(_, host)| host.deadline().is_some_and(|d| d <= now))
            .map(|(id, _)| *id)
            .collect();
        for id in due {
            if let Some(host) = hosts.get_mut(&id) {
                let mut cx = RenderCx {
                    now: Instant::now(),
                    text,
                    look: *look,
                    outputs: output_infos,
                    primary: *primary,
                };
                host.frame(&mut cx);
            }
        }
    }

    fn next_deadline(&self) -> Option<Instant> {
        self.hosts.values().filter_map(|h| h.deadline()).min()
    }

    fn handle_message(&mut self, message: Message) {
        match message {
            Message::Install(id, factory) => {
                let platform = self.platform();
                let OverlayState {
                    hosts,
                    qh,
                    text,
                    look,
                    output_infos,
                    primary,
                    surface_ids,
                    ..
                } = self;
                let mut cx = RenderCx {
                    now: Instant::now(),
                    text,
                    look: *look,
                    outputs: output_infos,
                    primary: *primary,
                };
                let host = factory(&mut cx, qh, &platform);
                if let Some(surface_id) = host.surface_id() {
                    surface_ids.insert(surface_id, id);
                }
                hosts.insert(id, host);
            }
            Message::Host(id, job) => {
                let OverlayState {
                    hosts,
                    text,
                    look,
                    output_infos,
                    primary,
                    surface_ids,
                    ..
                } = self;
                if let Some(host) = hosts.get_mut(&id) {
                    let mut cx = RenderCx {
                        now: Instant::now(),
                        text,
                        look: *look,
                        outputs: output_infos,
                        primary: *primary,
                    };
                    job(host.as_mut(), &mut cx);
                    if let Some(surface_id) = host.surface_id() {
                        surface_ids.insert(surface_id, id);
                    }
                }
            }
            Message::Look(look) => {
                let OverlayState {
                    hosts,
                    text,
                    look: stored_look,
                    output_infos,
                    primary,
                    ..
                } = self;
                *stored_look = look;
                let ids: Vec<WindowId> = hosts.keys().copied().collect();
                for id in ids {
                    if let Some(host) = hosts.get_mut(&id) {
                        let mut cx = RenderCx {
                            now: Instant::now(),
                            text,
                            look,
                            outputs: output_infos,
                            primary: *primary,
                        };
                        host.look(&mut cx);
                    }
                }
            }
        }
    }
}

impl Dispatch<wl_registry::WlRegistry, GlobalListContents> for OverlayState {
    fn event(
        state: &mut Self,
        _proxy: &wl_registry::WlRegistry,
        event: wl_registry::Event,
        _data: &GlobalListContents,
        _conn: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        match event {
            wl_registry::Event::Global {
                name,
                interface,
                version,
            } if interface == "wl_output" => {
                // 输出热插拔：新显示器加入时补建绑定的 wl_output/xdg_output，并触发一次重排。
                let output: wl_output::WlOutput = _proxy.bind(name, version.min(4), qh, OutputKey(name));
                let xdg = state
                    .xdg_output_manager
                    .as_ref()
                    .map(|manager| manager.get_xdg_output(&output, qh, OutputKey(name)));
                state.outputs.insert(
                    name,
                    OutputData {
                        output,
                        _xdg: xdg,
                        logical_x: 0.0,
                        logical_y: 0.0,
                        logical_w: 0.0,
                        logical_h: 0.0,
                        wl_scale: 1,
                        mode_w: 0,
                        mode_h: 0,
                        name: None,
                    },
                );
                state.outputs_dirty = true;
            }
            wl_registry::Event::GlobalRemove { name } => {
                if state.outputs.remove(&name).is_some() {
                    state.outputs_dirty = true;
                }
            }
            _ => {}
        }
    }
}

impl Dispatch<wl_output::WlOutput, OutputKey> for OverlayState {
    fn event(
        state: &mut Self,
        _proxy: &wl_output::WlOutput,
        event: wl_output::Event,
        data: &OutputKey,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
    ) {
        let Some(output) = state.outputs.get_mut(&data.0) else {
            return;
        };
        let mut changed = false;
        match event {
            wl_output::Event::Scale { factor } => {
                output.wl_scale = factor;
                changed = true;
            }
            wl_output::Event::Mode {
                flags,
                width,
                height,
                ..
            } => {
                if let WEnum::Value(flags) = flags {
                    if flags.contains(wl_output::Mode::Current) {
                        output.mode_w = width;
                        output.mode_h = height;
                        changed = true;
                    }
                }
            }
            _ => {}
        }
        if changed {
            state.outputs_dirty = true;
        }
    }
}

impl Dispatch<zxdg_output_v1::ZxdgOutputV1, OutputKey> for OverlayState {
    fn event(
        state: &mut Self,
        _proxy: &zxdg_output_v1::ZxdgOutputV1,
        event: zxdg_output_v1::Event,
        data: &OutputKey,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
    ) {
        let Some(output) = state.outputs.get_mut(&data.0) else {
            return;
        };
        let mut changed = false;
        match event {
            zxdg_output_v1::Event::LogicalPosition { x, y } => {
                output.logical_x = f64::from(x);
                output.logical_y = f64::from(y);
                changed = true;
            }
            zxdg_output_v1::Event::LogicalSize { width, height } => {
                output.logical_w = f64::from(width);
                output.logical_h = f64::from(height);
                changed = true;
            }
            zxdg_output_v1::Event::Name { name } => output.name = Some(name),
            _ => {}
        }
        if changed {
            state.outputs_dirty = true;
        }
    }
}

impl Dispatch<wl_seat::WlSeat, ()> for OverlayState {
    fn event(
        state: &mut Self,
        _proxy: &wl_seat::WlSeat,
        event: wl_seat::Event,
        _data: &(),
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
    ) {
        if let wl_seat::Event::Capabilities { capabilities } = event {
            if let WEnum::Value(caps) = capabilities {
                if caps.contains(wl_seat::Capability::Pointer) {
                    state.ensure_pointer();
                }
                if caps.contains(wl_seat::Capability::Keyboard) {
                    state.ensure_keyboard();
                }
            }
        }
    }
}

impl Dispatch<wl_pointer::WlPointer, ()> for OverlayState {
    fn event(
        state: &mut Self,
        _proxy: &wl_pointer::WlPointer,
        event: wl_pointer::Event,
        _data: &(),
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
    ) {
        match event {
            wl_pointer::Event::Enter {
                serial,
                surface,
                surface_x,
                surface_y,
                ..
            } => {
                if let Some(window) = state.window_for_surface(&surface) {
                    state.pointer_focus = Some(window);
                    state.pointer_enter_serial = serial;
                    state.pending.push_back(PendingEvent::PointerEnter {
                        window,
                        x: surface_x,
                        y: surface_y,
                    });
                }
            }
            wl_pointer::Event::Leave { surface, .. } => {
                if let Some(window) = state.window_for_surface(&surface) {
                    state
                        .pending
                        .push_back(PendingEvent::PointerLeave { window });
                }
            }
            wl_pointer::Event::Motion {
                surface_x,
                surface_y,
                ..
            } => {
                if let Some(window) = state.pointer_focus {
                    state.pending.push_back(PendingEvent::PointerMotion {
                        window,
                        x: surface_x,
                        y: surface_y,
                    });
                }
            }
            wl_pointer::Event::Button {
                button,
                state: button_state,
                ..
            } => {
                if let Some(window) = state.pointer_focus {
                    if let WEnum::Value(bs) = button_state {
                        state.pending.push_back(PendingEvent::PointerButton {
                            window,
                            button,
                            pressed: bs == wl_pointer::ButtonState::Pressed,
                        });
                    }
                }
            }
            wl_pointer::Event::Axis { axis, value, .. } => {
                if axis == WEnum::Value(wl_pointer::Axis::VerticalScroll) {
                    if let Some(window) = state.pointer_focus {
                        state
                            .pending
                            .push_back(PendingEvent::PointerAxis { window, value });
                    }
                }
            }
            _ => {}
        }
    }
}

impl Dispatch<wl_keyboard::WlKeyboard, ()> for OverlayState {
    fn event(
        state: &mut Self,
        _proxy: &wl_keyboard::WlKeyboard,
        event: wl_keyboard::Event,
        _data: &(),
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
    ) {
        match event {
            wl_keyboard::Event::Keymap { format, fd, size } => {
                let WEnum::Value(format) = format else { return };
                if format != wl_keyboard::KeymapFormat::XkbV1 {
                    return;
                }
                let mut file = File::from(fd);
                let mut bytes = Vec::new();
                use std::io::{Read, Seek, SeekFrom};
                // 协议 fd 由服务端 dup 而来，文件偏移可能停在末尾，读之前先回到开头。
                let _ = file.seek(SeekFrom::Start(0));
                if size > 0 && size < 16 * 1024 * 1024 && file.read_to_end(&mut bytes).is_ok() {
                    let end = bytes
                        .iter()
                        .position(|byte| *byte == 0)
                        .unwrap_or(bytes.len());
                    let text = String::from_utf8_lossy(&bytes[..end]).into_owned();
                    if let Some(keymap) = xkb::Keymap::new_from_string(
                        &state.xkb_context,
                        text,
                        xkb::KEYMAP_FORMAT_TEXT_V1,
                        xkb::KEYMAP_COMPILE_NO_FLAGS,
                    ) {
                        state.xkb_state = Some(xkb::State::new(&keymap));
                    }
                }
            }
            wl_keyboard::Event::Enter { surface, .. } => {
                if let Some(window) = state.window_for_surface(&surface) {
                    state.keyboard_focus = Some(window);
                    state.pending.push_back(PendingEvent::Focus {
                        window,
                        focused: true,
                    });
                }
            }
            wl_keyboard::Event::Leave { surface, .. } => {
                if let Some(window) = state.window_for_surface(&surface) {
                    if state.keyboard_focus == Some(window) {
                        state.keyboard_focus = None;
                    }
                    state.pending.push_back(PendingEvent::Focus {
                        window,
                        focused: false,
                    });
                }
            }
            wl_keyboard::Event::Key {
                key,
                state: key_state,
                ..
            } => {
                let Some(window) = state.keyboard_focus else {
                    return;
                };
                let Some(xkb_state) = state.xkb_state.as_mut() else {
                    return;
                };
                let WEnum::Value(key_state) = key_state else {
                    return;
                };
                let keycode = key + 8;
                let direction = if key_state == wl_keyboard::KeyState::Pressed {
                    xkb::KeyDirection::Down
                } else {
                    xkb::KeyDirection::Up
                };
                xkb_state.update_key(xkb::Keycode::new(keycode), direction);
                if key_state != wl_keyboard::KeyState::Pressed {
                    return;
                }
                if let Some(input) = key_input_from_xkb(xkb_state, keycode) {
                    state.pending.push_back(PendingEvent::Key { window, input });
                }
            }
            _ => {}
        }
    }
}

fn key_input_from_xkb(state: &xkb::State, keycode: u32) -> Option<KeyInput> {
    let ctrl = state.mod_name_is_active("Control", xkb::STATE_MODS_EFFECTIVE)
        || state.mod_name_is_active("Ctrl", xkb::STATE_MODS_EFFECTIVE);
    let shift = state.mod_name_is_active("Shift", xkb::STATE_MODS_EFFECTIVE);
    let alt = state.mod_name_is_active("Mod1", xkb::STATE_MODS_EFFECTIVE)
        || state.mod_name_is_active("Alt", xkb::STATE_MODS_EFFECTIVE);
    let super_key = state.mod_name_is_active("Super", xkb::STATE_MODS_EFFECTIVE)
        || state.mod_name_is_active("Logo", xkb::STATE_MODS_EFFECTIVE)
        || state.mod_name_is_active("Mod4", xkb::STATE_MODS_EFFECTIVE);
    let modifiers = Modifiers {
        command: ctrl || super_key,
        shift,
        alt,
    };
    use xkb::keysyms::*;
    let sym = state.key_get_one_sym(xkb::Keycode::new(keycode));
    let raw = sym.raw();
    #[allow(non_upper_case_globals)]
    let function = match raw {
        KEY_Escape => Some(Key::Escape),
        KEY_Return | KEY_KP_Enter => Some(Key::Enter),
        KEY_Tab | KEY_ISO_Left_Tab => Some(Key::Tab),
        KEY_BackSpace => Some(Key::Backspace),
        KEY_Delete => Some(Key::Delete),
        KEY_Left => Some(Key::Left),
        KEY_Right => Some(Key::Right),
        KEY_Up => Some(Key::Up),
        KEY_Down => Some(Key::Down),
        KEY_Home => Some(Key::Home),
        KEY_End => Some(Key::End),
        KEY_Page_Up => Some(Key::PageUp),
        KEY_Page_Down => Some(Key::PageDown),
        _ => None,
    };
    if let Some(key) = function {
        return Some(KeyInput::Down { key, modifiers });
    }
    if modifiers.command {
        if (0x61..=0x7a).contains(&raw) || (0x41..=0x5a).contains(&raw) {
            let letter = char::from_u32(raw)?.to_ascii_uppercase();
            return Some(KeyInput::Down {
                key: Key::Letter(letter),
                modifiers,
            });
        }
        return None;
    }
    if alt {
        return None;
    }
    let text = state.key_get_utf8(xkb::Keycode::new(keycode));
    let filtered: String = text.chars().filter(|ch| !ch.is_control()).collect();
    if filtered.is_empty() {
        None
    } else {
        Some(KeyInput::Text(filtered))
    }
}

impl Dispatch<wl_surface::WlSurface, WindowId> for OverlayState {
    fn event(
        _state: &mut Self,
        _proxy: &wl_surface::WlSurface,
        _event: wl_surface::Event,
        _data: &WindowId,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<zwlr_layer_surface_v1::ZwlrLayerSurfaceV1, WindowId> for OverlayState {
    fn event(
        state: &mut Self,
        _proxy: &zwlr_layer_surface_v1::ZwlrLayerSurfaceV1,
        event: zwlr_layer_surface_v1::Event,
        data: &WindowId,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
    ) {
        match event {
            zwlr_layer_surface_v1::Event::Configure { serial, .. } => {
                state.pending.push_back(PendingEvent::Configure {
                    window: *data,
                    serial,
                });
            }
            zwlr_layer_surface_v1::Event::Closed => {
                state
                    .pending
                    .push_back(PendingEvent::Closed { window: *data });
            }
            _ => {}
        }
    }
}

impl Dispatch<wp_fractional_scale_v1::WpFractionalScaleV1, WindowId> for OverlayState {
    fn event(
        state: &mut Self,
        _proxy: &wp_fractional_scale_v1::WpFractionalScaleV1,
        event: wp_fractional_scale_v1::Event,
        data: &WindowId,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
    ) {
        if let wp_fractional_scale_v1::Event::PreferredScale { scale } = event {
            state.pending.push_back(PendingEvent::PreferredScale {
                window: *data,
                scale_120: scale,
            });
        }
    }
}

impl Dispatch<wl_buffer::WlBuffer, Arc<AtomicBool>> for OverlayState {
    fn event(
        _state: &mut Self,
        _proxy: &wl_buffer::WlBuffer,
        event: wl_buffer::Event,
        data: &Arc<AtomicBool>,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
    ) {
        if let wl_buffer::Event::Release = event {
            data.store(false, Ordering::Release);
        }
    }
}

delegate_noop!(OverlayState: ignore wl_compositor::WlCompositor);
delegate_noop!(OverlayState: ignore wl_shm::WlShm);
delegate_noop!(OverlayState: ignore wl_shm_pool::WlShmPool);
delegate_noop!(OverlayState: ignore wp_cursor_shape_manager_v1::WpCursorShapeManagerV1);
delegate_noop!(OverlayState: ignore wp_cursor_shape_device_v1::WpCursorShapeDeviceV1);
delegate_noop!(OverlayState: ignore zxdg_output_manager_v1::ZxdgOutputManagerV1);
delegate_noop!(OverlayState: ignore wp_fractional_scale_manager_v1::WpFractionalScaleManagerV1);
delegate_noop!(OverlayState: ignore wp_viewporter::WpViewporter);
delegate_noop!(OverlayState: ignore wp_viewport::WpViewport);
delegate_noop!(OverlayState: ignore zwlr_layer_shell_v1::ZwlrLayerShellV1);
delegate_noop!(OverlayState: ignore wl_region::WlRegion);

// ---------------------------------------------------------------------------
// 全局注册表与线程
// ---------------------------------------------------------------------------

struct Mailbox {
    tx: Sender<Message>,
    rx: Mutex<Option<Receiver<Message>>>,
}

static MAILBOX: LazyLock<Mailbox> = LazyLock::new(|| {
    let (tx, rx) = mpsc::channel();
    Mailbox {
        tx,
        rx: Mutex::new(Some(rx)),
    }
});

fn mailbox() -> &'static Mailbox {
    &MAILBOX
}

static STARTED: OnceLock<bool> = OnceLock::new();
static LOOK: Mutex<Option<Look>> = Mutex::new(None);
static REFERENCE: Mutex<Option<(f64, f64)>> = Mutex::new(None);
static OUTPUT_SNAPSHOT: Mutex<Vec<(f64, f64, f64, f64, f64)>> = Mutex::new(Vec::new());
static CURSOR_PROVIDER: Mutex<Option<fn() -> Option<(i32, i32)>>> = Mutex::new(None);
static WORK_AREA_PROVIDER: Mutex<Option<fn() -> Option<(i32, i32, i32, i32)>>> = Mutex::new(None);

pub fn set_cursor_provider(provider: fn() -> Option<(i32, i32)>) {
    if let Ok(mut slot) = CURSOR_PROVIDER.lock() {
        *slot = Some(provider);
    }
}

pub fn set_work_area_provider(provider: fn() -> Option<(i32, i32, i32, i32)>) {
    if let Ok(mut slot) = WORK_AREA_PROVIDER.lock() {
        *slot = Some(provider);
    }
}

fn work_area_logical() -> Option<(i32, i32, i32, i32)> {
    WORK_AREA_PROVIDER
        .lock()
        .ok()
        .and_then(|slot| *slot)
        .and_then(|provider| provider())
}

pub fn cursor_px() -> Option<(i32, i32)> {
    CURSOR_PROVIDER
        .lock()
        .ok()
        .and_then(|slot| *slot)
        .and_then(|provider| provider())
}

/// KWin 逻辑坐标 → DesktopPx（与模型使用的物理像素坐标一致）。
pub fn logical_to_desktop(x: i32, y: i32) -> Option<(i32, i32)> {
    let outputs = OUTPUT_SNAPSHOT.lock().ok()?.clone();
    let lx = f64::from(x);
    let ly = f64::from(y);
    let chosen = outputs
        .iter()
        .find(|(ox, oy, ow, oh, _)| lx >= *ox && lx < ox + ow && ly >= *oy && ly < oy + oh)
        .or_else(|| outputs.first())?;
    let scale = chosen.4;
    Some(((lx * scale).round() as i32, (ly * scale).round() as i32))
}

#[derive(Clone, Copy, Debug)]
pub struct MonitorInfo {
    pub x: i32,
    pub y: i32,
    pub width: u32,
    pub height: u32,
    pub scale_factor: f64,
    pub work_x: i32,
    pub work_y: i32,
    pub work_width: u32,
    pub work_height: u32,
}

/// 当前 Wayland 输出列表（DesktopPx 坐标），主输出排在最前；工作区来自 KWin 桥接。
pub fn desktop_monitors() -> Vec<MonitorInfo> {
    let outputs = match OUTPUT_SNAPSHOT.lock() {
        Ok(guard) => guard.clone(),
        Err(_) => return Vec::new(),
    };
    let work = work_area_logical();
    outputs
        .iter()
        .enumerate()
        .map(|(index, (lx, ly, lw, lh, scale))| {
            let scale = scale.max(0.1);
            let x = (lx * scale).round() as i32;
            let y = (ly * scale).round() as i32;
            let width = (lw * scale).round().max(1.0) as u32;
            let height = (lh * scale).round().max(1.0) as u32;
            let (wx, wy, ww, wh) = work
                .filter(|_| index == 0)
                .and_then(|(wx, wy, ww, wh)| {
                    let (wx_f, wy_f, ww_f, wh_f) = (wx as f64, wy as f64, ww as f64, wh as f64);
                    let intersects = wx_f < *lx + lw
                        && wx_f + ww_f > *lx
                        && wy_f < *ly + lh
                        && wy_f + wh_f > *ly;
                    intersects.then_some((wx, wy, ww, wh))
                })
                .map(|(wx, wy, ww, wh)| {
                    (
                        (wx as f64 * scale).round() as i32,
                        (wy as f64 * scale).round() as i32,
                        (ww as f64 * scale).round().max(1.0) as u32,
                        (wh as f64 * scale).round().max(1.0) as u32,
                    )
                })
                .unwrap_or((x, y, width, height));
            MonitorInfo {
                x,
                y,
                width,
                height,
                scale_factor: scale,
                work_x: wx,
                work_y: wy,
                work_width: ww,
                work_height: wh,
            }
        })
        .collect()
}

pub fn reference_size() -> Option<(f64, f64)> {
    REFERENCE.lock().ok().and_then(|v| *v)
}

fn send(message: Message) {
    if mailbox().tx.send(message).is_err() {
        eprintln!("[native-overlay] overlay thread stopped");
    }
}

pub(crate) fn send_host_job(id: WindowId, job: HostJob) {
    send(Message::Host(id, job));
}

pub fn started_flag() -> bool {
    *STARTED.get().unwrap_or(&false)
}

fn run_overlay_thread(rx: Receiver<Message>, ready: Sender<bool>) {
    let initialized = (|| -> Option<(EventQueue<OverlayState>, OverlayState)> {
        let conn = Connection::connect_to_env().ok()?;
        let (globals, event_queue) = registry_queue_init::<OverlayState>(&conn).ok()?;
        let qh = event_queue.handle();
        let compositor = globals
            .bind::<wl_compositor::WlCompositor, _, _>(&qh, 1..=6, ())
            .ok()?;
        let shm = globals.bind::<wl_shm::WlShm, _, _>(&qh, 1..=2, ()).ok()?;
        let layer_shell = globals
            .bind::<zwlr_layer_shell_v1::ZwlrLayerShellV1, _, _>(&qh, 1..=4, ())
            .ok()?;
        let fractional_scale = globals
            .bind::<wp_fractional_scale_manager_v1::WpFractionalScaleManagerV1, _, _>(
                &qh,
                1..=1,
                (),
            )
            .ok();
        let viewporter = globals
            .bind::<wp_viewporter::WpViewporter, _, _>(&qh, 1..=1, ())
            .ok();
        let cursor_shape_manager = globals
            .bind::<wp_cursor_shape_manager_v1::WpCursorShapeManagerV1, _, _>(&qh, 1..=1, ())
            .ok();
        let seat = globals.bind::<wl_seat::WlSeat, _, _>(&qh, 1..=7, ()).ok();
        let xdg_output_manager = globals
            .bind::<zxdg_output_manager_v1::ZxdgOutputManagerV1, _, _>(&qh, 1..=3, ())
            .ok();
        let look = LOOK
            .lock()
            .ok()
            .and_then(|v| *v)
            .unwrap_or(Look::MACOS_DEFAULT);
        let mut state = OverlayState {
            qh: qh.clone(),
            compositor,
            shm,
            layer_shell,
            fractional_scale,
            viewporter,
            cursor_shape_manager,
            cursor_device: None,
            seat,
            pointer: None,
            keyboard: None,
            outputs: HashMap::new(),
            output_infos: Vec::new(),
            primary: 0,
            xdg_output_manager: xdg_output_manager.clone(),
            outputs_dirty: false,
            hosts: BTreeMap::new(),
            pending: VecDeque::new(),
            pointer_focus: None,
            pointer_enter_serial: 0,
            keyboard_focus: None,
            xkb_context: xkb::Context::new(xkb::CONTEXT_NO_FLAGS),
            xkb_state: None,
            look,
            text: LinuxText::new(),
            surface_ids: HashMap::new(),
        };
        let mut output_keys: Vec<u32> = Vec::new();
        for global in globals.contents().clone_list() {
            if global.interface == "wl_output" {
                let output: wl_output::WlOutput = globals.registry().bind(
                    global.name,
                    global.version.min(4),
                    &qh,
                    OutputKey(global.name),
                );
                let xdg = xdg_output_manager
                    .as_ref()
                    .map(|mgr| mgr.get_xdg_output(&output, &qh, OutputKey(global.name)));
                state.outputs.insert(
                    global.name,
                    OutputData {
                        output,
                        _xdg: xdg,
                        logical_x: 0.0,
                        logical_y: 0.0,
                        logical_w: 0.0,
                        logical_h: 0.0,
                        wl_scale: 1,
                        mode_w: 0,
                        mode_h: 0,
                        name: None,
                    },
                );
                output_keys.push(global.name);
            }
        }
        let mut event_queue = event_queue;
        event_queue.roundtrip(&mut state).ok()?;
        let mut infos = Vec::new();
        for key in &output_keys {
            if let Some(info) = state.outputs.get(key).and_then(|data| data.info(*key)) {
                infos.push(info);
            }
        }
        if infos.is_empty() {
            return None;
        }
        infos.sort_by(|a, b| {
            (a.logical_y, a.logical_x)
                .partial_cmp(&(b.logical_y, b.logical_x))
                .unwrap_or(std::cmp::Ordering::Equal)
        });
        state.primary = infos[0].key;
        let reference = infos
            .iter()
            .find(|o| o.key == state.primary)
            .map(|o| (o.logical_w, o.logical_h));
        if let Ok(mut slot) = REFERENCE.lock() {
            *slot = reference;
        }
        if let Ok(mut slot) = OUTPUT_SNAPSHOT.lock() {
            *slot = infos
                .iter()
                .map(|o| (o.logical_x, o.logical_y, o.logical_w, o.logical_h, o.scale))
                .collect();
        }
        state.output_infos = infos;
        let _ = conn;
        Some((event_queue, state))
    })();
    let Some((event_queue, state)) = initialized else {
        eprintln!("[native-overlay] Wayland/layer-shell 初始化失败");
        let _ = ready.send(false);
        return;
    };
    if ready.send(true).is_err() {
        return;
    }
    thread_main(event_queue, state, rx);
}

pub fn ensure_started() -> bool {
    *STARTED.get_or_init(|| {
        let rx = match mailbox().rx.lock().ok().and_then(|mut guard| guard.take()) {
            Some(rx) => rx,
            None => return false,
        };
        let (ready_tx, ready_rx) = mpsc::channel::<bool>();
        let spawn = std::thread::Builder::new()
            .name("overlay-linux".into())
            .spawn(move || run_overlay_thread(rx, ready_tx));
        if spawn.is_err() {
            eprintln!("[native-overlay] 启动 overlay 线程失败");
            return false;
        }
        ready_rx.recv().unwrap_or(false)
    })
}

pub(crate) fn set_look_global(look: Look) {
    if let Ok(mut slot) = LOOK.lock() {
        *slot = Some(look);
    }
    if started_flag() {
        send(Message::Look(look));
    }
}

pub(crate) fn send_install(id: WindowId, factory: Factory) {
    send(Message::Install(id, factory));
}

fn thread_main(
    mut event_queue: EventQueue<OverlayState>,
    mut state: OverlayState,
    rx: Receiver<Message>,
) {
    loop {
        let _ = event_queue.flush();
        if event_queue.dispatch_pending(&mut state).is_err() {
            break;
        }
        state.refresh_outputs();
        while let Ok(message) = rx.try_recv() {
            state.handle_message(message);
        }
        state.process_pending();
        state.run_deadlines();
        let _ = event_queue.flush();

        let now = Instant::now();
        let timeout = state
            .next_deadline()
            .map(|d| d.saturating_duration_since(now).as_millis().min(16) as i32)
            .unwrap_or(16)
            .max(0);
        if let Some(guard) = event_queue.prepare_read() {
            let fd = guard.connection_fd().as_raw_fd();
            let mut pfd = libc::pollfd {
                fd,
                events: libc::POLLIN,
                revents: 0,
            };
            let ready = unsafe { libc::poll(&mut pfd, 1, timeout) };
            if ready > 0 {
                if pfd.revents & libc::POLLIN != 0 {
                    let _ = guard.read();
                } else if pfd.revents & (libc::POLLHUP | libc::POLLERR) != 0 {
                    break;
                }
            }
        } else if timeout > 0 {
            std::thread::sleep(Duration::from_millis(timeout as u64));
        }
    }
}
