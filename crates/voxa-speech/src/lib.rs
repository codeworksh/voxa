//! Worker-side protocol handler.
//!
//! The worker reads framed commands and PCM from stdin and writes framed
//! events to stdout. Diagnostics go to stderr. This module owns handshake
//! order, request lifetimes, chunk sequence checks and cancellation; the
//! engine boundary in `voxa-speech-engine` owns model and transcription work.
//! Until real inference lands the binary runs the deterministic mock engine.

#![forbid(unsafe_code)]

use std::{collections::HashSet, fmt, io};
use voxa_speech_engine::{
    EngineError, EngineLifecycle, EngineModel, LanguageHint as EngineLanguageHint, MockEngine,
    SpeechEngine, TranscriptionRequest,
};
use voxa_speech_protocol::{
    AudioFormat, Command, Event, Handshake, LanguageHint, ModelSpec, ProtocolError, RequestId,
    ShutdownReason, TerminalError,
};
use voxa_speech_transport::{
    self as transport, Input, read_client_hello, read_input, write_event, write_worker_hello,
};

/// Default engine used by the standalone worker executable.
pub type DefaultEngine = MockEngine;

/// Observable model lifecycle owned by the worker.
///
/// The protocol exposes `Loading` and `Ready` as `model_loading` and
/// `model_ready` events, `Unloaded` as `model_unloaded`, and a load failure as
/// a terminal `error` event. The worker keeps the model state explicit so a
/// failed load, duplicate load or rejected unload cannot leave it claiming a
/// model that the engine is not actually serving.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ModelState {
    /// No model is resident.
    Unloaded,
    /// A load or replacement is in progress for the named model.
    Loading(ModelSpec),
    /// The named model is verified and ready for transcription.
    Ready(ModelSpec),
    /// The last load attempt for the named model failed. No model is usable
    /// until a later load succeeds or an explicit unload resets the state.
    Failed(ModelSpec),
}

impl ModelState {
    /// The model associated with this lifecycle state, if any.
    pub const fn model(&self) -> Option<&ModelSpec> {
        match self {
            Self::Unloaded => None,
            Self::Loading(model) | Self::Ready(model) | Self::Failed(model) => Some(model),
        }
    }

    /// True only when a model is verified and ready to accept audio.
    pub const fn is_ready(&self) -> bool {
        matches!(self, Self::Ready(_))
    }
}

/// Errors that end the worker connection. Display strings are safe for stderr:
/// they contain frame/protocol codes and version ranges, never payload bytes,
/// audio, transcripts, paths or peer-supplied text.
#[derive(Debug)]
pub enum WorkerError {
    Io(io::Error),
    Protocol(ProtocolError),
}

impl fmt::Display for WorkerError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(error) => fmt::Display::fmt(error, f),
            Self::Protocol(error) => fmt::Display::fmt(error, f),
        }
    }
}

impl std::error::Error for WorkerError {}

impl From<io::Error> for WorkerError {
    fn from(error: io::Error) -> Self {
        Self::Io(error)
    }
}

impl From<ProtocolError> for WorkerError {
    fn from(error: ProtocolError) -> Self {
        Self::Protocol(error)
    }
}

struct ActiveAudio {
    model: ModelSpec,
    language: LanguageHint,
    next_sequence: u32,
    next_preview: u32,
}

/// One worker connection. The engine lives for the life of the worker process.
pub struct Worker<E: SpeechEngine> {
    engine: E,
    model: ModelState,
    active: Option<(RequestId, ActiveAudio)>,
    finished: HashSet<RequestId>,
}

impl<E: SpeechEngine> Worker<E> {
    pub fn new(engine: E) -> Self {
        Self {
            engine,
            model: ModelState::Unloaded,
            active: None,
            finished: HashSet::new(),
        }
    }

    /// Current model lifecycle state. Loading and Failed are terminal only
    /// through the protocol events emitted by the request that caused them;
    /// callers can inspect the settled state directly as well.
    pub const fn model_state(&self) -> &ModelState {
        &self.model
    }

    /// Convenience entry point for one complete recording on an already
    /// handshaken connection. It produces the same `begin_audio`,
    /// bounded PCM chunks and explicit `end_audio` marker that the speech
    /// client sends, writing every event produced for the request to `output`.
    ///
    /// Empty recordings send zero PCM chunks and still end with
    /// `last_sequence: 0`. The model must already be ready. If the worker
    /// rejects the request, no later chunk or end frame is sent.
    pub fn transcribe_recording(
        &mut self,
        request_id: RequestId,
        model: ModelSpec,
        session_id: u64,
        options: voxa_speech_protocol::RecognitionOptions,
        samples: &[i16],
        output: &mut impl io::Write,
    ) -> io::Result<()> {
        use voxa_speech_protocol::MAX_CHUNK_SAMPLES;
        self.command(
            Command::BeginAudio {
                request_id,
                model,
                session_id,
                format: AudioFormat::CANONICAL,
                options,
            },
            output,
        )?;
        if !self
            .active
            .as_ref()
            .is_some_and(|(active_id, _)| *active_id == request_id)
        {
            return Ok(());
        }
        let mut last_sequence = 0u32;
        for chunk in samples.chunks(MAX_CHUNK_SAMPLES as usize) {
            let Some(next) = last_sequence.checked_add(1) else {
                return self.terminal(
                    request_id,
                    TerminalError::AudioOverflow {
                        capacity: voxa_speech_protocol::MAX_AUDIO_CHUNKS,
                    },
                    output,
                );
            };
            last_sequence = next;
            if last_sequence > voxa_speech_protocol::MAX_AUDIO_CHUNKS {
                return self.terminal(
                    request_id,
                    TerminalError::AudioOverflow {
                        capacity: voxa_speech_protocol::MAX_AUDIO_CHUNKS,
                    },
                    output,
                );
            }
            self.audio(request_id, last_sequence, chunk, output)?;
            if !self
                .active
                .as_ref()
                .is_some_and(|(active_id, _)| *active_id == request_id)
            {
                return Ok(());
            }
        }
        self.end_audio(request_id, last_sequence, output)
    }

    /// Serve one connection until the parent closes stdin or sends a malformed
    /// frame. A clean EOF between frames returns `Ok(())` so the process exits
    /// without leaving work behind.
    pub fn serve(
        &mut self,
        input: &mut impl io::Read,
        output: &mut impl io::Write,
    ) -> Result<(), WorkerError> {
        let result = self.serve_connection(input, output);
        // A peer may go away during streaming or while we write an ack.
        // Release any active engine session without producing a final.
        if self.active.take().is_some() {
            self.engine.cancel();
        }
        result
    }

