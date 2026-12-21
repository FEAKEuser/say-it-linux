mod debug;
mod dynamic;
mod redact;
mod references;
mod linux;
mod model;
mod normalize;
mod ocr_layout;

use model::DICTATION_RESOLVE_WAIT;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use tokio::sync::oneshot;
use tokio::sync::oneshot::error::TryRecvError;

const MAX_CONCURRENT_CAPTURES: usize = 4;

pub(crate) use debug::{
    request_debug_capture, reset_debug_capture, set_debug_capture_overrides, DEBUG_STATE_EVENT,
};
pub(crate) use model::{
    is_blocked_app_name, normalized_app_stem, ActivationTarget, ActiveAppContextExtractionMethod,
    ActiveAppContextSummary, AppIdentity, CaptureOptions, CaptureStatus, CapturedActiveAppContext,
    TargetInjectionCheck, BUILTIN_SENSITIVE_APPS,
};

pub(crate) use redact::redact_sensitive_text;

pub(crate) fn truncate_selection_text(value: &str) -> (String, bool) {
    normalize::truncate_chars(value, model::DEFAULT_MAX_CHARS)
}

/// 判断当前前台窗口是否为截图工具的选区/蒙版窗口（Windows）。
pub(crate) fn foreground_is_screen_capture() -> bool {
    {
        false
    }
}

/// 捕获目标窗口截图并编码为内联 PNG Data URL（严格遵循黑名单与受保护密码框拦截）。
pub(crate) fn capture_window_screenshot_data_url(
    target: ActivationTarget,
    blocked_apps: &[String],
    max_side: u32,
) -> Result<Option<String>, String> {
    {
        linux::capture_window_screenshot_data_url(target, blocked_apps, max_side)
    }
}

/// 面向内置输入法的同步轻量上下文采样入口：复用现有平台探针、黑名单与密码框拦截，
/// 始终仅使用本地 OCR（绝不调用收费云端 OCR），不改变语音听写采样链路。
pub(crate) fn capture_for_ime_context(
    target: ActivationTarget,
    blocked_apps: &[String],
    method: ActiveAppContextExtractionMethod,
    cancelled: &Arc<AtomicBool>,
) -> CapturedActiveAppContext {
    let options = CaptureOptions::for_method(
        method,
        crate::providers::capabilities::OcrProvider::default_local(),
    );
    {
        linux::LinuxActiveAppContextProvider.capture(target, blocked_apps, options, cancelled)
    }
}

pub(crate) trait ActiveAppContextProvider: Send + Sync + 'static {
    fn capture(
        &self,
        target: ActivationTarget,
        blocked_apps: &[String],
        options: CaptureOptions,
        cancelled: &Arc<AtomicBool>,
    ) -> CapturedActiveAppContext;
}

struct CaptureRequest {
    target: ActivationTarget,
    blocked_apps: Vec<String>,
    options: CaptureOptions,
    cancelled: Arc<AtomicBool>,
    reply: oneshot::Sender<CapturedActiveAppContext>,
    supplement: Supplement,
}

/// 软件提供的文字不够时，读完之后要不要接着截图识别补上（见 `needs_ocr_supplement`）。
enum Supplement {
    No,
    /// 补完合在一起再交出结果（调试窗口：要看到和听写一样的内容，不赶时间）。
    #[cfg_attr(not(any(windows, target_os = "macos")), allow(dead_code))]
    Merged(crate::providers::capabilities::OcrProvider),
    /// 先交出软件文字，截图识别的结果另走一个通道：听写结束时识别还没完也不耽误已读到的文字。
    #[cfg_attr(not(any(windows, target_os = "macos")), allow(dead_code))]
    Separate(crate::providers::capabilities::OcrProvider, oneshot::Sender<CapturedActiveAppContext>),
}

pub(crate) struct ContextCaptureHandle {
    started: std::time::Instant,
    deadline: std::time::Instant,
    receiver: Option<oneshot::Receiver<CapturedActiveAppContext>>,
    /// 听写过程中先取到的结果；正式解析直接用它，保证与边说边整理时看到的一致。
    ready: Option<CapturedActiveAppContext>,
    cancelled: Arc<AtomicBool>,
    /// 正文读取在独立线程/进程中执行，超时不能抹去已同步获得的窗口元信息。
    fallback: CapturedActiveAppContext,
    /// 软件文字不够时另行截图识别的结果（`Supplement::Separate`）。
    ocr: Option<oneshot::Receiver<CapturedActiveAppContext>>,
    ocr_ready: Option<CapturedActiveAppContext>,
}

