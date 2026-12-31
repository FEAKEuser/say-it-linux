//! 流式 PCM16 音频播放器（用于同声传译译音实时输出到虚拟声卡、耳机或扬声器）。
//!
//! 接收任意采样率（如百炼实时同传的 24 kHz）单声道 16-bit LE PCM 字节块，
//! 线性重采样到目标播放设备的原生采样率与声道数，经有界环形缓冲持续送入输出流。
//! Linux 上 `pactl` 列出的 PipeWire/PulseAudio sink 名通过 `pw-play` / `paplay` 播放，
//! 其余情况（系统默认或纯 ALSA 设备名）继续走 `cpal`。

use std::collections::VecDeque;
use std::io::{BufRead, BufReader, Write};
use std::process::{Child, ChildStderr, ChildStdin, Command, ExitStatus, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use cpal::{FromSample, SampleFormat, SizedSample, Stream, StreamConfig};

/// 最多缓冲 6 秒目标采样率单声道采样；超出时丢弃最旧样本，避免网络抖动造成不可控累计延迟。
const MAX_BUFFER_SECONDS: usize = 6;

/// 外部播放进程固定输出 48 kHz 单声道 s16le；输入 PCM 由 `ResampleRing` 统一重采样。
const EXTERNAL_SAMPLE_RATE: u32 = 48_000;
const EXTERNAL_CHANNELS: usize = 1;
const FEED_CHUNK_SAMPLES: usize = 2048;
const EARLY_EXIT_PROBE_TIMEOUT: Duration = Duration::from_millis(150);
const STDERR_CAPTURE_LIMIT: usize = 4096;

#[derive(Default)]
struct ResampleRing {
    samples: VecDeque<f32>,
    max_samples: usize,
}

impl ResampleRing {
    fn new(output_sample_rate: u32) -> Self {
        Self {
            samples: VecDeque::with_capacity(output_sample_rate as usize),
            max_samples: (output_sample_rate as usize).saturating_mul(MAX_BUFFER_SECONDS).max(4096),
        }
    }

    fn push_f32_slice(&mut self, slice: &[f32]) {
        if slice.is_empty() {
            return;
        }
        if slice.len() >= self.max_samples {
            self.samples.clear();
            let start = slice.len() - self.max_samples;
            self.samples.extend(&slice[start..]);
            return;
        }
        let total = self.samples.len() + slice.len();
        if total > self.max_samples {
            let drop_count = total - self.max_samples;
            self.samples.drain(..drop_count);
        }
        self.samples.extend(slice);
    }

    fn pop_sample(&mut self) -> f32 {
        self.samples.pop_front().unwrap_or(0.0)
    }

    fn clear(&mut self) {
        self.samples.clear();
    }
}

pub(crate) fn linear_resample_mono(
    input: &[f32],
    input_rate: u32,
    output_rate: u32,
) -> Vec<f32> {
    if input.is_empty() || input_rate == 0 || output_rate == 0 {
        return Vec::new();
    }
    if input_rate == output_rate {
        return input.to_vec();
    }
    if input.len() == 1 {
        let out_len = ((output_rate as u64) / input_rate as u64).max(1) as usize;
        return vec![input[0]; out_len];
    }
    let ratio = input_rate as f64 / output_rate as f64;
    let out_len = ((input.len() as f64 / ratio).round() as usize).max(1);
    let mut output = Vec::with_capacity(out_len);
    let last = input.len() - 1;
    for i in 0..out_len {
        let pos = i as f64 * ratio;
        let idx = (pos.floor() as usize).min(last);
        let next = (idx + 1).min(last);
        let frac = (pos - idx as f64).clamp(0.0, 1.0) as f32;
        let value = input[idx] * (1.0 - frac) + input[next] * frac;
        output.push(value);
    }
    output
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum OutputRoute {
    Pulse { target: Option<String> },
    Cpal { name: Option<String> },
}

enum PlaybackBackend {
    Cpal { _stream: Stream },
    External { _player: ExternalPlayer },
}

struct ExternalPlayer {
    child: Child,
    stop: Arc<AtomicBool>,
    feeder: Option<JoinHandle<()>>,
    stderr_logger: Option<JoinHandle<String>>,
}

impl Drop for ExternalPlayer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        let _ = self.child.kill();
        if let Some(feeder) = self.feeder.take() {
            let _ = feeder.join();
        }
        let _ = self.child.wait();
        if let Some(stderr_logger) = self.stderr_logger.take() {
            let _ = stderr_logger.join();
        }
    }
}

