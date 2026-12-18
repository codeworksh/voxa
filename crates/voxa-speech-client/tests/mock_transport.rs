use std::{
    io,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
        mpsc,
    },
    time::Duration,
};
use voxa_speech_client::{
    ClientError, CommandWriter, EventReader, RequestIdSource, SpeechClient, TransportError,
};
use voxa_speech_protocol::{
    AudioFormat as ProtocolAudioFormat, Command, Event, LanguageHint, ModelSpec, ProtocolError,
    RecognitionOptions, RequestId, ShutdownReason, TerminalError,
    WorkerHello as ProtocolWorkerHello,
};

#[derive(Debug, Clone, PartialEq, Eq)]
enum Wire {
    Hello,
    Command(Command),
    Audio {
        request_id: RequestId,
        sequence: u32,
        samples: Vec<i16>,
    },
}

struct MockWriter {
    wire: mpsc::Sender<Wire>,
}

impl CommandWriter for MockWriter {
    fn write_client_hello(
        &mut self,
        _: &voxa_speech_protocol::ClientHello,
    ) -> Result<(), TransportError> {
        self.wire
            .send(Wire::Hello)
            .map_err(|_| TransportError::Disconnected)
    }

    fn write_command(&mut self, command: &Command) -> Result<(), TransportError> {
        self.wire
            .send(Wire::Command(command.clone()))
            .map_err(|_| TransportError::Disconnected)
    }

    fn write_audio(
        &mut self,
        request_id: RequestId,
        sequence: u32,
        samples: &[i16],
    ) -> Result<(), TransportError> {
        self.wire
            .send(Wire::Audio {
                request_id,
                sequence,
                samples: samples.to_vec(),
            })
            .map_err(|_| TransportError::Disconnected)
    }
}

enum ReadStep {
    Event(Event),
    End,
    Error(TransportError),
}

struct MockReader {
    hello: Option<Result<ProtocolWorkerHello, TransportError>>,
    events: mpsc::Receiver<ReadStep>,
}

impl EventReader for MockReader {
    fn read_worker_hello(&mut self) -> Result<Option<ProtocolWorkerHello>, TransportError> {
        match self.hello.take() {
            Some(Ok(hello)) => Ok(Some(hello)),
            Some(Err(error)) => Err(error),
            None => Ok(None),
        }
    }

    fn read_event(&mut self) -> Result<Option<Event>, TransportError> {
        match self.events.recv() {
            Ok(ReadStep::Event(event)) => Ok(Some(event)),
            Ok(ReadStep::End) | Err(_) => Ok(None),
            Ok(ReadStep::Error(error)) => Err(error),
        }
    }
}

struct Mock {
    client: SpeechClient,
    wire: mpsc::Receiver<Wire>,
    events: mpsc::Sender<ReadStep>,
}

fn mock() -> Mock {
    let (wire_tx, wire_rx) = mpsc::channel();
    let (events_tx, events_rx) = mpsc::channel();
    let ids = RequestIdSource::new();
    let client = SpeechClient::connect_with_ids(
        MockWriter { wire: wire_tx },
        MockReader {
            hello: Some(Ok(ProtocolWorkerHello::current("test").unwrap())),
            events: events_rx,
        },
        "test",
        ids.clone(),
    )
    .unwrap();
    Mock {
        client,
        wire: wire_rx,
        events: events_tx,
    }
}

fn parakeet() -> ModelSpec {
    ModelSpec::ParakeetUnifiedEnglish
}

fn ping_id(command: Command) -> RequestId {
    command.request_id()
}

#[test]
fn concurrent_requests_are_matched_by_id_even_out_of_order() {
    let mock = mock();
    assert_eq!(
        mock.wire.recv_timeout(Duration::from_secs(1)).unwrap(),
        Wire::Hello
    );

    let load = mock.client.load_model(parakeet(), None).unwrap();
    let ping = mock.client.ping().unwrap();
    let unload = mock.client.unload_model().unwrap();
    let load_id = load.request_id();
    let ping_id_value = ping.request_id();
    let unload_id = unload.request_id();
    assert_ne!(load_id, ping_id_value);
    assert_ne!(ping_id_value, unload_id);

    // Drain and verify the commands are written in call order.
    for expected in [
        Command::LoadModel {
            request_id: load_id,
            model: parakeet(),
            unload_after_minutes: None,
        },
        Command::Ping {
            request_id: ping_id_value,
        },
        Command::UnloadModel {
            request_id: unload_id,
        },
    ] {
        assert_eq!(
            mock.wire.recv_timeout(Duration::from_secs(1)).unwrap(),
            Wire::Command(expected)
        );
    }

    // Respond to the newest request first, then the oldest.
    mock.events
        .send(ReadStep::Event(Event::ModelUnloaded {
            request_id: unload_id,
        }))
        .unwrap();
    mock.events
        .send(ReadStep::Event(Event::Pong {
            request_id: ping_id_value,
        }))
        .unwrap();
    mock.events
        .send(ReadStep::Event(Event::ModelLoading {
            request_id: load_id,
            model: parakeet(),
        }))
        .unwrap();
    mock.events
        .send(ReadStep::Event(Event::ModelReady {
            request_id: load_id,
            model: parakeet(),
            audio: ProtocolAudioFormat::CANONICAL,
        }))
        .unwrap();

    assert_eq!(
        unload.wait_timeout(Duration::from_secs(1)).unwrap(),
        Event::ModelUnloaded {
            request_id: unload_id
        }
    );
    assert_eq!(
        ping.wait_timeout(Duration::from_secs(1)).unwrap(),
        Event::Pong {
            request_id: ping_id_value
        }
    );
    assert_eq!(
        load.wait_timeout(Duration::from_secs(1)).unwrap(),
        Event::ModelReady {
            request_id: load_id,
            model: parakeet(),
            audio: ProtocolAudioFormat::CANONICAL,
        }
    );
    assert!(mock.client.take_unmatched_events().is_empty());
    assert!(mock.client.restore_target().is_none());
}

