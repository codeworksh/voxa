//! Run this test executable as both peers. Disable libtest so its progress
//! messages cannot contaminate the child's protocol stream.
use std::io::{self, Write};
use std::process::{Command as Process, Stdio};
use voxa_speech_protocol::{ClientHello, Command, Event, Handshake, RequestId};
use voxa_speech_transport::*;

fn peer() -> io::Result<()> {
    // Bound the test even if a missing flush leaves both peers reading.
    std::thread::spawn(|| {
        std::thread::sleep(std::time::Duration::from_secs(15));
        std::process::exit(2);
    });
    let mut input = io::stdin().lock();
    let mut output = io::stdout().lock();
    let hello = read_client_hello(&mut input)?.unwrap();
    let reply = Handshake::new().accept_client_hello(hello).unwrap();
    write_worker_hello(&mut output, &reply)?;
    eprintln!("ready");
    while let Some(frame) = read_input(&mut input)? {
        let event = match frame {
            Input::Command(Command::Ping { request_id }) => Event::Pong { request_id },
            Input::Audio {
                request_id,
                sequence,
                samples,
            } => {
                assert!(samples == [i16::MIN, -1, 0, i16::MAX]);
                Event::AudioAck {
                    request_id,
                    sequence,
                    samples: samples.len() as u32,
                }
            }
            _ => panic!("unexpected test input"),
        };
        write_event(&mut output, &event)?;
    }
    Ok(())
}

fn main() {
    if std::env::args().nth(1).as_deref() == Some("--peer") {
        if let Err(e) = peer() {
            eprintln!("{:?}", e.kind());
            std::process::exit(1);
        }
        return;
    }
    enum Case {
        Exchange,
        ClosedOutput,
        TruncatedInput,
    }
    for case in [Case::Exchange, Case::ClosedOutput, Case::TruncatedInput] {
        let mut child = Process::new(std::env::current_exe().unwrap())
            .arg("--peer")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        if matches!(case, Case::ClosedOutput) {
            drop(child.stdout.take());
        }
        let mut pipe = child.stdin.take().unwrap();
        let hello = ClientHello::new("test").unwrap();
        write_client_hello(&mut pipe, &hello).unwrap();
        if matches!(case, Case::ClosedOutput) {
            drop(pipe);
            let result = child.wait_with_output().unwrap();
            assert_eq!(result.status.code(), Some(1));
            assert_eq!(result.stderr, b"BrokenPipe\n");
            continue;
        }

        // Verify the worker flushes each response while stdin is still open.
        let mut output = child.stdout.take().unwrap();
        let mut handshake = Handshake::new();
        handshake.offer_client_hello(hello).unwrap();
        handshake
            .accept_worker_hello(read_worker_hello(&mut output).unwrap().unwrap())
            .unwrap();
        if matches!(case, Case::TruncatedInput) {
            pipe.write_all(&[2, 14, 0, 0, 0, 1]).unwrap();
            drop(pipe);
            assert!(read_event(&mut output).unwrap().is_none());
            let result = child.wait_with_output().unwrap();
            assert_eq!(result.status.code(), Some(1));
            assert_eq!(result.stderr, b"ready\nUnexpectedEof\n");
            continue;
        }
        let request_id = RequestId::new(2).unwrap();
        write_command(
            &mut pipe,
            &Command::Ping {
                request_id: RequestId::FIRST,
            },
        )
        .unwrap();
        assert_eq!(
            read_event(&mut output).unwrap(),
            Some(Event::Pong {
                request_id: RequestId::FIRST
            })
        );
        write_audio(&mut pipe, request_id, 1, &[i16::MIN, -1, 0, i16::MAX]).unwrap();
        assert_eq!(
            read_event(&mut output).unwrap(),
            Some(Event::AudioAck {
                request_id,
                sequence: 1,
                samples: 4
            })
        );
        drop(pipe);
        assert!(read_event(&mut output).unwrap().is_none());
        let result = child.wait_with_output().unwrap();
        assert!(result.status.success());
        assert_eq!(result.stderr, b"ready\n");
    }
}
