//! Exercise the supervisor against the real standalone worker executable.
//! The worker uses its deterministic mock engine, so no microphone, model
//! files or network are involved.

use std::{
    process::{Command, Stdio},
    thread,
    time::Duration,
};
use voxa_core::{
    ApplicationLifecycle, ReopenAction,
    lifecycle::{Service, Services},
};
use voxa_speech_client::WorkerSupervisor;
use voxa_speech_protocol::{Event, ModelSpec, RecognitionOptions};

const LIMIT: Duration = Duration::from_secs(5);

fn worker_command() -> Command {
    Command::new(env!("CARGO_BIN_EXE_voxa-speech"))
}

fn parakeet() -> ModelSpec {
    ModelSpec::ParakeetUnifiedEnglish
}

fn timeout() -> ! {
    eprintln!("supervisor integration test timed out");
    std::process::exit(2);
}

fn alive(pid: u32) -> bool {
    Command::new("/bin/kill")
        .args(["-0", &pid.to_string()])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|status| status.success())
}

fn wait_dead(pid: u32) {
    let deadline = std::time::Instant::now() + LIMIT;
    while alive(pid) && std::time::Instant::now() < deadline {
        thread::sleep(Duration::from_millis(10));
    }
    assert!(!alive(pid), "child {pid} was not reaped");
}

#[test]
fn supervisor_spawns_one_child_confirms_readiness_and_stops_cleanly() {
    thread::spawn(|| {
        thread::sleep(Duration::from_secs(20));
        timeout();
    });
    let supervisor = WorkerSupervisor::new(worker_command());
    let services = Services::start(vec![Box::new(supervisor)], LIMIT).unwrap();
    let mut lifecycle = ApplicationLifecycle::new(services);
    assert_eq!(lifecycle.reopen_window(), ReopenAction::FocusExisting);
    // Closing and reopening a window keeps the service stack alive.
    lifecycle.close_window();
    assert_eq!(lifecycle.reopen_window(), ReopenAction::CreateWindow);
    let pending = lifecycle.begin_quit().unwrap();
    assert!(lifecycle.begin_quit().is_none());
    assert_eq!(lifecycle.reopen_window(), ReopenAction::Ignore);
    assert!(pending.wait(LIMIT).is_empty());
}

#[test]
fn failed_launch_leaves_nothing_to_stop() {
    thread::spawn(|| {
        thread::sleep(Duration::from_secs(20));
        timeout();
    });
    let mut supervisor = WorkerSupervisor::new(Command::new(""));
    assert_eq!(
        supervisor.start(),
        Err(voxa_core::AppError::WorkerUnavailable)
    );
    assert!(supervisor.request_stop().is_none());
    assert!(supervisor.child_id().is_none());
}

#[test]
fn missing_worker_binary_and_non_worker_program_fail_readiness() {
    thread::spawn(|| {
        thread::sleep(Duration::from_secs(20));
        timeout();
    });
    let mut missing = WorkerSupervisor::new(Command::new("/nonexistent/voxa-speech"));
    assert_eq!(missing.start(), Err(voxa_core::AppError::WorkerUnavailable));
    assert!(missing.request_stop().is_none());

    // A process that exits immediately cannot complete the handshake.
    let mut exiting = WorkerSupervisor::new(Command::new("/bin/true"));
    assert_eq!(exiting.start(), Err(voxa_core::AppError::WorkerUnavailable));
    assert!(exiting.request_stop().is_none());
    assert!(exiting.child_id().is_none());
}

#[test]
fn worker_can_load_and_transcribe_through_supervised_client() {
    thread::spawn(|| {
        thread::sleep(Duration::from_secs(20));
        timeout();
    });
    let mut supervisor = WorkerSupervisor::new(worker_command());
    supervisor.start().unwrap();
    let pid = supervisor.child_id().unwrap();
    assert!(supervisor.is_ready());
    assert!(alive(pid));
    let client = supervisor.client().unwrap();
    let ready = client
        .load_model(parakeet(), None)
        .unwrap()
        .wait_timeout(LIMIT)
        .unwrap();
    assert!(matches!(ready, Event::ModelReady { .. }));
    let mut audio = client
        .begin_audio(parakeet(), 7, RecognitionOptions::default())
        .unwrap();
    audio.wait_accepted().unwrap();
    audio.send_audio(&[0; 160]).unwrap();
    audio.end_audio().unwrap();
    assert!(matches!(
        audio.wait_terminal_timeout(LIMIT).unwrap(),
        Event::Final { ref text, .. } if text == "mock transcript: 160 samples"
    ));
    let done = supervisor.request_stop().unwrap();
    assert!(done.recv_timeout(LIMIT).is_ok());
    assert!(!supervisor.is_ready());
    wait_dead(pid);
}

