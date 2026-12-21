use crate::application::audio_session::{AudioLease, AudioOwner};
use crate::desktop::backend_mic::{
    flush_backend_mic_buffer, interleaved_to_mono_f32_from_f32, push_backend_mic_samples,
    report_backend_mic_capture_error,
};
use crate::desktop::linux_audio::{resolve_monitor_target, spawn_record_process};
use crate::prelude::*;
use crate::state::*;
use std::io::Read;

const SAMPLE_RATE: u32 = 48_000;
const CHANNELS: usize = 2;
const BYTES_PER_SAMPLE: usize = 4;

#[tauri::command(async)]
pub(crate) async fn start_backend_system_audio(
    app: tauri::AppHandle,
    device_name: Option<String>,
) -> Result<BackendMicStartResponse, String> {
    tauri::async_runtime::spawn_blocking(move || {
        let state = app.state::<RuntimeState>();
        let lease = {
            let mut current = state
                .legacy_audio_lease
                .lock()
                .map_err(|_| "音频会话锁失败")?;
            if !current
                .as_ref()
                .is_some_and(|lease| state.audio_session.holds(lease))
            {
                *current = Some(state.audio_session.acquire(AudioOwner::Legacy)?);
            }
            current
                .clone()
                .ok_or_else(|| "音频会话租约缺失".to_string())?
        };
        match start_backend_system_audio_inner(device_name, &state, &lease) {
            Ok(response) => Ok(response),
            Err(error) => {
                let _ = state.audio_session.release(&lease);
                if let Ok(mut current) = state.legacy_audio_lease.lock() {
                    if current.as_ref() == Some(&lease) {
                        *current = None;
                    }
                }
                Err(error)
            }
        }
    })
    .await
    .map_err(|e| format!("系统音频启动任务异常：{e}"))?
}

