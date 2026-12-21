use crate::persistence::save_persisted_state_with_app_settings;
use crate::state::RuntimeState;
use serde::Serialize;
use tauri::{AppHandle, State};

pub(crate) const ONBOARDING_VERSION: u32 = 1;

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct SetupCheckResult {
    id: String,
    status: String,
    title: String,
    message: String,
    action: Option<String>,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct SetupStatus {
    onboarding_version: u32,
    required_version: u32,
    complete: bool,
    checks: Vec<SetupCheckResult>,
}

fn check(
    id: &str,
    status: &str,
    title: &str,
    message: impl Into<String>,
    action: Option<&str>,
) -> SetupCheckResult {
    SetupCheckResult {
        id: id.into(),
        status: status.into(),
        title: title.into(),
        message: message.into(),
        action: action.map(str::to_string),
    }
}

fn microphone_check() -> SetupCheckResult {
    use crate::i18n::{current, tr3, Locale};
    let title = tr3("麦克风", "麥克風", "Microphone");
    match crate::desktop::list_audio_devices() {
        Ok(devices) if !devices.inputs.is_empty() => {
            let count = devices.inputs.len();
            let ready = match current() {
                Locale::En => format!("{count} input device(s) detected"),
                Locale::ZhHant => format!("偵測到 {count} 個輸入裝置"),
                Locale::ZhHans => format!("检测到 {count} 个输入设备"),
            };
            check("microphone", "ready", title, ready, None)
        }
        Ok(_) => check(
            "microphone",
            "blocked",
            title,
            tr3("没有检测到输入设备", "未偵測到輸入裝置", "No input devices detected"),
            Some("audio"),
        ),
        Err(error) => check("microphone", "blocked", title, error, Some("audio")),
    }
}

fn permission_check(app: &AppHandle) -> SetupCheckResult {
    use crate::i18n::tr3;
    {
        let _ = app;
        check(
            "permissions",
            "ready",
            tr3("系统权限", "系統權限", "System Permissions"),
            tr3(
                "Linux 基础语音输入无需额外授权（X11 会话需允许合成键鼠事件）",
                "Linux 基礎語音輸入無需額外授權（X11 工作階段需允許合成鍵鼠事件）",
                "Basic dictation on Linux requires no extra permission (X11 sessions must allow synthetic input)",
            ),
            None,
        )
    }
}

/// macOS 上用截图读取当前软件上下文，需要屏幕录制权限。

/// 已授予输入监控时始终返回就绪并补齐键盘监听；未授予时仅在绑定了 Caps Lock 时标为阻断。

fn provider_check(state: &RuntimeState) -> SetupCheckResult {
    let (configured, incomplete) = state
        .providers
        .lock()
        .ok()
        .map(|settings| {
            settings
                .profiles
                .iter()
                .filter(|profile| {
                    profile.enabled
                        && profile
                            .capabilities
                            .iter()
                            .any(|capability| capability == "asr")
                })
                .fold((0usize, 0usize), |(ready, incomplete), profile| {
                    let requires_key = profile.auth_kind == "api-key";
                    let has_key =
                        crate::providers::credential_store::key_for_profile(profile, "apiKey")
                            .and_then(|key| state.credentials.get(&key))
                            .is_ok_and(|value| value.is_some_and(|value| !value.trim().is_empty()));
                    if !requires_key || has_key || profile.kind.starts_with("plugin:") {
                        (ready + 1, incomplete)
                    } else {
                        (ready, incomplete + 1)
                    }
                })
        })
        .unwrap_or_default();
    let title = crate::i18n::tr3("识别能力", "語音辨識", "Speech Recognition");
    if configured > 0 {
        check(
            "provider",
            "ready",
            title,
            match crate::i18n::current() {
                crate::i18n::Locale::En => format!("{configured} enabled speech service(s) or local engine(s) detected"),
                crate::i18n::Locale::ZhHant => format!("偵測到 {configured} 個已啟用的語音辨識服務或本機引擎"),
                crate::i18n::Locale::ZhHans => format!("检测到 {configured} 个已启用的语音识别服务或本地引擎"),
            },
            None,
        )
    } else if incomplete > 0 {
        check(
            "provider",
            "blocked",
            title,
            match crate::i18n::current() {
                crate::i18n::Locale::En => format!("{incomplete} enabled service(s) found, but credentials are incomplete"),
                crate::i18n::Locale::ZhHant => format!("偵測到 {incomplete} 個已啟用服務，但驗證資訊尚未設定完成"),
                crate::i18n::Locale::ZhHans => format!("检测到 {incomplete} 个已启用服务，但认证信息尚未配置完整"),
            },
            Some("model"),
        )
    } else {
        check(
            "provider",
            "blocked",
            title,
            crate::i18n::tr3(
                "尚未启用语音识别服务或本地模型",
                "尚未啟用語音辨識服務或本機模型",
                "No speech recognition service or local model enabled",
            ),
            Some("model"),
        )
    }
}

fn shortcut_check(state: &RuntimeState) -> SetupCheckResult {
    use crate::i18n::{current, tr3, Locale};
    let title = tr3("主快捷键", "主快捷鍵", "Primary Shortcut");
    match state.dictation.lock() {
        Ok(settings) if !settings.key_code.trim().is_empty() => check(
            "shortcut",
            "ready",
            title,
            match current() {
                Locale::En => format!("Set to {}", settings.key_code),
                Locale::ZhHant => format!("已設定 {}", settings.key_code),
                Locale::ZhHans => format!("已设置 {}", settings.key_code),
            },
            None,
        ),
        Ok(_) => check(
            "shortcut",
            "blocked",
            title,
            tr3(
                "语音输入的主快捷键尚未设置",
                "語音輸入的主快捷鍵尚未設定",
                "Primary dictation shortcut is not set",
            ),
            Some("keys"),
        ),
        Err(_) => check(
            "shortcut",
            "blocked",
            title,
            tr3("读取快捷键配置失败", "讀取快捷鍵設定失敗", "Failed to read shortcut configuration"),
            Some("keys"),
        ),
    }
}

fn collect(app: &AppHandle, state: &RuntimeState) -> Vec<SetupCheckResult> {
    let mut checks = vec![microphone_check()];
    // Windows 基础听写没有需要用户处理的授权步骤，不在首次引导里展示一条
    // “已通过”的技术性权限检查。macOS 和尚未正式支持的平台仍保留检查。
    checks.push(permission_check(app));
    checks.push(provider_check(state));
    checks.push(shortcut_check(state));
    checks
}

fn persist_result(
    app: &AppHandle,
    state: &State<'_, RuntimeState>,
    result: &SetupCheckResult,
) -> Result<(), String> {
    let checked_at = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
    let entry = serde_json::json!({
        "version": ONBOARDING_VERSION,
        "checkedAt": checked_at,
        "result": result,
    });
    let (previous, next) = {
        let mut settings = state.app_settings.lock().map_err(|_| "应用配置锁失败")?;
        let previous = settings.setup_results.clone();
        if !settings.setup_results.is_object() {
            settings.setup_results = serde_json::json!({});
        }
        settings.setup_results[&result.id] = entry;
        (previous, settings.clone())
    };
    if let Err(err) = save_persisted_state_with_app_settings(app, state, Some(&next)) {
        if let Ok(mut settings) = state.app_settings.lock() {
            settings.setup_results = previous;
        }
        return Err(err);
    }
    Ok(())
}

// Windows 上体检会同步查询 WASAPI 音频设备；放到异步命令线程避免阻塞主窗口 UI。
// macOS 上权限检查会刷新键盘监听，保留原有调用方式。
#[cfg_attr(windows, tauri::command(async))]
#[cfg_attr(not(windows), tauri::command)]
pub(crate) fn get_setup_status(
    app: AppHandle,
    state: State<'_, RuntimeState>,
) -> Result<SetupStatus, String> {
    let onboarding_version = state
        .app_settings
        .lock()
        .map_err(|_| "应用配置锁失败")?
        .onboarding_version;
    let checks = collect(&app, &state);
    Ok(SetupStatus {
        onboarding_version,
        required_version: ONBOARDING_VERSION,
        complete: onboarding_version >= ONBOARDING_VERSION,
        checks,
    })
}

#[cfg_attr(windows, tauri::command(async))]
#[cfg_attr(not(windows), tauri::command)]
pub(crate) fn run_setup_check(
    app: AppHandle,
    id: String,
    state: State<'_, RuntimeState>,
) -> Result<SetupCheckResult, String> {
    let result = match id.as_str() {
        "microphone" => Ok(microphone_check()),
        "permissions" => Ok(permission_check(&app)),
        "provider" => Ok(provider_check(&state)),
        "shortcut" => Ok(shortcut_check(&state)),
        _ => Err(format!("未知体检项目：{id}")),
    }?;
    persist_result(&app, &state, &result)?;
    Ok(result)
}

#[tauri::command(async)]
pub(crate) fn request_setup_permissions(
    app: AppHandle,
    state: State<'_, RuntimeState>,
) -> Result<SetupCheckResult, String> {
    let result = permission_check(&app);
    persist_result(&app, &state, &result)?;
    Ok(result)
}

/// 这台电脑跑本地模型的条件。界面据此提示某个本地模型合不合适，只是参考，不拦着用户用。
#[derive(Clone, Debug, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct HardwareSummary {
    /// 独立显存最大的那块显卡；没有读到时为空。
    pub(crate) gpu_name: Option<String>,
    /// 显卡可用的内存。统一内存的 Mac 上是系统建议给显卡常驻的上限，不是独立显存。
    pub(crate) gpu_memory_mb: u64,
    /// 显卡现在还能用的内存（此刻的读数，随其他程序的占用变化）；读不到为 0。
    pub(crate) gpu_available_mb: u64,
    pub(crate) memory_mb: u64,
    /// 系统现在还能给新程序的内存（此刻的读数）；读不到为 0。
    pub(crate) memory_available_mb: u64,
    /// 显卡与处理器共用内存（Apple 芯片）。
    pub(crate) unified_memory: bool,
}