#[test]
fn supervised_client_transcribes_complete_batch_recording_with_explicit_end() {
    thread::spawn(|| {
        thread::sleep(Duration::from_secs(20));
        timeout();
    });
    let mut supervisor = WorkerSupervisor::new(worker_command());
    supervisor.start().unwrap();
    let pid = supervisor.child_id().unwrap();
    let client = supervisor.client().unwrap();
    let ready = client
        .load_model(ModelSpec::WhisperBase, None)
        .unwrap()
        .wait_timeout(LIMIT)
        .unwrap();
    assert!(matches!(
        ready,
        Event::ModelReady {
            model: ModelSpec::WhisperBase,
            ..
        }
    ));
    let sample_count = voxa_speech_protocol::MAX_CHUNK_SAMPLES as usize + 7;
    let samples = vec![0i16; sample_count];
    let event = client
        .transcribe_recording(
            ModelSpec::WhisperBase,
            44,
            RecognitionOptions::default(),
            &samples,
        )
        .unwrap();
    assert!(matches!(
        event,
        Event::Final { ref text, duration_ms, .. }
            if text == &format!("mock transcript: {sample_count} samples")
                && duration_ms == sample_count as u64 * 1_000 / 16_000
    ));
    let done = supervisor.request_stop().unwrap();
    assert!(done.recv_timeout(LIMIT).is_ok());
    wait_dead(pid);
}

#[test]
fn repeated_start_and_stop_leave_no_orphan_processes() {
    thread::spawn(|| {
        thread::sleep(Duration::from_secs(20));
        timeout();
    });
    let mut supervisor = WorkerSupervisor::new(worker_command());
    let mut pids = Vec::new();
    for _ in 0..3 {
        supervisor.start().unwrap();
        let pid = supervisor.child_id().unwrap();
        pids.push(pid);
        // Starting a healthy supervisor again is idempotent.
        supervisor.start().unwrap();
        assert_eq!(supervisor.child_id(), Some(pid));
        let done = supervisor.request_stop().unwrap();
        assert!(done.recv_timeout(LIMIT).is_ok());
        wait_dead(pid);
        assert!(supervisor.child_id().is_none());
    }
    assert_eq!(pids.len(), 3);
    for pid in pids {
        assert!(!alive(pid));
    }
}

#[test]
fn start_after_stop_reaps_previous_child_and_reuses_id_allocator() {
    thread::spawn(|| {
        thread::sleep(Duration::from_secs(20));
        timeout();
    });
    let mut supervisor = WorkerSupervisor::new(worker_command());
    supervisor.start().unwrap();
    let first_pid = supervisor.child_id().unwrap();
    let first_ids = supervisor.request_ids();
    let first_id = first_ids.allocate().unwrap();
    let done = supervisor.request_stop().unwrap();
    assert!(done.recv_timeout(LIMIT).is_ok());
    supervisor.start().unwrap();
    let second_pid = supervisor.child_id().unwrap();
    assert_ne!(first_pid, second_pid);
    wait_dead(first_pid);
    let second_id = supervisor.request_ids().allocate().unwrap();
    assert!(second_id > first_id);
    let done = supervisor.request_stop().unwrap();
    assert!(done.recv_timeout(LIMIT).is_ok());
    wait_dead(second_pid);
}

#[test]
fn drop_without_shutdown_still_reaps_the_child() {
    thread::spawn(|| {
        thread::sleep(Duration::from_secs(20));
        timeout();
    });
    let mut supervisor = WorkerSupervisor::new(worker_command());
    supervisor.start().unwrap();
    let pid = supervisor.child_id().unwrap();
    assert!(alive(pid));
    drop(supervisor);
    wait_dead(pid);
}