#[test]
fn streaming_audio_surfaces_ack_preview_and_final() {
    let mock = mock();
    let _ = mock.wire.recv_timeout(Duration::from_secs(1)).unwrap();
    let mut audio = mock
        .client
        .begin_audio(
            parakeet(),
            7,
            RecognitionOptions {
                live_preview: true,
                language: LanguageHint::new("en").unwrap(),
                vocabulary: vec!["Voxa".into()],
            },
        )
        .unwrap();
    let id = audio.request_id();
    assert_eq!(
        mock.wire.recv_timeout(Duration::from_secs(1)).unwrap(),
        Wire::Command(Command::BeginAudio {
            request_id: id,
            model: parakeet(),
            session_id: 7,
            format: ProtocolAudioFormat::CANONICAL,
            options: RecognitionOptions {
                live_preview: true,
                language: LanguageHint::new("en").unwrap(),
                vocabulary: vec!["Voxa".into()],
            },
        })
    );
    mock.events
        .send(ReadStep::Event(Event::AudioAccepted {
            request_id: id,
            format: ProtocolAudioFormat::CANONICAL,
        }))
        .unwrap();
    assert_eq!(
        audio.wait_accepted().unwrap(),
        ProtocolAudioFormat::CANONICAL
    );
    assert_eq!(audio.send_audio(&[1, 2, 3]).unwrap(), 1);
    assert_eq!(
        mock.wire.recv_timeout(Duration::from_secs(1)).unwrap(),
        Wire::Audio {
            request_id: id,
            sequence: 1,
            samples: vec![1, 2, 3],
        }
    );
    assert_eq!(audio.send_audio(&[4, 5]).unwrap(), 2);
    assert_eq!(
        mock.wire.recv_timeout(Duration::from_secs(1)).unwrap(),
        Wire::Audio {
            request_id: id,
            sequence: 2,
            samples: vec![4, 5],
        }
    );
    audio.end_audio().unwrap();
    assert_eq!(
        mock.wire.recv_timeout(Duration::from_secs(1)).unwrap(),
        Wire::Command(Command::EndAudio {
            request_id: id,
            last_sequence: 2,
        })
    );
    for event in [
        Event::AudioAck {
            request_id: id,
            sequence: 1,
            samples: 3,
        },
        Event::Partial {
            request_id: id,
            sequence: 1,
            text: "synthetic preview".into(),
        },
        Event::Final {
            request_id: id,
            text: "synthetic transcript".into(),
            model: parakeet(),
            language: LanguageHint::new("en").unwrap(),
            duration_ms: 10,
            finalization_ms: 2,
        },
    ] {
        mock.events.send(ReadStep::Event(event)).unwrap();
    }
    assert_eq!(
        audio.recv_timeout(Duration::from_secs(1)).unwrap(),
        Event::AudioAck {
            request_id: id,
            sequence: 1,
            samples: 3
        }
    );
    assert!(matches!(
        audio.recv_timeout(Duration::from_secs(1)).unwrap(),
        Event::Partial { .. }
    ));
    assert!(matches!(
        audio.wait_terminal_timeout(Duration::from_secs(1)).unwrap(),
        Event::Final { .. }
    ));
}

#[test]
fn unknown_and_late_ids_are_isolated_from_pending_requests() {
    let mock = mock();
    let _ = mock.wire.recv_timeout(Duration::from_secs(1)).unwrap();
    let first = mock.client.ping().unwrap();
    let second = mock.client.ping().unwrap();
    let first_id = first.request_id();
    let second_id = second.request_id();

    let unknown = RequestId::new(999).unwrap();
    mock.events
        .send(ReadStep::Event(Event::Pong {
            request_id: unknown,
        }))
        .unwrap();
    // A late reply for the first request after it was dropped must not reach
    // the second request or fail the connection.
    drop(first);
    mock.events
        .send(ReadStep::Event(Event::Pong {
            request_id: first_id,
        }))
        .unwrap();
    mock.events
        .send(ReadStep::Event(Event::Pong {
            request_id: second_id,
        }))
        .unwrap();

    assert_eq!(
        second.wait_timeout(Duration::from_secs(1)).unwrap(),
        Event::Pong {
            request_id: second_id
        }
    );
    let unmatched = mock.client.take_unmatched_events();
    assert_eq!(unmatched.len(), 2);
    assert!(unmatched.contains(&Event::Pong {
        request_id: unknown
    }));
    assert!(unmatched.contains(&Event::Pong {
        request_id: first_id
    }));
    assert!(mock.client.take_unmatched_events().is_empty());
}

#[test]
fn disconnection_while_waiting_fails_every_pending_call_with_typed_error() {
    let mock = mock();
    let _ = mock.wire.recv_timeout(Duration::from_secs(1)).unwrap();
    let load = mock.client.load_model(parakeet(), None).unwrap();
    let ping = mock.client.ping().unwrap();
    mock.events.send(ReadStep::End).unwrap();

    assert_eq!(
        load.wait_timeout(Duration::from_secs(1)),
        Err(ClientError::Disconnected)
    );
    assert_eq!(
        ping.wait_timeout(Duration::from_secs(1)),
        Err(ClientError::Disconnected)
    );
    assert_eq!(mock.client.closed_error(), Some(ClientError::Disconnected));
    assert!(mock.client.is_disconnected());
    assert_eq!(mock.client.ping().err(), Some(ClientError::Disconnected));
}

#[test]
fn malformed_transport_error_and_worker_shutdown_are_distinct_failures() {
    let first = mock();
    let _ = first.wire.recv_timeout(Duration::from_secs(1)).unwrap();
    let ping = first.client.ping().unwrap();
    first
        .events
        .send(ReadStep::Error(TransportError::InvalidData))
        .unwrap();
    assert_eq!(
        ping.wait_timeout(Duration::from_secs(1)),
        Err(ClientError::Transport(TransportError::InvalidData))
    );

    let second = mock();
    let _ = second.wire.recv_timeout(Duration::from_secs(1)).unwrap();
    let ping = second.client.ping().unwrap();
    second
        .events
        .send(ReadStep::Event(Event::WorkerShutdown {
            reason: ShutdownReason::Requested,
        }))
        .unwrap();
    assert_eq!(
        ping.wait_timeout(Duration::from_secs(1)),
        Err(ClientError::WorkerShutdown {
            reason: ShutdownReason::Requested
        })
    );
    assert_eq!(
        second.client.closed_error(),
        Some(ClientError::WorkerShutdown {
            reason: ShutdownReason::Requested
        })
    );
}