impl ContextCaptureHandle {
    /// 结果已经到达时取出并留在句柄里；还没到时返回 `None`，不等待。截图识别的补充已经到了就合进去。
    fn ready(&mut self) -> Option<CapturedActiveAppContext> {
        if self.ready.is_none() {
            self.ready = self.receiver.as_mut().and_then(|receiver| receiver.try_recv().ok());
        }
        if self.ocr_ready.is_none() {
            self.ocr_ready = self.ocr.as_mut().and_then(|receiver| receiver.try_recv().ok());
        }
        let ready = self.ready.clone()?;
        Some(match &self.ocr_ready {
            Some(ocr) => ready.with_ocr(ocr),
            None => ready,
        })
    }
}

#[derive(Clone)]
pub(crate) struct ContextCaptureCancellation {
    capture_cancelled: Arc<AtomicBool>,
    /// 动态上下文的采集，开了才有。
    monitor_closed: Option<Arc<AtomicBool>>,
    session_cancelled: Arc<AtomicBool>,
}

impl ContextCaptureCancellation {
    pub(crate) fn cancel(&self) {
        self.session_cancelled.store(true, Ordering::Release);
        self.capture_cancelled.store(true, Ordering::Release);
        if let Some(closed) = &self.monitor_closed {
            closed.store(true, Ordering::Release);
        }
    }

    pub(crate) fn is_cancelled(&self) -> bool {
        self.session_cancelled.load(Ordering::Acquire)
    }
}

pub(crate) struct DictationContextCaptureHandle {
    initial: InitialCapture,
}

/// 听写开头那一次读取。
enum InitialCapture {
    Eager(ContextCaptureHandle),
}

impl DictationContextCaptureHandle {
    /// 已经读到的上下文，按正式整理时的格式给出；还没读到，或要到听写结束才识别（延迟 OCR）时为 `None`。
    pub(crate) fn ready_for_prompt(&mut self) -> Option<String> {
        let context = match &mut self.initial {
            InitialCapture::Eager(handle) => handle.ready()?,
        };
        Some(context.format_for_prompt())
    }

    /// 识别文字更新时记下已识别的字数，用来估计每个字是什么时候说的。没开动态上下文时什么也不做。
    pub(crate) fn note_transcript(&self, chars: usize) {
        let _ = chars;
    }

    /// 录音停了就不再观察用户的操作：收尾这段时间里切换窗口、移动鼠标不是说话时做的。
    pub(crate) fn stop_watching(&self) {
    }

    pub(crate) fn cancellation(&self) -> ContextCaptureCancellation {
        let cancelled = match &self.initial {
            InitialCapture::Eager(handle) => Arc::clone(&handle.cancelled),
        };
        let monitor_closed = None;
        ContextCaptureCancellation {
            capture_cancelled: cancelled,
            monitor_closed,
            session_cancelled: Arc::new(AtomicBool::new(false)),
        }
    }
}



pub(crate) struct ContextCaptureService {
    latest: Arc<Mutex<Option<ActiveAppContextSummary>>>,
    in_flight: Arc<AtomicUsize>,
}

impl Drop for ContextCaptureHandle {
    fn drop(&mut self) {
        self.cancelled.store(true, Ordering::Release);
    }
}


impl Default for ContextCaptureService {
    fn default() -> Self {
        Self {
            latest: Arc::new(Mutex::new(None)),
            in_flight: Arc::new(AtomicUsize::new(0)),
        }
    }
}

struct CapturePermit {
    in_flight: Arc<AtomicUsize>,
}

impl Drop for CapturePermit {
    fn drop(&mut self) {
        self.in_flight.fetch_sub(1, Ordering::AcqRel);
    }
}

fn try_acquire_capture(in_flight: &Arc<AtomicUsize>) -> Option<CapturePermit> {
    in_flight
        .fetch_update(Ordering::AcqRel, Ordering::Acquire, |current| {
            (current < MAX_CONCURRENT_CAPTURES).then_some(current + 1)
        })
        .ok()?;
    Some(CapturePermit {
        in_flight: Arc::clone(in_flight),
    })
}