/// 包含「读不到（None）」与「真实剩余 0 MB（Some(0)）」区分的硬件探针结果，供弹性驻留托管做准确压力判定。
#[derive(Clone, Debug, Default)]
pub(crate) struct HardwareProbe {
    pub(crate) summary: HardwareSummary,
    pub(crate) gpu_available_mb: Option<u64>,
    pub(crate) memory_available_mb: Option<u64>,
}

/// 显卡的本地显存现在还剩多少：系统给本进程的预算减去所有程序已占用的部分。



fn hardware_probe() -> HardwareProbe {
    fn memory_kb(key: &str) -> Option<u64> {
        let text = std::fs::read_to_string("/proc/meminfo").ok()?;
        text.lines().find_map(|line| {
            let rest = line.strip_prefix(key)?;
            rest.trim().trim_end_matches("kB").trim().parse::<u64>().ok()
        })
    }
    let memory_mb = memory_kb("MemTotal:").unwrap_or(0).div_ceil(1024);
    let memory_available_mb = memory_kb("MemAvailable:").map(|kb| kb.div_ceil(1024));
    fn read_u64(path: std::path::PathBuf) -> Option<u64> {
        std::fs::read_to_string(path).ok()?.trim().parse().ok()
    }
    // 驱动未提供 nvidia-smi（AMD/Intel/ nouveau 等）时，从 DRM 设备表和 amdgpu 的显存读数兜底。
    fn drm_gpus(memory_mb: u64, memory_available_mb: u64) -> Vec<(String, u64, u64, bool)> {
        let Ok(entries) = std::fs::read_dir("/sys/class/drm") else {
            return Vec::new();
        };
        let mut gpus = Vec::new();
        for entry in entries.flatten() {
            let file_name = entry.file_name();
            let file_name = file_name.to_string_lossy();
            let Some(suffix) = file_name.strip_prefix("card") else {
                continue;
            };
            if suffix.is_empty() || !suffix.chars().all(|ch| ch.is_ascii_digit()) {
                continue;
            }
            let device = entry.path().join("device");
            let Ok(vendor_raw) = std::fs::read_to_string(device.join("vendor")) else {
                continue;
            };
            let vendor = vendor_raw.trim().to_ascii_lowercase();
            let driver = std::fs::read_to_string(device.join("uevent"))
                .ok()
                .and_then(|text| {
                    text.lines().find_map(|line| {
                        line.strip_prefix("DRIVER=").map(str::trim).map(str::to_string)
                    })
                })
                .unwrap_or_default();
            let label = match vendor.as_str() {
                "0x10de" => "NVIDIA GPU",
                "0x1002" => "AMD Radeon",
                "0x8086" => "Intel Graphics",
                _ if !driver.is_empty() => "GPU",
                _ => continue,
            };
            let vram_total = read_u64(device.join("mem_info_vram_total"))
                .unwrap_or(0)
                .div_ceil(1024 * 1024);
            let vram_used = read_u64(device.join("mem_info_vram_used"))
                .unwrap_or(0)
                .div_ceil(1024 * 1024);
            let unified = match vendor.as_str() {
                "0x8086" => true,
                "0x1002" => vram_total == 0 || vram_total < 2048,
                _ => false,
            };
            let (memory, available) = if unified {
                let cap = memory_mb.saturating_mul(2) / 3;
                (cap, cap.min(memory_available_mb))
            } else {
                (vram_total, vram_total.saturating_sub(vram_used))
            };
            let name = if driver.is_empty() {
                label.to_string()
            } else {
                format!("{label} ({driver})")
            };
            gpus.push((name, memory, available, unified));
        }
        gpus.sort_by(|left, right| {
            left.3
                .cmp(&right.3)
                .then_with(|| right.1.cmp(&left.1))
        });
        gpus
    }
    let gpu = std::process::Command::new("nvidia-smi")
        .args([
            "--query-gpu=name,memory.total,memory.free",
            "--format=csv,noheader,nounits",
        ])
        .output()
        .ok()
        .filter(|output| output.status.success())
        .and_then(|output| {
            let text = String::from_utf8_lossy(&output.stdout);
            text.lines().find_map(|line| {
                let mut parts = line.split(',').map(str::trim);
                let name = parts.next()?.to_string();
                let total = parts.next()?.parse::<u64>().ok()?;
                let free = parts.next()?.parse::<u64>().ok()?;
                Some((name, total, free, false))
            })
        })
        .or_else(|| {
            drm_gpus(memory_mb, memory_available_mb.unwrap_or(0))
                .into_iter()
                .next()
        });
    let (gpu_name, gpu_memory_mb, gpu_available_mb, unified_memory, gpu_probe_available) = match gpu {
        Some((name, total, free, unified)) => (Some(name), total, free, unified, Some(free)),
        None => (None, 0, 0, false, None),
    };
    HardwareProbe {
        summary: HardwareSummary {
            gpu_name,
            gpu_memory_mb,
            gpu_available_mb,
            memory_mb,
            memory_available_mb: memory_available_mb.unwrap_or(0),
            unified_memory,
        },
        gpu_available_mb: gpu_probe_available,
        memory_available_mb,
    }
}