#[test]
fn worker_terminal_error_and_cancellation_are_typed() {
    let mock = mock();
    let _ = mock.wire.recv_timeout(Duration::from_secs(1)).unwrap();
    let load = mock.client.load_model(parakeet(), None).unwrap();
    let id = load.request_id();
    mock.events
        .send(ReadStep::Event(Event::Error {
            request_id: id,
            error: TerminalError::ModelUnavailable,
        }))
        .unwrap();
    assert_eq!(
        load.wait_timeout(Duration::from_secs(1)).unwrap(),
        Event::Error {
            request_id: id,
            error: TerminalError::ModelUnavailable
        }
    );

    let mut audio = mock
        .client
        .begin_audio(parakeet(), 1, RecognitionOptions::default())
        .unwrap();
    let audio_id = audio.request_id();
    mock.events
        .send(ReadStep::Event(Event::AudioAccepted {
            request_id: audio_id,
            format: ProtocolAudioFormat::CANONICAL,
        }))
        .unwrap();
    audio.wait_accepted().unwrap();
    mock.events
        .send(ReadStep::Event(Event::Cancelled {
            request_id: audio_id,
        }))
        .unwrap();
    assert_eq!(
        audio.recv_timeout(Duration::from_secs(1)).unwrap(),
        Event::Cancelled {
            request_id: audio_id
        }
    );
}

#[test]
fn handshake_mismatch_and_eof_before_hello_are_reported_without_commands() {
    let (wire_tx, wire_rx) = mpsc::channel();
    let (_events_tx, events_rx) = mpsc::channel();
    let future = ProtocolWorkerHello {
        protocol_version: 2,
        min_supported: 2,
        max_supported: 2,
        worker_version: "future".into(),
    };
    let error = SpeechClient::connect(
        MockWriter { wire: wire_tx },
        MockReader {
            hello: Some(Ok(future)),
            events: events_rx,
        },
        "test",
    )
    .err()
    .unwrap();
    assert!(matches!(
        error,
        ClientError::Handshake(ProtocolError::UnsupportedVersion { .. })
    ));
    assert!(error.to_string().contains("offered 2"));
    assert_eq!(
        wire_rx.recv_timeout(Duration::from_secs(1)).unwrap(),
        Wire::Hello
    );
    assert!(wire_rx.recv_timeout(Duration::from_millis(20)).is_err());

    let (wire_tx, wire_rx) = mpsc::channel();
    let (_events_tx, events_rx) = mpsc::channel();
    let error = SpeechClient::connect(
        MockWriter { wire: wire_tx },
        MockReader {
            hello: None,
            events: events_rx,
        },
        "test",
    )
    .err()
    .unwrap();
    assert_eq!(error, ClientError::Disconnected);
    assert_eq!(
        wire_rx.recv_timeout(Duration::from_secs(1)).unwrap(),
        Wire::Hello
    );
}

#[test]
fn shared_allocator_never_reuses_ids_across_reconnects() {
    let ids = RequestIdSource::new();
    let first_id = {
        let (wire_tx, wire_rx) = mpsc::channel();
        let (_events_tx, events_rx) = mpsc::channel();
        let client = SpeechClient::connect_with_ids(
            MockWriter { wire: wire_tx },
            MockReader {
                hello: Some(Ok(ProtocolWorkerHello::current("test").unwrap())),
                events: events_rx,
            },
            "test",
            ids.clone(),
        )
        .unwrap();
        let request = client.ping().unwrap();
        let id = request.request_id();
        assert_eq!(
            wire_rx.recv_timeout(Duration::from_secs(1)).unwrap(),
            Wire::Hello
        );
        assert_eq!(
            ping_id(
                match wire_rx.recv_timeout(Duration::from_secs(1)).unwrap() {
                    Wire::Command(command) => command,
                    other => panic!("unexpected wire frame: {other:?}"),
                }
            ),
            id
        );
        id
    };
    let (wire_tx, wire_rx) = mpsc::channel();
    let (_events_tx, events_rx) = mpsc::channel();
    let client = SpeechClient::connect_with_ids(
        MockWriter { wire: wire_tx },
        MockReader {
            hello: Some(Ok(ProtocolWorkerHello::current("test").unwrap())),
            events: events_rx,
        },
        "test",
        ids,
    )
    .unwrap();
    let second = client.ping().unwrap();
    assert!(second.request_id() > first_id);
    let _ = wire_rx.recv_timeout(Duration::from_secs(1)).unwrap();
    assert_eq!(
        ping_id(
            match wire_rx.recv_timeout(Duration::from_secs(1)).unwrap() {
                Wire::Command(command) => command,
                other => panic!("unexpected wire frame: {other:?}"),
            }
        ),
        second.request_id()
    );
}

#[test]
fn timeout_and_drop_abandon_requests_and_discard_late_replies() {
    let mock = mock();
    let _ = mock.wire.recv_timeout(Duration::from_secs(1)).unwrap();
    let request = mock.client.ping().unwrap();
    let id = request.request_id();
    assert_eq!(
        request.wait_timeout(Duration::from_millis(10)),
        Err(ClientError::Timeout)
    );
    mock.events
        .send(ReadStep::Event(Event::Pong { request_id: id }))
        .unwrap();
    let second = mock.client.ping().unwrap();
    let second_id = second.request_id();
    mock.events
        .send(ReadStep::Event(Event::Pong {
            request_id: second_id,
        }))
        .unwrap();
    assert_eq!(
        second.wait_timeout(Duration::from_secs(1)).unwrap(),
        Event::Pong {
            request_id: second_id
        }
    );
    assert!(
        mock.client
            .take_unmatched_events()
            .contains(&Event::Pong { request_id: id })
    );
}