pub(crate) struct StreamingAudioPlayer {
    // 只负责在播放器析构时关闭 cpal 流或结束外部播放进程，不参与读取。
    _backend: PlaybackBackend,
    ring: Arc<Mutex<ResampleRing>>,
    output_sample_rate: u32,
    channels: usize,
    sample_format_label: &'static str,
    device_name: String,
    runtime_error: Arc<Mutex<Option<String>>>,
}

fn normalize_output_device(device_name: Option<&str>) -> Option<&str> {
    device_name
        .map(str::trim)
        .filter(|name| !name.is_empty() && *name != "default")
}

/// 在 Pulse/PipeWire sink 名与 cpal/ALSA 设备名之间决定播放后端；sink 名优先。
fn choose_output_route(
    wanted: Option<&str>,
    pulse_sinks: Option<&[String]>,
    cpal_outputs: &[String],
    cpal_default_available: bool,
) -> Result<OutputRoute, String> {
    if let Some(target) = wanted {
        if pulse_sinks.is_some_and(|sinks| sinks.iter().any(|name| name == target)) {
            return Ok(OutputRoute::Pulse {
                target: Some(target.to_string()),
            });
        }
        if cpal_outputs.iter().any(|name| name == target) {
            return Ok(OutputRoute::Cpal {
                name: Some(target.to_string()),
            });
        }
        return Err(format!(
            "未找到指定的播放设备「{target}」，请检查设备连接或重新选择。"
        ));
    }
    // 系统默认仍走 cpal（与提示音、TTS 一致），sink 名只在用户明确选择时使用。
    if cpal_default_available {
        return Ok(OutputRoute::Cpal { name: None });
    }
    if pulse_sinks.is_some() {
        return Ok(OutputRoute::Pulse { target: None });
    }
    Err("当前系统没有可用的默认播放设备。".to_string())
}

fn pulse_sink_names() -> Option<Vec<String>> {
    crate::desktop::linux_audio::pulse_sinks()
        .map(|sinks| sinks.into_iter().map(|sink| sink.name).collect())
}

fn resolve_output_route<FSinks, FCpal, FDefault>(
    device_name: Option<&str>,
    pulse_sinks: FSinks,
    cpal_outputs: FCpal,
    cpal_default_available: FDefault,
) -> Result<OutputRoute, String>
where
    FSinks: FnOnce() -> Option<Vec<String>>,
    FCpal: FnOnce() -> Result<Vec<String>, String>,
    FDefault: FnOnce() -> bool,
{
    let wanted = normalize_output_device(device_name);
    let pulse_sinks = pulse_sinks();
    if let Some(target) = wanted {
        if pulse_sinks
            .as_deref()
            .is_some_and(|sinks| sinks.iter().any(|name| name == target))
        {
            return Ok(OutputRoute::Pulse {
                target: Some(target.to_string()),
            });
        }
        let cpal_outputs = cpal_outputs()?;
        return choose_output_route(wanted, pulse_sinks.as_deref(), &cpal_outputs, false);
    }
    let default_available = cpal_default_available();
    choose_output_route(None, pulse_sinks.as_deref(), &[], default_available)
}

fn resolve_output_route_from_system(device_name: Option<&str>) -> Result<OutputRoute, String> {
    resolve_output_route(
        device_name,
        pulse_sink_names,
        || {
            let host = cpal::default_host();
            host.output_devices()
                .map_err(|error| format!("枚举播放设备失败：{error}"))
                .map(|devices| {
                    devices
                        .filter_map(|device| device.name().ok())
                        .collect::<Vec<_>>()
                })
        },
        || cpal::default_host().default_output_device().is_some(),
    )
}

fn pipewire_socket_exists() -> bool {
    std::env::var_os("XDG_RUNTIME_DIR")
        .map(std::path::PathBuf::from)
        .map(|dir| dir.join("pipewire-0"))
        .is_some_and(|socket| socket.exists())
}

