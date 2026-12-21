//! 开发者「指向测试」的启动、进度和结果，见 `active_app_context::pointer_probe`。点开始后先等几秒，
//! 让用户切到要测的软件；结果留在内存里供界面和本地接口读，同时写进追踪目录。
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde_json::{json, Value};

const COUNTDOWN: Duration = Duration::from_secs(3);
const MAX_SECONDS: u64 = 60;

fn state() -> &'static Mutex<Value> {
    static STATE: OnceLock<Mutex<Value>> = OnceLock::new();
    STATE.get_or_init(|| Mutex::new(json!({"status":"idle"})))
}

fn cancelled() -> &'static AtomicBool {
    static CANCELLED: AtomicBool = AtomicBool::new(false);
    &CANCELLED
}

fn set(value: Value) {
    if let Ok(mut current) = state().lock() {
        *current = value;
    }
}

pub(crate) fn current() -> Value {
    state().lock().map(|value| value.clone()).unwrap_or_else(|_| json!({"status":"idle"}))
}

pub(crate) fn start(seconds: u64) -> Result<Value, String> {
    if !cfg!(windows) {
        return Err("指向测试目前只支持 Windows".into());
    }
    let seconds = seconds.clamp(3, MAX_SECONDS);
    {
        let mut current = state().lock().map_err(|_| "指向测试状态锁失败")?;
        if matches!(current["status"].as_str(), Some("waiting" | "running")) {
            return Err("指向测试正在进行".into());
        }
        *current = json!({"status":"waiting","seconds":seconds,"countdownMs":COUNTDOWN.as_millis() as u64});
    }
    cancelled().store(false, Ordering::Release);
    std::thread::Builder::new()
        .name("dev-pointer-probe".into())
        .spawn(move || run(seconds))
        .map_err(|error| format!("无法启动指向测试：{error}"))?;
    Ok(current())
}

pub(crate) fn cancel() -> Value {
    cancelled().store(true, Ordering::Release);
    current()
}


fn run(_seconds: u64) {}

#[tauri::command]
pub(crate) fn dev_pointer_probe_start(seconds: u64) -> Result<Value, String> {
    crate::application::diagnostics::require_developer_mode()?;
    start(seconds)
}

#[tauri::command]
pub(crate) fn dev_pointer_probe_state() -> Result<Value, String> {
    crate::application::diagnostics::require_developer_mode()?;
    Ok(current())
}

#[tauri::command]
pub(crate) fn dev_pointer_probe_cancel() -> Result<Value, String> {
    crate::application::diagnostics::require_developer_mode()?;
    Ok(cancel())
}
