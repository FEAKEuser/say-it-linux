use super::*;
use crate::state::AsrStreamHandle;
use std::time::Duration;

#[test]
fn quiet_session_sleeps_until_the_actual_deadline() {
    let (_handle, mut receiver) = AsrStreamHandle::channel();
    let host = Notify::new();
    let waiter = SessionWait::new();
    let end = Instant::now() + Duration::from_millis(120);
    assert!(matches!(
        waiter.wait(&mut receiver, &host, Some(end)),
        SessionWake::Deadline
    ));
    assert!(Instant::now() >= end);
    assert!(
        waiter.polls.get() <= 4,
        "quiet polls={}",
        waiter.polls.get()
    );
}

#[test]
fn expired_finish_deadline_does_not_hide_stop_or_input_failure() {
    for failed in [false, true] {
        let (handle, mut receiver) = AsrStreamHandle::channel();
        if failed {
            handle.tx.fail("device failed".into());
        } else {
            handle.stop();
        }
        let wake = SessionWait::new().wait(&mut receiver, &Notify::new(), Some(Instant::now()));
        match (failed, wake) {
            (false, SessionWake::Input(Some(AsrStreamInput::Stop))) => {}
            (true, SessionWake::Input(Some(AsrStreamInput::Failed(error)))) => {
                assert_eq!(error, "device failed")
            }
            _ => panic!("deadline hid the terminal input"),
        }
    }
}

#[test]
fn queued_and_racing_host_events_are_never_lost() {
    let (_handle, mut receiver) = AsrStreamHandle::channel();
    let host = Arc::new(Notify::new());
    let waiter = SessionWait::new();
    for queued in [true, false] {
        for _ in 0..64 {
            let notify = host.clone();
            if queued {
                notify.notify_one();
            }
            let worker = std::thread::spawn(move || {
                if !queued {
                    notify.notify_one();
                }
            });
            assert!(matches!(
                waiter.wait(
                    &mut receiver,
                    &host,
                    Some(Instant::now() + Duration::from_secs(2))
                ),
                SessionWake::HostEvents
            ));
            worker.join().unwrap();
        }
    }
}

#[test]
fn idle_audio_failure_stop_disconnect_and_namespace_cancel_wake_the_waiter() {
    for mode in 0..5 {
        let (handle, mut receiver) = AsrStreamHandle::channel();
        let host = Arc::new(Notify::new());
        let cancel = receiver.cancellation_flag();
        let notify = host.clone();
        let producer = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(15));
            match mode {
                0 => {
                    handle
                        .tx
                        .send(AsrStreamInput::RawF32(vec![0.25, -0.0]))
                        .unwrap();
                }
                1 => handle.tx.fail("test failure".into()),
                2 => handle.stop(),
                3 => {} // 最后一个发送者被释放。
                4 => {
                    cancel.store(true, std::sync::atomic::Ordering::Release);
                    notify.notify_one();
                    // 保留发送者，证明单独的宿主取消通知足以唤醒。
                    std::thread::sleep(Duration::from_millis(50));
                }
                _ => unreachable!(),
            }
        });
        let waiter = SessionWait::new();
        let end = Some(Instant::now() + Duration::from_secs(2));
        let mut wake = waiter.wait(&mut receiver, &host, end);
        if matches!(wake, SessionWake::HostEvents) {
            wake = waiter.wait(&mut receiver, &host, end);
        }
        match (mode, wake) {
            (0, SessionWake::Input(Some(AsrStreamInput::RawF32(samples)))) => {
                assert_eq!(samples.len(), 2);
                assert_eq!(samples[1].to_bits(), (-0.0f32).to_bits());
            }
            (1, SessionWake::Input(Some(AsrStreamInput::Failed(error)))) => {
                assert_eq!(error, "test failure")
            }
            (2 | 4, SessionWake::Input(Some(AsrStreamInput::Stop)))
            | (3, SessionWake::Input(None)) => {}
            _ => panic!("wrong wake reason for {mode}"),
        }
        producer.join().unwrap();
    }
}

#[test]
fn host_notifications_do_not_drop_spilled_audio_or_finish_tail() {
    let (handle, mut receiver) = AsrStreamHandle::channel();
    for i in 0..1024 {
        handle
            .tx
            .send(AsrStreamInput::RawF32(vec![i as f32; 4096]))
            .unwrap();
    }
    handle
        .tx
        .send(AsrStreamInput::RawF32(vec![-0.75; 17]))
        .unwrap();
    handle.tx.send(AsrStreamInput::Finish).unwrap();
    let host = Notify::new();
    let waiter = SessionWait::new();
    let mut index = 0;
    let mut interrupted = 0;
    let mut notify = true;
    let end = Some(Instant::now() + Duration::from_secs(5));
    loop {
        // 每个包至多打断一次，打断后让等待者真正休眠到落盘读写完成。
        // 每轮都通知会变成忙等，macOS 的 yield 不保证把 CPU 让给暂存读写线程。
        if notify {
            host.notify_one();
        }
        match waiter.wait(&mut receiver, &host, end) {
            SessionWake::Input(Some(AsrStreamInput::RawF32(samples))) => {
                if index < 1024 {
                    assert_eq!(samples, vec![index as f32; 4096]);
                } else {
                    assert_eq!(samples, [-0.75; 17]);
                }
                index += 1;
                notify = true;
            }
            SessionWake::Input(Some(AsrStreamInput::Finish)) => break,
            SessionWake::HostEvents => {
                interrupted += 1;
                notify = false;
            }
            SessionWake::Deadline => panic!("timed out after {index} packets"),
            SessionWake::Input(Some(AsrStreamInput::Failed(error))) => {
                panic!("failed after {index} packets: {error}")
            }
            _ => panic!("lost packet after {index} packets"),
        }
    }
    assert_eq!(index, 1025);
    assert!(interrupted > 0, "host notifications never interrupted a pending read");
}