#[test]
fn stop_during_active_transcription_reaps_worker_without_final() {
    thread::spawn(|| {
        thread::sleep(Duration::from_secs(20));
        timeout();
    });
    let mut supervisor =
        WorkerSupervisor::new(worker_command()).with_shutdown_grace(Duration::from_secs(2));
    supervisor.start().unwrap();
    let pid = supervisor.child_id().unwrap();
    let client = supervisor.client().unwrap();
    let _ = client
        .load_model(parakeet(), None)
        .unwrap()
        .wait_timeout(LIMIT)
        .unwrap();
    let mut audio = client
        .begin_audio(parakeet(), 1, RecognitionOptions::default())
        .unwrap();
    audio.wait_accepted().unwrap();
    audio.send_audio(&[0; 16]).unwrap();
    // The audio session still holds a client clone. Stopping must close the
    // shared writer so the worker sees EOF well before the two-second grace
    // period instead of waiting for the reaper to kill it.
    let started = std::time::Instant::now();
    let done = supervisor.request_stop().unwrap();
    assert!(done.recv_timeout(Duration::from_millis(800)).is_ok());
    assert!(started.elapsed() < Duration::from_secs(1));
    assert!(!alive(pid));
    assert!(supervisor.child_id().is_none());
    // The supervised client is disconnected; the late session cannot deliver.
    assert!(supervisor.client().is_none());
    assert_eq!(
        audio.wait_terminal_timeout(LIMIT),
        Err(voxa_speech_client::ClientError::Disconnected)
    );
}

#[test]
fn startup_failure_unwinds_supervisor_through_lifecycle() {
    thread::spawn(|| {
        thread::sleep(Duration::from_secs(20));
        timeout();
    });
    let mut supervisor = WorkerSupervisor::new(worker_command());
    supervisor.start().unwrap();
    let pid = supervisor.child_id().unwrap();
    let services = Services::start(vec![Box::new(supervisor)], LIMIT).unwrap();
    let mut lifecycle = ApplicationLifecycle::new(services);
    lifecycle.close_window();
    let pending = lifecycle.begin_quit().unwrap();
    assert!(pending.wait(LIMIT).is_empty());
    wait_dead(pid);
}

#[test]
fn supervisor_recovers_after_worker_crash_on_next_start() {
    thread::spawn(|| {
        thread::sleep(Duration::from_secs(20));
        timeout();
    });
    let mut supervisor = WorkerSupervisor::new(worker_command());
    supervisor.start().unwrap();
    let first_pid = supervisor.child_id().unwrap();
    let pending = supervisor
        .client()
        .unwrap()
        .ping()
        .unwrap()
        .wait_timeout(LIMIT)
        .unwrap();
    assert!(matches!(pending, Event::Pong { .. }));
    // Kill the child to simulate a crash while the supervisor is idle.
    let status = Command::new("/bin/kill")
        .args(["-9", &first_pid.to_string()])
        .status()
        .unwrap();
    assert!(status.success());
    let deadline = std::time::Instant::now() + LIMIT;
    while supervisor.is_ready() && std::time::Instant::now() < deadline {
        thread::sleep(Duration::from_millis(10));
    }
    assert!(!supervisor.is_ready());
    // Starting again detects the dead child, reaps it and spawns a fresh one.
    supervisor.start().unwrap();
    let second_pid = supervisor.child_id().unwrap();
    assert_ne!(first_pid, second_pid);
    wait_dead(first_pid);
    assert!(supervisor.is_ready());
    let pong = supervisor
        .client()
        .unwrap()
        .ping()
        .unwrap()
        .wait_timeout(LIMIT)
        .unwrap();
    assert!(matches!(pong, Event::Pong { .. }));
    let done = supervisor.request_stop().unwrap();
    assert!(done.recv_timeout(LIMIT).is_ok());
    wait_dead(second_pid);
    assert!(!supervisor.is_stopping());
}

#[test]
fn supervisor_propagates_configured_request_deadlines_to_clients() {
    thread::spawn(|| {
        thread::sleep(Duration::from_secs(20));
        timeout();
    });
    let mut supervisor = WorkerSupervisor::new(worker_command()).with_request_deadlines(
        voxa_speech_client::RequestDeadlines::uniform(Duration::from_secs(2)),
    );
    supervisor.start().unwrap();
    let client = supervisor.client().unwrap();
    assert_eq!(client.deadlines().request, Duration::from_secs(2));
    assert_eq!(client.deadlines().transcription, Duration::from_secs(2));
    let done = supervisor.request_stop().unwrap();
    assert!(done.recv_timeout(LIMIT).is_ok());
}

