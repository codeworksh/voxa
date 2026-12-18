use std::io::{self, ErrorKind, Read, Write};
use voxa_speech_protocol::{Command, MAX_AUDIO_CHUNKS, MAX_CHUNK_SAMPLES, RequestId};
use voxa_speech_transport::*;

#[derive(Default)]
struct Fragmented(Vec<u8>);

impl Write for Fragmented {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.0.write(&buf[..buf.len().min(2)])
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}
struct Bytes<'a>(&'a [u8]);
impl Read for Bytes<'_> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let n = buf.len().min(1);
        self.0.read(&mut buf[..n])
    }
}

#[test]
fn fragmented_back_to_back_frames() {
    let mut stream = Fragmented::default();
    let request_id = RequestId::new(u64::MAX).unwrap();
    let command = Command::Ping { request_id };
    write_command(&mut stream, &command).unwrap();
    let samples = vec![-1234; MAX_CHUNK_SAMPLES as usize];
    write_audio(&mut stream, request_id, MAX_AUDIO_CHUNKS, &samples).unwrap();
    let mut input = Bytes(&stream.0);
    assert!(matches!(read_input(&mut input).unwrap(),Some(Input::Command(c)) if c == command));
    assert!(
        matches!(read_input(&mut input).unwrap(),Some(Input::Audio{request_id:id,sequence:MAX_AUDIO_CHUNKS,samples:data}) if id == request_id && data == samples)
    );
    assert!(read_input(&mut input).unwrap().is_none());
}

#[test]
fn truncated_frames_are_not_clean_disconnects() {
    let mut audio = vec![];
    let mut control = vec![];
    let request_id = RequestId::FIRST;
    write_command(&mut control, &Command::Cancel { request_id }).unwrap();
    write_audio(&mut audio, request_id, 2, &[-2, 256]).unwrap();
    assert!(
        audio
            == [
                2, 16, 0, 0, 0, 1, 0, 0, 0, 0, 0, 0, 0, 2, 0, 0, 0, 254, 255, 0, 1
            ]
    );
    assert_eq!(
        read_event(&mut audio.as_slice()).unwrap_err().kind(),
        ErrorKind::InvalidData
    );
    for data in [audio, control] {
        for end in 1..data.len() {
            assert_eq!(
                read_input(&mut &data[..end]).err().unwrap().kind(),
                ErrorKind::UnexpectedEof
            );
        }
    }
}

#[test]
fn invalid_headers_fail_without_payload_reads() {
    for (tag, len) in [
        (0, 1u32),
        (3, 1),
        (1, 0),
        (1, MAX_CONTROL_BYTES as u32 + 1),
        (1, u32::MAX),
        (2, 0),
        (2, 12),
        (2, 15),
        (2, 14 + 2 * MAX_CHUNK_SAMPLES),
    ] {
        let mut frame = vec![tag];
        frame.extend(len.to_le_bytes());
        assert_eq!(
            read_input(&mut frame.as_slice()).err().unwrap().kind(),
            ErrorKind::InvalidData
        );
    }
}

#[test]
fn reject_invalid_audio_before_writing_or_reading_samples() {
    let mut data = vec![];
    let id = RequestId::FIRST;
    for (seq, count) in [
        (0, 1),
        (MAX_AUDIO_CHUNKS + 1, 1),
        (1, 0),
        (1, MAX_CHUNK_SAMPLES + 1),
    ] {
        assert!(write_audio(&mut data, id, seq, &vec![0; count as usize]).is_err());
        assert!(data.is_empty());
    }
    for index in [5, 13] {
        data.clear();
        write_audio(&mut data, id, 1, &[0]).unwrap();
        data[index] = 0;
        assert_eq!(
            read_input(&mut &data[..17]).err().unwrap().kind(),
            ErrorKind::InvalidData
        );
    }
}

#[test]
fn malformed_control_is_redacted() {
    let error = read_input(&mut &b"\x01\x06\0\0\0secret"[..]).err().unwrap();
    assert_eq!(error.kind(), ErrorKind::InvalidData);
    assert!(!format!("{error:?}").contains("secret"));
}

#[test]
fn writes_flush_before_waiting_for_a_response() {
    let mut buffered = io::BufWriter::new(Vec::new());
    let request_id = RequestId::FIRST;
    write_command(&mut buffered, &Command::Ping { request_id }).unwrap();
    let mut wire = buffered.get_ref().as_slice();
    assert!(matches!(
        read_input(&mut wire),
        Ok(Some(Input::Command(Command::Ping { .. })))
    ));
    assert!(wire.is_empty());
}

#[test]
fn impossible_kinds_fail_before_waiting_for_a_length() {
    // The peer may be waiting for our reply with the pipe still open.
    assert_eq!(
        read_input(&mut &[0xff][..]).err().unwrap().kind(),
        ErrorKind::InvalidData
    );
    assert_eq!(
        read_event(&mut &[2][..]).unwrap_err().kind(),
        ErrorKind::InvalidData
    );
    assert_eq!(
        read_client_hello(&mut &[2][..]).err().unwrap().kind(),
        ErrorKind::InvalidData
    );
    assert_eq!(
        read_worker_hello(&mut &[2][..]).err().unwrap().kind(),
        ErrorKind::InvalidData
    );
}

#[test]
fn control_limit_applies_to_responses_including_escaped_text() {
    use voxa_speech_protocol::{Event, MAX_TEXT_UTF16};
    let event = Event::Partial {
        request_id: RequestId::FIRST,
        sequence: 1,
        text: "\0".repeat(MAX_TEXT_UTF16),
    };
    let mut frame = Vec::new();
    write_event(&mut frame, &event).unwrap();
    let mut input = Bytes(&frame);
    assert_eq!(read_event(&mut input).unwrap(), Some(event));
    assert!(read_event(&mut input).unwrap().is_none());
    assert_eq!(
        read_event(&mut &frame[..frame.len() - 1])
            .unwrap_err()
            .kind(),
        ErrorKind::UnexpectedEof
    );

    let mut header = vec![1];
    header.extend((MAX_CONTROL_BYTES as u32).to_le_bytes());
    assert_eq!(
        read_event(&mut header.as_slice()).unwrap_err().kind(),
        ErrorKind::UnexpectedEof
    );
    header[1..].copy_from_slice(&(MAX_CONTROL_BYTES as u32 + 1).to_le_bytes());
    assert_eq!(
        read_event(&mut header.as_slice()).unwrap_err().kind(),
        ErrorKind::InvalidData
    );
}