    fn serve_connection(
        &mut self,
        input: &mut impl io::Read,
        output: &mut impl io::Write,
    ) -> Result<(), WorkerError> {
        let mut handshake = Handshake::new();
        let Some(hello) = read_client_hello(input)? else {
            return Ok(());
        };
        let reply = handshake
            .accept_client_hello(hello)
            .map_err(WorkerError::Protocol)?;
        write_worker_hello(output, &reply)?;
        while let Some(frame) = read_input(input)? {
            self.handle(frame, output)?;
        }
        Ok(())
    }

    fn handle(&mut self, frame: Input, output: &mut impl io::Write) -> Result<(), WorkerError> {
        match frame {
            Input::Command(command) => self.command(command, output),
            Input::Audio {
                request_id,
                sequence,
                samples,
            } => self.audio(request_id, sequence, &samples, output),
        }
        .map_err(WorkerError::Io)
    }

    fn command(&mut self, command: Command, output: &mut impl io::Write) -> io::Result<()> {
        match command {
            Command::LoadModel {
                request_id, model, ..
            } => self.load_model(request_id, model, output),
            Command::UnloadModel { request_id } => self.unload_model(request_id, output),
            Command::BeginAudio {
                request_id,
                model,
                format,
                options,
                ..
            } => self.begin_audio(request_id, model, format, options, output),
            Command::EndAudio {
                request_id,
                last_sequence,
            } => self.end_audio(request_id, last_sequence, output),
            Command::Cancel { request_id } => self.cancel(request_id, output),
            Command::Ping { request_id } => {
                if self.is_busy_id(request_id) {
                    return self.terminal(
                        request_id,
                        TerminalError::RequestAlreadyFinished,
                        output,
                    );
                }
                self.finished.insert(request_id);
                write_event(output, &Event::Pong { request_id })
            }
        }
    }

    fn is_busy_id(&self, request_id: RequestId) -> bool {
        self.finished.contains(&request_id)
            || self
                .active
                .as_ref()
                .is_some_and(|(active_id, _)| *active_id == request_id)
    }

    fn terminal(
        &mut self,
        request_id: RequestId,
        error: TerminalError,
        output: &mut impl io::Write,
    ) -> io::Result<()> {
        // A terminal response for the active ID must stop its work so no
        // later Final or AudioAck can follow the error for the same request.
        if self
            .active
            .as_ref()
            .is_some_and(|(active_id, _)| *active_id == request_id)
        {
            self.engine.cancel();
            self.active = None;
        }
        self.finished.insert(request_id);
        write_event(output, &Event::Error { request_id, error })
    }

    fn load_model(
        &mut self,
        request_id: RequestId,
        model: ModelSpec,
        output: &mut impl io::Write,
    ) -> io::Result<()> {
        if self.is_busy_id(request_id) {
            return self.terminal(request_id, TerminalError::RequestAlreadyFinished, output);
        }
        if self.active.is_some() {
            return self.terminal(request_id, TerminalError::NotReady, output);
        }
        self.model = ModelState::Loading(model.clone());
        write_event(
            output,
            &Event::ModelLoading {
                request_id,
                model: model.clone(),
            },
        )?;
        match self.engine.load_model(engine_model(&model)) {
            Ok(metadata) => {
                if metadata.sample_rate_hz != AudioFormat::SAMPLE_RATE_HZ
                    || metadata.channels != voxa_speech_engine::CHANNELS
                {
                    // A model that reports an incompatible native format must
                    // never be left resident or reported as ready.
                    let _ = self.engine.unload_model();
                    self.model = ModelState::Failed(model.clone());
                    return self.terminal(
                        request_id,
                        TerminalError::UnsupportedModel { model },
                        output,
                    );
                }
                self.model = ModelState::Ready(model.clone());
                self.finished.insert(request_id);
                write_event(
                    output,
                    &Event::ModelReady {
                        request_id,
                        model,
                        audio: AudioFormat::CANONICAL,
                    },
                )
            }
            Err(error) => {
                // Some engine errors (for example an unknown model) leave a
                // previously loaded idle model intact. Release it so the
                // failed replacement cannot masquerade as a ready model.
                if matches!(self.engine.lifecycle(), EngineLifecycle::Ready(_)) {
                    let _ = self.engine.unload_model();
                }
                self.model = ModelState::Failed(model.clone());
                self.terminal(request_id, engine_error(error, &model), output)
            }
        }
    }

    fn unload_model(
        &mut self,
        request_id: RequestId,
        output: &mut impl io::Write,
    ) -> io::Result<()> {
        if self.is_busy_id(request_id) {
            return self.terminal(request_id, TerminalError::RequestAlreadyFinished, output);
        }
        if self.active.is_some() {
            // Rejecting an unload during active work must leave the resident
            // model and the active request untouched.
            return self.terminal(request_id, TerminalError::NotReady, output);
        }
        let model = self
            .model
            .model()
            .cloned()
            .unwrap_or(ModelSpec::ParakeetUnifiedEnglish);
        match self.engine.unload_model() {
            Ok(()) => {
                self.model = ModelState::Unloaded;
                self.finished.insert(request_id);
                write_event(output, &Event::ModelUnloaded { request_id })
            }
            Err(error) => {
                // Failed unloads leave the previous model state intact when
                // the engine still owns that model.
                self.terminal(request_id, engine_error(error, &model), output)
            }
        }
    }

    fn begin_audio(
        &mut self,
        request_id: RequestId,
        model: ModelSpec,
        format: AudioFormat,
        options: voxa_speech_protocol::RecognitionOptions,
        output: &mut impl io::Write,
    ) -> io::Result<()> {
        if self.is_busy_id(request_id) {
            return self.terminal(request_id, TerminalError::RequestAlreadyFinished, output);
        }
        if self.active.is_some() {
            return self.terminal(request_id, TerminalError::NotReady, output);
        }
        if let Err(problem) = format.validate() {
            let problem = match problem {
                ProtocolError::UnsupportedAudioFormat(problem) => problem,
                _ => voxa_speech_protocol::AudioFormatProblem::Encoding,
            };
            return self.terminal(
                request_id,
                TerminalError::UnsupportedAudioFormat { problem },
                output,
            );
        }
        if !matches!(&self.model, ModelState::Ready(loaded) if loaded == &model) {
            return self.terminal(request_id, TerminalError::NotReady, output);
        }
        let request = TranscriptionRequest::new(engine_model(&model), options.live_preview)
            .with_language(engine_language(&options.language));
        match self.engine.begin_transcription(request) {
            Ok(()) => {
                self.active = Some((
                    request_id,
                    ActiveAudio {
                        model,
                        language: options.language,
                        next_sequence: 1,
                        next_preview: 1,
                    },
                ));
                write_event(
                    output,
                    &Event::AudioAccepted {
                        request_id,
                        format: AudioFormat::CANONICAL,
                    },
                )?;
                Ok(())
            }
            Err(error) => self.terminal(request_id, engine_error(error, &model), output),
        }
    }