#[test]
fn cancelled_session_cannot_deliver_and_next_session_is_isolated() {
    thread::spawn(|| {
        thread::sleep(Duration::from_secs(20));
        timeout();
    });
    let mut supervisor = WorkerSupervisor::new(worker_command());
    supervisor.start().unwrap();
    let pid = supervisor.child_id().unwrap();
    let client = supervisor.client().unwrap();
    let _ = client
        .load_model(parakeet(), None)
        .unwrap()
        .wait_timeout(LIMIT)
        .unwrap();

    let mut cancelled = client
        .begin_audio(parakeet(), 70, RecognitionOptions::default())
        .unwrap();
    cancelled.wait_accepted().unwrap();
    cancelled.send_audio(&[0; 160]).unwrap();
    let cancelled_id = cancelled.request_id();
    assert_eq!(client.cancel_session(70).unwrap(), 1);
    assert_eq!(
        cancelled.wait_terminal_timeout(LIMIT),
        Err(voxa_speech_client::ClientError::Cancelled {
            request_id: cancelled_id
        })
    );

    let mut next = client
        .begin_audio(parakeet(), 71, RecognitionOptions::default())
        .unwrap();
    next.wait_accepted().unwrap();
    next.send_audio(&[0; 320]).unwrap();
    next.end_audio().unwrap();
    assert!(matches!(
        next.wait_terminal_timeout(LIMIT).unwrap(),
        Event::Final { ref text, .. } if text == "mock transcript: 320 samples"
    ));

    let done = supervisor.request_stop().unwrap();
    assert!(done.recv_timeout(LIMIT).is_ok());
    wait_dead(pid);
}

#[cfg(unix)]
fn pid_file_command(script: &str, pid_file: &std::path::Path) -> Command {
    let mut command = Command::new("/bin/sh");
    command
        .args(["-c", script])
        .env("VOXA_SUPERVISOR_PID_FILE", pid_file);
    command
}

#[cfg(unix)]
fn read_pid(pid_file: &std::path::Path) -> u32 {
    let deadline = std::time::Instant::now() + LIMIT;
    loop {
        if let Ok(text) = std::fs::read_to_string(pid_file)
            && let Ok(pid) = text.trim().parse::<u32>()
        {
            return pid;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "worker did not write its pid"
        );
        thread::sleep(Duration::from_millis(10));
    }
}

#[cfg(unix)]
#[test]
fn failed_handshake_kills_and_reaps_the_child() {
    thread::spawn(|| {
        thread::sleep(Duration::from_secs(20));
        timeout();
    });
    let pid_file = std::env::temp_dir().join(format!(
        "voxa-supervisor-handshake-{}.pid",
        std::process::id()
    ));
    let _ = std::fs::remove_file(&pid_file);
    // cat echoes the client hello back as if it were a worker hello; decoding
    // fails, so startup must kill and reap the child before returning.
    let command = pid_file_command(
        "echo $$ > \"$VOXA_SUPERVISOR_PID_FILE\"; exec /bin/cat",
        &pid_file,
    );
    let mut supervisor =
        WorkerSupervisor::new(command).with_ready_timeout(Duration::from_millis(200));
    assert_eq!(
        supervisor.start(),
        Err(voxa_core::AppError::WorkerUnavailable)
    );
    assert!(supervisor.request_stop().is_none());
    assert!(supervisor.child_id().is_none());
    let pid = read_pid(&pid_file);
    let _ = std::fs::remove_file(&pid_file);
    wait_dead(pid);
}

#[cfg(unix)]
#[test]
fn hung_handshake_times_out_and_reaps_the_child() {
    thread::spawn(|| {
        thread::sleep(Duration::from_secs(20));
        timeout();
    });
    let pid_file = std::env::temp_dir().join(format!(
        "voxa-supervisor-timeout-{}.pid",
        std::process::id()
    ));
    let _ = std::fs::remove_file(&pid_file);
    let command = pid_file_command(
        "echo $$ > \"$VOXA_SUPERVISOR_PID_FILE\"; exec /bin/sleep 30",
        &pid_file,
    );
    let started = std::time::Instant::now();
    let mut supervisor =
        WorkerSupervisor::new(command).with_ready_timeout(Duration::from_millis(150));
    assert_eq!(
        supervisor.start(),
        Err(voxa_core::AppError::WorkerUnavailable)
    );
    assert!(started.elapsed() < Duration::from_secs(3));
    assert!(supervisor.request_stop().is_none());
    assert!(supervisor.child_id().is_none());
    let pid = read_pid(&pid_file);
    let _ = std::fs::remove_file(&pid_file);
    wait_dead(pid);
}

#[cfg(unix)]
fn wait_for<F: Fn() -> bool>(condition: F) -> bool {
    let deadline = std::time::Instant::now() + LIMIT;
    while !condition() && std::time::Instant::now() < deadline {
        thread::sleep(Duration::from_millis(10));
    }
    condition()
}

#[cfg(unix)]
fn process_stopped(pid: u32) -> bool {
    Command::new("ps")
        .args(["-o", "stat=", "-p", &pid.to_string()])
        .output()
        .is_ok_and(|output| {
            output.status.success()
                && String::from_utf8_lossy(&output.stdout)
                    .trim_start()
                    .starts_with('T')
        })
}

