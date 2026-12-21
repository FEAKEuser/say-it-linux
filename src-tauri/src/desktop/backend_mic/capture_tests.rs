use super::*;


// 冻结旧采集分包逻辑，仅用于输出对照与独立性能基线。
pub(crate) fn legacy_push(mic: &Arc<Mutex<BackendMicState>>, input: Vec<f32>) {
    if input.is_empty() {
        return;
    }
    let Ok(mut guard) = mic.lock() else {
        return;
    };
    guard.last_rms = rms_f32(&input);
    if guard.tx.is_none() && guard.session_id.is_none() && guard.raw_txs.is_empty() {
        return;
    }
    guard.buffer.extend_from_slice(&input);
    while guard.buffer.len() >= BACKEND_MIC_CHUNK_FRAMES {
        let chunk: Vec<f32> = guard.buffer.drain(..BACKEND_MIC_CHUNK_FRAMES).collect();
        guard.chunk_count += 1;
        guard.raw_txs.retain(|subscriber| {
            subscriber
                .tx
                .send(AsrStreamInput::RawF32(chunk.clone()))
                .is_ok()
        });
        if let Some(tx) = guard.tx.as_ref() {
            if tx.send(AsrStreamInput::RawF32(chunk.clone())).is_ok() {
                continue;
            }
            guard.tx = None;
            guard.session_id = None;
        }
        guard.pending.push_back(chunk);
        while guard.pending.len() > 240 {
            guard.pending.pop_front();
        }
    }
}

fn capture(preroll: AsrPreroll) -> (Arc<Mutex<BackendMicState>>, RawAudioReceiver) {
    let (tx, rx) = RawAudioReceiver::channel();
    (
        Arc::new(Mutex::new(BackendMicState {
            raw_txs: vec![BackendMicRawSubscriber { tx, preroll }],
            ..Default::default()
        })),
        rx,
    )
}

fn collect(rx: &mut RawAudioReceiver, count: usize) -> Vec<f32> {
    let mut result = Vec::new();
    while result.len() < count {
        result.extend(rx.blocking_recv().unwrap().unwrap());
    }
    assert_eq!(result.len(), count);
    result
}

fn collect_asr(rx: &mut AsrStreamReceiver, count: usize) -> Vec<f32> {
    let mut result = Vec::new();
    while result.len() < count {
        let Some(AsrStreamInput::RawF32(samples)) = rx.blocking_recv() else {
            panic!("识别输入提前结束")
        };
        result.extend(samples);
    }
    assert_eq!(result.len(), count);
    result
}

#[test]
fn chunking_matches_original_for_device_boundaries_and_large_packets() {
    let input: Vec<f32> = (0..480_017)
        .map(|i| (i % 997) as f32 / 997.0 - 0.5)
        .collect();
    for packet in [1, 479, 480, 4096, 4097, 480_000] {
        for preroll in [AsrPreroll::Enabled, AsrPreroll::Disabled] {
            let (old, mut old_rx) = capture(preroll);
            let (new, mut new_rx) = capture(preroll);
            for part in input.chunks(packet) {
                legacy_push(&old, part.to_vec());
                push_backend_mic_samples(&new, part.to_vec());
                assert!(new.lock().unwrap().buffer.capacity() <= BACKEND_MIC_CHUNK_FRAMES);
            }
            // 冻结的旧分包器会让尾包保留整段输入的容量；它原来使用无界通道。
            // 此处直接拼接旧尾包作为样本基准，避免让新通道的单包预算改写旧算法语义。
            let old_tail = std::mem::take(&mut old.lock().unwrap().buffer);
            let mut old_samples = collect(&mut old_rx, input.len() - old_tail.len());
            old_samples.extend(old_tail);
            flush_backend_mic_buffer(&mut new.lock().unwrap()).unwrap();
            assert_eq!(old_samples, input);
            assert_eq!(collect(&mut new_rx, input.len()), input);
        }
    }
}

#[test]
fn recording_consumers_need_no_duplicate_preroll_or_last_copy() {
    let (state, mut rx) = capture(AsrPreroll::Disabled);
    for i in 0..300 {
        push_backend_mic_samples(&state, vec![i as f32; 4096]);
        assert_eq!(collect(&mut rx, 4096), vec![i as f32; 4096]);
        assert!(state.lock().unwrap().pending.is_empty());
    }
    // 扇出最后一份直接转移分配，其余消费者仍得到独立且相同的样本。
    let (tx, mut first) = RawAudioReceiver::channel();
    let (tx2, mut last) = RawAudioReceiver::channel();
    let samples = vec![0.25; 4096];
    let original = samples.as_ptr();
    let mut subscribers = vec![
        BackendMicRawSubscriber {
            tx,
            preroll: AsrPreroll::Disabled,
        },
        BackendMicRawSubscriber {
            tx: tx2,
            preroll: AsrPreroll::Disabled,
        },
    ];
    assert!(fanout_raw(&mut subscribers, samples, false).0.is_none());
    let AsrStreamInput::RawF32(received) = last.try_recv().unwrap() else {
        panic!()
    };
    assert_eq!(received.as_ptr(), original);
    assert_eq!(collect(&mut first, received.len()), received);
}