pub(crate) fn start_backend_system_audio_inner(
    device_name: Option<String>,
    state: &RuntimeState,
    lease: &AudioLease,
) -> Result<BackendMicStartResponse, String> {
    let _lifecycle = state
        .backend_system_audio_lifecycle
        .lock()
        .map_err(|_| "系统音频启停锁失败")?;
    if !state.audio_session.holds(lease) {
        return Err("音频会话租约已过期".into());
    }
    let requested = device_name.and_then(|s| {
        let trimmed = s.trim().to_string();
        if trimmed.is_empty() {
            None
        } else {
            Some(trimmed)
        }
    });
    let resolved_device_name = requested.as_deref().and_then(|name| {
        let target = resolve_monitor_target(Some(name));
        (target != "@DEFAULT_MONITOR@").then_some(name.to_string())
    });

    {
        let guard = state
            .backend_system_audio
            .lock()
            .map_err(|_| "Backend system audio lock failed".to_string())?;
        if guard.worker.is_some() && guard.current_device == resolved_device_name {
            return Ok(BackendMicStartResponse {
                sample_rate: guard.sample_rate,
                channels: guard.channels,
                reused: true,
                device_name: guard.current_device.clone(),
                fallback: false,
            });
        }
    }

    let previous_worker = {
        let mut guard = state
            .backend_system_audio
            .lock()
            .map_err(|_| "Backend system audio lock failed".to_string())?;
        guard.worker.take()
    };
    if let Some(worker) = previous_worker {
        let (stop_tx, stop_rx) = std::sync::mpsc::channel();
        if worker
            .send(BackendMicCommand::Stop {
                reply: Some(stop_tx),
            })
            .is_ok()
        {
            let _ = stop_rx.recv_timeout(Duration::from_secs(2));
        }
    }

    let target = resolve_monitor_target(resolved_device_name.as_deref());
    let target_for_log = target.clone();
    let (worker_tx, worker_rx) = std::sync::mpsc::channel::<BackendMicCommand>();
    let system_audio = state.backend_system_audio.clone();
    let (startup_tx, startup_rx) = std::sync::mpsc::channel::<Result<(), String>>();
    let my_worker_id = {
        let mut guard = system_audio
            .lock()
            .map_err(|_| "Backend system audio lock failed".to_string())?;
        guard.worker_id = guard.worker_id.wrapping_add(1);
        guard.worker = Some(worker_tx.clone());
        guard.sample_rate = SAMPLE_RATE;
        guard.channels = CHANNELS;
        guard.session_id = None;
        guard.tx = None;
        guard.raw_txs.clear();
        guard.pending.clear();
        guard.buffer.clear();
        guard.chunk_count = 0;
        guard.last_rms = 0.0;
        guard.last_error = None;
        guard.current_device = resolved_device_name.clone();
        guard.worker_id
    };

    let worker_for_thread = worker_tx.clone();
    std::thread::spawn(move || {
        let (mut child, mut stdout, program) =
            match spawn_record_process(Some(&target), CHANNELS as u32) {
            Ok(value) => value,
            Err(err) => {
                dlog!("[backend-system-audio] {err}");
                if let Ok(mut guard) = system_audio.lock() {
                    if guard.worker_id == my_worker_id {
                        guard.last_error = Some(err.clone());
                        guard.worker = None;
                        guard.sample_rate = 0;
                        guard.channels = 0;
                        guard.current_device = None;
                    }
                }
                let _ = startup_tx.send(Err(err));
                return;
            }
            };
        let stopping = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let failed = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let reader_stopping = stopping.clone();
        let reader_failed = failed.clone();
        let reader_worker = worker_for_thread.clone();
        let reader_audio = system_audio.clone();
        let reader = std::thread::spawn(move || {
            let mut leftover = Vec::new();
            let mut buf = [0u8; 8192];
            let mut started = false;
            loop {
                if reader_stopping.load(std::sync::atomic::Ordering::Acquire) {
                    break;
                }
                match stdout.read(&mut buf) {
                    Ok(0) => {
                        if !reader_stopping.load(std::sync::atomic::Ordering::Acquire) {
                            let message = "系统音频采集进程已退出".to_string();
                            report_backend_mic_capture_error(
                                &reader_worker,
                                &reader_failed,
                                message.clone(),
                            );
                            if !started {
                                let _ = startup_tx.send(Err(message));
                            }
                        }
                        break;
                    }
                    Ok(n) => {
                        leftover.extend_from_slice(&buf[..n]);
                        let frame_bytes = CHANNELS * BYTES_PER_SAMPLE;
                        let usable = (leftover.len() / frame_bytes) * frame_bytes;
                        if usable > 0 {
                            let samples: Vec<f32> = leftover[..usable]
                                .chunks_exact(4)
                                .map(|bytes| {
                                    f32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]])
                                })
                                .collect();
                            leftover.drain(..usable);
                            let mono = interleaved_to_mono_f32_from_f32(&samples, CHANNELS);
                            push_backend_mic_samples(&reader_audio, mono);
                        }
                        if !started {
                            started = true;
                            let _ = startup_tx.send(Ok(()));
                        }
                    }
                    Err(error) => {
                        if !reader_stopping.load(std::sync::atomic::Ordering::Acquire) {
                            let message = format!("读取系统音频采集数据失败: {error}");
                            report_backend_mic_capture_error(
                                &reader_worker,
                                &reader_failed,
                                message.clone(),
                            );
                            if !started {
                                let _ = startup_tx.send(Err(message));
                            }
                        }
                        break;
                    }
                }
            }
        });
        dlog!(
            "[backend-system-audio] worker 已启动程序={program} target={target} sample_rate={SAMPLE_RATE} channels={CHANNELS}"
        );
        let mut stop_reply: Option<std::sync::mpsc::Sender<()>> = None;
        while let Ok(command) = worker_rx.recv() {
            match command {
                BackendMicCommand::Attach {
                    session_id,
                    tx,
                    reply,
                } => {
                    let result = (|| {
                        let mut guard = system_audio
                            .lock()
                            .map_err(|_| "Backend system audio lock failed".to_string())?;
                        guard.session_id = Some(session_id);
                        guard.tx = Some(tx.clone());
                        let mut flushed = 0usize;
                        flushed += flush_backend_mic_buffer(&mut guard)?;
                        while let Some(samples) = guard.pending.pop_front() {
                            tx.send(AsrStreamInput::RawF32(samples))
                                .map_err(|_| "ASR stream channel closed".to_string())?;
                            flushed += 1;
                        }
                        Ok(BackendMicAttachResponse {
                            flushed_chunks: flushed,
                        })
                    })();
                    let _ = reply.send(result);
                }
                BackendMicCommand::AttachRaw {
                    tx,
                    preroll,
                    include_idle_preroll: _,
                    reply,
                } => {
                    let result = (|| {
                        let mut guard = system_audio
                            .lock()
                            .map_err(|_| "Backend system audio lock failed".to_string())?;
                        guard.raw_txs.push(BackendMicRawSubscriber { tx, preroll });
                        Ok(BackendMicAttachResponse { flushed_chunks: 0 })
                    })();
                    let _ = reply.send(result);
                }
                BackendMicCommand::Pause { reply } => {
                    let result = (|| {
                        let mut guard = system_audio
                            .lock()
                            .map_err(|_| "Backend system audio lock failed".to_string())?;
                        let flushed = flush_backend_mic_buffer(&mut guard)?;
                        guard.session_id = None;
                        guard.tx = None;
                        guard.pending.clear();
                        Ok(flushed)
                    })();
                    let _ = reply.send(result);
                }
                BackendMicCommand::CaptureError { message } => {
                    if let Ok(mut guard) = system_audio.lock() {
                        for subscriber in &guard.raw_txs {
                            subscriber.tx.fail(message.clone());
                        }
                        guard.last_error = Some(message);
                    }
                    break;
                }
                BackendMicCommand::Stop { reply } => {
                    stop_reply = reply;
                    break;
                }
            }
        }
        stopping.store(true, std::sync::atomic::Ordering::Release);
        let _ = child.kill();
        let _ = child.wait();
        let _ = reader.join();
        if let Ok(mut guard) = system_audio.lock() {
            if guard.worker_id == my_worker_id {
                guard.worker = None;
                guard.sample_rate = 0;
                guard.channels = 0;
                guard.session_id = None;
                guard.tx = None;
                guard.raw_txs.clear();
                guard.pending.clear();
                guard.buffer.clear();
                guard.chunk_count = 0;
                guard.current_device = None;
            }
        }
        dlog!("[backend-system-audio] worker 已停止");
        if let Some(reply) = stop_reply {
            let _ = reply.send(());
        }
    });

    match startup_rx.recv_timeout(Duration::from_secs(3)) {
        Ok(Ok(())) => {
            let guard = state
                .backend_system_audio
                .lock()
                .map_err(|_| "Backend system audio lock failed".to_string())?;
            if guard.worker.is_none() {
                return Err(guard
                    .last_error
                    .clone()
                    .unwrap_or_else(|| "系统音频采集进程已意外停止".into()));
            }
        }
        Ok(Err(error)) => return Err(error),
        Err(_) => {
            let _ = worker_tx.send(BackendMicCommand::Stop { reply: None });
            let error = "启动系统音频采集超时".to_string();
            if let Ok(mut guard) = state.backend_system_audio.lock() {
                if guard.worker_id == my_worker_id {
                    guard.worker = None;
                    guard.sample_rate = 0;
                    guard.channels = 0;
                    guard.current_device = None;
                    guard.last_error = Some(error.clone());
                }
            }
            return Err(error);
        }
    }
    dlog!(
        "[backend-system-audio] 已启动系统音频采集 sample_rate={SAMPLE_RATE} channels={CHANNELS} target={target_for_log}"
    );
    Ok(BackendMicStartResponse {
        sample_rate: SAMPLE_RATE,
        channels: CHANNELS,
        reused: false,
        device_name: resolved_device_name,
        fallback: false,
    })
}