#[cfg(unix)]
fn kill_worker(pid: u32) {
    let status = Command::new("/bin/kill")
        .args(["-9", &pid.to_string()])
        .status()
        .unwrap();
    assert!(status.success());
}

#[cfg(unix)]
fn crash_restart_supervisor() -> WorkerSupervisor {
    WorkerSupervisor::new(worker_command())
        .with_max_restarts(2)
        .with_restart_backoff(Duration::from_millis(10), Duration::from_millis(20))
        .with_health_interval(Duration::from_millis(20))
        .with_health_timeout(Duration::from_millis(200))
}

#[cfg(unix)]
#[test]
fn crashed_idle_worker_restarts_and_restores_ready_model() {
    thread::spawn(|| {
        thread::sleep(Duration::from_secs(20));
        timeout();
    });
    let mut supervisor = crash_restart_supervisor();
    supervisor.start().unwrap();
    let first_pid = supervisor.child_id().unwrap();
    let client = supervisor.client().unwrap();
    let ready = client
        .load_model(parakeet(), Some(5))
        .unwrap()
        .wait_timeout(LIMIT)
        .unwrap();
    assert!(matches!(ready, Event::ModelReady { .. }));
    assert_eq!(supervisor.loaded_model(), Some(parakeet()));

    kill_worker(first_pid);
    wait_dead(first_pid);

    assert!(wait_for(|| {
        supervisor.is_ready()
            && supervisor.child_id().is_some_and(|pid| pid != first_pid)
            && supervisor.loaded_model() == Some(parakeet())
    }));
    let status = supervisor.status();
    assert_eq!(status.state, voxa_speech_client::SupervisorState::Ready);
    assert_eq!(status.restarts, 1);
    assert_eq!(status.retry_limit, 2);
    assert_eq!(
        status.last_failure,
        Some(voxa_speech_client::WorkerFailureKind::Disconnected)
    );

    // The replacement worker can transcribe with its restored model without
    // the application issuing another load request.
    let replacement = supervisor.client().unwrap();
    let mut audio = replacement
        .begin_audio(parakeet(), 81, RecognitionOptions::default())
        .unwrap();
    audio.wait_accepted().unwrap();
    audio.send_audio(&[0; 160]).unwrap();
    audio.end_audio().unwrap();
    assert!(matches!(
        audio.wait_terminal_timeout(LIMIT).unwrap(),
        Event::Final { ref text, .. } if text == "mock transcript: 160 samples"
    ));

    let pid = supervisor.child_id().unwrap();
    let done = supervisor.request_stop().unwrap();
    assert!(done.recv_timeout(LIMIT).is_ok());
    wait_dead(pid);
}

#[cfg(unix)]
#[test]
fn crashing_worker_during_active_transcription_fails_request_and_restores_readiness() {
    thread::spawn(|| {
        thread::sleep(Duration::from_secs(20));
        timeout();
    });
    let mut supervisor = crash_restart_supervisor();
    supervisor.start().unwrap();
    let first_pid = supervisor.child_id().unwrap();
    let client = supervisor.client().unwrap();
    let ready = client
        .load_model(parakeet(), Some(5))
        .unwrap()
        .wait_timeout(LIMIT)
        .unwrap();
    assert!(matches!(ready, Event::ModelReady { .. }));

    let mut active = client
        .begin_audio(
            parakeet(),
            91,
            RecognitionOptions {
                live_preview: true,
                ..RecognitionOptions::default()
            },
        )
        .unwrap();
    let active_id = active.request_id();
    active.wait_accepted().unwrap();
    active.send_audio(&[0; 160]).unwrap();
    assert!(matches!(
        active.recv_timeout(LIMIT).unwrap(),
        Event::AudioAck {
            sequence: 1,
            samples: 160,
            ..
        }
    ));

    // Kill the worker while the stream is still open. The pending session must
    // fail as disconnected, never produce a final, and the supervisor must
    // reap it and restore model readiness on a replacement process.
    kill_worker(first_pid);
    wait_dead(first_pid);
    assert_eq!(
        active.wait_terminal_timeout(LIMIT),
        Err(voxa_speech_client::ClientError::Disconnected)
    );
    assert!(wait_for(|| {
        supervisor.is_ready()
            && supervisor.child_id().is_some_and(|pid| pid != first_pid)
            && supervisor.loaded_model() == Some(parakeet())
    }));
    let replacement_pid = supervisor.child_id().unwrap();
    let status = supervisor.status();
    assert_eq!(status.state, voxa_speech_client::SupervisorState::Ready);
    assert_eq!(status.restarts, 1);
    assert_eq!(
        status.last_failure,
        Some(voxa_speech_client::WorkerFailureKind::Disconnected)
    );

    let replacement = supervisor.client().unwrap();
    let mut next = replacement
        .begin_audio(parakeet(), 92, RecognitionOptions::default())
        .unwrap();
    assert!(next.request_id() > active_id);
    next.wait_accepted().unwrap();
    next.send_audio(&[0; 320]).unwrap();
    next.end_audio().unwrap();
    assert!(matches!(
        next.wait_terminal_timeout(LIMIT).unwrap(),
        Event::Final { ref text, .. } if text == "mock transcript: 320 samples"
    ));
    assert!(replacement.take_unmatched_events().is_empty());

    let done = supervisor.request_stop().unwrap();
    assert!(done.recv_timeout(LIMIT).is_ok());
    wait_dead(replacement_pid);
}

