//! Run this test executable as both peers. Disable libtest so its progress
//! messages cannot contaminate the child's protocol stream.
use std::io;
use std::process::{Command as Process, Stdio};
use voxa_speech_protocol::{ClientHello, Command, Event, Handshake, RequestId};
use voxa_speech_transport::*;

fn peer() -> io::Result<()> {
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
    for disconnect in [false, true] {
        let mut child = Process::new(std::env::current_exe().unwrap())
            .arg("--peer")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        if disconnect {
            drop(child.stdout.take());
        }
        let mut pipe = child.stdin.take().unwrap();
        let hello = ClientHello::new("test").unwrap();
        write_client_hello(&mut pipe, &hello).unwrap();
        let request_id = RequestId::new(2).unwrap();
        if !disconnect {
            write_command(
                &mut pipe,
                &Command::Ping {
                    request_id: RequestId::FIRST,
                },
            )
            .unwrap();
            write_audio(&mut pipe, request_id, 1, &[i16::MIN, -1, 0, i16::MAX]).unwrap();
        }
        drop(pipe);
        let result = child.wait_with_output().unwrap();
        if disconnect {
            assert_eq!(result.status.code(), Some(1));
            assert_eq!(result.stderr, b"BrokenPipe\n");
            continue;
        }
        assert!(result.status.success());
        assert_eq!(result.stderr, b"ready\n");
        let mut output = result.stdout.as_slice();
        let mut handshake = Handshake::new();
        handshake.offer_client_hello(hello).unwrap();
        handshake
            .accept_worker_hello(read_worker_hello(&mut output).unwrap().unwrap())
            .unwrap();
        assert_eq!(
            read_event(&mut output).unwrap(),
            Some(Event::Pong {
                request_id: RequestId::FIRST
            })
        );
        assert_eq!(
            read_event(&mut output).unwrap(),
            Some(Event::AudioAck {
                request_id,
                sequence: 1,
                samples: 4
            })
        );
        assert!(read_event(&mut output).unwrap().is_none());
    }
}