#[test]
fn failed_write_closes_connection_for_all_callers() {
    struct FailingWriter;
    impl CommandWriter for FailingWriter {
        fn write_client_hello(
            &mut self,
            _: &voxa_speech_protocol::ClientHello,
        ) -> Result<(), TransportError> {
            Ok(())
        }
        fn write_command(&mut self, _: &Command) -> Result<(), TransportError> {
            Err(TransportError::Disconnected)
        }
        fn write_audio(&mut self, _: RequestId, _: u32, _: &[i16]) -> Result<(), TransportError> {
            Err(TransportError::Disconnected)
        }
    }
    let (_events_tx, events_rx) = mpsc::channel();
    let client = SpeechClient::connect(
        FailingWriter,
        MockReader {
            hello: Some(Ok(ProtocolWorkerHello::current("test").unwrap())),
            events: events_rx,
        },
        "test",
    )
    .unwrap();
    assert_eq!(client.ping().err(), Some(ClientError::Disconnected));
    assert!(client.is_disconnected());
    assert_eq!(client.ping().err(), Some(ClientError::Disconnected));
}

#[test]
fn cancelling_writes_cancel_for_the_same_request_id() {
    let mock = mock();
    let _ = mock.wire.recv_timeout(Duration::from_secs(1)).unwrap();
    let mut audio = mock
        .client
        .begin_audio(parakeet(), 4, RecognitionOptions::default())
        .unwrap();
    let id = audio.request_id();
    let _ = mock.wire.recv_timeout(Duration::from_secs(1)).unwrap();
    mock.client.cancel(id).unwrap();
    assert_eq!(
        mock.wire.recv_timeout(Duration::from_secs(1)).unwrap(),
        Wire::Command(Command::Cancel { request_id: id })
    );
    mock.events
        .send(ReadStep::Event(Event::AudioAccepted {
            request_id: id,
            format: ProtocolAudioFormat::CANONICAL,
        }))
        .unwrap();
    audio.wait_accepted().unwrap();
    mock.events
        .send(ReadStep::Event(Event::Cancelled { request_id: id }))
        .unwrap();
    assert_eq!(
        audio.wait_terminal_timeout(Duration::from_secs(1)).unwrap(),
        Event::Cancelled { request_id: id }
    );
}

#[test]
fn close_drops_shared_writer_and_fails_pending_clones() {
    let mock = mock();
    let _ = mock.wire.recv_timeout(Duration::from_secs(1)).unwrap();
    let clone = mock.client.clone();
    let pending = mock.client.ping().unwrap();
    let pending_id = pending.request_id();
    // The ping was written before close; consume it from the mock writer.
    assert_eq!(
        mock.wire.recv_timeout(Duration::from_secs(1)).unwrap(),
        Wire::Command(Command::Ping {
            request_id: pending_id
        })
    );
    mock.client.close();
    assert!(mock.client.is_disconnected());
    assert_eq!(
        pending.wait_timeout(Duration::from_secs(1)),
        Err(ClientError::Disconnected)
    );
    assert_eq!(clone.ping().err(), Some(ClientError::Disconnected));
    // Closing is idempotent and no new command reaches the wire.
    mock.client.close();
    assert!(mock.wire.recv_timeout(Duration::from_millis(20)).is_err());
}

#[test]
fn complete_recording_is_sent_as_ordered_bounded_chunks_with_explicit_end() {
    use voxa_speech_protocol::MAX_CHUNK_SAMPLES;

    let mock = mock();
    let _ = mock.wire.recv_timeout(Duration::from_secs(1)).unwrap();
    let mut audio = mock
        .client
        .begin_audio(parakeet(), 11, RecognitionOptions::default())
        .unwrap();
    let id = audio.request_id();
    assert_eq!(
        mock.wire.recv_timeout(Duration::from_secs(1)).unwrap(),
        Wire::Command(Command::BeginAudio {
            request_id: id,
            model: parakeet(),
            session_id: 11,
            format: ProtocolAudioFormat::CANONICAL,
            options: RecognitionOptions::default(),
        })
    );
    mock.events
        .send(ReadStep::Event(Event::AudioAccepted {
            request_id: id,
            format: ProtocolAudioFormat::CANONICAL,
        }))
        .unwrap();
    audio.wait_accepted().unwrap();

    let samples = vec![7i16; MAX_CHUNK_SAMPLES as usize + 3];
    assert_eq!(audio.finish_recording(&samples).unwrap(), 2);
    assert_eq!(
        mock.wire.recv_timeout(Duration::from_secs(1)).unwrap(),
        Wire::Audio {
            request_id: id,
            sequence: 1,
            samples: vec![7; MAX_CHUNK_SAMPLES as usize],
        }
    );
    assert_eq!(
        mock.wire.recv_timeout(Duration::from_secs(1)).unwrap(),
        Wire::Audio {
            request_id: id,
            sequence: 2,
            samples: vec![7; 3],
        }
    );
    assert_eq!(
        mock.wire.recv_timeout(Duration::from_secs(1)).unwrap(),
        Wire::Command(Command::EndAudio {
            request_id: id,
            last_sequence: 2,
        })
    );
    // The explicit end marker is required and cannot be sent twice.
    assert_eq!(audio.end_audio(), Err(ClientError::RequestFinished));
    assert_eq!(audio.send_audio(&[1]), Err(ClientError::RequestFinished));

    mock.events
        .send(ReadStep::Event(Event::Final {
            request_id: id,
            text: "synthetic complete recording".into(),
            model: parakeet(),
            language: LanguageHint::auto(),
            duration_ms: 100,
            finalization_ms: 1,
        }))
        .unwrap();
    assert!(matches!(
        audio.recv_timeout(Duration::from_secs(1)).unwrap(),
        Event::Final { .. }
    ));
    // A terminal event ends the request; no second final can be consumed.
    assert_eq!(audio.recv(), Err(ClientError::RequestFinished));
}