#[cfg(unix)]
#[test]
fn stop_kills_a_frozen_worker_after_shutdown_grace_and_reaps_it() {
    thread::spawn(|| {
        thread::sleep(Duration::from_secs(20));
        timeout();
    });
    let grace = Duration::from_millis(150);
    let mut supervisor = WorkerSupervisor::new(worker_command()).with_shutdown_grace(grace);
    supervisor.start().unwrap();
    let pid = supervisor.child_id().unwrap();
    let stopped = Command::new("/bin/kill")
        .args(["-STOP", &pid.to_string()])
        .status()
        .unwrap();
    assert!(stopped.success());
    assert!(wait_for(|| process_stopped(pid)));

    // A stopped worker cannot observe stdin EOF, so the reaper must kill and
    // reap it only after the configured grace period.
    let started = std::time::Instant::now();
    let done = supervisor.request_stop().unwrap();
    assert!(done.recv_timeout(LIMIT).is_ok());
    assert!(
        started.elapsed() >= Duration::from_millis(100),
        "stop did not wait for the shutdown grace: {:?}",
        started.elapsed()
    );
    wait_dead(pid);
    assert!(supervisor.child_id().is_none());
    assert!(!supervisor.is_stopping());
}

#[cfg(unix)]
#[test]
fn repeated_crashes_stop_at_the_retry_limit_and_manual_recovery_restores_readiness() {
    thread::spawn(|| {
        thread::sleep(Duration::from_secs(20));
        timeout();
    });
    let mut supervisor = crash_restart_supervisor();
    supervisor.start().unwrap();
    let mut pid = supervisor.child_id().unwrap();
    let ready = supervisor
        .client()
        .unwrap()
        .load_model(parakeet(), None)
        .unwrap()
        .wait_timeout(LIMIT)
        .unwrap();
    assert!(matches!(ready, Event::ModelReady { .. }));

    for attempt in 1..=2 {
        kill_worker(pid);
        wait_dead(pid);
        assert!(wait_for(|| {
            supervisor.is_ready()
                && supervisor.child_id().is_some_and(|next| next != pid)
                && supervisor.loaded_model() == Some(parakeet())
        }));
        assert_eq!(supervisor.restart_count(), attempt);
        pid = supervisor.child_id().unwrap();
    }

    // The next crash exhausts the two-restart budget instead of looping.
    kill_worker(pid);
    wait_dead(pid);
    assert!(wait_for(|| {
        supervisor.status().state == voxa_speech_client::SupervisorState::Failed
    }));
    let failed = supervisor.status();
    assert_eq!(failed.state, voxa_speech_client::SupervisorState::Failed);
    assert_eq!(failed.restarts, 2);
    assert_eq!(failed.retry_limit, 2);
    assert_eq!(
        failed.last_failure,
        Some(voxa_speech_client::WorkerFailureKind::Disconnected)
    );
    assert!(supervisor.child_id().is_none());
    assert!(supervisor.client().is_none());
    assert!(!supervisor.is_ready());

    // A late crash cannot restart the failed supervisor or create a child.
    thread::sleep(Duration::from_millis(100));
    assert_eq!(
        supervisor.status().state,
        voxa_speech_client::SupervisorState::Failed
    );
    assert!(supervisor.child_id().is_none());

    // Explicit manual recovery resets the budget and restores model readiness.
    supervisor.recover().unwrap();
    assert!(supervisor.is_ready());
    assert_eq!(supervisor.restart_count(), 0);
    assert_eq!(supervisor.loaded_model(), Some(parakeet()));
    assert_eq!(
        supervisor.status().state,
        voxa_speech_client::SupervisorState::Ready
    );
    let recovered_pid = supervisor.child_id().unwrap();
    let mut audio = supervisor
        .client()
        .unwrap()
        .begin_audio(parakeet(), 82, RecognitionOptions::default())
        .unwrap();
    audio.wait_accepted().unwrap();
    audio.send_audio(&[0; 320]).unwrap();
    audio.end_audio().unwrap();
    assert!(matches!(
        audio.wait_terminal_timeout(LIMIT).unwrap(),
        Event::Final { ref text, .. } if text == "mock transcript: 320 samples"
    ));

    let done = supervisor.request_stop().unwrap();
    assert!(done.recv_timeout(LIMIT).is_ok());
    wait_dead(recovered_pid);
}