fn playback_args(program: &str, target: Option<&str>, rate: u32, channels: usize) -> Vec<String> {
    if program == "pw-play" {
        let mut args = vec![
            "--raw".to_string(),
            "--format".to_string(),
            "s16".to_string(),
            "--rate".to_string(),
            rate.to_string(),
            "--channels".to_string(),
            channels.to_string(),
        ];
        if let Some(target) = target {
            args.push("--target".to_string());
            args.push(target.to_string());
        }
        args.push("-".to_string());
        args
    } else {
        vec![
            "--raw".to_string(),
            "--format=s16le".to_string(),
            format!("--rate={rate}"),
            format!("--channels={channels}"),
            format!("--device={}", target.unwrap_or("@DEFAULT_SINK@")),
        ]
    }
}

struct RunningExternalPlayback {
    child: Child,
    program: String,
    stop: Arc<AtomicBool>,
    runtime_error: Arc<Mutex<Option<String>>>,
    stderr_logger: Option<JoinHandle<String>>,
}

impl RunningExternalPlayback {
    fn abort(mut self) {
        self.stop.store(true, Ordering::Release);
        let _ = self.child.kill();
        let _ = self.child.wait();
        if let Some(stderr_logger) = self.stderr_logger.take() {
            let _ = stderr_logger.join();
        }
    }
}

fn record_external_failure(
    runtime_error: &Mutex<Option<String>>,
    program: &str,
    target: &str,
    detail: &str,
) {
    let message = format!(
        "音频播放进程 {program} 失败（目标设备：{target}）：{detail}。请检查 PipeWire/PulseAudio 服务与所选设备是否仍可用，必要时在实时同传中重新选择播放设备。"
    );
    if let Ok(mut slot) = runtime_error.lock() {
        if slot.is_some() {
            return;
        }
        *slot = Some(message.clone());
    }
    eprintln!("[live-interpret-player] {message}");
}

fn capture_external_stderr(
    stderr: ChildStderr,
    program: &str,
    target: &str,
    stop: &AtomicBool,
    runtime_error: &Mutex<Option<String>>,
) -> String {
    let mut reader = BufReader::new(stderr);
    let mut line = String::new();
    let mut captured = String::new();
    loop {
        line.clear();
        match reader.read_line(&mut line) {
            Ok(0) => break,
            Ok(_) => {
                let trimmed = line.trim_end_matches(['\r', '\n']);
                if trimmed.is_empty() {
                    continue;
                }
                eprintln!("[live-interpret-player] {program}: {trimmed}");
                if captured.len() < STDERR_CAPTURE_LIMIT {
                    let remaining = STDERR_CAPTURE_LIMIT - captured.len();
                    let piece: String = trimmed.chars().take(remaining).collect();
                    captured.push_str(&piece);
                    captured.push('\n');
                }
            }
            Err(_) => break,
        }
    }
    if !stop.load(Ordering::Acquire) {
        let detail = if captured.trim().is_empty() {
            "播放进程已退出，无 stderr 输出".to_string()
        } else {
            format!("播放进程已退出，stderr：{}", captured.trim())
        };
        record_external_failure(runtime_error, program, target, &detail);
    }
    captured
}

fn wait_for_immediate_exit(child: &mut Child, timeout: Duration) -> Option<ExitStatus> {
    let deadline = Instant::now() + timeout;
    loop {
        match child.try_wait() {
            Ok(Some(status)) => return Some(status),
            Ok(None) => {
                if Instant::now() >= deadline {
                    return None;
                }
                std::thread::sleep(Duration::from_millis(10));
            }
            Err(_) => return None,
        }
    }
}

