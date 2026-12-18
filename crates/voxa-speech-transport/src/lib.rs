//! Blocking speech IPC for dedicated pipe threads. Use one writer per pipe.
//! Read the hello first and negotiate via the protocol crate before reading
//! requests or events. Close the connection on any error (no resynchronization).
//! Only a clean EOF between frames yields Ok(None). Keep logs on stderr.

#![forbid(unsafe_code)]

use std::io::{self, ErrorKind, Read, Write};
use voxa_speech_protocol::{
    self as protocol, ClientHello, Command, Event, MAX_AUDIO_CHUNKS, MAX_CHUNK_SAMPLES, RequestId,
    WorkerHello,
};

const JSON: u8 = 1;
const PCM: u8 = 2;
/// Includes room for worst-case JSON escaping of a transcript and model path.
pub const MAX_CONTROL_BYTES: usize = 128 * 1024;
const METADATA: usize = 8 + 4;

/// Worker input after negotiation. Never log the payload.
pub enum Input {
    Command(Command),
    Audio {
        request_id: RequestId,
        sequence: u32,
        samples: Vec<i16>,
    },
}

fn invalid() -> io::Error {
    io::Error::new(ErrorKind::InvalidData, "invalid speech frame")
}

fn checked<T>(result: Result<T, protocol::ProtocolError>) -> io::Result<T> {
    result.map_err(|error| io::Error::new(ErrorKind::InvalidData, error))
}

fn valid_length(kind: u8, len: usize) -> bool {
    match kind {
        JSON => (1..=MAX_CONTROL_BYTES).contains(&len),
        PCM => {
            (METADATA + 2..=METADATA + 2 * MAX_CHUNK_SAMPLES as usize).contains(&len)
                && len.is_multiple_of(2)
        }
        _ => false,
    }
}

fn read_header(reader: &mut impl Read, allowed: &[u8]) -> io::Result<Option<(u8, usize)>> {
    let mut kind = [0];
    loop {
        match reader.read(&mut kind) {
            Ok(0) => return Ok(None),
            Ok(_) => break,
            Err(e) if e.kind() == ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        }
    }
    // A peer that sent an impossible tag may never send a length.
    if !allowed.contains(&kind[0]) {
        return Err(invalid());
    }
    let mut size = [0; 4];
    reader.read_exact(&mut size)?;
    let len = u32::from_le_bytes(size) as usize;
    if !valid_length(kind[0], len) {
        return Err(invalid());
    }
    Ok(Some((kind[0], len)))
}

fn read_json<T>(
    reader: &mut impl Read,
    len: usize,
    decode: fn(&[u8]) -> Result<T, protocol::ProtocolError>,
) -> io::Result<T> {
    let mut data = vec![0; len];
    reader.read_exact(&mut data)?;
    checked(decode(&data))
}

fn read_control<T>(
    reader: &mut impl Read,
    decode: fn(&[u8]) -> Result<T, protocol::ProtocolError>,
) -> io::Result<Option<T>> {
    match read_header(reader, &[JSON])? {
        None => Ok(None),
        Some((_, len)) => read_json(reader, len, decode).map(Some),
    }
}

pub fn read_client_hello(reader: &mut impl Read) -> io::Result<Option<ClientHello>> {
    read_control(reader, protocol::decode_client_hello)
}

pub fn read_worker_hello(reader: &mut impl Read) -> io::Result<Option<WorkerHello>> {
    read_control(reader, protocol::decode_worker_hello)
}

pub fn read_event(reader: &mut impl Read) -> io::Result<Option<Event>> {
    read_control(reader, protocol::decode_event)
}

pub fn read_input(reader: &mut impl Read) -> io::Result<Option<Input>> {
    let Some((kind, len)) = read_header(reader, &[JSON, PCM])? else {
        return Ok(None);
    };
    if kind == JSON {
        return read_json(reader, len, protocol::decode_command)
            .map(Input::Command)
            .map(Some);
    }
    let mut id = [0; 8];
    let mut seq = [0; 4];
    reader.read_exact(&mut id)?;
    reader.read_exact(&mut seq)?;
    let request_id = checked(RequestId::new(u64::from_le_bytes(id)))?;
    let sequence = u32::from_le_bytes(seq);
    if !(1..=MAX_AUDIO_CHUNKS).contains(&sequence) {
        return Err(invalid());
    }
    let mut bytes = vec![0; len - METADATA];
    reader.read_exact(&mut bytes)?;
    let samples = bytes
        .as_chunks::<2>()
        .0
        .iter()
        .map(|b| i16::from_le_bytes(*b))
        .collect();
    Ok(Some(Input::Audio {
        request_id,
        sequence,
        samples,
    }))
}

fn write_frame(writer: &mut impl Write, kind: u8, payload: &[u8]) -> io::Result<()> {
    if !valid_length(kind, payload.len()) {
        return Err(invalid());
    }
    writer.write_all(&[kind])?;
    writer.write_all(&(payload.len() as u32).to_le_bytes())?;
    writer.write_all(payload)?;
    writer.flush()
}

pub fn write_client_hello(writer: &mut impl Write, hello: &ClientHello) -> io::Result<()> {
    write_frame(
        writer,
        JSON,
        &checked(protocol::encode_client_hello(hello))?,
    )
}

pub fn write_worker_hello(writer: &mut impl Write, hello: &WorkerHello) -> io::Result<()> {
    write_frame(
        writer,
        JSON,
        &checked(protocol::encode_worker_hello(hello))?,
    )
}

pub fn write_command(writer: &mut impl Write, command: &Command) -> io::Result<()> {
    write_frame(writer, JSON, &checked(protocol::encode_command(command))?)
}

pub fn write_event(writer: &mut impl Write, event: &Event) -> io::Result<()> {
    write_frame(writer, JSON, &checked(protocol::encode_event(event))?)
}

pub fn write_audio(
    writer: &mut impl Write,
    request_id: RequestId,
    sequence: u32,
    samples: &[i16],
) -> io::Result<()> {
    checked(RequestId::new(request_id.get()))?;
    if !(1..=MAX_AUDIO_CHUNKS).contains(&sequence)
        || !(1..=MAX_CHUNK_SAMPLES as usize).contains(&samples.len())
    {
        return Err(invalid());
    }
    let mut payload = Vec::with_capacity(METADATA + 2 * samples.len());
    payload.extend(request_id.get().to_le_bytes());
    payload.extend(sequence.to_le_bytes());
    payload.extend(samples.iter().flat_map(|s| s.to_le_bytes()));
    write_frame(writer, PCM, &payload)
}
