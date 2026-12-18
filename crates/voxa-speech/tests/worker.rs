//! Exercise the real worker executable over OS pipes with the deterministic
//! mock engine. No microphone, model files or network are involved.

mod common;
use common::handshaken_worker;
use std::{
    io::{BufReader, Write},
    process::{Command as Process, Stdio},
    thread,
    time::Duration,
};
#[cfg(unix)]
use voxa_speech_client::{ClientError, PipeReader, PipeWriter, SpeechClient};
use voxa_speech_protocol::{
    AudioFormat, ClientHello, Command, Event, Handshake, LanguageHint, ModelSpec,
    RecognitionOptions, RequestId,
};
use voxa_speech_transport::{
    read_event, read_worker_hello, write_audio, write_client_hello, write_command,
};

fn worker() -> Process {
    Process::new(env!("CARGO_BIN_EXE_voxa-speech"))
}

fn timeout() -> ! {
    eprintln!("worker integration test timed out");
    std::process::exit(2);
}

fn id(value: u64) -> RequestId {
    RequestId::new(value).unwrap()
}

fn parakeet() -> ModelSpec {
    ModelSpec::ParakeetUnifiedEnglish
}

#[cfg(unix)]
fn process_stopped(pid: u32) -> bool {
    Process::new("ps")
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
fn wait_until_stopped(pid: u32) {
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    while !process_stopped(pid) && std::time::Instant::now() < deadline {
        thread::sleep(Duration::from_millis(10));
    }
    assert!(process_stopped(pid), "worker {pid} did not stop");
}

#[test]
fn executable_handshakes_transcribes_with_mock_engine_and_exits_on_disconnect() {
    thread::spawn(|| {
        thread::sleep(Duration::from_secs(15));
        timeout();
    });
    let mut child = worker()
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut stdin = child.stdin.take().unwrap();
    let mut stdout = BufReader::new(child.stdout.take().unwrap());

    let hello = ClientHello::new("integration").unwrap();
    write_client_hello(&mut stdin, &hello).unwrap();
    let reply = read_worker_hello(&mut stdout).unwrap().unwrap();
    let mut handshake = Handshake::new();
    handshake.offer_client_hello(hello).unwrap();
    assert_eq!(handshake.accept_worker_hello(reply), Ok(1));

    write_command(
        &mut stdin,
        &Command::LoadModel {
            request_id: id(1),
            model: parakeet(),
            unload_after_minutes: None,
        },
    )
    .unwrap();
    assert_eq!(
        read_event(&mut stdout).unwrap(),
        Some(Event::ModelLoading {
            request_id: id(1),
            model: parakeet(),
        })
    );
    assert_eq!(
        read_event(&mut stdout).unwrap(),
        Some(Event::ModelReady {
            request_id: id(1),
            model: parakeet(),
            audio: AudioFormat::CANONICAL,
        })
    );

    write_command(
        &mut stdin,
        &Command::BeginAudio {
            request_id: id(2),
            model: parakeet(),
            session_id: 7,
            format: AudioFormat::CANONICAL,
            options: RecognitionOptions {
                live_preview: true,
                language: LanguageHint::new("en").unwrap(),
                vocabulary: vec!["Voxa".into()],
            },
        },
    )
    .unwrap();
    assert_eq!(
        read_event(&mut stdout).unwrap(),
        Some(Event::AudioAccepted {
            request_id: id(2),
            format: AudioFormat::CANONICAL,
        })
    );
    write_audio(&mut stdin, id(2), 1, &[0; 640]).unwrap();
    assert_eq!(
        read_event(&mut stdout).unwrap(),
        Some(Event::AudioAck {
            request_id: id(2),
            sequence: 1,
            samples: 640,
        })
    );
    assert_eq!(
        read_event(&mut stdout).unwrap(),
        Some(Event::Partial {
            request_id: id(2),
            sequence: 1,
            text: "mock preview: 640 samples".into(),
        })
    );
    write_command(
        &mut stdin,
        &Command::EndAudio {
            request_id: id(2),
            last_sequence: 1,
        },
    )
    .unwrap();
    assert_eq!(
        read_event(&mut stdout).unwrap(),
        Some(Event::Final {
            request_id: id(2),
            text: "mock transcript: 640 samples".into(),
            model: parakeet(),
            language: LanguageHint::new("en").unwrap(),
            duration_ms: 40,
            finalization_ms: 0,
        })
    );
    write_command(&mut stdin, &Command::Ping { request_id: id(3) }).unwrap();
    assert_eq!(
        read_event(&mut stdout).unwrap(),
        Some(Event::Pong { request_id: id(3) })
    );

    // Dropping the parent end of stdin is the normal parent-disconnect path.
    drop(stdin);
    assert!(read_event(&mut stdout).unwrap().is_none());
    let output = child.wait_with_output().unwrap();
    assert!(output.status.success(), "{output:?}");
    assert!(output.stderr.is_empty(), "{:?}", output.stderr);
}

#[test]
fn executable_handles_batch_recordings_and_streaming_previews_with_one_final() {
    thread::spawn(|| {
        thread::sleep(Duration::from_secs(15));
        timeout();
    });
    let mut child = worker()
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut stdin = child.stdin.take().unwrap();
    let mut stdout = BufReader::new(child.stdout.take().unwrap());

    let hello = ClientHello::new("integration").unwrap();
    write_client_hello(&mut stdin, &hello).unwrap();
    let reply = read_worker_hello(&mut stdout).unwrap().unwrap();
    let mut handshake = Handshake::new();
    handshake.offer_client_hello(hello).unwrap();
    assert_eq!(handshake.accept_worker_hello(reply), Ok(1));

    // Batch-only Whisper model: a complete recording split into ordered PCM
    // chunks plus an explicit end marker yields acknowledgements, no previews
    // and exactly one final response.
    write_command(
        &mut stdin,
        &Command::LoadModel {
            request_id: id(1),
            model: ModelSpec::WhisperBase,
            unload_after_minutes: None,
        },
    )
    .unwrap();
    assert_eq!(
        read_event(&mut stdout).unwrap(),
        Some(Event::ModelLoading {
            request_id: id(1),
            model: ModelSpec::WhisperBase,
        })
    );
    assert_eq!(
        read_event(&mut stdout).unwrap(),
        Some(Event::ModelReady {
            request_id: id(1),
            model: ModelSpec::WhisperBase,
            audio: AudioFormat::CANONICAL,
        })
    );
    write_command(
        &mut stdin,
        &Command::BeginAudio {
            request_id: id(2),
            model: ModelSpec::WhisperBase,
            session_id: 12,
            format: AudioFormat::CANONICAL,
            options: RecognitionOptions::default(),
        },
    )
    .unwrap();
    assert_eq!(
        read_event(&mut stdout).unwrap(),
        Some(Event::AudioAccepted {
            request_id: id(2),
            format: AudioFormat::CANONICAL,
        })
    );
    let complete: Vec<i16> = (0..(voxa_speech_protocol::MAX_CHUNK_SAMPLES as usize + 4))
        .map(|index| index as i16)
        .collect();
    for (index, chunk) in complete
        .chunks(voxa_speech_protocol::MAX_CHUNK_SAMPLES as usize)
        .enumerate()
    {
        let sequence = index as u32 + 1;
        write_audio(&mut stdin, id(2), sequence, chunk).unwrap();
        assert_eq!(
            read_event(&mut stdout).unwrap(),
            Some(Event::AudioAck {
                request_id: id(2),
                sequence,
                samples: chunk.len() as u32,
            })
        );
        // Batch-only models never emit previews while audio is streaming;
        // the next event is the acknowledgement read above.
    }
    write_command(
        &mut stdin,
        &Command::EndAudio {
            request_id: id(2),
            last_sequence: 2,
        },
    )
    .unwrap();
    assert_eq!(
        read_event(&mut stdout).unwrap(),
        Some(Event::Final {
            request_id: id(2),
            text: format!(
                "mock transcript: {} samples",
                voxa_speech_protocol::MAX_CHUNK_SAMPLES as usize + 4
            ),
            model: ModelSpec::WhisperBase,
            language: LanguageHint::auto(),
            duration_ms: (voxa_speech_protocol::MAX_CHUNK_SAMPLES as usize + 4) as u64 * 1_000
                / 16_000,
            finalization_ms: 0,
        })
    );
    // No extra response for the completed recording.
    write_command(&mut stdin, &Command::Ping { request_id: id(3) }).unwrap();
    assert_eq!(
        read_event(&mut stdout).unwrap(),
        Some(Event::Pong { request_id: id(3) })
    );

    // Streaming model: previews arrive in order and exactly one final follows
    // the explicit end marker.
    write_command(
        &mut stdin,
        &Command::LoadModel {
            request_id: id(4),
            model: parakeet(),
            unload_after_minutes: None,
        },
    )
    .unwrap();
    assert_eq!(
        read_event(&mut stdout).unwrap(),
        Some(Event::ModelLoading {
            request_id: id(4),
            model: parakeet(),
        })
    );
    assert_eq!(
        read_event(&mut stdout).unwrap(),
        Some(Event::ModelReady {
            request_id: id(4),
            model: parakeet(),
            audio: AudioFormat::CANONICAL,
        })
    );
    write_command(
        &mut stdin,
        &Command::BeginAudio {
            request_id: id(5),
            model: parakeet(),
            session_id: 13,
            format: AudioFormat::CANONICAL,
            options: RecognitionOptions {
                live_preview: true,
                ..RecognitionOptions::default()
            },
        },
    )
    .unwrap();
    assert_eq!(
        read_event(&mut stdout).unwrap(),
        Some(Event::AudioAccepted {
            request_id: id(5),
            format: AudioFormat::CANONICAL,
        })
    );
    let mut preview_sequences = Vec::new();
    for sequence in 1..=3u32 {
        write_audio(&mut stdin, id(5), sequence, &[0; 80]).unwrap();
        assert_eq!(
            read_event(&mut stdout).unwrap(),
            Some(Event::AudioAck {
                request_id: id(5),
                sequence,
                samples: 80,
            })
        );
        match read_event(&mut stdout).unwrap() {
            Some(Event::Partial {
                request_id,
                sequence,
                ..
            }) => {
                assert_eq!(request_id, id(5));
                preview_sequences.push(sequence);
            }
            other => panic!("expected ordered partial preview, got {other:?}"),
        }
    }
    assert_eq!(preview_sequences, [1, 2, 3]);
    write_command(
        &mut stdin,
        &Command::EndAudio {
            request_id: id(5),
            last_sequence: 3,
        },
    )
    .unwrap();
    assert_eq!(
        read_event(&mut stdout).unwrap(),
        Some(Event::Final {
            request_id: id(5),
            text: "mock transcript: 240 samples".into(),
            model: parakeet(),
            language: LanguageHint::auto(),
            duration_ms: 15,
            finalization_ms: 0,
        })
    );
    write_command(&mut stdin, &Command::Ping { request_id: id(6) }).unwrap();
    assert_eq!(
        read_event(&mut stdout).unwrap(),
        Some(Event::Pong { request_id: id(6) })
    );

    // Repeating the end marker for a completed recording is harmless and must
    // never emit a second final.
    write_command(
        &mut stdin,
        &Command::EndAudio {
            request_id: id(5),
            last_sequence: 3,
        },
    )
    .unwrap();
    write_command(&mut stdin, &Command::Ping { request_id: id(7) }).unwrap();
    assert_eq!(
        read_event(&mut stdout).unwrap(),
        Some(Event::Pong { request_id: id(7) })
    );

    drop(stdin);
    assert!(read_event(&mut stdout).unwrap().is_none());
    let output = child.wait_with_output().unwrap();
    assert!(output.status.success(), "{output:?}");
    assert!(output.stderr.is_empty(), "{:?}", output.stderr);
}

#[test]
fn executable_exits_cleanly_on_empty_parent_disconnect() {
    thread::spawn(|| {
        thread::sleep(Duration::from_secs(15));
        timeout();
    });
    let child = worker()
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let output = child.wait_with_output().unwrap();
    assert!(output.status.success(), "{output:?}");
    assert!(output.stdout.is_empty());
    assert!(output.stderr.is_empty());
}

#[test]
fn executable_reports_malformed_frames_without_leaking_payload() {
    thread::spawn(|| {
        thread::sleep(Duration::from_secs(15));
        timeout();
    });
    let mut child = worker()
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut stdin = child.stdin.take().unwrap();
    let mut stdout = BufReader::new(child.stdout.take().unwrap());
    write_client_hello(&mut stdin, &ClientHello::new("integration").unwrap()).unwrap();
    let _ = read_worker_hello(&mut stdout).unwrap().unwrap();
    // A control frame with a private marker but invalid JSON.
    stdin.write_all(&[1, 6, 0, 0, 0]).unwrap();
    stdin.write_all(b"secret").unwrap();
    stdin.flush().unwrap();
    drop(stdin);
    let output = child.wait_with_output().unwrap();
    assert_eq!(output.status.code(), Some(1), "{output:?}");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(stderr, "voxa-speech: malformed speech protocol message\n");
    assert!(!stderr.contains("secret"), "{stderr:?}");
}

#[test]
fn executable_version_and_unsupported_arguments_do_not_open_protocol() {
    thread::spawn(|| {
        thread::sleep(Duration::from_secs(15));
        timeout();
    });
    let version = worker().arg("--version").output().unwrap();
    assert!(version.status.success());
    assert_eq!(
        String::from_utf8(version.stdout).unwrap(),
        format!("voxa-speech {}\n", env!("CARGO_PKG_VERSION"))
    );
    assert!(version.stderr.is_empty());

    for args in [vec!["--protocol"], vec!["--version", "extra"]] {
        let output = worker().args(&args).output().unwrap();
        assert_eq!(output.status.code(), Some(2), "{args:?}");
        assert!(output.stdout.is_empty());
        assert_eq!(
            String::from_utf8(output.stderr).unwrap(),
            "voxa-speech: unsupported invocation\nusage: voxa-speech [--version]\n"
        );
    }
}

#[test]
fn executable_rejects_truncated_and_invalid_frames_with_safe_diagnostics() {
    thread::spawn(|| {
        thread::sleep(Duration::from_secs(15));
        timeout();
    });
    let cases: &[(&str, &[u8])] = &[
        ("unknown frame kind", &[0]),
        ("truncated frame header", &[1]),
        ("oversized control length", &[1, 0xff, 0xff, 0xff, 0xff]),
        ("truncated PCM metadata", &[2, 14, 0, 0, 0, 1]),
        (
            "zero request id in audio frame",
            &[
                2, 16, 0, 0, 0, // PCM header, 16-byte payload
                0, 0, 0, 0, 0, 0, 0, 0, // reserved request ID 0
                1, 0, 0, 0, // sequence 1
                7, 0, 0, 0, // one sample
            ],
        ),
    ];
    for (name, bytes) in cases {
        let (child, mut stdin, mut stdout) = handshaken_worker();
        stdin.write_all(bytes).unwrap();
        stdin.flush().unwrap();
        drop(stdin);
        let output = child.wait_with_output().unwrap();
        assert_eq!(output.status.code(), Some(1), "{name}: {output:?}");
        assert_eq!(read_event(&mut stdout).unwrap(), None, "{name}");
        let stderr = String::from_utf8(output.stderr).unwrap();
        assert!(stderr.starts_with("voxa-speech: "), "{name}: {stderr:?}");
        assert!(!stderr.contains("secret"), "{name}: {stderr:?}");
    }
}

#[test]
fn executable_rejects_incompatible_handshake_without_worker_hello() {
    thread::spawn(|| {
        thread::sleep(Duration::from_secs(15));
        timeout();
    });
    let mut child = worker()
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut stdin = child.stdin.take().unwrap();
    let mut stdout = BufReader::new(child.stdout.take().unwrap());
    let future = ClientHello {
        protocol_version: 2,
        max_supported: 2,
        client_version: "future".into(),
    };
    write_client_hello(&mut stdin, &future).unwrap();
    assert!(read_worker_hello(&mut stdout).unwrap().is_none());
    drop(stdin);
    let output = child.wait_with_output().unwrap();
    assert_eq!(output.status.code(), Some(1), "{output:?}");
    assert_eq!(
        String::from_utf8(output.stderr).unwrap(),
        "voxa-speech: incompatible speech protocol version. Peer offered 2. The supported version range is 1..=1\n"
    );
}

#[cfg(unix)]
#[test]
fn executable_times_out_paused_worker_and_discards_late_events() {
    thread::spawn(|| {
        thread::sleep(Duration::from_secs(15));
        timeout();
    });
    let mut child = worker()
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let pid = child.id();
    let stdin = child.stdin.take().unwrap();
    let stdout = child.stdout.take().unwrap();
    let client = SpeechClient::connect(
        PipeWriter::new(stdin),
        PipeReader::new(stdout),
        "integration",
    )
    .unwrap();
    let ready = client
        .load_model(parakeet(), Some(5))
        .unwrap()
        .wait_timeout(Duration::from_secs(5))
        .unwrap();
    assert!(matches!(ready, Event::ModelReady { .. }));

    let stopped = Process::new("/bin/kill")
        .args(["-STOP", &pid.to_string()])
        .status()
        .unwrap();
    assert!(stopped.success());
    wait_until_stopped(pid);

    let mut slow = client
        .begin_audio(parakeet(), 7, RecognitionOptions::default())
        .unwrap();
    let slow_id = slow.request_id();
    assert_eq!(
        slow.wait_accepted_timeout(Duration::from_millis(100)),
        Err(ClientError::Timeout)
    );
    let resumed = Process::new("/bin/kill")
        .args(["-CONT", &pid.to_string()])
        .status()
        .unwrap();
    assert!(resumed.success());

    // The worker processes the cancelled request before this ping. Its late
    // `audio_accepted` and `cancelled` replies are retained only as unmatched
    // diagnostics and cannot satisfy another request.
    let pong = client
        .ping()
        .unwrap()
        .wait_timeout(Duration::from_secs(5))
        .unwrap();
    assert!(matches!(pong, Event::Pong { .. }));
    let unmatched = client.take_unmatched_events();
    assert!(unmatched.iter().any(
        |event| matches!(event, Event::AudioAccepted { request_id, .. } if *request_id == slow_id)
    ));
    assert!(
        unmatched.iter().any(
            |event| matches!(event, Event::Cancelled { request_id } if *request_id == slow_id)
        )
    );
    assert!(
        !unmatched
            .iter()
            .any(|event| matches!(event, Event::Final { .. }))
    );

    let mut next = client
        .begin_audio(parakeet(), 8, RecognitionOptions::default())
        .unwrap();
    assert!(next.request_id() > slow_id);
    next.wait_accepted_timeout(Duration::from_secs(5)).unwrap();
    next.send_audio(&[0; 160]).unwrap();
    next.end_audio().unwrap();
    assert!(matches!(
        next.wait_terminal_timeout(Duration::from_secs(5)).unwrap(),
        Event::Final { ref text, .. } if text == "mock transcript: 160 samples"
    ));

    drop(slow);
    client.close();
    drop(client);
    let output = child.wait_with_output().unwrap();
    assert!(output.status.success(), "{output:?}");
    assert!(output.stderr.is_empty(), "{:?}", output.stderr);
}