fn try_spawn_playback(
    program: &str,
    target: Option<&str>,
    rate: u32,
    channels: usize,
) -> Result<RunningExternalPlayback, String> {
    let args = playback_args(program, target, rate, channels);
    let mut child = Command::new(program)
        .args(&args)
        .env("LC_ALL", "C")
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|error| format!("{program} 启动失败：{error}"))?;
    let Some(stderr) = child.stderr.take() else {
        let _ = child.kill();
        let _ = child.wait();
        return Err(format!("{program} 未提供 stderr 管道"));
    };
    let stop = Arc::new(AtomicBool::new(false));
    let runtime_error = Arc::new(Mutex::new(None));
    let target_label = normalize_output_device(target)
        .unwrap_or("default")
        .to_string();
    let logger_program = program.to_string();
    let logger_target = target_label.clone();
    let logger_stop = stop.clone();
    let logger_runtime_error = runtime_error.clone();
    let stderr_logger = std::thread::Builder::new()
        .name("live-interpret-playback-stderr".into())
        .spawn(move || {
            capture_external_stderr(
                stderr,
                &logger_program,
                &logger_target,
                &logger_stop,
                &logger_runtime_error,
            )
        })
        .map_err(|error| {
            let _ = child.kill();
            let _ = child.wait();
            format!("{program} 启动 stderr 读取线程失败：{error}")
        })?;
    if let Some(status) = wait_for_immediate_exit(&mut child, EARLY_EXIT_PROBE_TIMEOUT) {
        stop.store(true, Ordering::Release);
        let captured = stderr_logger.join().unwrap_or_default();
        let _ = child.wait();
        let detail = if captured.trim().is_empty() {
            format!("退出状态 {status}")
        } else {
            format!("退出状态 {status}，stderr：{}", captured.trim())
        };
        return Err(format!(
            "{program} 启动后立即退出（目标：{target_label}；{detail}）"
        ));
    }
    Ok(RunningExternalPlayback {
        child,
        program: program.to_string(),
        stop,
        runtime_error,
        stderr_logger: Some(stderr_logger),
    })
}

fn spawn_external_playback(
    target: Option<&str>,
    rate: u32,
    channels: usize,
) -> Result<RunningExternalPlayback, String> {
    let programs = if pipewire_socket_exists() {
        ["pw-play", "paplay"]
    } else {
        ["paplay", "pw-play"]
    };
    spawn_external_playback_with_programs(&programs, target, rate, channels)
}

fn spawn_external_playback_with_programs(
    programs: &[&str],
    target: Option<&str>,
    rate: u32,
    channels: usize,
) -> Result<RunningExternalPlayback, String> {
    let mut failures = Vec::new();
    for program in programs {
        match try_spawn_playback(program, target, rate, channels) {
            Ok(playback) => return Ok(playback),
            Err(error) => failures.push(error),
        }
    }
    Err(format_playback_spawn_failure(&failures))
}

fn format_playback_spawn_failure(failures: &[String]) -> String {
    format!(
        "无法启动 PipeWire/PulseAudio 播放工具：{}。请确认 PipeWire/PulseAudio 服务与目标设备正常；若缺少播放工具，Fedora 请安装 pipewire-utils，Debian/Ubuntu 请安装 pipewire-bin 或 pulseaudio-utils 后重试。",
        failures.join("；")
    )
}

fn spawn_external_feeder(
    mut stdin: ChildStdin,
    ring: Arc<Mutex<ResampleRing>>,
    stop: Arc<AtomicBool>,
    program: String,
    target_label: String,
    runtime_error: Arc<Mutex<Option<String>>>,
) -> Result<JoinHandle<()>, String> {
    std::thread::Builder::new()
        .name("live-interpret-playback".into())
        .spawn(move || {
            let mut bytes = Vec::with_capacity(FEED_CHUNK_SAMPLES * 2);
            while !stop.load(Ordering::Acquire) {
                let chunk = {
                    let Ok(mut guard) = ring.lock() else { break };
                    let count = guard.samples.len().min(FEED_CHUNK_SAMPLES);
                    if count == 0 {
                        Vec::new()
                    } else {
                        (0..count).map(|_| guard.pop_sample()).collect::<Vec<f32>>()
                    }
                };
                if chunk.is_empty() {
                    std::thread::sleep(Duration::from_millis(5));
                    continue;
                }
                bytes.clear();
                for sample in chunk {
                    let value = (sample.clamp(-1.0, 1.0) * i16::MAX as f32).round() as i16;
                    bytes.extend_from_slice(&value.to_le_bytes());
                }
                if stdin.write_all(&bytes).is_err() {
                    if !stop.load(Ordering::Acquire) {
                        record_external_failure(
                            &runtime_error,
                            &program,
                            &target_label,
                            "写入 PCM 失败，播放进程可能已退出",
                        );
                    }
                    break;
                }
            }
        })
        .map_err(|error| format!("启动播放写入线程失败：{error}"))
}