#[test]
fn transcribe_recording_runs_batch_request_without_partial_events() {
    let Mock {
        client,
        wire,
        events,
    } = mock();
    let _ = wire.recv_timeout(Duration::from_secs(1)).unwrap();

    let server = std::thread::spawn(move || {
        let Wire::Command(Command::BeginAudio {
            request_id,
            model,
            session_id,
            format,
            options,
        }) = wire.recv_timeout(Duration::from_secs(1)).unwrap()
        else {
            panic!("expected begin_audio");
        };
        assert_eq!(model, parakeet());
        assert_eq!(session_id, 23);
        assert_eq!(format, ProtocolAudioFormat::CANONICAL);
        assert!(!options.live_preview);
        events
            .send(ReadStep::Event(Event::AudioAccepted {
                request_id,
                format: ProtocolAudioFormat::CANONICAL,
            }))
            .unwrap();

        let mut next_sequence = 1;
        loop {
            match wire.recv_timeout(Duration::from_secs(1)).unwrap() {
                Wire::Audio {
                    request_id: id,
                    sequence,
                    samples,
                } => {
                    assert_eq!(id, request_id);
                    assert_eq!(sequence, next_sequence);
                    assert!(!samples.is_empty());
                    events
                        .send(ReadStep::Event(Event::AudioAck {
                            request_id,
                            sequence,
                            samples: samples.len() as u32,
                        }))
                        .unwrap();
                    next_sequence += 1;
                }
                Wire::Command(Command::EndAudio {
                    request_id: id,
                    last_sequence,
                }) => {
                    assert_eq!(id, request_id);
                    assert_eq!(last_sequence, next_sequence - 1);
                    events
                        .send(ReadStep::Event(Event::Final {
                            request_id,
                            text: "synthetic transcript".into(),
                            model,
                            language: LanguageHint::auto(),
                            duration_ms: 10,
                            finalization_ms: 1,
                        }))
                        .unwrap();
                    break;
                }
                other => panic!("unexpected wire frame: {other:?}"),
            }
        }
    });

    let event = client
        .transcribe_recording(
            parakeet(),
            23,
            RecognitionOptions::default(),
            &vec![3; voxa_speech_protocol::MAX_CHUNK_SAMPLES as usize + 1],
        )
        .unwrap();
    assert!(matches!(event, Event::Final { ref text, .. } if text == "synthetic transcript"));
    server.join().unwrap();
}

#[test]
fn previews_must_be_strictly_increasing_and_terminal_events_are_single() {
    let mock = mock();
    let _ = mock.wire.recv_timeout(Duration::from_secs(1)).unwrap();
    let mut audio = mock
        .client
        .begin_audio(parakeet(), 31, RecognitionOptions::default())
        .unwrap();
    let id = audio.request_id();
    let _ = mock.wire.recv_timeout(Duration::from_secs(1)).unwrap();
    mock.events
        .send(ReadStep::Event(Event::AudioAccepted {
            request_id: id,
            format: ProtocolAudioFormat::CANONICAL,
        }))
        .unwrap();
    audio.wait_accepted().unwrap();
    for sequence in [1, 3, 3] {
        mock.events
            .send(ReadStep::Event(Event::Partial {
                request_id: id,
                sequence,
                text: "synthetic preview".into(),
            }))
            .unwrap();
    }
    assert!(matches!(
        audio.recv_timeout(Duration::from_secs(1)).unwrap(),
        Event::Partial { sequence: 1, .. }
    ));
    assert!(matches!(
        audio.recv_timeout(Duration::from_secs(1)).unwrap(),
        Event::Partial { sequence: 3, .. }
    ));
    assert_eq!(
        audio.recv_timeout(Duration::from_secs(1)),
        Err(ClientError::Protocol(ProtocolError::InvalidPreviewSequence))
    );
}

#[test]
fn blank_recording_still_requires_explicit_end_marker() {
    let mock = mock();
    let _ = mock.wire.recv_timeout(Duration::from_secs(1)).unwrap();
    let mut audio = mock
        .client
        .begin_audio(parakeet(), 41, RecognitionOptions::default())
        .unwrap();
    let id = audio.request_id();
    let _ = mock.wire.recv_timeout(Duration::from_secs(1)).unwrap();
    mock.events
        .send(ReadStep::Event(Event::AudioAccepted {
            request_id: id,
            format: ProtocolAudioFormat::CANONICAL,
        }))
        .unwrap();
    audio.wait_accepted().unwrap();
    assert_eq!(audio.finish_recording(&[]).unwrap(), 0);
    assert_eq!(
        mock.wire.recv_timeout(Duration::from_secs(1)).unwrap(),
        Wire::Command(Command::EndAudio {
            request_id: id,
            last_sequence: 0,
        })
    );
}

