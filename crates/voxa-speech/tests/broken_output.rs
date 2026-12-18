//! Keep this test in its own process. A concurrent fork can inherit the
//! stdout reader until exec, allowing a write after the parent closes it.
mod common;

use common::handshaken_worker;
use std::{io::Write, thread, time::Duration};
use voxa_speech_protocol::{Command, ModelPath, ModelSpec, RequestId};
use voxa_speech_transport::write_command;

#[test]
fn executable_exits_on_broken_output_pipe_without_leaking_command() {
    thread::spawn(|| {
        thread::sleep(Duration::from_secs(15));
        eprintln!("worker integration test timed out");
        std::process::exit(2);
    });
    let (child, mut stdin, stdout) = handshaken_worker();
    drop(stdout);
    let private = "/private/secret/model.gguf";
    write_command(
        &mut stdin,
        &Command::LoadModel {
            request_id: RequestId::FIRST,
            model: ModelSpec::CustomGguf {
                path: ModelPath::new(private).unwrap(),
            },
            unload_after_minutes: None,
        },
    )
    .unwrap();
    stdin.flush().unwrap();
    drop(stdin);
    let output = child.wait_with_output().unwrap();
    assert_eq!(output.status.code(), Some(1), "{output:?}");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.starts_with("voxa-speech: "), "{stderr:?}");
    assert!(!stderr.contains("private"), "{stderr:?}");
    assert!(!stderr.contains("secret"), "{stderr:?}");
}