impl ContextCaptureService {
    pub(crate) fn begin_dictation_capture(
        &self,
        target: ActivationTarget,
        blocked_apps: Vec<String>,
        ocr_provider: crate::providers::capabilities::OcrProvider,
        defer_ocr: bool,
    ) -> DictationContextCaptureHandle {
        // 说话过程中跟着用户的操作补充上下文，Windows 与 macOS 上均启用。
        let initial = {
            let _ = defer_ocr;
            let (reply, receiver) = oneshot::channel();
            let mut native = self.begin_capture_inner(
                target,
                blocked_apps,
                CaptureOptions::for_context(ocr_provider.clone()),
                Supplement::Separate(ocr_provider, reply),
            );
            native.ocr = Some(receiver);
            InitialCapture::Eager(native)
        };
        DictationContextCaptureHandle {
            initial,
        }
    }

    pub(crate) fn begin_selection_capture(
        &self,
        target: ActivationTarget,
        copy_selection: bool,
    ) -> ContextCaptureHandle {
        let mut options = CaptureOptions::for_method(
            ActiveAppContextExtractionMethod::NativeText,
            crate::providers::capabilities::OcrProvider::default_local(),
        );
        options.selection_only = true;
        options.copy_selection = copy_selection;
        self.begin_capture_inner(target, Vec::new(), options, Supplement::No)
    }


    pub(crate) fn begin_debug_capture(
        &self,
        target: ActivationTarget,
        blocked_apps: Vec<String>,
        debug_window_handle: Option<isize>,
        method: ActiveAppContextExtractionMethod,
        ocr_provider: crate::providers::capabilities::OcrProvider,
        max_capture_side_override: Option<u32>,
    ) -> ContextCaptureHandle {
        let mut options = CaptureOptions::for_method(method, ocr_provider);
        options.debug = true;
        options.occluding_window_handle = debug_window_handle;
        options.max_capture_side_override = max_capture_side_override;
        // 和听写一样：先读软件文字，不足阈值时再截图识别补全。
        let supplement = match options.method {
            ActiveAppContextExtractionMethod::NativeText
                if cfg!(any(windows, target_os = "macos", target_os = "linux")) =>
            {
                Supplement::Merged(options.ocr_provider.clone())
            }
            _ => Supplement::No,
        };
        self.begin_capture_inner(target, blocked_apps, options, supplement)
    }

    fn begin_capture_inner(
        &self,
        target: ActivationTarget,
        blocked_apps: Vec<String>,
        options: CaptureOptions,
        supplement: Supplement,
    ) -> ContextCaptureHandle {
        let timeout = options.method.timeout();
        let started = options.deadline - timeout;
        let deadline = options.deadline;
        let fallback = linux::baseline_context(target, &blocked_apps, options.method);
        let (reply, receiver) = oneshot::channel();
        let cancelled = Arc::new(AtomicBool::new(false));
        let Some(permit) = try_acquire_capture(&self.in_flight) else {
            let mut fallback = fallback;
            let _ = fallback.use_metadata_fallback("上下文任务繁忙，仅使用基础窗口信息。 ");
            let _ = reply.send(fallback);
            return ContextCaptureHandle {
                started,
                deadline,
                receiver: Some(receiver),
                ready: None,
                cancelled,
                fallback: CapturedActiveAppContext::default(),
                ocr: None,
                ocr_ready: None,
            };
        };
        let request = CaptureRequest {
            target,
            blocked_apps,
            options,
            cancelled: Arc::clone(&cancelled),
            reply,
            supplement,
        };
        let _ = std::thread::Builder::new()
            .name("active-app-context".into())
            .spawn(move || {
                if request.cancelled.load(Ordering::Acquire) {
                    crate::development_debug_log(
                        "active-app-context",
                        "捕获任务在启动前已取消，跳过平台读取",
                    );
                    return;
                }
                let provider = linux::LinuxActiveAppContextProvider;
                let ocr_options = |ocr_provider| request.options.as_ocr(ocr_provider);
                let result = provider.capture(
                    request.target,
                    &request.blocked_apps,
                    request.options.clone(),
                    &request.cancelled,
                );
                let wants_ocr = result.needs_ocr_supplement() && !request.cancelled.load(Ordering::Acquire);
                match request.supplement {
                    Supplement::No => {
                        let _ = request.reply.send(result);
                    }
                    Supplement::Merged(ocr_provider) => {
                        let result = match wants_ocr {
                            true => {
                                let ocr = provider.capture(request.target, &request.blocked_apps, ocr_options(ocr_provider), &request.cancelled);
                                result.with_ocr(&ocr)
                            }
                            false => result,
                        };
                        let _ = request.reply.send(result);
                    }
                    Supplement::Separate(ocr_provider, ocr_reply) => {
                        let _ = request.reply.send(result);
                        if wants_ocr {
                            let ocr = provider.capture(request.target, &request.blocked_apps, ocr_options(ocr_provider), &request.cancelled);
                            let _ = ocr_reply.send(ocr);
                        }
                    }
                }
                drop(permit);
            });
        ContextCaptureHandle {
            started,
            deadline,
            receiver: Some(receiver),
            ready: None,
            cancelled,
            fallback,
            ocr: None,
            ocr_ready: None,
        }
    }

