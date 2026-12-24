//! Linux / PipeWire / PulseAudio 共享音频工具：
//! - 通过 `pactl` 枚举真实输入/输出节点（cpal 在 Linux 上只能看到 ALSA 抽象/硬件设备）；
//! - 通过 `pw-cat`（PipeWire 原生）或 `parec`（PulseAudio/兼容层）采集默认或指定节点；
//! - 所有命令走参数数组并固定英文输出，不依赖 shell 或本机设备命名。

use std::io::Read;
use std::process::{Child, ChildStdout, Command, Stdio};

#[derive(Clone, Debug)]
pub(crate) struct PulseNode {
    pub(crate) name: String,
    pub(crate) description: String,
    pub(crate) is_default: bool,
}

pub(crate) fn command_output(program: &str, args: &[&str]) -> Option<String> {
    let output = Command::new(program)
        .args(args)
        .env("LC_ALL", "C")
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let text = String::from_utf8_lossy(&output.stdout).trim().to_string();
    (!text.is_empty()).then_some(text)
}

fn default_pulse_node(kind: &str) -> Option<String> {
    command_output("pactl", &[&format!("get-default-{kind}")]).or_else(|| {
        let info = command_output("pactl", &["info"])?;
        let prefix = if kind == "source" {
            "Default Source:"
        } else {
            "Default Sink:"
        };
        info.lines().find_map(|line| {
            line.strip_prefix(prefix)
                .map(str::trim)
                .filter(|value| !value.is_empty())
                .map(str::to_string)
        })
    })
}

fn parse_pulse_nodes(text: &str, what: &str) -> Vec<PulseNode> {
    let header_prefix = if what == "sources" {
        "Source #"
    } else {
        "Sink #"
    };
    let mut nodes = Vec::new();
    let mut current: Option<(String, String, bool)> = None;
    let flush = |current: &mut Option<(String, String, bool)>, nodes: &mut Vec<PulseNode>| {
        if let Some((name, description, monitor)) = current.take() {
            let name = name.trim().to_string();
            if !name.is_empty() && !monitor && !name.ends_with(".monitor") {
                let description = description.trim();
                nodes.push(PulseNode {
                    description: if description.is_empty() {
                        name.clone()
                    } else {
                        description.to_string()
                    },
                    name,
                    is_default: false,
                });
            }
        }
    };
    for line in text.lines() {
        if line.starts_with(header_prefix) {
            flush(&mut current, &mut nodes);
            current = Some((String::new(), String::new(), false));
            continue;
        }
        if line.trim().is_empty() {
            flush(&mut current, &mut nodes);
            continue;
        }
        let Some((name, description, monitor)) = current.as_mut() else {
            continue;
        };
        if let Some(value) = line.strip_prefix("\tName: ") {
            *name = value.trim().to_string();
        } else if let Some(value) = line.strip_prefix("\tDescription: ") {
            *description = value.trim().to_string();
        } else if what == "sources" {
            if let Some(value) = line.strip_prefix("\tMonitor of Sink: ") {
                let value = value.trim();
                if !value.is_empty() && !value.eq_ignore_ascii_case("n/a") {
                    *monitor = true;
                }
            }
        }
    }
    flush(&mut current, &mut nodes);
    nodes
}

fn pulse_nodes(what: &str) -> Option<Vec<PulseNode>> {
    let text = command_output("pactl", &["list", what])?;
    let mut nodes = parse_pulse_nodes(&text, what);
    if nodes.is_empty() {
        return None;
    }
    let default_kind = if what == "sources" { "source" } else { "sink" };
    if let Some(default) = default_pulse_node(default_kind) {
        for node in &mut nodes {
            node.is_default = node.name == default;
        }
    }
    Some(nodes)
}

pub(crate) fn pulse_sources() -> Option<Vec<PulseNode>> {
    pulse_nodes("sources")
}

pub(crate) fn pulse_sinks() -> Option<Vec<PulseNode>> {
    pulse_nodes("sinks")
}

pub(crate) fn pulse_source_exists(name: &str) -> Option<bool> {
    let sources = pulse_sources()?;
    Some(sources.iter().any(|source| source.name == name))
}

pub(crate) fn resolve_monitor_target(requested: Option<&str>) -> String {
    let Some(name) = requested.map(str::trim).filter(|name| !name.is_empty()) else {
        return "@DEFAULT_MONITOR@".to_string();
    };
    if name == "default" || name == "@DEFAULT_SINK@" {
        return "@DEFAULT_MONITOR@".to_string();
    }
    if name.ends_with(".monitor") {
        name.to_string()
    } else {
        format!("{name}.monitor")
    }
}

/// `parec` 不保证解析 `@DEFAULT_MONITOR@` 这类特殊设备名，改为查默认输出的 monitor 源。
pub(crate) fn resolve_parec_target(target: &str) -> String {
    if target != "@DEFAULT_MONITOR@" {
        return target.to_string();
    }
    let sink = command_output("pactl", &["get-default-sink"]).or_else(|| {
        let info = command_output("pactl", &["info"])?;
        info.lines().find_map(|line| {
            line.strip_prefix("Default Sink:")
                .map(str::trim)
                .filter(|value| !value.is_empty())
                .map(str::to_string)
        })
    });
    match sink {
        Some(sink) => format!("{sink}.monitor"),
        None => target.to_string(),
    }
}