impl StreamingAudioPlayer {
    /// 启动前轻量校验目标播放设备是否存在，避免跨线程传递 `!Send` 的播放对象。
    /// 返回 `Ok(None)` 表示使用系统默认播放设备，`Ok(Some(name))` 表示已校验通过的指定设备名。
    pub(crate) fn validate_device(device_name: Option<&str>) -> Result<Option<String>, String> {
        match resolve_output_route_from_system(device_name)? {
            OutputRoute::Pulse { target } => Ok(target),
            OutputRoute::Cpal { name } => Ok(name),
        }
    }

    /// 打开指定名称的播放设备；`device_name` 为 `None`、空串或 `"default"` 时使用系统默认播放设备。
    pub(crate) fn open(device_name: Option<&str>) -> Result<Self, String> {
        match resolve_output_route_from_system(device_name)? {
            OutputRoute::Pulse { target } => Self::open_external(target.as_deref()),
            OutputRoute::Cpal { name } => Self::open_cpal(name.as_deref()),
        }
    }

    fn open_external(target: Option<&str>) -> Result<Self, String> {
        let ring = Arc::new(Mutex::new(ResampleRing::new(EXTERNAL_SAMPLE_RATE)));
        let mut playback =
            spawn_external_playback(target, EXTERNAL_SAMPLE_RATE, EXTERNAL_CHANNELS)?;
        let stdin = match playback.child.stdin.take() {
            Some(stdin) => stdin,
            None => {
                let program = playback.program.clone();
                playback.abort();
                return Err(format!("{program} 未提供标准输入管道"));
            }
        };
        let target_label = normalize_output_device(target)
            .unwrap_or("default")
            .to_string();
        let feeder = match spawn_external_feeder(
            stdin,
            ring.clone(),
            playback.stop.clone(),
            playback.program.clone(),
            target_label,
            playback.runtime_error.clone(),
        ) {
            Ok(feeder) => feeder,
            Err(error) => {
                playback.abort();
                return Err(error);
            }
        };
        let resolved_name = target.unwrap_or("default").to_string();
        let runtime_error = playback.runtime_error.clone();
        Ok(Self {
            _backend: PlaybackBackend::External {
                _player: ExternalPlayer {
                    child: playback.child,
                    stop: playback.stop,
                    feeder: Some(feeder),
                    stderr_logger: playback.stderr_logger.take(),
                },
            },
            ring,
            output_sample_rate: EXTERNAL_SAMPLE_RATE,
            channels: EXTERNAL_CHANNELS,
            sample_format_label: "s16le",
            device_name: resolved_name,
            runtime_error,
        })
    }

    fn open_cpal(device_name: Option<&str>) -> Result<Self, String> {
        let host = cpal::default_host();
        let wanted = normalize_output_device(device_name);

        let device = if let Some(target_name) = wanted {
            host.output_devices()
                .map_err(|error| format!("枚举播放设备失败：{error}"))?
                .find(|candidate| candidate.name().ok().as_deref() == Some(target_name))
                .ok_or_else(|| format!("未找到指定的播放设备「{target_name}」，请检查设备连接或重新选择。"))?
        } else {
            host.default_output_device()
                .ok_or_else(|| "当前系统没有可用的默认播放设备。".to_string())?
        };

        let resolved_name = device.name().unwrap_or_else(|_| "默认播放设备".to_string());
        let supported = device
            .default_output_config()
            .map_err(|error| format!("读取播放设备「{resolved_name}」音频配置失败：{error}"))?;
        let sample_format = supported.sample_format();
        let config: StreamConfig = supported.into();
        let output_sample_rate = config.sample_rate.0;
        let channels = usize::from(config.channels.max(1));
        let ring = Arc::new(Mutex::new(ResampleRing::new(output_sample_rate)));

        let (stream, sample_format_label) = match sample_format {
            SampleFormat::F32 => (build_output_stream::<f32>(&device, &config, channels, ring.clone())?, "f32"),
            SampleFormat::I16 => (build_output_stream::<i16>(&device, &config, channels, ring.clone())?, "i16"),
            SampleFormat::U16 => (build_output_stream::<u16>(&device, &config, channels, ring.clone())?, "u16"),
            SampleFormat::I32 => (build_output_stream::<i32>(&device, &config, channels, ring.clone())?, "i32"),
            other => {
                return Err(format!(
                    "播放设备「{resolved_name}」使用暂不支持的采样格式：{other:?}"
                ));
            }
        };
        stream
            .play()
            .map_err(|error| format!("启动播放设备「{resolved_name}」音频流失败：{error}"))?;

        Ok(Self {
            _backend: PlaybackBackend::Cpal { _stream: stream },
            ring,
            output_sample_rate,
            channels,
            sample_format_label,
            device_name: resolved_name,
            runtime_error: Arc::new(Mutex::new(None)),
        })
    }