    pub(crate) async fn resolve(&self, handle: ContextCaptureHandle) -> CapturedActiveAppContext {
        let max_wait = handle.deadline.saturating_duration_since(handle.started);
        self.resolve_with_wait(handle, max_wait).await
    }

    pub(crate) async fn resolve_for_dictation(
        &self,
        handle: ContextCaptureHandle,
    ) -> CapturedActiveAppContext {
        self.resolve_with_wait(handle, DICTATION_RESOLVE_WAIT).await
    }

    /// 选区捕获的解析：给足捕获自己的截止时间。
    ///
    /// 不能用 `resolve_for_dictation`。`DICTATION_RESOLVE_WAIT` 只有 150ms，它的前提是「捕获在
    /// 听写开始时就发起、结束时多半已完成，只做兜底短等」；而选区捕获是当场发起当场
    /// 解析，150ms 就是全部预算。探针给自己的预算是 650ms，光剪贴板回退一项就约 370ms，
    /// 于是在最需要它的那批应用（Chromium / Electron / VS Code / PDF）里必然超时；
    /// 而超时会置 cancelled → 探针被 kill，此刻它正处于「已 Ctrl+C 复制、尚未恢复备份」，
    /// 用户原有的剪贴板就此被选区文本永久覆盖。
    pub(crate) async fn resolve_for_selection(
        &self,
        handle: ContextCaptureHandle,
    ) -> CapturedActiveAppContext {
        let max_wait = handle.deadline.saturating_duration_since(handle.started);
        self.resolve_with_wait(handle, max_wait).await
    }

    pub(crate) async fn resolve_dictation_capture(
        &self,
        handle: DictationContextCaptureHandle,
    ) -> CapturedActiveAppContext {
        #[cfg_attr(not(any(windows, target_os = "macos")), allow(unused_mut))]
        let mut context = match handle.initial {
            InitialCapture::Eager(handle) => self.resolve_for_dictation(handle).await,
        };
        context
    }


