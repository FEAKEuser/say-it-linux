use crate::prelude::*;

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct AudioDeviceInfo {
    pub(crate) name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) label: Option<String>,
    pub(crate) is_default: bool,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct AudioDeviceList {
    pub(crate) inputs: Vec<AudioDeviceInfo>,
    pub(crate) outputs: Vec<AudioDeviceInfo>,
}

// 音频设备枚举会触发系统 WASAPI/CoreAudio 查询，放到异步命令线程避免阻塞主窗口 UI 消息循环。
#[tauri::command(async)]
pub(crate) fn list_audio_devices() -> Result<AudioDeviceList, String> {
    let host = cpal::default_host();
    let default_output_name = host
        .default_output_device()
        .and_then(|device| device.name().ok());
    let outputs = host
        .output_devices()
        .map_err(|e| format!("枚举播放设备失败: {e}"))?
        .filter_map(|device| device.name().ok())
        .map(|name| AudioDeviceInfo {
            is_default: Some(&name) == default_output_name.as_ref(),
            label: None,
            name,
        })
        .collect();

    if let Some(sources) = crate::desktop::linux_audio::pulse_sources() {
        let inputs = sources
            .into_iter()
            .map(|node| AudioDeviceInfo {
                label: (node.description != node.name).then_some(node.description),
                name: node.name,
                is_default: node.is_default,
            })
            .collect();
        return Ok(AudioDeviceList { inputs, outputs });
    }

    let default_input_name = host
        .default_input_device()
        .and_then(|device| device.name().ok());
    let inputs = host
        .input_devices()
        .map_err(|e| format!("枚举麦克风设备失败: {e}"))?
        .filter_map(|device| device.name().ok())
        .map(|name| AudioDeviceInfo {
            is_default: Some(&name) == default_input_name.as_ref(),
            label: None,
            name,
        })
        .collect();

    Ok(AudioDeviceList { inputs, outputs })
}

/// 仅枚举麦克风输入设备名称（供托盘菜单使用，跳过无关的播放输出设备枚举）。
pub(crate) fn list_input_device_names() -> Result<Vec<String>, String> {
    if let Some(sources) = crate::desktop::linux_audio::pulse_sources() {
        return Ok(sources.into_iter().map(|node| node.name).collect());
    }
    let host = cpal::default_host();
    Ok(host
        .input_devices()
        .map_err(|e| format!("枚举麦克风设备失败: {e}"))?
        .filter_map(|device| device.name().ok())
        .collect())
}