pub(crate) fn attach_backend_system_audio_to_asr_inner(
    session_id: &str,
    state: &RuntimeState,
) -> Result<BackendMicAttachResponse, String> {
    let tx = {
        let guard = state
            .asr_streams
            .lock()
            .map_err(|_| "ASR stream lock failed".to_string())?;
        guard
            .get(session_id)
            .ok_or_else(|| "ASR stream not found".to_string())?
            .tx
            .clone()
    };

    let worker = {
        let guard = state
            .backend_system_audio
            .lock()
            .map_err(|_| "Backend system audio lock failed".to_string())?;
        guard
            .worker
            .clone()
            .ok_or_else(|| "系统音频采集未启动".to_string())?
    };

    let (reply_tx, reply_rx) = std::sync::mpsc::channel();
    worker
        .send(BackendMicCommand::Attach {
            session_id: session_id.to_string(),
            tx,
            reply: reply_tx,
        })
        .map_err(|_| "系统音频采集线程已停止".to_string())?;
    reply_rx
        .recv_timeout(Duration::from_secs(2))
        .map_err(|_| "系统音频采集绑定超时".to_string())?
}

pub(crate) fn attach_backend_system_audio_raw_inner(
    state: &RuntimeState,
) -> Result<(BackendMicAttachResponse, RawAudioReceiver), String> {
    let worker = state
        .backend_system_audio
        .lock()
        .map_err(|_| "Backend system audio lock failed".to_string())?
        .worker
        .clone()
        .ok_or_else(|| "系统音频采集未启动".to_string())?;
    let (tx, rx) = RawAudioReceiver::channel();
    let (reply_tx, reply_rx) = std::sync::mpsc::channel();
    worker
        .send(BackendMicCommand::AttachRaw {
            preroll: AsrPreroll::Enabled,
            include_idle_preroll: false,
            tx,
            reply: reply_tx,
        })
        .map_err(|_| "系统音频采集线程已停止".to_string())?;
    let response = reply_rx
        .recv_timeout(Duration::from_secs(2))
        .map_err(|_| "系统音频采集绑定超时".to_string())??;
    Ok((response, rx))
}