    async fn resolve_with_wait(
        &self,
        mut handle: ContextCaptureHandle,
        max_wait: std::time::Duration,
    ) -> CapturedActiveAppContext {
        let started = handle.started;
        let deadline = handle.deadline;
        let fallback = handle.fallback.clone();
        let ready = handle.ready.take();
        let ocr_ready = handle.ocr_ready.take();
        let ocr_receiver = handle.ocr.take();
        let mut receiver = handle
            .receiver
            .take()
            .expect("context capture handle should be resolved only once");
        let remaining = deadline
            .saturating_duration_since(std::time::Instant::now())
            .min(max_wait);
        crate::development_debug_log(
            "active-app-context",
            format_args!(
                "等待上下文结果：本次最多等待 {} ms，距总截止还剩 {} ms，已运行 {} ms",
                max_wait.as_millis(),
                deadline
                    .saturating_duration_since(std::time::Instant::now())
                    .as_millis(),
                started.elapsed().as_millis(),
            ),
        );
        // 听写可能持续超过捕获硬截止，但 OCR 已在截止前完成并写入通道。
        // 必须先读取已就绪的结果，不能因为“现在已过截止”而错误丢弃它。
        let mut result = match ready.map_or_else(|| receiver.try_recv(), Ok) {
            Ok(result) => {
                crate::development_debug_log(
                    "active-app-context",
                    "上下文结果已就绪，即使当前已过总截止仍会用于本次语音输入",
                );
                result
            }
            Err(TryRecvError::Closed) => {
                crate::development_debug_log(
                    "active-app-context",
                    "上下文工作线程在返回结果前断开",
                );
                metadata_fallback(
                    fallback,
                    "上下文工作线程在返回结果前断开，仅使用基础窗口信息。",
                )
            }
            Err(TryRecvError::Empty) if remaining.is_zero() => {
                crate::development_debug_log(
                    "active-app-context",
                    "等待正文时已到总截止且任务尚未完成；本次使用已取得的基础窗口信息",
                );
                metadata_fallback(fallback, "正文读取已到截止，仅使用基础窗口信息。")
            }
            Err(TryRecvError::Empty) => {
                match tokio::time::timeout(remaining, &mut receiver).await {
                    Ok(Ok(result)) => result,
                    Ok(Err(_)) => {
                        crate::development_debug_log(
                            "active-app-context",
                            "上下文工作线程在返回结果前断开",
                        );
                        metadata_fallback(
                            fallback,
                            "上下文工作线程在返回结果前断开，仅使用基础窗口信息。",
                        )
                    }
                    Err(_) => {
                        crate::development_debug_log(
                        "active-app-context",
                        format_args!(
                            "本次等待 {} ms 后仍未获得正文；后台上下文任务可能仍在结束，本次使用基础窗口信息",
                            remaining.as_millis(),
                        ),
                    );
                        metadata_fallback(fallback, "正文读取等待超时，仅使用基础窗口信息。")
                    }
                }
            }
        };
        if result.status == CaptureStatus::TimedOut {
            result.elapsed_ms = deadline.saturating_duration_since(started).as_millis() as u64;
        }
        // 截图识别的补充：已经到了就合进去，没到最多再等一会儿，等不到就只用已读到的软件文字。
        let ocr = match (ocr_ready, ocr_receiver) {
            (Some(ocr), _) => Some(ocr),
            (None, Some(mut receiver)) => match receiver.try_recv() {
                Ok(ocr) => Some(ocr),
                Err(TryRecvError::Closed) => None,
                Err(TryRecvError::Empty) => tokio::time::timeout(max_wait.min(DICTATION_RESOLVE_WAIT), receiver)
                    .await
                    .ok()
                    .and_then(Result::ok),
            },
            (None, None) => None,
        };
        if let Some(ocr) = ocr {
            result = result.with_ocr(&ocr);
        }
        crate::development_debug_log(
            "active-app-context",
            format_args!(
                "上下文解析结果：状态={:?}，返回耗时 {} ms，诊断：{}",
                result.status,
                result.elapsed_ms,
                result.diagnostics.join("；"),
            ),
        );
        result
    }

    pub(crate) fn remember(&self, context: &CapturedActiveAppContext) {
        if let Ok(mut latest) = self.latest.lock() {
            *latest = Some(ActiveAppContextSummary::from(context));
        }
    }

    pub(crate) fn latest_summary(&self) -> Option<ActiveAppContextSummary> {
        self.latest.lock().ok().and_then(|value| value.clone())
    }
}

fn metadata_fallback(
    mut fallback: CapturedActiveAppContext,
    reason: impl Into<String>,
) -> CapturedActiveAppContext {
    if fallback.status == CaptureStatus::Blocked {
        return fallback;
    }
    if !fallback.use_metadata_fallback(reason) {
        fallback.status = CaptureStatus::TimedOut;
    }
    fallback
}



pub(crate) fn shutdown() {
}



pub(crate) fn activation_target() -> Option<ActivationTarget> {
    {
        linux::activation_target()
    }
}

pub(crate) fn same_activation_target(left: ActivationTarget, right: ActivationTarget) -> bool {
    left.process_id == right.process_id && left.window_handle == right.window_handle
}

/// 恢复听写启动时的目标窗口。仅用于用户在悬浮窗确认失败降级后，避免原文被
/// 注入到刚刚点击的悬浮 WebView 中。
pub(crate) fn activate_target(target: ActivationTarget) -> Result<(), String> {
    {
        linux::activate_target(target)
    }
}

/// 连击点击处的可编辑性判定结果：明确可输入、明确不可输入，或系统无法确定（交由工字光标兜底）。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum InputHitEditability {
    Editable,
    NotEditable,
    Unknown,
}