    pub(crate) fn push_pcm16_mono(&self, bytes: &[u8], input_sample_rate: u32) {
        if bytes.len() < 2 || input_sample_rate == 0 || self.output_sample_rate == 0 {
            return;
        }
        // 在锁外完成解码与线性重采样，避免阻塞实时音频输出回调线程。
        let mut mono = Vec::with_capacity(bytes.len() / 2);
        for chunk in bytes.chunks_exact(2) {
            let sample = i16::from_le_bytes([chunk[0], chunk[1]]);
            mono.push(sample as f32 / 32768.0);
        }
        let samples = if input_sample_rate == self.output_sample_rate {
            mono
        } else {
            linear_resample_mono(&mono, input_sample_rate, self.output_sample_rate)
        };
        if let Ok(mut guard) = self.ring.lock() {
            guard.push_f32_slice(&samples);
        }
    }

    pub(crate) fn clear(&self) {
        if let Ok(mut guard) = self.ring.lock() {
            guard.clear();
        }
    }

    pub(crate) fn device_name(&self) -> &str {
        &self.device_name
    }

    pub(crate) fn output_sample_rate(&self) -> u32 {
        self.output_sample_rate
    }

    pub(crate) fn channels(&self) -> usize {
        self.channels
    }

    pub(crate) fn sample_format_label(&self) -> &'static str {
        self.sample_format_label
    }

    pub(crate) fn runtime_error(&self) -> Option<String> {
        match self.runtime_error.lock() {
            Ok(guard) => guard.clone(),
            Err(_) => None,
        }
    }
}