pub(crate) fn probe_hardware() -> HardwareProbe {
    hardware_probe()
}

pub(crate) fn current_hardware_snapshot() -> HardwareSummary {
    hardware_probe().summary
}

#[tauri::command(async)]
pub(crate) fn detect_hardware() -> HardwareSummary {
    hardware_probe().summary
}

#[cfg_attr(windows, tauri::command(async))]
#[cfg_attr(not(windows), tauri::command)]
pub(crate) fn complete_onboarding(
    app: AppHandle,
    state: State<'_, RuntimeState>,
) -> Result<SetupStatus, String> {
    let checks = collect(&app, &state);
    let (previous_version, previous_results, next) = {
        let mut settings = state.app_settings.lock().map_err(|_| "应用配置锁失败")?;
        let previous_version = settings.onboarding_version;
        let previous_results = settings.setup_results.clone();
        settings.onboarding_version = ONBOARDING_VERSION;
        if !settings.setup_results.is_object() {
            settings.setup_results = serde_json::json!({});
        }
        for result in &checks {
            settings.setup_results[&result.id] = serde_json::json!({
                "version": ONBOARDING_VERSION,
                "result": result,
            });
        }
        (previous_version, previous_results, settings.clone())
    };
    if let Err(err) = save_persisted_state_with_app_settings(&app, &state, Some(&next)) {
        if let Ok(mut settings) = state.app_settings.lock() {
            settings.onboarding_version = previous_version;
            settings.setup_results = previous_results;
        }
        return Err(err);
    }
    Ok(SetupStatus {
        onboarding_version: next.onboarding_version,
        required_version: ONBOARDING_VERSION,
        complete: next.onboarding_version >= ONBOARDING_VERSION,
        checks,
    })
}