pub(crate) fn should_trigger_rapid_click_input(
    verdict: InputHitEditability,
    cursor_is_ibeam: bool,
) -> bool {
    match verdict {
        InputHitEditability::Editable => true,
        InputHitEditability::NotEditable => false,
        InputHitEditability::Unknown => cursor_is_ibeam,
    }
}

/// 判断鼠标快速连击的位置是否处于文字输入区域。
/// 明确可编辑时放行，明确非输入控件/只读区/密码框拦截，系统无法判断时结合工字光标智能放行。
pub(crate) fn target_accepts_rapid_click_input(
    target: Option<ActivationTarget>,
    position: (i32, i32),
    cursor_is_ibeam: bool,
) -> bool {
    {
        let _ = (target, position);
        cursor_is_ibeam
    }
}

/// 跨进程控件树检查超时时的快速兜底：直接依据系统工字光标裁决，不阻塞悬浮球唤出。
pub(crate) fn rapid_click_timeout_fallback(cursor_is_ibeam: bool) -> bool {
    {
        cursor_is_ibeam
    }
}

/// 焦点能否输入文字：`Some(true)` 能，`Some(false)` 确定不能，`None` 判断不了。
/// 不暴露无障碍控件的软件（如 Qt 写的微信）焦点永远是整个窗口，只能判为 `None`；
/// 调用方按误判的代价自己决定把 `None` 当成哪一边。
pub(crate) fn focused_target_editability(target: ActivationTarget) -> Result<Option<bool>, String> {
    {
        return crate::linux_native::a11y::focused_target_editability(target);
    }
}

pub(crate) fn target_is_sensitive(target: ActivationTarget) -> Result<bool, String> {
    {
        return Ok(crate::linux_native::a11y::target_is_sensitive(target));
    }
}

pub(crate) fn inspect_target_for_injection(
    target: ActivationTarget,
) -> Result<TargetInjectionCheck, String> {
    {
        let is_sensitive = crate::linux_native::a11y::target_is_sensitive(target);
        let editable = if is_sensitive {
            Some(false)
        } else {
            crate::linux_native::a11y::focused_target_editability(target)?
        };
        return Ok(TargetInjectionCheck {
            is_sensitive,
            editable,
        });
    }
}

/// 听写启动时解析前台软件标识。同步、无跨进程调用，可在每次启动时无条件调用。
pub(crate) fn app_identity(target: ActivationTarget) -> Option<AppIdentity> {
    {
        linux::app_identity(target)
    }
}

/// 无活动窗口桥接的 Wayland 会话里按 AT-SPI 焦点解析前台软件身份。
pub(crate) fn fallback_app_identity() -> Option<AppIdentity> {
    {
        linux::fallback_app_identity()
    }
}

/// 仅供无活动窗口桥接的 Wayland 会话采集上下文使用，不参与窗口激活与注入。
pub(crate) fn targetless_context_target() -> Option<ActivationTarget> {
    {
        linux::targetless_context_target()
    }
}