fn pipewire_socket_exists() -> bool {
    std::env::var_os("XDG_RUNTIME_DIR")
        .map(std::path::PathBuf::from)
        .map(|dir| dir.join("pipewire-0"))
        .is_some_and(|socket| socket.exists())
}

/// 采集固定 48 kHz 32-bit float PCM。`target=None` 使用系统默认输入/输出。
pub(crate) fn spawn_record_process(
    target: Option<&str>,
    channels: u32,
) -> Result<(Child, ChildStdout, &'static str), String> {
    let pw_args = |target: Option<&str>| {
        let mut args = vec![
            "--record".to_string(),
            "--raw".to_string(),
            "--format".to_string(),
            "f32".to_string(),
            "--rate".to_string(),
            "48000".to_string(),
            "--channels".to_string(),
            channels.to_string(),
            "--latency".to_string(),
            "20ms".to_string(),
        ];
        if let Some(target) = target {
            args.push("--target".to_string());
            args.push(target.to_string());
        }
        args.push("-".to_string());
        args
    };
    let parec_args = |target: Option<&str>| {
        let mut args = vec![
            "--raw".to_string(),
            "--format=float32le".to_string(),
            "--rate=48000".to_string(),
            format!("--channels={channels}"),
            "--latency-msec=20".to_string(),
        ];
        if let Some(target) = target {
            args.push(format!("--device={}", resolve_parec_target(target)));
        }
        args
    };
    let mut attempts = vec![("pw-cat", pw_args(target)), ("parec", parec_args(target))];
    // 只有 PulseAudio 会话时勿优先用 pw-cat（即使包残留，进程也会立刻退出）。
    if !pipewire_socket_exists() {
        attempts.swap(0, 1);
    }
    let mut last_error = String::new();
    for (program, args) in attempts {
        match Command::new(program)
            .args(&args)
            .env("LC_ALL", "C")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
        {
            Ok(mut child) => {
                let Some(stdout) = child.stdout.take() else {
                    let _ = child.kill();
                    last_error = format!("{program} 没有提供标准输出管道");
                    continue;
                };
                return Ok((child, stdout, program));
            }
            Err(error) => {
                last_error = format!("启动 {program} 失败: {error}");
            }
        }
    }
    Err(if last_error.is_empty() {
        "未找到可用的 PipeWire/Pulse 录音工具（pw-cat 或 parec）".to_string()
    } else {
        last_error
    })
}

/// 把采集子进程的 f32 交错流读到单/多声道回调；`on_error` 仅在非主动停止时触发。
pub(crate) fn spawn_record_reader(
    mut stdout: ChildStdout,
    channels: usize,
    stopping: std::sync::Arc<std::sync::atomic::AtomicBool>,
    mut on_samples: impl FnMut(Vec<f32>) + Send + 'static,
    on_error: impl FnOnce(String) + Send + 'static,
) -> std::thread::JoinHandle<()> {
    std::thread::spawn(move || {
        let mut leftover = Vec::new();
        let mut buf = [0u8; 8192];
        let frame_bytes = channels.max(1) * 4;
        loop {
            if stopping.load(std::sync::atomic::Ordering::Acquire) {
                break;
            }
            match stdout.read(&mut buf) {
                Ok(0) => {
                    if !stopping.load(std::sync::atomic::Ordering::Acquire) {
                        on_error("音频采集进程已退出".to_string());
                    }
                    break;
                }
                Ok(n) => {
                    leftover.extend_from_slice(&buf[..n]);
                    let usable = (leftover.len() / frame_bytes) * frame_bytes;
                    if usable > 0 {
                        let samples: Vec<f32> = leftover[..usable]
                            .chunks_exact(4)
                            .map(|bytes| f32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]))
                            .collect();
                        leftover.drain(..usable);
                        on_samples(samples);
                    }
                }
                Err(error) => {
                    if !stopping.load(std::sync::atomic::Ordering::Acquire) {
                        on_error(format!("读取音频采集数据失败: {error}"));
                    }
                    break;
                }
            }
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolves_monitor_target_names() {
        assert_eq!(resolve_monitor_target(None), "@DEFAULT_MONITOR@");
        assert_eq!(resolve_monitor_target(Some("default")), "@DEFAULT_MONITOR@");
        assert_eq!(
            resolve_monitor_target(Some("alsa_output.example.analog-stereo")),
            "alsa_output.example.analog-stereo.monitor"
        );
        assert_eq!(
            resolve_monitor_target(Some("example_sink.monitor")),
            "example_sink.monitor"
        );
        assert_eq!(
            resolve_monitor_target(Some("example_sink")),
            "example_sink.monitor"
        );
    }

    #[test]
    fn parses_pulse_nodes_and_skips_monitors() {
        let text = "\
Source #10
\tState: SUSPENDED
\tName: alsa_input.example.analog-stereo
\tDescription: Example Analog Stereo
\tMonitor of Sink: n/a
\tProperties:
\t\tName: nested/property
\tPorts:
\t\tanalog-input-mic: Microphone (type: Mic, priority: 100)

Source #11
\tState: RUNNING
\tName: example_sink.monitor
\tDescription: Monitor of Example Sink
\tMonitor of Sink: example_sink
";
        let nodes = parse_pulse_nodes(text, "sources");
        assert_eq!(nodes.len(), 1);
        assert_eq!(nodes[0].name, "alsa_input.example.analog-stereo");
        assert_eq!(nodes[0].description, "Example Analog Stereo");
    }
}