#[test]
fn cancel_session_releases_only_matching_session_and_isolates_later_replies() {
    let mock = mock();
    let _ = mock.wire.recv_timeout(Duration::from_secs(1)).unwrap();

    let mut first = mock
        .client
        .begin_audio(parakeet(), 7, RecognitionOptions::default())
        .unwrap();
    let first_id = first.request_id();
    assert_eq!(
        mock.wire.recv_timeout(Duration::from_secs(1)).unwrap(),
        Wire::Command(Command::BeginAudio {
            request_id: first_id,
            model: parakeet(),
            session_id: 7,
            format: ProtocolAudioFormat::CANONICAL,
            options: RecognitionOptions::default(),
        })
    );
    mock.events
        .send(ReadStep::Event(Event::AudioAccepted {
            request_id: first_id,
            format: ProtocolAudioFormat::CANONICAL,
        }))
        .unwrap();
    first.wait_accepted().unwrap();

    let mut other = mock
        .client
        .begin_audio(parakeet(), 8, RecognitionOptions::default())
        .unwrap();
    let other_id = other.request_id();
    assert_eq!(
        mock.wire.recv_timeout(Duration::from_secs(1)).unwrap(),
        Wire::Command(Command::BeginAudio {
            request_id: other_id,
            model: parakeet(),
            session_id: 8,
            format: ProtocolAudioFormat::CANONICAL,
            options: RecognitionOptions::default(),
        })
    );
    mock.events
        .send(ReadStep::Event(Event::AudioAccepted {
            request_id: other_id,
            format: ProtocolAudioFormat::CANONICAL,
        }))
        .unwrap();
    other.wait_accepted().unwrap();

    assert_eq!(mock.client.cancel_session(7).unwrap(), 1);
    assert_eq!(
        mock.wire.recv_timeout(Duration::from_secs(1)).unwrap(),
        Wire::Command(Command::Cancel {
            request_id: first_id
        })
    );
    assert_eq!(
        first.recv(),
        Err(ClientError::Cancelled {
            request_id: first_id
        })
    );

    other.end_audio().unwrap();
    assert!(
        matches!(mock.wire.recv_timeout(Duration::from_secs(1)).unwrap(), Wire::Command(Command::EndAudio{request_id,..}) if request_id == other_id)
    );
    // The next session is unaffected by late or duplicate replies from the
    // cancelled session, and still receives its own final.
    let next = mock
        .client
        .begin_audio(parakeet(), 9, RecognitionOptions::default())
        .unwrap();
    let next_id = next.request_id();
    assert_eq!(
        mock.wire.recv_timeout(Duration::from_secs(1)).unwrap(),
        Wire::Command(Command::BeginAudio {
            request_id: next_id,
            model: parakeet(),
            session_id: 9,
            format: ProtocolAudioFormat::CANONICAL,
            options: RecognitionOptions::default(),
        })
    );
    mock.events
        .send(ReadStep::Event(Event::AudioAccepted {
            request_id: next_id,
            format: ProtocolAudioFormat::CANONICAL,
        }))
        .unwrap();
    for event in [
        Event::Final {
            request_id: first_id,
            text: "stale transcript".into(),
            model: parakeet(),
            language: LanguageHint::auto(),
            duration_ms: 1,
            finalization_ms: 1,
        },
        Event::Final {
            request_id: first_id,
            text: "duplicate transcript".into(),
            model: parakeet(),
            language: LanguageHint::auto(),
            duration_ms: 1,
            finalization_ms: 1,
        },
        Event::Final {
            request_id: other_id,
            text: "other transcript".into(),
            model: parakeet(),
            language: LanguageHint::auto(),
            duration_ms: 1,
            finalization_ms: 1,
        },
    ] {
        mock.events.send(ReadStep::Event(event)).unwrap();
    }
    let mut next = next;
    next.wait_accepted().unwrap();
    next.send_audio(&[1, 2]).unwrap();
    assert_eq!(
        mock.wire.recv_timeout(Duration::from_secs(1)).unwrap(),
        Wire::Audio {
            request_id: next_id,
            sequence: 1,
            samples: vec![1, 2],
        }
    );
    next.end_audio().unwrap();
    assert_eq!(
        mock.wire.recv_timeout(Duration::from_secs(1)).unwrap(),
        Wire::Command(Command::EndAudio {
            request_id: next_id,
            last_sequence: 1,
        })
    );
    mock.events
        .send(ReadStep::Event(Event::Final {
            request_id: next_id,
            text: "next transcript".into(),
            model: parakeet(),
            language: LanguageHint::auto(),
            duration_ms: 2,
            finalization_ms: 1,
        }))
        .unwrap();
    assert!(matches!(
        next.wait_terminal_timeout(Duration::from_secs(1)).unwrap(),
        Event::Final { request_id, ref text, .. } if request_id == next_id && text == "next transcript"
    ));
    assert!(matches!(
        other.wait_terminal_timeout(Duration::from_secs(1)).unwrap(),
        Event::Final { request_id, ref text, .. } if request_id == other_id && text == "other transcript"
    ));
    let unmatched = mock.client.take_unmatched_events();
    assert!(unmatched.iter().any(|event| matches!(event, Event::Final { request_id, text, .. } if *request_id == first_id && text == "stale transcript")));
    assert!(unmatched.iter().any(|event| matches!(event, Event::Final { request_id, text, .. } if *request_id == first_id && text == "duplicate transcript")));
}

#[test]
fn client_deadlines_are_configurable_and_timeouts_cancel_the_worker_request() {
    use voxa_speech_client::RequestDeadlines;

    let (wire_tx, wire_rx) = mpsc::channel();
    let (events_tx, events_rx) = mpsc::channel();
    let client = SpeechClient::connect_with_deadlines(
        MockWriter { wire: wire_tx },
        MockReader {
            hello: Some(Ok(ProtocolWorkerHello::current("test").unwrap())),
            events: events_rx,
        },
        "test",
        RequestDeadlines::uniform(Duration::from_millis(30)),
    )
    .unwrap();
    let _ = wire_rx.recv_timeout(Duration::from_secs(1)).unwrap();
    assert_eq!(client.deadlines().request, Duration::from_millis(30));

    let request = client.ping().unwrap();
    let request_id = request.request_id();
    assert_eq!(
        wire_rx.recv_timeout(Duration::from_secs(1)).unwrap(),
        Wire::Command(Command::Ping { request_id })
    );
    assert_eq!(request.wait(), Err(ClientError::Timeout));
    assert_eq!(
        wire_rx.recv_timeout(Duration::from_secs(1)).unwrap(),
        Wire::Command(Command::Cancel { request_id })
    );

    let mut audio = client
        .begin_audio(parakeet(), 12, RecognitionOptions::default())
        .unwrap();
    let audio_id = audio.request_id();
    let _ = wire_rx.recv_timeout(Duration::from_secs(1)).unwrap();
    assert_eq!(audio.wait_accepted(), Err(ClientError::Timeout));
    assert_eq!(
        wire_rx.recv_timeout(Duration::from_secs(1)).unwrap(),
        Wire::Command(Command::Cancel {
            request_id: audio_id
        })
    );
    // Late acceptance after timeout cannot revive the abandoned request.
    events_tx
        .send(ReadStep::Event(Event::AudioAccepted {
            request_id: audio_id,
            format: ProtocolAudioFormat::CANONICAL,
        }))
        .unwrap();
    let next = client.ping().unwrap();
    let next_id = next.request_id();
    let _ = wire_rx.recv_timeout(Duration::from_secs(1)).unwrap();
    events_tx
        .send(ReadStep::Event(Event::Pong {
            request_id: next_id,
        }))
        .unwrap();
    assert_eq!(
        next.wait(),
        Ok(Event::Pong {
            request_id: next_id
        })
    );
    assert!(client.take_unmatched_events().iter().any(
        |event| matches!(event, Event::AudioAccepted { request_id, .. } if *request_id == audio_id)
    ));
}