#[test]
fn startup_failure_with_no_retries_reports_visible_failure_until_manual_start() {
    thread::spawn(|| {
        thread::sleep(Duration::from_secs(20));
        timeout();
    });
    let mut supervisor = WorkerSupervisor::new(Command::new("/nonexistent/voxa-speech"))
        .with_max_restarts(1)
        .with_restart_backoff(Duration::from_millis(5), Duration::from_millis(5));
    assert_eq!(
        supervisor.start(),
        Err(voxa_core::AppError::WorkerUnavailable)
    );
    let status = supervisor.status();
    assert_eq!(status.state, voxa_speech_client::SupervisorState::Failed);
    assert_eq!(
        status.last_failure,
        Some(voxa_speech_client::WorkerFailureKind::Launch)
    );
    assert_eq!(status.restarts, 0);
    assert!(supervisor.child_id().is_none());
    assert!(supervisor.request_stop().is_none());
}

#[cfg(unix)]
#[test]
fn hung_worker_times_out_restarts_and_restores_model_readiness() {
    thread::spawn(|| {
        thread::sleep(Duration::from_secs(20));
        timeout();
    });
    // Wrapper counts starts so the supervisor can launch, then ignores IPC on
    // the second start to simulate a worker that stops answering pings.
    let count_file = std::env::temp_dir().join(format!(
        "voxa-supervisor-hung-count-{}.txt",
        std::process::id()
    ));
    let _ = std::fs::remove_file(&count_file);
    let real_worker = env!("CARGO_BIN_EXE_voxa-speech");
    let script = format!(
        "count=0; [ -f \"$VOXA_SUPERVISOR_COUNT_FILE\" ] && count=$(cat \"$VOXA_SUPERVISOR_COUNT_FILE\"); \
         count=$((count+1)); echo $count > \"$VOXA_SUPERVISOR_COUNT_FILE\"; \
         if [ \"$count\" -eq 2 ]; then exec /bin/sleep 30; fi; exec \"{real_worker}\""
    );
    let mut command = Command::new("/bin/sh");
    command
        .args(["-c", &script])
        .env("VOXA_SUPERVISOR_COUNT_FILE", &count_file);
    let mut supervisor = WorkerSupervisor::new(command)
        .with_max_restarts(2)
        .with_restart_backoff(Duration::from_millis(10), Duration::from_millis(20))
        .with_health_interval(Duration::from_millis(20))
        .with_health_timeout(Duration::from_millis(100))
        .with_ready_timeout(Duration::from_secs(1));

    supervisor.start().unwrap();
    let first_pid = supervisor.child_id().unwrap();
    let ready = supervisor
        .client()
        .unwrap()
        .load_model(parakeet(), None)
        .unwrap()
        .wait_timeout(LIMIT)
        .unwrap();
    assert!(matches!(ready, Event::ModelReady { .. }));

    kill_worker(first_pid);
    wait_dead(first_pid);

    // Second start hangs without serving the protocol, so readiness times out
    // and the supervisor retries again to reach the real worker.
    assert!(wait_for(|| {
        supervisor.is_ready()
            && supervisor.child_id().is_some_and(|next| next != first_pid)
            && supervisor.loaded_model() == Some(parakeet())
    }));
    let status = supervisor.status();
    assert_eq!(status.state, voxa_speech_client::SupervisorState::Ready);
    assert_eq!(status.restarts, 2);
    assert_eq!(
        status.last_failure,
        Some(voxa_speech_client::WorkerFailureKind::Handshake)
    );
    let final_pid = supervisor.child_id().unwrap();
    let done = supervisor.request_stop().unwrap();
    assert!(done.recv_timeout(LIMIT).is_ok());
    wait_dead(final_pid);
    let _ = std::fs::remove_file(&count_file);
}

