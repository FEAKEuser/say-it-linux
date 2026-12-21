//! 实时字幕 Spout2 输出：Windows 实现已从 Linux 分支移除，保留空实现供字幕流程调用。
use serde::Serialize;

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct SpoutSubtitleStatus {
    pub(crate) supported: bool,
    pub(crate) active: bool,
    pub(crate) sender_name: String,
    pub(crate) width: u32,
    pub(crate) height: u32,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) error: Option<String>,
}

pub(crate) fn ensure_started() {}
pub(crate) fn shutdown() {}
pub(crate) fn set_config(_config: serde_json::Value) {}
pub(crate) fn set_layout(_width: f64, _height: f64, _anchor: &str, _offset_y: f64) {}
pub(crate) fn show() {}
pub(crate) fn clear() {}
pub(crate) fn set_text(_text: String, _fade: bool) {}
pub(crate) fn set_translation(_text: String) {}
pub(crate) fn status() -> SpoutSubtitleStatus {
    SpoutSubtitleStatus {
        supported: false,
        active: false,
        sender_name: "SayIt Linux Live Captions".to_string(),
        width: 0,
        height: 0,
        error: None,
    }
}
