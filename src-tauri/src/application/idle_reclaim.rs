//! 资源释放事件触发一次延迟回收；Linux 分支不做堆管理器回收，仅保留空闲判定接口。
use tauri::AppHandle;

#[cfg(feature = "performance-acceptance")]
pub(crate) fn acceptance_stats() -> serde_json::Value {
    serde_json::Value::Null
}

/// 只合并释放通知，Linux 无系统堆缓存回收，保持空实现。
pub(crate) fn request(_app: &AppHandle) {}

/// 检查当前是否没有任何活跃的音频采集、识别、听写、字幕或转写任务。
/// 供本地模型显存自动让出共用，确保正在使用时绝不打断。
pub(crate) fn pipeline_is_idle(state: &crate::state::RuntimeState) -> bool {
    use super::contract::DomainRunState;
    let settled = |state| matches!(state, DomainRunState::Idle | DomainRunState::Failed);
    !state.audio_session.is_busy()
        && state
            .asr_streams
            .lock()
            .is_ok_and(|streams| streams.is_empty())
        && state
            .transcriptions
            .lock()
            .is_ok_and(|jobs| jobs.is_empty())
        && super::dictation::domain_snapshot(state).is_ok_and(|snapshot| settled(snapshot.state))
        && super::subtitles::domain_snapshot(state).is_ok_and(|snapshot| settled(snapshot.state))
        && state.compare_runtime.is_settled()
        && state.audio_lab_runtime.is_idle_for_reclaim()
        && !crate::providers::local_llm::is_busy()
}