    fn audio(
        &mut self,
        request_id: RequestId,
        sequence: u32,
        samples: &[i16],
        output: &mut impl io::Write,
    ) -> io::Result<()> {
        let Some((active_id, active)) = self.active.as_mut() else {
            if self.finished.contains(&request_id) {
                return Ok(());
            }
            return self.terminal(request_id, TerminalError::UnknownRequest, output);
        };
        if *active_id != request_id {
            if self.finished.contains(&request_id) {
                return Ok(());
            }
            return self.terminal(request_id, TerminalError::UnknownRequest, output);
        }
        if sequence != active.next_sequence {
            let expected = active.next_sequence;
            self.engine.cancel();
            self.active = None;
            return self.terminal(
                request_id,
                TerminalError::SequenceOutOfOrder {
                    expected,
                    received: sequence,
                },
                output,
            );
        }
        if samples.is_empty() || samples.len() > voxa_speech_protocol::MAX_CHUNK_SAMPLES as usize {
            self.engine.cancel();
            self.active = None;
            return self.terminal(request_id, TerminalError::InvalidAudioChunk, output);
        }
        let model = active.model.clone();
        match self.engine.push_audio(samples) {
            Ok(previews) => {
                active.next_sequence += 1;
                write_event(
                    output,
                    &Event::AudioAck {
                        request_id,
                        sequence,
                        samples: samples.len() as u32,
                    },
                )?;
                for preview in previews {
                    let preview_sequence = active.next_preview;
                    active.next_preview = active.next_preview.saturating_add(1);
                    write_event(
                        output,
                        &Event::Partial {
                            request_id,
                            sequence: preview_sequence,
                            text: preview.text,
                        },
                    )?;
                }
                Ok(())
            }
            Err(error) => {
                self.engine.cancel();
                self.active = None;
                self.terminal(request_id, engine_error(error, &model), output)
            }
        }
    }

    fn end_audio(
        &mut self,
        request_id: RequestId,
        last_sequence: u32,
        output: &mut impl io::Write,
    ) -> io::Result<()> {
        let Some((active_id, active)) = self.active.take() else {
            if self.finished.contains(&request_id) {
                return Ok(());
            }
            return self.terminal(request_id, TerminalError::UnknownRequest, output);
        };
        if active_id != request_id {
            self.active = Some((active_id, active));
            if self.finished.contains(&request_id) {
                return Ok(());
            }
            return self.terminal(request_id, TerminalError::UnknownRequest, output);
        }
        let expected_last = active.next_sequence - 1;
        if last_sequence != expected_last {
            self.engine.cancel();
            let error = if expected_last == 0 || last_sequence == 0 {
                TerminalError::RequestOutOfOrder
            } else {
                TerminalError::SequenceOutOfOrder {
                    expected: expected_last,
                    received: last_sequence,
                }
            };
            return self.terminal(request_id, error, output);
        }
        match self.engine.finish_transcription() {
            Ok(transcription) => {
                self.finished.insert(request_id);
                write_event(
                    output,
                    &Event::Final {
                        request_id,
                        text: transcription.text,
                        model: active.model,
                        language: active.language,
                        duration_ms: transcription.duration_ms,
                        finalization_ms: transcription.finalization_ms,
                    },
                )
            }
            Err(error) => {
                let model = active.model.clone();
                self.engine.cancel();
                self.terminal(request_id, engine_error(error, &model), output)
            }
        }
    }

    fn cancel(&mut self, request_id: RequestId, output: &mut impl io::Write) -> io::Result<()> {
        if self
            .active
            .as_ref()
            .is_some_and(|(active_id, _)| *active_id == request_id)
        {
            self.engine.cancel();
            self.active = None;
            self.finished.insert(request_id);
            return write_event(output, &Event::Cancelled { request_id });
        }
        if self.finished.contains(&request_id) {
            return Ok(());
        }
        self.terminal(request_id, TerminalError::UnknownRequest, output)
    }
}

fn engine_model(model: &ModelSpec) -> EngineModel {
    match model {
        ModelSpec::ParakeetUnifiedEnglish => EngineModel::ParakeetUnifiedEnglish,
        ModelSpec::WhisperBase => EngineModel::WhisperBase,
        ModelSpec::WhisperSmall => EngineModel::WhisperSmall,
        ModelSpec::CustomGguf { .. } => EngineModel::Custom,
    }
}

fn engine_language(language: &LanguageHint) -> EngineLanguageHint {
    EngineLanguageHint::parse(language.as_str()).unwrap_or_default()
}

fn engine_error(error: EngineError, model: &ModelSpec) -> TerminalError {
    match error {
        EngineError::UnsupportedModel => TerminalError::UnsupportedModel {
            model: model.clone(),
        },
        EngineError::ModelUnavailable => TerminalError::ModelUnavailable,
        EngineError::NotReady => TerminalError::NotReady,
        EngineError::PreviewUnsupported => TerminalError::PreviewUnsupported,
        // Protocol version 1 has no dedicated language error. Its
        // transcription failure guidance covers unsupported languages.
        EngineError::UnsupportedLanguage => TerminalError::TranscriptionFailed,
        EngineError::TranscriptionFailed => TerminalError::TranscriptionFailed,
        EngineError::Internal => TerminalError::Internal,
    }
}

/// Run the default worker connection loop over the process pipes.
pub fn serve(input: &mut impl io::Read, output: &mut impl io::Write) -> Result<(), WorkerError> {
    Worker::new(DefaultEngine::new()).serve(input, output)
}

/// Build the `worker_shutdown` event used when a supervisor asks the worker to
/// stop after draining. Kept here so tests and future shutdown paths agree.
pub fn shutdown_event(reason: ShutdownReason) -> Event {
    Event::WorkerShutdown { reason }
}

/// Re-export the transport constant so callers do not need to depend on the
/// transport crate just to size a control frame.
pub const MAX_CONTROL_BYTES: usize = transport::MAX_CONTROL_BYTES;

#[cfg(test)]
mod tests {
    use super::*;
    use voxa_speech_protocol::{
        ClientHello, LanguageHint, ModelSpec, RecognitionOptions, RequestId, encode_client_hello,
        encode_command, encode_event,
    };
    use voxa_speech_transport::{
        read_event, read_worker_hello, write_audio, write_client_hello, write_command,
    };

    fn hello() -> ClientHello {
        ClientHello::new("test").unwrap()
    }