#[test]
fn reconnect_replays_same_bounded_history_before_live_tail_once() {
    let (state, mut raw) = capture(AsrPreroll::Enabled);
    for i in 0..250 {
        push_backend_mic_samples(&state, vec![i as f32; 4096]);
        assert_eq!(collect(&mut raw, 4096), vec![i as f32; 4096]);
    }
    assert_eq!(state.lock().unwrap().pending.len(), 240);
    push_backend_mic_samples(&state, vec![250.0; 17]);
    let (handle, mut asr) = AsrStreamHandle::channel();
    let tx = handle.tx;
    {
        let mut guard = state.lock().unwrap();
        guard.tx = Some(tx);
        flush_backend_mic_buffer(&mut guard).unwrap();
    }
    let mut expected: Vec<f32> = (10..250).flat_map(|i| vec![i as f32; 4096]).collect();
    expected.extend([250.0; 17]);
    assert_eq!(collect_asr(&mut asr, expected.len()), expected);
    assert_eq!(
        collect(&mut raw, 17),
        vec![250.0; 17],
        "预滚不能重复送给原始消费者"
    );
    push_backend_mic_samples(&state, vec![251.0; 4096]);
    assert_eq!(collect(&mut raw, 4096), vec![251.0; 4096]);
    assert_eq!(collect_asr(&mut asr, 4096), vec![251.0; 4096]);
    assert!(state.lock().unwrap().pending.is_empty());
    drop(asr);
    push_backend_mic_samples(&state, vec![252.0; 4096]);
    assert_eq!(collect(&mut raw, 4096), vec![252.0; 4096]);
    assert_eq!(
        state.lock().unwrap().pending.front().unwrap(),
        &vec![252.0; 4096]
    );
}

#[test]
fn closed_monitor_does_not_keep_recording_subscribers_in_preroll_mode() {
    let (state, mut recording) = capture(AsrPreroll::Disabled);
    let (tx, monitor) = RawAudioReceiver::channel();
    state.lock().unwrap().raw_txs.push(BackendMicRawSubscriber {
        tx,
        preroll: AsrPreroll::Enabled,
    });
    push_backend_mic_samples(&state, vec![0.1; 4096]);
    assert_eq!(state.lock().unwrap().pending.len(), 1);
    drop(monitor);
    push_backend_mic_samples(&state, vec![0.2; 4096]);
    assert!(state.lock().unwrap().pending.is_empty());
    let mut expected = vec![0.1; 4096];
    expected.extend([0.2; 4096]);
    assert_eq!(collect(&mut recording, expected.len()), expected);
}

#[test]
fn failed_monitor_is_reported_and_does_not_interrupt_healthy_recording() {
    let (state, mut recording) = capture(AsrPreroll::Disabled);
    let (tx, mut monitor) = RawAudioReceiver::channel();
    assert!(tx.send(AsrStreamInput::RawF32(vec![0.0; 20_000])).is_err());
    state.lock().unwrap().raw_txs.push(BackendMicRawSubscriber {
        tx,
        preroll: AsrPreroll::Enabled,
    });
    push_backend_mic_samples(&state, vec![0.25; 4096]);
    assert_eq!(collect(&mut recording, 4096), vec![0.25; 4096]);
    assert!(monitor.blocking_recv().is_err());
    let state = state.lock().unwrap();
    assert_eq!(state.raw_txs.len(), 1);
    assert!(state.pending.is_empty());
}


/// 回归：并发启动只能打开一条采集流。曾经每个并发调用各开一条流写进同一份状态，
/// 4 路并发时每秒收到 4 倍采样，录音被拉长 4 倍。

#[test]
fn idle_preroll_retains_latest_300ms_samples_only() {
    let mic = Arc::new(Mutex::new(BackendMicState {
        sample_rate: 10_000,
        ..Default::default()
    }));
    // 10kHz 下 300ms 应精确保留最后 3000 个样本。
    for batch in 0..5 {
        let start = batch * 1000;
        let samples: Vec<f32> = (start..start + 1000).map(|i| i as f32).collect();
        push_backend_mic_samples(&mic, samples);
    }
    let guard = mic.lock().unwrap();
    assert_eq!(guard.idle_preroll.len(), 3000);
    assert_eq!(guard.idle_preroll.front().copied(), Some(2000.0));
    assert_eq!(guard.idle_preroll.back().copied(), Some(4999.0));
}