/// 当前可切换的顶层窗口列表，供应用规则的软件下拉框使用。
pub(crate) fn list_running_apps() -> Vec<AppIdentity> {
    {
        linux::list_running_apps()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn activation_target_requires_the_same_process_and_window() {
        let target = ActivationTarget {
            window_handle: 12,
            process_id: 34,
            cursor_position: None,
        };
        assert!(same_activation_target(target, target));
        assert!(!same_activation_target(
            target,
            ActivationTarget {
                window_handle: 13,
                ..target
            }
        ));
    }

    #[tokio::test]
    async fn expired_capture_returns_timeout_without_updating_latest_summary() {
        let service = ContextCaptureService::default();
        let (_sender, receiver) = oneshot::channel();
        let timeout = ActiveAppContextExtractionMethod::NativeText.timeout();
        // 两个时刻取自同一个 now：等待上限是二者之差，分开取在慢机器上会多出几毫秒。
        let now = std::time::Instant::now();
        let result = service
            .resolve(ContextCaptureHandle {
                started: now - timeout - std::time::Duration::from_millis(1),
                deadline: now - std::time::Duration::from_millis(1),
                receiver: Some(receiver),
                ready: None,
                cancelled: Arc::new(AtomicBool::new(false)),
                fallback: CapturedActiveAppContext::default(),
                ocr: None,
                ocr_ready: None,
            })
            .await;
        assert_eq!(result.status, CaptureStatus::TimedOut);
        assert_eq!(result.elapsed_ms, timeout.as_millis() as u64);
        assert!(service.latest_summary().is_none());
    }

    #[tokio::test]
    async fn completed_capture_is_used_even_if_dictation_finishes_after_deadline() {
        let service = ContextCaptureService::default();
        let (sender, receiver) = oneshot::channel();
        sender
            .send(CapturedActiveAppContext {
                status: CaptureStatus::Captured,
                app_name: "ChatGPT".into(),
                ocr_text: vec!["已完成的 OCR 内容".into()],
                ..Default::default()
            })
            .expect("receiver should accept the completed capture");

        let result = service
            .resolve_for_dictation(ContextCaptureHandle {
                started: std::time::Instant::now()
                    - ActiveAppContextExtractionMethod::Ocr.timeout()
                    - std::time::Duration::from_millis(1),
                deadline: std::time::Instant::now() - std::time::Duration::from_millis(1),
                receiver: Some(receiver),
                ready: None,
                cancelled: Arc::new(AtomicBool::new(false)),
                fallback: CapturedActiveAppContext::default(),
                ocr: None,
                ocr_ready: None,
            })
            .await;

        assert_eq!(result.status, CaptureStatus::Captured);
        assert_eq!(
            result.format_for_prompt(),
            "应用：ChatGPT\n窗口可见文字：已完成的 OCR 内容"
        );
    }

    /// 选区捕获必须按自己的截止时间等，不能用听写那 150ms 的兜底短等。
    ///
    /// 探针自己的预算是 650ms，光剪贴板回退一项就约 370ms。拿 150ms 去等，在 Chromium /
    /// Electron / VS Code / PDF 这批只能靠剪贴板回退的应用里必然超时：用户明明选中了文本，
    /// 却被告知「请先选中需要修改的文本」；超时还会置 cancelled，把正在「已复制、未恢复
    /// 备份」的探针直接 kill 掉。
    #[tokio::test]
    async fn selection_capture_waits_for_its_own_deadline_not_the_dictation_grace() {
        let slow_capture = || {
            let (sender, receiver) = oneshot::channel();
            tokio::spawn(async move {
                tokio::time::sleep(std::time::Duration::from_millis(300)).await;
                let _ = sender.send(CapturedActiveAppContext {
                    status: CaptureStatus::Captured,
                    selected_text: Some("选中的文本".into()),
                    ..Default::default()
                });
            });
            ContextCaptureHandle {
                started: std::time::Instant::now(),
                deadline: std::time::Instant::now()
                    + ActiveAppContextExtractionMethod::NativeText.timeout(),
                receiver: Some(receiver),
                ready: None,
                cancelled: Arc::new(AtomicBool::new(false)),
                fallback: CapturedActiveAppContext::default(),
                ocr: None,
                ocr_ready: None,
            }
        };

        let service = ContextCaptureService::default();
        let handle = slow_capture();
        let cancelled = handle.cancelled.clone();
        let dictation = service.resolve_for_dictation(handle).await;
        assert_eq!(
            dictation.status,
            CaptureStatus::TimedOut,
            "听写的 150ms 兜底短等本来就等不到这种捕获"
        );
        assert!(
            cancelled.load(Ordering::Acquire),
            "超时会把捕获置为已取消，探针随即被 kill"
        );

        let service = ContextCaptureService::default();
        let selection = service.resolve_for_selection(slow_capture()).await;
        assert_eq!(selection.status, CaptureStatus::Captured);
        assert_eq!(selection.selected_text.as_deref(), Some("选中的文本"));
    }

    #[tokio::test]
    async fn timeout_uses_synchronously_captured_window_metadata() {
        let service = ContextCaptureService::default();
        let (_sender, receiver) = oneshot::channel();
        let result = service
            .resolve(ContextCaptureHandle {
                started: std::time::Instant::now(),
                deadline: std::time::Instant::now() + std::time::Duration::from_millis(1),
                receiver: Some(receiver),
                ready: None,
                cancelled: Arc::new(AtomicBool::new(false)),
                fallback: CapturedActiveAppContext {
                    app_name: "msedge".into(),
                    window_title: Some("文档 - Microsoft Edge".into()),
                    ..Default::default()
                },
                ocr: None,
                ocr_ready: None,
            })
            .await;

        assert_eq!(result.status, CaptureStatus::Captured);
        assert_eq!(
            result.format_for_prompt(),
            "应用：msedge\n窗口：文档 - Microsoft Edge"
        );
    }

    fn eager_dictation_handle(handle: ContextCaptureHandle) -> DictationContextCaptureHandle {
        DictationContextCaptureHandle {
            initial: InitialCapture::Eager(handle),
        }
    }

    #[tokio::test]
    async fn context_read_during_dictation_is_reused_by_the_final_resolve() {
        let service = ContextCaptureService::default();
        let (sender, receiver) = oneshot::channel();
        let mut handle = eager_dictation_handle(ContextCaptureHandle {
            started: std::time::Instant::now(),
            deadline: std::time::Instant::now()
                + ActiveAppContextExtractionMethod::Ocr.timeout(),
            receiver: Some(receiver),
            ready: None,
            cancelled: Arc::new(AtomicBool::new(false)),
            fallback: CapturedActiveAppContext::default(),
            ocr: None,
            ocr_ready: None,
        });
        assert_eq!(handle.ready_for_prompt(), None);
        sender
            .send(CapturedActiveAppContext {
                status: CaptureStatus::Captured,
                app_name: "Claude".into(),
                ocr_text: vec!["屏幕上的文字".into()],
                ..Default::default()
            })
            .expect("receiver should accept the capture");
        let early = handle.ready_for_prompt().expect("capture already arrived");
        assert!(early.contains("屏幕上的文字"));

        let result = service.resolve_dictation_capture(handle).await;
        assert_eq!(result.format_for_prompt(), early);
    }

    #[test]
    fn dropping_capture_handle_cancels_pending_work() {
        let cancelled = Arc::new(AtomicBool::new(false));
        let (_sender, receiver) = oneshot::channel();
        let handle = ContextCaptureHandle {
            started: std::time::Instant::now(),
            deadline: std::time::Instant::now()
                + ActiveAppContextExtractionMethod::NativeText.timeout(),
            receiver: Some(receiver),
            ready: None,
            cancelled: Arc::clone(&cancelled),
            fallback: CapturedActiveAppContext::default(),
            ocr: None,
            ocr_ready: None,
        };

        drop(handle);

        assert!(cancelled.load(Ordering::Acquire));
    }

    #[test]
    fn dictation_cancellation_survives_after_the_capture_handle_is_moved() {
        let capture_cancelled = Arc::new(AtomicBool::new(false));
        let (_sender, receiver) = oneshot::channel();
        let handle = eager_dictation_handle(ContextCaptureHandle {
            started: std::time::Instant::now(),
            deadline: std::time::Instant::now()
                + ActiveAppContextExtractionMethod::NativeText.timeout(),
            receiver: Some(receiver),
            ready: None,
            cancelled: Arc::clone(&capture_cancelled),
            fallback: CapturedActiveAppContext::default(),
            ocr: None,
            ocr_ready: None,
        });
        let cancellation = handle.cancellation();

        cancellation.cancel();

        assert!(cancellation.is_cancelled());
        assert!(capture_cancelled.load(Ordering::Acquire));
    }



    #[test]
    fn capture_slots_are_bounded_and_released() {
        let in_flight = Arc::new(AtomicUsize::new(0));
        let permits = (0..MAX_CONCURRENT_CAPTURES)
            .map(|_| try_acquire_capture(&in_flight).expect("slot should be available"))
            .collect::<Vec<_>>();
        assert!(try_acquire_capture(&in_flight).is_none());
        drop(permits);
        assert!(try_acquire_capture(&in_flight).is_some());
    }

    #[test]
    fn rapid_click_input_gate_uses_ibeam_only_for_unknown_verdict() {
        assert!(should_trigger_rapid_click_input(InputHitEditability::Editable, false));
        assert!(should_trigger_rapid_click_input(InputHitEditability::Editable, true));
        assert!(!should_trigger_rapid_click_input(InputHitEditability::NotEditable, false));
        assert!(!should_trigger_rapid_click_input(InputHitEditability::NotEditable, true));
        assert!(!should_trigger_rapid_click_input(InputHitEditability::Unknown, false));
        assert!(should_trigger_rapid_click_input(InputHitEditability::Unknown, true));
    }
}