    fn run(
        frames: impl FnOnce(&mut Vec<u8>),
        engine: impl SpeechEngine,
    ) -> (Vec<u8>, Result<(), WorkerError>) {
        let mut input = Vec::new();
        write_client_hello(&mut input, &hello()).unwrap();
        frames(&mut input);
        let mut output = Vec::new();
        let result = Worker::new(engine).serve(&mut input.as_slice(), &mut output);
        (output, result)
    }

    fn events(mut output: &[u8]) -> Vec<Event> {
        let hello = read_worker_hello(&mut output).unwrap().unwrap();
        assert_eq!(hello.protocol_version, 1);
        read_events(output)
    }

    fn read_events(mut output: &[u8]) -> Vec<Event> {
        let mut events = Vec::new();
        while let Some(event) = read_event(&mut output).unwrap() {
            events.push(event);
        }
        events
    }

    fn parakeet() -> ModelSpec {
        ModelSpec::ParakeetUnifiedEnglish
    }

    fn id(value: u64) -> RequestId {
        RequestId::new(value).unwrap()
    }

    #[test]
    fn handshake_load_transcribe_ping_and_clean_disconnect() {
        let (output, result) = run(
            |input| {
                write_command(
                    input,
                    &Command::LoadModel {
                        request_id: id(1),
                        model: parakeet(),
                        unload_after_minutes: None,
                    },
                )
                .unwrap();
                write_command(
                    input,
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
                write_audio(input, id(2), 1, &[0; 640]).unwrap();
                write_audio(input, id(2), 2, &[0; 320]).unwrap();
                write_command(
                    input,
                    &Command::EndAudio {
                        request_id: id(2),
                        last_sequence: 2,
                    },
                )
                .unwrap();
                write_command(input, &Command::Ping { request_id: id(3) }).unwrap();
            },
            MockEngine::new(),
        );
        assert!(result.is_ok(), "{result:?}");
        assert_eq!(
            events(&output),
            [
                Event::ModelLoading {
                    request_id: id(1),
                    model: parakeet(),
                },
                Event::ModelReady {
                    request_id: id(1),
                    model: parakeet(),
                    audio: AudioFormat::CANONICAL,
                },
                Event::AudioAccepted {
                    request_id: id(2),
                    format: AudioFormat::CANONICAL,
                },
                Event::AudioAck {
                    request_id: id(2),
                    sequence: 1,
                    samples: 640,
                },
                Event::Partial {
                    request_id: id(2),
                    sequence: 1,
                    text: "mock preview: 640 samples".into(),
                },
                Event::AudioAck {
                    request_id: id(2),
                    sequence: 2,
                    samples: 320,
                },
                Event::Partial {
                    request_id: id(2),
                    sequence: 2,
                    text: "mock preview: 960 samples".into(),
                },
                Event::Final {
                    request_id: id(2),
                    text: "mock transcript: 960 samples".into(),
                    model: parakeet(),
                    language: LanguageHint::new("en").unwrap(),
                    duration_ms: 60,
                    finalization_ms: 0,
                },
                Event::Pong { request_id: id(3) },
            ]
        );
    }

    #[test]
    fn cancel_discards_active_audio_and_ignores_late_frames() {
        let (output, result) = run(
            |input| {
                write_command(
                    input,
                    &Command::LoadModel {
                        request_id: id(1),
                        model: parakeet(),
                        unload_after_minutes: None,
                    },
                )
                .unwrap();
                write_command(
                    input,
                    &Command::BeginAudio {
                        request_id: id(2),
                        model: parakeet(),
                        session_id: 7,
                        format: AudioFormat::CANONICAL,
                        options: RecognitionOptions::default(),
                    },
                )
                .unwrap();
                write_audio(input, id(2), 1, &[1; 16]).unwrap();
                write_command(input, &Command::Cancel { request_id: id(2) }).unwrap();
                // Late frames for the cancelled request must not produce a final.
                write_audio(input, id(2), 2, &[2; 16]).unwrap();
                write_command(
                    input,
                    &Command::EndAudio {
                        request_id: id(2),
                        last_sequence: 2,
                    },
                )
                .unwrap();
                write_command(input, &Command::Cancel { request_id: id(2) }).unwrap();
            },
            MockEngine::new(),
        );
        assert!(result.is_ok(), "{result:?}");
        let events = events(&output);
        assert!(events.contains(&Event::AudioAck {
            request_id: id(2),
            sequence: 1,
            samples: 16,
        }));
        assert!(events.contains(&Event::Cancelled { request_id: id(2) }));
        assert!(
            !events
                .iter()
                .any(|event| matches!(event, Event::Final { .. }))
        );
        assert!(
            !events
                .iter()
                .any(|event| matches!(event, Event::Error { .. }))
        );
    }

    #[test]
    fn out_of_order_chunks_and_requests_before_readiness_fail_with_typed_errors() {
        let (output, result) = run(
            |input| {
                write_command(
                    input,
                    &Command::BeginAudio {
                        request_id: id(1),
                        model: parakeet(),
                        session_id: 7,
                        format: AudioFormat::CANONICAL,
                        options: RecognitionOptions::default(),
                    },
                )
                .unwrap();
                write_command(
                    input,
                    &Command::LoadModel {
                        request_id: id(2),
                        model: parakeet(),
                        unload_after_minutes: None,
                    },
                )
                .unwrap();
                write_command(
                    input,
                    &Command::BeginAudio {
                        request_id: id(3),
                        model: parakeet(),
                        session_id: 7,
                        format: AudioFormat::CANONICAL,
                        options: RecognitionOptions::default(),
                    },
                )
                .unwrap();
                write_audio(input, id(3), 2, &[0; 8]).unwrap();
                // The failed request is terminal; the next one can load and run.
                write_command(
                    input,
                    &Command::LoadModel {
                        request_id: id(4),
                        model: parakeet(),
                        unload_after_minutes: None,
                    },
                )
                .unwrap();
                write_command(
                    input,
                    &Command::BeginAudio {
                        request_id: id(5),
                        model: parakeet(),
                        session_id: 7,
                        format: AudioFormat::CANONICAL,
                        options: RecognitionOptions::default(),
                    },
                )
                .unwrap();
                write_command(
                    input,
                    &Command::EndAudio {
                        request_id: id(5),
                        last_sequence: 0,
                    },
                )
                .unwrap();
            },
            MockEngine::new(),
        );
        assert!(result.is_ok(), "{result:?}");
        let events = events(&output);
        assert!(events.contains(&Event::Error {
            request_id: id(1),
            error: TerminalError::NotReady,
        }));
        assert!(events.contains(&Event::Error {
            request_id: id(3),
            error: TerminalError::SequenceOutOfOrder {
                expected: 1,
                received: 2,
            },
        }));
        assert!(events.contains(&Event::Final {
            request_id: id(5),
            text: String::new(),
            model: parakeet(),
            language: LanguageHint::auto(),
            duration_ms: 0,
            finalization_ms: 0,
        }));
    }

    #[test]
    fn duplicate_and_unknown_request_ids_are_rejected() {
        let (output, result) = run(
            |input| {
                write_command(input, &Command::Ping { request_id: id(1) }).unwrap();
                write_command(input, &Command::Ping { request_id: id(1) }).unwrap();
                write_command(
                    input,
                    &Command::EndAudio {
                        request_id: id(9),
                        last_sequence: 0,
                    },
                )
                .unwrap();
                write_command(input, &Command::Cancel { request_id: id(10) }).unwrap();
            },
            MockEngine::new(),
        );
        assert!(result.is_ok(), "{result:?}");
        let events = events(&output);
        assert_eq!(
            events,
            [
                Event::Pong { request_id: id(1) },
                Event::Error {
                    request_id: id(1),
                    error: TerminalError::RequestAlreadyFinished,
                },
                Event::Error {
                    request_id: id(9),
                    error: TerminalError::UnknownRequest,
                },
                Event::Error {
                    request_id: id(10),
                    error: TerminalError::UnknownRequest,
                },
            ]
        );
    }

    #[test]
    fn duplicate_loads_replace_an_idle_model_and_keep_readiness_explicit() {
        let mut worker = Worker::new(MockEngine::new());
        let mut input = Vec::new();
        write_client_hello(&mut input, &hello()).unwrap();
        for command in [
            Command::LoadModel {
                request_id: id(1),
                model: parakeet(),
                unload_after_minutes: None,
            },
            Command::LoadModel {
                request_id: id(2),
                model: parakeet(),
                unload_after_minutes: None,
            },
            Command::LoadModel {
                request_id: id(3),
                model: ModelSpec::WhisperBase,
                unload_after_minutes: None,
            },
            // Reusing a completed request ID is rejected and must not disturb
            // the currently ready model.
            Command::LoadModel {
                request_id: id(1),
                model: parakeet(),
                unload_after_minutes: None,
            },
            Command::UnloadModel { request_id: id(4) },
        ] {
            write_command(&mut input, &command).unwrap();
        }
        let mut output = Vec::new();
        worker.serve(&mut input.as_slice(), &mut output).unwrap();
        assert_eq!(
            events(&output),
            [
                Event::ModelLoading {
                    request_id: id(1),
                    model: parakeet(),
                },
                Event::ModelReady {
                    request_id: id(1),
                    model: parakeet(),
                    audio: AudioFormat::CANONICAL,
                },
                Event::ModelLoading {
                    request_id: id(2),
                    model: parakeet(),
                },
                Event::ModelReady {
                    request_id: id(2),
                    model: parakeet(),
                    audio: AudioFormat::CANONICAL,
                },
                Event::ModelLoading {
                    request_id: id(3),
                    model: ModelSpec::WhisperBase,
                },
                Event::ModelReady {
                    request_id: id(3),
                    model: ModelSpec::WhisperBase,
                    audio: AudioFormat::CANONICAL,
                },
                Event::Error {
                    request_id: id(1),
                    error: TerminalError::RequestAlreadyFinished,
                },
                Event::ModelUnloaded { request_id: id(4) },
            ]
        );
        assert_eq!(worker.model_state(), &ModelState::Unloaded);
    }

    #[test]
    fn requests_before_readiness_and_after_unload_are_rejected() {
        let mut worker = Worker::new(MockEngine::new());
        let mut input = Vec::new();
        write_client_hello(&mut input, &hello()).unwrap();
        write_command(
            &mut input,
            &Command::BeginAudio {
                request_id: id(1),
                model: parakeet(),
                session_id: 7,
                format: AudioFormat::CANONICAL,
                options: RecognitionOptions::default(),
            },
        )
        .unwrap();
        write_audio(&mut input, id(2), 1, &[0; 8]).unwrap();
        write_command(
            &mut input,
            &Command::EndAudio {
                request_id: id(3),
                last_sequence: 0,
            },
        )
        .unwrap();
        write_command(
            &mut input,
            &Command::LoadModel {
                request_id: id(4),
                model: parakeet(),
                unload_after_minutes: None,
            },
        )
        .unwrap();
        // A different model is not ready even though one model is loaded.
        write_command(
            &mut input,
            &Command::BeginAudio {
                request_id: id(5),
                model: ModelSpec::WhisperBase,
                session_id: 7,
                format: AudioFormat::CANONICAL,
                options: RecognitionOptions::default(),
            },
        )
        .unwrap();
        write_command(&mut input, &Command::UnloadModel { request_id: id(6) }).unwrap();
        write_command(
            &mut input,
            &Command::BeginAudio {
                request_id: id(7),
                model: parakeet(),
                session_id: 7,
                format: AudioFormat::CANONICAL,
                options: RecognitionOptions::default(),
            },
        )
        .unwrap();
        let mut output = Vec::new();
        let result = worker.serve(&mut input.as_slice(), &mut output);
        assert!(result.is_ok(), "{result:?}");
        let events = events(&output);
        assert_eq!(
            events,
            [
                Event::Error {
                    request_id: id(1),
                    error: TerminalError::NotReady,
                },
                Event::Error {
                    request_id: id(2),
                    error: TerminalError::UnknownRequest,
                },
                Event::Error {
                    request_id: id(3),
                    error: TerminalError::UnknownRequest,
                },
                Event::ModelLoading {
                    request_id: id(4),
                    model: parakeet(),
                },
                Event::ModelReady {
                    request_id: id(4),
                    model: parakeet(),
                    audio: AudioFormat::CANONICAL,
                },
                Event::Error {
                    request_id: id(5),
                    error: TerminalError::NotReady,
                },
                Event::ModelUnloaded { request_id: id(6) },
                Event::Error {
                    request_id: id(7),
                    error: TerminalError::NotReady,
                },
            ]
        );
        assert!(
            !events
                .iter()
                .any(|event| matches!(event, Event::AudioAccepted { .. } | Event::Final { .. }))
        );
        assert_eq!(worker.model_state(), &ModelState::Unloaded);
    }

    #[test]
    fn unload_and_duplicate_load_are_rejected_during_active_work() {
        let mut worker = Worker::new(MockEngine::new());
        let mut input = Vec::new();
        write_client_hello(&mut input, &hello()).unwrap();
        write_command(
            &mut input,
            &Command::LoadModel {
                request_id: id(1),
                model: parakeet(),
                unload_after_minutes: None,
            },
        )
        .unwrap();
        write_command(
            &mut input,
            &Command::BeginAudio {
                request_id: id(2),
                model: parakeet(),
                session_id: 7,
                format: AudioFormat::CANONICAL,
                options: RecognitionOptions::default(),
            },
        )
        .unwrap();
        write_command(&mut input, &Command::UnloadModel { request_id: id(3) }).unwrap();
        write_command(
            &mut input,
            &Command::LoadModel {
                request_id: id(4),
                model: parakeet(),
                unload_after_minutes: None,
            },
        )
        .unwrap();
        write_audio(&mut input, id(2), 1, &[0; 16]).unwrap();
        write_command(
            &mut input,
            &Command::EndAudio {
                request_id: id(2),
                last_sequence: 1,
            },
        )
        .unwrap();
        write_command(&mut input, &Command::UnloadModel { request_id: id(5) }).unwrap();
        let mut output = Vec::new();
        let result = worker.serve(&mut input.as_slice(), &mut output);
        assert!(result.is_ok(), "{result:?}");
        let events = events(&output);
        assert!(events.contains(&Event::Error {
            request_id: id(3),
            error: TerminalError::NotReady,
        }));
        assert!(events.contains(&Event::Error {
            request_id: id(4),
            error: TerminalError::NotReady,
        }));
        assert!(!events.iter().any(
            |event| matches!(event, Event::ModelLoading { request_id, .. } if *request_id == id(4))
        ));
        assert!(events.contains(&Event::Final {
            request_id: id(2),
            text: "mock transcript: 16 samples".into(),
            model: parakeet(),
            language: LanguageHint::auto(),
            duration_ms: 1,
            finalization_ms: 0,
        }));
        assert!(events.contains(&Event::ModelUnloaded { request_id: id(5) }));
        assert_eq!(worker.model_state(), &ModelState::Unloaded);
    }

    #[test]
    fn failed_loads_expose_failed_state_and_release_stale_readiness() {
        let metadata = MockEngine::new()
            .metadata(EngineModel::ParakeetUnifiedEnglish)
            .unwrap();
        let mut worker = Worker::new(MockEngine::new().with_models(vec![metadata]));
        let mut input = Vec::new();
        write_client_hello(&mut input, &hello()).unwrap();
        for command in [
            Command::LoadModel {
                request_id: id(1),
                model: parakeet(),
                unload_after_minutes: None,
            },
            // Whisper is unsupported by this configured mock runtime.
            Command::LoadModel {
                request_id: id(2),
                model: ModelSpec::WhisperBase,
                unload_after_minutes: None,
            },
            // The failed replacement must not leave parakeet ready.
            Command::BeginAudio {
                request_id: id(3),
                model: parakeet(),
                session_id: 7,
                format: AudioFormat::CANONICAL,
                options: RecognitionOptions::default(),
            },
            // A later valid load recovers from the failed state.
            Command::LoadModel {
                request_id: id(4),
                model: parakeet(),
                unload_after_minutes: None,
            },
        ] {
            write_command(&mut input, &command).unwrap();
        }
        let mut output = Vec::new();
        worker.serve(&mut input.as_slice(), &mut output).unwrap();
        assert_eq!(
            events(&output),
            [
                Event::ModelLoading {
                    request_id: id(1),
                    model: parakeet(),
                },
                Event::ModelReady {
                    request_id: id(1),
                    model: parakeet(),
                    audio: AudioFormat::CANONICAL,
                },
                Event::ModelLoading {
                    request_id: id(2),
                    model: ModelSpec::WhisperBase,
                },
                Event::Error {
                    request_id: id(2),
                    error: TerminalError::UnsupportedModel {
                        model: ModelSpec::WhisperBase,
                    },
                },
                Event::Error {
                    request_id: id(3),
                    error: TerminalError::NotReady,
                },
                Event::ModelLoading {
                    request_id: id(4),
                    model: parakeet(),
                },
                Event::ModelReady {
                    request_id: id(4),
                    model: parakeet(),
                    audio: AudioFormat::CANONICAL,
                },
            ]
        );
        assert_eq!(worker.model_state(), &ModelState::Ready(parakeet()));

        let mut unavailable = Worker::new(MockEngine::new().with_load_failure());
        let mut input = Vec::new();
        write_client_hello(&mut input, &hello()).unwrap();
        for command in [
            Command::LoadModel {
                request_id: id(1),
                model: parakeet(),
                unload_after_minutes: None,
            },
            Command::BeginAudio {
                request_id: id(2),
                model: parakeet(),
                session_id: 7,
                format: AudioFormat::CANONICAL,
                options: RecognitionOptions::default(),
            },
            Command::UnloadModel { request_id: id(3) },
        ] {
            write_command(&mut input, &command).unwrap();
        }
        let mut output = Vec::new();
        unavailable
            .serve(&mut input.as_slice(), &mut output)
            .unwrap();
        assert_eq!(
            events(&output),
            [
                Event::ModelLoading {
                    request_id: id(1),
                    model: parakeet(),
                },
                Event::Error {
                    request_id: id(1),
                    error: TerminalError::ModelUnavailable,
                },
                // A failed load is not ready for audio.
                Event::Error {
                    request_id: id(2),
                    error: TerminalError::NotReady,
                },
                // An explicit unload clears the failed state back to unloaded.
                Event::ModelUnloaded { request_id: id(3) },
            ]
        );
        let failed = ModelState::Failed(parakeet());
        assert_eq!(unavailable.model_state(), &ModelState::Unloaded);
        assert_eq!(failed.model(), Some(&parakeet()));
        assert!(!failed.is_ready());
        let loading = ModelState::Loading(parakeet());
        assert_eq!(loading.model(), Some(&parakeet()));
        assert!(!loading.is_ready());
        assert!(ModelState::Ready(parakeet()).is_ready());
        assert_eq!(ModelState::Unloaded.model(), None);
    }

    #[test]
    fn worker_exposes_loading_before_ready_for_an_inspectable_engine() {
        /// Engine wrapper that records the worker lifecycle during a load.
        struct Observing {
            inner: MockEngine,
            seen: Vec<EngineLifecycle>,
        }

        impl SpeechEngine for Observing {
            fn metadata(
                &self,
                model: EngineModel,
            ) -> Result<voxa_speech_engine::ModelMetadata, EngineError> {
                self.inner.metadata(model)
            }

            fn lifecycle(&self) -> EngineLifecycle {
                self.inner.lifecycle()
            }

            fn load_model(
                &mut self,
                model: EngineModel,
            ) -> Result<voxa_speech_engine::ModelMetadata, EngineError> {
                self.seen.push(self.inner.lifecycle());
                self.inner.load_model(model)
            }

            fn unload_model(&mut self) -> Result<(), EngineError> {
                self.inner.unload_model()
            }

            fn begin_transcription(
                &mut self,
                request: TranscriptionRequest,
            ) -> Result<(), EngineError> {
                self.inner.begin_transcription(request)
            }

            fn push_audio(
                &mut self,
                samples: &[i16],
            ) -> Result<Vec<voxa_speech_engine::Preview>, EngineError> {
                self.inner.push_audio(samples)
            }

            fn finish_transcription(
                &mut self,
            ) -> Result<voxa_speech_engine::Transcription, EngineError> {
                self.inner.finish_transcription()
            }

            fn cancel(&mut self) {
                self.inner.cancel();
            }
        }

        let mut worker = Worker::new(Observing {
            inner: MockEngine::new(),
            seen: Vec::new(),
        });
        let mut input = Vec::new();
        write_client_hello(&mut input, &hello()).unwrap();
        write_command(
            &mut input,
            &Command::LoadModel {
                request_id: id(1),
                model: parakeet(),
                unload_after_minutes: None,
            },
        )
        .unwrap();
        let mut output = Vec::new();
        worker.serve(&mut input.as_slice(), &mut output).unwrap();
        assert_eq!(worker.engine.seen, [EngineLifecycle::Unloaded]);
        assert_eq!(worker.model_state(), &ModelState::Ready(parakeet()));
        assert_eq!(
            events(&output),
            [
                Event::ModelLoading {
                    request_id: id(1),
                    model: parakeet(),
                },
                Event::ModelReady {
                    request_id: id(1),
                    model: parakeet(),
                    audio: AudioFormat::CANONICAL,
                },
            ]
        );
    }

    #[test]
    fn unload_and_reload_are_reported() {
        let (output, result) = run(
            |input| {
                for command in [
                    Command::LoadModel {
                        request_id: id(1),
                        model: parakeet(),
                        unload_after_minutes: None,
                    },
                    Command::UnloadModel { request_id: id(2) },
                    Command::UnloadModel { request_id: id(3) },
                ] {
                    write_command(input, &command).unwrap();
                }
            },
            MockEngine::new(),
        );
        assert!(result.is_ok(), "{result:?}");
        let events = events(&output);
        assert!(events.contains(&Event::ModelUnloaded { request_id: id(2) }));
        assert!(events.contains(&Event::ModelUnloaded { request_id: id(3) }));
    }

    #[test]
    fn eof_mid_transcription_exits_without_final_or_error() {
        let mut worker = Worker::new(MockEngine::new());
        let mut bytes = Vec::new();
        let input = &mut bytes;
        write_client_hello(input, &hello()).unwrap();
        write_command(
            input,
            &Command::LoadModel {
                request_id: id(1),
                model: parakeet(),
                unload_after_minutes: None,
            },
        )
        .unwrap();
        write_command(
            input,
            &Command::BeginAudio {
                request_id: id(2),
                model: parakeet(),
                session_id: 7,
                format: AudioFormat::CANONICAL,
                options: RecognitionOptions::default(),
            },
        )
        .unwrap();
        write_audio(input, id(2), 1, &[0; 8]).unwrap();
        let mut output = Vec::new();
        let result = worker.serve(&mut bytes.as_slice(), &mut output);
        assert!(worker.active.is_none());
        assert_eq!(worker.engine.active_samples(), None);
        assert!(result.is_ok(), "{result:?}");
        let events = events(&output);
        assert!(
            !events
                .iter()
                .any(|event| matches!(event, Event::Final { .. }))
        );
        assert!(
            !events
                .iter()
                .any(|event| matches!(event, Event::Error { .. }))
        );
    }

    #[test]
    fn incompatible_handshake_reports_versions_and_closes() {
        let hello = ClientHello {
            protocol_version: 2,
            max_supported: 2,
            client_version: "future".into(),
        };
        let mut input = Vec::new();
        write_client_hello(&mut input, &hello).unwrap();
        let mut output = Vec::new();
        let error = Worker::new(MockEngine::new())
            .serve(&mut input.as_slice(), &mut output)
            .unwrap_err();
        assert!(output.is_empty());
        assert_eq!(
            error.to_string(),
            "incompatible speech protocol version. Peer offered 2. The supported version range is 1..=1"
        );
    }

    #[test]
    fn batch_only_engine_rejects_previews_and_keeps_final_delivery() {
        let engine = MockEngine::new().with_capabilities(
            voxa_speech_engine::ModelCapabilities::streaming_english().batch_only(),
        );
        let (output, result) = run(
            |input| {
                write_command(
                    input,
                    &Command::LoadModel {
                        request_id: id(1),
                        model: parakeet(),
                        unload_after_minutes: None,
                    },
                )
                .unwrap();
                write_command(
                    input,
                    &Command::BeginAudio {
                        request_id: id(2),
                        model: parakeet(),
                        session_id: 7,
                        format: AudioFormat::CANONICAL,
                        options: RecognitionOptions {
                            live_preview: true,
                            ..RecognitionOptions::default()
                        },
                    },
                )
                .unwrap();
                write_command(
                    input,
                    &Command::BeginAudio {
                        request_id: id(3),
                        model: parakeet(),
                        session_id: 7,
                        format: AudioFormat::CANONICAL,
                        options: RecognitionOptions::default(),
                    },
                )
                .unwrap();
                write_audio(input, id(3), 1, &[0; 16]).unwrap();
                write_command(
                    input,
                    &Command::EndAudio {
                        request_id: id(3),
                        last_sequence: 1,
                    },
                )
                .unwrap();
            },
            engine,
        );
        assert!(result.is_ok(), "{result:?}");
        let events = events(&output);
        assert!(events.contains(&Event::Error {
            request_id: id(2),
            error: TerminalError::PreviewUnsupported,
        }));
        assert!(
            !events
                .iter()
                .any(|event| matches!(event, Event::Partial { .. }))
        );
        assert!(events.contains(&Event::Final {
            request_id: id(3),
            text: "mock transcript: 16 samples".into(),
            model: parakeet(),
            language: LanguageHint::auto(),
            duration_ms: 1,
            finalization_ms: 0,
        }));
    }

    #[test]
    fn unsupported_language_is_rejected_before_audio_is_accepted() {
        let (output, result) = run(
            |input| {
                write_command(
                    input,
                    &Command::LoadModel {
                        request_id: id(1),
                        model: parakeet(),
                        unload_after_minutes: None,
                    },
                )
                .unwrap();
                write_command(
                    input,
                    &Command::BeginAudio {
                        request_id: id(2),
                        model: parakeet(),
                        session_id: 7,
                        format: AudioFormat::CANONICAL,
                        options: RecognitionOptions {
                            language: LanguageHint::new("es").unwrap(),
                            ..RecognitionOptions::default()
                        },
                    },
                )
                .unwrap();
            },
            MockEngine::new(),
        );
        assert!(result.is_ok(), "{result:?}");
        let events = events(&output);
        assert!(events.contains(&Event::Error {
            request_id: id(2),
            error: TerminalError::TranscriptionFailed,
        }));
        assert!(
            !events
                .iter()
                .any(|event| matches!(event, Event::AudioAccepted { .. }))
        );
    }

    #[test]
    fn streaming_sessions_emit_ordered_previews_and_one_final() {
        let (output, result) = run(
            |input| {
                write_command(
                    input,
                    &Command::LoadModel {
                        request_id: id(1),
                        model: parakeet(),
                        unload_after_minutes: None,
                    },
                )
                .unwrap();
                write_command(
                    input,
                    &Command::BeginAudio {
                        request_id: id(2),
                        model: parakeet(),
                        session_id: 9,
                        format: AudioFormat::CANONICAL,
                        options: RecognitionOptions {
                            live_preview: true,
                            ..RecognitionOptions::default()
                        },
                    },
                )
                .unwrap();
                for sequence in 1..=3u32 {
                    write_audio(input, id(2), sequence, &[0; 160]).unwrap();
                }
                write_command(
                    input,
                    &Command::EndAudio {
                        request_id: id(2),
                        last_sequence: 3,
                    },
                )
                .unwrap();
            },
            MockEngine::new(),
        );
        assert!(result.is_ok(), "{result:?}");
        let events = events(&output);
        let previews: Vec<u32> = events
            .iter()
            .filter_map(|event| match event {
                Event::Partial { sequence, .. } => Some(*sequence),
                _ => None,
            })
            .collect();
        assert_eq!(previews, [1, 2, 3]);
        assert_eq!(
            events
                .iter()
                .filter(|event| matches!(event, Event::Final { .. }))
                .count(),
            1
        );
        assert!(events.iter().any(|event| matches!(
            event,
            Event::Final { text, .. } if text == "mock transcript: 480 samples"
        )));
        assert_eq!(
            events
                .iter()
                .filter(|event| matches!(event, Event::AudioAck { .. }))
                .count(),
            3
        );
    }

    #[test]
    fn complete_recordings_work_for_batch_and_streaming_models_with_explicit_end() {
        let mut worker = Worker::new(MockEngine::new());
        let mut input = Vec::new();
        write_client_hello(&mut input, &hello()).unwrap();
        write_command(
            &mut input,
            &Command::LoadModel {
                request_id: id(1),
                model: parakeet(),
                unload_after_minutes: None,
            },
        )
        .unwrap();
        let mut output = Vec::new();
        worker.serve(&mut input.as_slice(), &mut output).unwrap();

        // Serve one complete recording through the worker helper on an
        // explicit end marker. A streaming model produces ordered previews.
        let mut streaming = Vec::new();
        worker
            .transcribe_recording(
                id(3),
                parakeet(),
                7,
                RecognitionOptions {
                    live_preview: true,
                    ..RecognitionOptions::default()
                },
                &[4; 400],
                &mut streaming,
            )
            .unwrap();
        let streaming_events = read_events(&streaming);
        let previews: Vec<u32> = streaming_events
            .iter()
            .filter_map(|event| match event {
                Event::Partial { sequence, .. } => Some(*sequence),
                _ => None,
            })
            .collect();
        assert_eq!(previews, [1]);
        assert_eq!(
            streaming_events
                .iter()
                .filter(|event| matches!(event, Event::Final { .. }))
                .count(),
            1
        );
        assert!(streaming_events.iter().any(|event| matches!(
            event,
            Event::Final { text, .. } if text == "mock transcript: 400 samples"
        )));

        // Load a batch-only model, then verify no previews and one final.
        let mut load = Vec::new();
        worker
            .command(
                Command::LoadModel {
                    request_id: id(2),
                    model: ModelSpec::WhisperBase,
                    unload_after_minutes: None,
                },
                &mut load,
            )
            .unwrap();
        assert!(read_events(&load).contains(&Event::ModelReady {
            request_id: id(2),
            model: ModelSpec::WhisperBase,
            audio: AudioFormat::CANONICAL,
        }));
        let mut batch = Vec::new();
        worker
            .transcribe_recording(
                id(4),
                ModelSpec::WhisperBase,
                8,
                RecognitionOptions {
                    live_preview: false,
                    language: LanguageHint::new("es").unwrap(),
                    vocabulary: Vec::new(),
                },
                &[5; 500],
                &mut batch,
            )
            .unwrap();
        let batch_events = read_events(&batch);
        assert!(
            !batch_events
                .iter()
                .any(|event| matches!(event, Event::Partial { .. }))
        );
        assert_eq!(
            batch_events
                .iter()
                .filter(|event| matches!(event, Event::Final { .. }))
                .count(),
            1
        );
        assert!(batch_events.contains(&Event::AudioAccepted {
            request_id: id(4),
            format: AudioFormat::CANONICAL,
        }));
        assert!(batch_events.iter().any(|event| matches!(
            event,
            Event::Final { text, language, .. }
                if text == "mock transcript: 500 samples"
                    && *language == LanguageHint::new("es").unwrap()
        )));

        // Empty complete recordings still end explicitly with last_sequence 0.
        let mut empty = Vec::new();
        worker
            .transcribe_recording(
                id(5),
                ModelSpec::WhisperBase,
                9,
                RecognitionOptions::default(),
                &[],
                &mut empty,
            )
            .unwrap();
        let empty_events = read_events(&empty);
        assert!(empty_events.iter().any(|event| matches!(
            event,
            Event::Final { text, duration_ms: 0, .. } if text.is_empty()
        )));

        // Repeating the end marker for a completed request never emits a
        // second final. Only the new ping receives a response.
        let mut duplicate = Vec::new();
        worker.end_audio(id(5), 0, &mut duplicate).unwrap();
        assert!(read_events(&duplicate).is_empty());
        worker
            .command(Command::Ping { request_id: id(6) }, &mut duplicate)
            .unwrap();
        assert_eq!(read_events(&duplicate), [Event::Pong { request_id: id(6) }]);
    }

    #[test]
    fn malformed_input_error_is_redacted() {
        let mut input = Vec::new();
        write_client_hello(&mut input, &hello()).unwrap();
        input.extend([1, 6, 0, 0, 0]);
        input.extend_from_slice(b"secret");
        let mut output = Vec::new();
        let error = Worker::new(MockEngine::new())
            .serve(&mut input.as_slice(), &mut output)
            .unwrap_err();
        assert!(!error.to_string().contains("secret"));
        assert!(!format!("{error:?}").contains("secret"));
        let _ = (
            encode_client_hello(&hello()).unwrap(),
            encode_command(&Command::Cancel { request_id: id(1) }).unwrap(),
            encode_event(&Event::Cancelled { request_id: id(1) }).unwrap(),
        );
    }
}