fn build_output_stream<T>(
    device: &cpal::Device,
    config: &StreamConfig,
    channels: usize,
    ring: Arc<Mutex<ResampleRing>>,
) -> Result<Stream, String>
where
    T: SizedSample + FromSample<f32>,
{
    device
        .build_output_stream(
            config,
            move |output: &mut [T], _| {
                if let Ok(mut guard) = ring.lock() {
                    for frame in output.chunks_mut(channels) {
                        let sample = T::from_sample(guard.pop_sample());
                        for slot in frame.iter_mut() {
                            *slot = sample;
                        }
                    }
                } else {
                    let silence = T::from_sample(0.0_f32);
                    output.fill(silence);
                }
            },
            |error| {
                eprintln!("[live-interpret-player] output stream error: {error}");
            },
            None,
        )
        .map_err(|error| format!("创建播放音频流失败：{error}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn unique_temp_dir(tag: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "sayit-audio-player-test-{}-{tag}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[cfg(unix)]
    fn write_fake_tool(dir: &std::path::Path, name: &str, body: &str) -> String {
        use std::os::unix::fs::PermissionsExt;
        let path = dir.join(name);
        std::fs::write(&path, body).unwrap();
        let mut permissions = std::fs::metadata(&path).unwrap().permissions();
        permissions.set_mode(0o755);
        std::fs::set_permissions(&path, permissions).unwrap();
        path.to_string_lossy().into_owned()
    }

    #[test]
    fn linear_resample_doubles_length_from_24k_to_48k() {
        let input = vec![0.0_f32, 0.5, 1.0, 0.5];
        let output = linear_resample_mono(&input, 24_000, 48_000);
        assert_eq!(output.len(), 8);
        assert!((output[0] - 0.0).abs() < 1e-6);
        assert!((output[1] - 0.25).abs() < 1e-6);
        assert!((output[2] - 0.5).abs() < 1e-6);
        assert_eq!(linear_resample_mono(&input, 24_000, 24_000), input);
    }

    #[test]
    fn ring_buffer_caps_memory_by_dropping_oldest_samples() {
        let mut ring = ResampleRing {
            samples: VecDeque::new(),
            max_samples: 4,
        };
        ring.push_f32_slice(&[1.0, 2.0, 3.0]);
        ring.push_f32_slice(&[4.0, 5.0, 6.0]);
        let drained: Vec<f32> = (0..4).map(|_| ring.pop_sample()).collect();
        assert_eq!(drained, vec![3.0, 4.0, 5.0, 6.0]);
        assert_eq!(ring.pop_sample(), 0.0);
    }

    #[test]
    fn output_route_prefers_pulse_sinks_and_supports_cpal_fallback() {
        let pulse = vec![
            "alsa_output.usb-DAC.analog-stereo".to_string(),
            "easyeffects_sink".to_string(),
        ];
        let cpal = vec!["sysdefault:CARD=DAC".to_string()];
        assert_eq!(
            choose_output_route(Some("easyeffects_sink"), Some(&pulse), &cpal, true),
            Ok(OutputRoute::Pulse {
                target: Some("easyeffects_sink".to_string())
            })
        );
        assert_eq!(
            choose_output_route(Some("sysdefault:CARD=DAC"), Some(&pulse), &cpal, true),
            Ok(OutputRoute::Cpal {
                name: Some("sysdefault:CARD=DAC".to_string())
            })
        );
        assert_eq!(
            choose_output_route(None, Some(&pulse), &cpal, false),
            Ok(OutputRoute::Pulse { target: None })
        );
        assert_eq!(
            choose_output_route(None, Some(&pulse), &[], true),
            Ok(OutputRoute::Cpal { name: None })
        );
        assert_eq!(
            choose_output_route(None, None, &[], true),
            Ok(OutputRoute::Cpal { name: None })
        );
    }

    #[test]
    fn output_route_reports_unknown_device_and_missing_default() {
        let error =
            choose_output_route(Some("alsa_output.removed"), Some(&[]), &[], false).unwrap_err();
        assert!(error.contains("alsa_output.removed"), "{error}");
        assert_eq!(
            choose_output_route(None, None, &[], false).unwrap_err(),
            "当前系统没有可用的默认播放设备。"
        );
    }

    #[test]
    fn resolve_output_route_wires_pulse_lookup_without_touching_cpal() {
        let route = resolve_output_route(
            Some("easyeffects_sink"),
            || {
                Some(vec![
                    "easyeffects_sink".to_string(),
                    "alsa_output.speaker".to_string(),
                ])
            },
            || panic!("命中 Pulse sink 时不应枚举 cpal 输出设备"),
            || panic!("命中 Pulse sink 时不应查询 cpal 默认设备"),
        )
        .unwrap();
        assert_eq!(
            route,
            OutputRoute::Pulse {
                target: Some("easyeffects_sink".to_string())
            }
        );
    }

    #[test]
    fn resolve_output_route_wires_cpal_fallback_default_and_errors() {
        let cpal_route = resolve_output_route(
            Some("sysdefault:CARD=DAC"),
            || Some(vec!["other_sink".to_string()]),
            || Ok(vec!["sysdefault:CARD=DAC".to_string()]),
            || panic!("指定设备解析时不应查询 cpal 默认设备"),
        )
        .unwrap();
        assert_eq!(
            cpal_route,
            OutputRoute::Cpal {
                name: Some("sysdefault:CARD=DAC".to_string())
            }
        );
        assert_eq!(
            resolve_output_route(
                None,
                || Some(vec!["sink".to_string()]),
                || panic!("默认设备存在时不应枚举 cpal 输出列表"),
                || true,
            )
            .unwrap(),
            OutputRoute::Cpal { name: None }
        );
        assert_eq!(
            resolve_output_route(
                None,
                || Some(vec!["sink".to_string()]),
                || panic!("默认设备缺失时不应枚举 cpal 输出列表"),
                || false,
            )
            .unwrap(),
            OutputRoute::Pulse { target: None }
        );
        let error = resolve_output_route(
            Some("sysdefault:CARD=DAC"),
            || None,
            || Err("枚举播放设备失败：模拟 cpal 错误".to_string()),
            || false,
        )
        .unwrap_err();
        assert!(error.contains("枚举播放设备失败"), "{error}");
    }

    #[test]
    fn runtime_failure_is_recorded_once_with_actionable_hint() {
        let slot = Mutex::new(None);
        record_external_failure(&slot, "pw-play", "easyeffects_sink", "播放进程已退出");
        let first = slot.lock().unwrap().clone().expect("应记录错误");
        assert!(first.contains("pw-play"), "{first}");
        assert!(first.contains("easyeffects_sink"), "{first}");
        assert!(first.contains("重新选择播放设备"), "{first}");
        record_external_failure(&slot, "pw-play", "easyeffects_sink", "写入 PCM 失败");
        assert_eq!(slot.lock().unwrap().clone().unwrap(), first);
    }

    #[test]
    fn external_playback_merges_missing_tool_errors_with_install_hint() {
        let dir = unique_temp_dir("missing-tools");
        let first = dir.join("pw-play-missing").to_string_lossy().into_owned();
        let second = dir.join("paplay-missing").to_string_lossy().into_owned();
        let error = spawn_external_playback_with_programs(
            &[first.as_str(), second.as_str()],
            Some("easyeffects_sink"),
            EXTERNAL_SAMPLE_RATE,
            EXTERNAL_CHANNELS,
        )
        .err()
        .expect("两个播放工具都不存在时必须返回错误");
        assert!(error.contains(&first), "{error}");
        assert!(error.contains(&second), "{error}");
        assert!(error.contains("pipewire-utils"), "{error}");
        assert!(error.contains("pipewire-bin"), "{error}");
        assert!(error.contains("pulseaudio-utils"), "{error}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn external_playback_reports_immediate_exit_with_stderr() {
        let dir = unique_temp_dir("immediate-exit");
        let fake = write_fake_tool(
            &dir,
            "pw-play",
            "#!/bin/sh\necho 'fake sink failure' >&2\nexit 7\n",
        );
        let error = spawn_external_playback_with_programs(
            &[fake.as_str()],
            Some("easyeffects_sink"),
            EXTERNAL_SAMPLE_RATE,
            EXTERNAL_CHANNELS,
        )
        .err()
        .expect("立即退出的播放工具必须返回错误");
        assert!(error.contains("启动后立即退出"), "{error}");
        assert!(error.contains("fake sink failure"), "{error}");
        assert!(error.contains("easyeffects_sink"), "{error}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn external_playback_falls_back_after_immediate_exit() {
        let dir = unique_temp_dir("fallback");
        let failing = write_fake_tool(
            &dir,
            "pw-play",
            "#!/bin/sh\necho 'pipewire down' >&2\nexit 1\n",
        );
        let running = write_fake_tool(&dir, "paplay", "#!/bin/sh\nexec cat >/dev/null\n");
        let playback = spawn_external_playback_with_programs(
            &[failing.as_str(), running.as_str()],
            Some("easyeffects_sink"),
            EXTERNAL_SAMPLE_RATE,
            EXTERNAL_CHANNELS,
        )
        .expect("第一个工具立即退出后应回退到第二个");
        assert_eq!(playback.program, running);
        playback.abort();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn playback_args_target_selected_sink() {
        let pw = playback_args("pw-play", Some("easyeffects_sink"), 48_000, 1);
        assert_eq!(
            pw.iter().map(String::as_str).collect::<Vec<_>>(),
            vec![
                "--raw",
                "--format",
                "s16",
                "--rate",
                "48000",
                "--channels",
                "1",
                "--target",
                "easyeffects_sink",
                "-"
            ]
        );
        let pa = playback_args("paplay", Some("easyeffects_sink"), 48_000, 1);
        assert_eq!(
            pa.iter().map(String::as_str).collect::<Vec<_>>(),
            vec![
                "--raw",
                "--format=s16le",
                "--rate=48000",
                "--channels=1",
                "--device=easyeffects_sink"
            ]
        );
    }
}