#[test]
fn model_tracking_remembers_ready_and_pending_load_targets_across_reconnects() {
    let mock = mock();
    let _ = mock.wire.recv_timeout(Duration::from_secs(1)).unwrap();

    let load = mock.client.load_model(parakeet(), Some(15)).unwrap();
    let load_id = load.request_id();
    let _ = mock.wire.recv_timeout(Duration::from_secs(1)).unwrap();
    assert_eq!(mock.client.loaded_model(), None);
    mock.events
        .send(ReadStep::Event(Event::ModelReady {
            request_id: load_id,
            model: parakeet(),
            audio: ProtocolAudioFormat::CANONICAL,
        }))
        .unwrap();
    assert!(matches!(
        load.wait_timeout(Duration::from_secs(1)).unwrap(),
        Event::ModelReady { .. }
    ));
    assert_eq!(mock.client.loaded_model(), Some(parakeet()));

    // A pending replacement is the restore target until it settles. Its
    // failure clears readiness so a stale model is not reloaded later.
    let replacement = mock
        .client
        .load_model(ModelSpec::WhisperBase, None)
        .unwrap();
    let replacement_id = replacement.request_id();
    let _ = mock.wire.recv_timeout(Duration::from_secs(1)).unwrap();
    assert_eq!(
        mock.client.restore_target().map(|(model, _)| model),
        Some(ModelSpec::WhisperBase)
    );
    mock.events
        .send(ReadStep::Event(Event::Error {
            request_id: replacement_id,
            error: TerminalError::ModelUnavailable,
        }))
        .unwrap();
    assert!(matches!(
        replacement.wait_timeout(Duration::from_secs(1)).unwrap(),
        Event::Error { .. }
    ));
    assert_eq!(mock.client.loaded_model(), None);
    assert!(mock.client.restore_target().is_none());
}

#[test]
fn pending_requests_counts_active_waits_until_completion_or_abandonment() {
    let mock = mock();
    let _ = mock.wire.recv_timeout(Duration::from_secs(1)).unwrap();
    assert_eq!(mock.client.pending_requests(), 0);
    let request = mock.client.ping().unwrap();
    assert_eq!(mock.client.pending_requests(), 1);
    let id = request.request_id();
    mock.events
        .send(ReadStep::Event(Event::Pong { request_id: id }))
        .unwrap();
    assert_eq!(
        request.wait_timeout(Duration::from_secs(1)).unwrap(),
        Event::Pong { request_id: id }
    );
    assert_eq!(mock.client.pending_requests(), 0);

    // Dropping an active request abandons it so it no longer looks busy.
    let dropped = mock.client.ping().unwrap();
    let _ = mock.wire.recv_timeout(Duration::from_secs(1)).unwrap();
    assert_eq!(mock.client.pending_requests(), 1);
    drop(dropped);
    assert_eq!(mock.client.pending_requests(), 0);
}

#[test]
fn broken_pipe_writes_are_mapped_to_disconnected_and_close_all_handles() {
    struct SwitchWriter {
        broken: Arc<AtomicBool>,
    }

    impl io::Write for SwitchWriter {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            if self.broken.load(Ordering::Acquire) {
                Err(io::ErrorKind::BrokenPipe.into())
            } else {
                Ok(buf.len())
            }
        }

        fn flush(&mut self) -> io::Result<()> {
            if self.broken.load(Ordering::Acquire) {
                Err(io::ErrorKind::BrokenPipe.into())
            } else {
                Ok(())
            }
        }
    }

    let broken = Arc::new(AtomicBool::new(false));
    let (_events_tx, events_rx) = mpsc::channel();
    let client = SpeechClient::connect(
        voxa_speech_client::PipeWriter::new(SwitchWriter {
            broken: broken.clone(),
        }),
        MockReader {
            hello: Some(Ok(ProtocolWorkerHello::current("test").unwrap())),
            events: events_rx,
        },
        "test",
    )
    .unwrap();
    let clone = client.clone();
    broken.store(true, Ordering::Release);
    assert_eq!(client.ping().err(), Some(ClientError::Disconnected));
    assert!(client.is_disconnected());
    assert_eq!(client.closed_error(), Some(ClientError::Disconnected));
    assert_eq!(clone.ping().err(), Some(ClientError::Disconnected));
}

#[test]
fn transport_io_error_is_distinct_from_malformed_data() {
    let mock = mock();
    let _ = mock.wire.recv_timeout(Duration::from_secs(1)).unwrap();
    let ping = mock.client.ping().unwrap();
    mock.events
        .send(ReadStep::Error(TransportError::Io))
        .unwrap();
    assert_eq!(
        ping.wait_timeout(Duration::from_secs(1)),
        Err(ClientError::Transport(TransportError::Io))
    );
    assert_eq!(
        mock.client.closed_error(),
        Some(ClientError::Transport(TransportError::Io))
    );
    assert!(mock.client.is_disconnected());
}

fn accepted(mock: &Mock) -> voxa_speech_client::AudioSession {
    let mut audio = mock
        .client
        .begin_audio(parakeet(), 77, RecognitionOptions::default())
        .unwrap();
    mock.events
        .send(ReadStep::Event(Event::AudioAccepted {
            request_id: audio.request_id(),
            format: ProtocolAudioFormat::CANONICAL,
        }))
        .unwrap();
    audio.wait_accepted().unwrap();
    audio
}