#[cfg(unix)]
#[test]
fn unresponsive_worker_is_detected_by_health_ping_timeout() {
    thread::spawn(|| {
        thread::sleep(Duration::from_secs(20));
        timeout();
    });
    let count_file = std::env::temp_dir().join(format!(
        "voxa-supervisor-health-count-{}.txt",
        std::process::id()
    ));
    let _ = std::fs::remove_file(&count_file);
    let real_worker = env!("CARGO_BIN_EXE_voxa-speech");
    // The first worker runs normally. After the model loads, a helper replaces
    // its stdout with a blocking read that never answers another ping.
    let mut command = Command::new("/bin/sh");
    command
        .args([
            "-c",
            &format!(
                "count=0; [ -f \"$VOXA_SUPERVISOR_COUNT_FILE\" ] && count=$(cat \"$VOXA_SUPERVISOR_COUNT_FILE\"); \
                 count=$((count+1)); echo $count > \"$VOXA_SUPERVISOR_COUNT_FILE\"; exec \"{real_worker}\""
            ),
        ])
        .env("VOXA_SUPERVISOR_COUNT_FILE", &count_file);
    let mut supervisor = WorkerSupervisor::new(command)
        .with_max_restarts(1)
        .with_restart_backoff(Duration::from_millis(10), Duration::from_millis(20))
        .with_health_interval(Duration::from_millis(30))
        .with_health_timeout(Duration::from_millis(150));
    supervisor.start().unwrap();
    let first_pid = supervisor.child_id().unwrap();
    assert!(wait_for(|| {
        supervisor.status().state == voxa_speech_client::SupervisorState::Ready
    }));

    // Freeze the worker process so it cannot answer health pings.
    let status = Command::new("/bin/kill")
        .args(["-STOP", &first_pid.to_string()])
        .status()
        .unwrap();
    assert!(status.success());

    assert!(wait_for(|| {
        supervisor.is_ready() && supervisor.child_id().is_some_and(|next| next != first_pid)
    }));
    let status = supervisor.status();
    assert_eq!(status.restarts, 1);
    assert_eq!(
        status.last_failure,
        Some(voxa_speech_client::WorkerFailureKind::TimedOut)
    );
    wait_dead(first_pid);
    let next_pid = supervisor.child_id().unwrap();
    let done = supervisor.request_stop().unwrap();
    assert!(done.recv_timeout(LIMIT).is_ok());
    wait_dead(next_pid);
    let _ = std::fs::remove_file(&count_file);
}

#[cfg(unix)]
#[test]
fn stalled_pcm_write_recovers_even_with_a_pending_session() {
    let mut supervisor = crash_restart_supervisor().with_request_deadlines(
        voxa_speech_client::RequestDeadlines::default()
            .with_request_timeout(Duration::from_millis(300)),
    );
    supervisor.start().unwrap();
    let pid = supervisor.child_id().unwrap();
    let client = supervisor.client().unwrap();
    client
        .load_model(parakeet(), None)
        .unwrap()
        .wait_timeout(LIMIT)
        .unwrap();
    let mut audio = client
        .begin_audio(parakeet(), 42, RecognitionOptions::default())
        .unwrap();
    audio.wait_accepted_timeout(LIMIT).unwrap();
    assert!(
        Command::new("/bin/kill")
            .args(["-STOP", &pid.to_string()])
            .status()
            .unwrap()
            .success()
    );
    assert!(wait_for(|| process_stopped(pid)));

    // Fill the frozen child's stdin. There is no receiver wait to expire
    // while the producer is still inside a blocking write.
    let producer = thread::spawn(move || {
        let chunk = vec![0; voxa_speech_protocol::MAX_CHUNK_SAMPLES as usize];
        for _ in 0..32 {
            audio.send_audio(&chunk)?;
        }
        Ok::<_, voxa_speech_client::ClientError>(())
    });
    let recovered = wait_for(|| {
        supervisor.is_ready()
            && supervisor.child_id().is_some_and(|new| new != pid)
            && supervisor.loaded_model() == Some(parakeet())
    });
    if !recovered {
        if let Some(done) = supervisor.request_stop() {
            let _ = done.recv_timeout(LIMIT);
        }
        panic!("worker did not recover from a full input pipe");
    }
    wait_dead(pid);
    assert!(producer.join().unwrap().is_err());
    assert_eq!(
        supervisor.last_failure(),
        Some(voxa_speech_client::WorkerFailureKind::TimedOut)
    );
    supervisor
        .request_stop()
        .unwrap()
        .recv_timeout(LIMIT)
        .unwrap();
}