pub(crate) fn pause_backend_system_audio_inner(
    state: &RuntimeState,
    lease: &AudioLease,
) -> Result<(), String> {
    let _lifecycle = state
        .backend_system_audio_lifecycle
        .lock()
        .map_err(|_| "系统音频启停锁失败")?;
    if !state.audio_session.holds(lease) {
        return Ok(());
    }
    let worker = {
        let guard = state
            .backend_system_audio
            .lock()
            .map_err(|_| "Backend system audio lock failed".to_string())?;
        guard.worker.clone()
    };
    if let Some(worker) = worker {
        let (reply_tx, reply_rx) = std::sync::mpsc::channel();
        worker
            .send(BackendMicCommand::Pause { reply: reply_tx })
            .map_err(|_| "系统音频采集线程已停止".to_string())?;
        let flushed = reply_rx
            .recv_timeout(Duration::from_secs(2))
            .map_err(|_| "系统音频采集暂停超时".to_string())??;
        dlog!("[backend-system-audio] 已暂停并 flush {flushed} 块尾部音频");
    }
    let mut guard = state
        .backend_system_audio
        .lock()
        .map_err(|_| "Backend system audio lock failed".to_string())?;
    guard.session_id = None;
    guard.tx = None;
    guard.pending.clear();
    guard.buffer.clear();
    Ok(())
}

#[tauri::command(async)]
pub(crate) fn release_backend_system_audio(
    state: tauri::State<'_, RuntimeState>,
) -> Result<(), String> {
    let lease = state
        .legacy_audio_lease
        .lock()
        .map_err(|_| "音频会话锁失败")?
        .take();
    let Some(lease) = lease.filter(|lease| state.audio_session.holds(lease)) else {
        return Ok(());
    };
    release_backend_system_audio_inner(&state, &lease)?;
    let _ = state.audio_session.release(&lease);
    Ok(())
}

pub(crate) fn release_backend_system_audio_inner(
    state: &RuntimeState,
    lease: &AudioLease,
) -> Result<(), String> {
    let _lifecycle = state
        .backend_system_audio_lifecycle
        .lock()
        .map_err(|_| "系统音频启停锁失败")?;
    if !state.audio_session.holds(lease) {
        return Ok(());
    }
    let worker = {
        let mut guard = state
            .backend_system_audio
            .lock()
            .map_err(|_| "Backend system audio lock failed".to_string())?;
        guard.worker.take()
    };
    if let Some(worker) = worker {
        let (reply, receiver) = std::sync::mpsc::channel();
        if worker
            .send(BackendMicCommand::Stop { reply: Some(reply) })
            .is_ok()
        {
            let _ = receiver.recv_timeout(Duration::from_secs(5));
        }
    }
    let mut guard = state
        .backend_system_audio
        .lock()
        .map_err(|_| "Backend system audio lock failed".to_string())?;
    guard.session_id = None;
    guard.tx = None;
    guard.raw_txs.clear();
    guard.pending.clear();
    guard.sample_rate = 0;
    guard.channels = 0;
    guard.chunk_count = 0;
    guard.current_device = None;
    guard.last_rms = 0.0;
    dlog!("[backend-system-audio] 已释放系统音频采集");
    Ok(())
}

#[tauri::command(async)]
pub(crate) fn get_backend_system_audio_level(
    state: tauri::State<'_, RuntimeState>,
) -> Result<f32, String> {
    let guard = state
        .backend_system_audio
        .lock()
        .map_err(|_| "Backend system audio lock failed".to_string())?;
    Ok(guard.last_rms)
}