// A pong is a barrier for earlier events on the single reader thread.
fn drain_reader(mock: &Mock) {
    let ping = mock.client.ping().unwrap();
    mock.events
        .send(ReadStep::Event(Event::Pong {
            request_id: ping.request_id(),
        }))
        .unwrap();
    ping.wait_timeout(Duration::from_secs(1)).unwrap();
}

#[test]
fn cancelled_session_stops_sending_and_discards_queued_previews() {
    let mock = mock();
    let mut audio = accepted(&mock);
    let request_id = audio.request_id();
    mock.events
        .send(ReadStep::Event(Event::Partial {
            request_id,
            sequence: 1,
            text: "test".into(),
        }))
        .unwrap();
    drain_reader(&mock);
    assert_eq!(mock.client.cancel_session(77), Ok(1));
    assert_eq!(
        audio.send_audio(&[0]),
        Err(ClientError::Cancelled { request_id })
    );
    assert_eq!(
        audio.end_audio(),
        Err(ClientError::Cancelled { request_id })
    );
    assert_eq!(audio.recv(), Err(ClientError::Cancelled { request_id }));
    assert!(!mock.wire.try_iter().any(|w| matches!(
        w,
        Wire::Audio { .. } | Wire::Command(Command::EndAudio { .. })
    )));
}

#[test]
fn cancellation_wins_over_an_unconsumed_final() {
    let mock = mock();
    let mut audio = accepted(&mock);
    audio.end_audio().unwrap();
    let request_id = audio.request_id();
    mock.events
        .send(ReadStep::Event(Event::Final {
            request_id,
            text: "test".into(),
            model: parakeet(),
            language: LanguageHint::auto(),
            duration_ms: 1,
            finalization_ms: 1,
        }))
        .unwrap();
    drain_reader(&mock);
    assert_eq!(mock.client.cancel_session(77), Ok(1));
    assert_eq!(
        audio.wait_terminal(),
        Err(ClientError::Cancelled { request_id })
    );
}

#[test]
fn stale_model_replies_and_busy_replacement_do_not_change_recovery() {
    let mock = mock();
    let initial = mock.client.load_model(parakeet(), Some(5)).unwrap();
    let id = initial.request_id();
    mock.events
        .send(ReadStep::Event(Event::ModelReady {
            request_id: id,
            model: parakeet(),
            audio: ProtocolAudioFormat::CANONICAL,
        }))
        .unwrap();
    initial.wait().unwrap();
    mock.events
        .send(ReadStep::Event(Event::ModelUnloaded { request_id: id }))
        .unwrap();
    drain_reader(&mock);
    assert_eq!(mock.client.restore_target(), Some((parakeet(), Some(5))));
    let busy = mock
        .client
        .load_model(ModelSpec::WhisperBase, None)
        .unwrap();
    mock.events
        .send(ReadStep::Event(Event::Error {
            request_id: busy.request_id(),
            error: TerminalError::NotReady,
        }))
        .unwrap();
    busy.wait().unwrap();
    assert_eq!(mock.client.restore_target(), Some((parakeet(), Some(5))));
    let abandoned = mock
        .client
        .load_model(ModelSpec::WhisperBase, None)
        .unwrap();
    let id = abandoned.request_id();
    drop(abandoned);
    mock.events
        .send(ReadStep::Event(Event::ModelReady {
            request_id: id,
            model: ModelSpec::WhisperBase,
            audio: ProtocolAudioFormat::CANONICAL,
        }))
        .unwrap();
    drain_reader(&mock);
    assert_ne!(
        mock.client.restore_target(),
        Some((ModelSpec::WhisperBase, None))
    );
}

#[test]
fn final_before_end_is_never_delivered() {
    let mock = mock();
    let mut audio = accepted(&mock);
    mock.events
        .send(ReadStep::Event(Event::Final {
            request_id: audio.request_id(),
            text: "test".into(),
            model: parakeet(),
            language: LanguageHint::auto(),
            duration_ms: 1,
            finalization_ms: 1,
        }))
        .unwrap();
    drain_reader(&mock);
    assert_eq!(audio.end_audio(), Err(ClientError::RequestFinished));
    assert!(matches!(
        audio.wait_terminal(),
        Err(ClientError::Protocol(
            ProtocolError::UnexpectedMessage { .. }
        ))
    ));
}

#[test]
fn closing_does_not_wait_for_a_blocked_writer() {
    struct Blocked(mpsc::Sender<()>, mpsc::Receiver<()>);
    impl CommandWriter for Blocked {
        fn write_client_hello(
            &mut self,
            _: &voxa_speech_protocol::ClientHello,
        ) -> Result<(), TransportError> {
            Ok(())
        }
        fn write_command(&mut self, _: &Command) -> Result<(), TransportError> {
            self.0.send(()).unwrap();
            let _ = self.1.recv_timeout(Duration::from_secs(5));
            Err(TransportError::Disconnected)
        }
        fn write_audio(&mut self, _: RequestId, _: u32, _: &[i16]) -> Result<(), TransportError> {
            unreachable!()
        }
    }
    let (entered, started) = mpsc::channel();
    let (release, blocked) = mpsc::channel();
    let (_tx, events) = mpsc::channel();
    let client = SpeechClient::connect(
        Blocked(entered, blocked),
        MockReader {
            hello: Some(Ok(ProtocolWorkerHello::current("test").unwrap())),
            events,
        },
        "test",
    )
    .unwrap();
    let copy = client.clone();
    let sending = std::thread::spawn(move || copy.ping().err());
    started.recv_timeout(Duration::from_secs(1)).unwrap();
    let start = std::time::Instant::now();
    client.close();
    assert!(start.elapsed() < Duration::from_secs(1));
    assert!(client.is_disconnected());
    release.send(()).unwrap();
    assert_eq!(sending.join().unwrap(), Some(ClientError::Disconnected));
}
