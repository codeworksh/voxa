use std::{
    io::BufReader,
    process::{Child, ChildStdin, ChildStdout, Command, Stdio},
};
use voxa_speech_protocol::{ClientHello, Handshake};
use voxa_speech_transport::{read_worker_hello, write_client_hello};

pub fn handshaken_worker() -> (Child, ChildStdin, BufReader<ChildStdout>) {
    let mut child = Command::new(env!("CARGO_BIN_EXE_voxa-speech"))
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
    (child, stdin, stdout)
}
