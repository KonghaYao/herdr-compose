#![allow(dead_code)]
use std::collections::BTreeMap;
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::mpsc;
use std::thread;
use std::time::Duration;

use herdr_board::board::{BoardClient, Secret};
use herdr_board::config::{Connection, DurationValue, Scope};
use serde_json::{json, Value};

pub struct Request {
    pub method: String,
    pub path: String,
    pub headers: BTreeMap<String, String>,
    pub body: Value,
}
pub struct Reply {
    pub status: u16,
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
}
impl Reply {
    pub fn json(status: u16, value: Value) -> Self {
        Self {
            status,
            headers: vec![],
            body: serde_json::to_vec(&value).unwrap(),
        }
    }
}
pub struct Server {
    pub url: String,
    done: mpsc::Receiver<()>,
    thread: thread::JoinHandle<()>,
}
impl Server {
    pub fn start(
        count: usize,
        handler: impl Fn(usize, Request, &str) -> Reply + Send + 'static,
    ) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let url = format!("http://{}/api/board", listener.local_addr().unwrap());
        let base = url.clone();
        let (sender, done) = mpsc::channel();
        let thread = thread::spawn(move || {
            let deadline = std::time::Instant::now() + Duration::from_secs(15);
            for index in 0..count {
                let mut stream = loop {
                    match listener.accept() {
                        Ok((stream, _)) => break stream,
                        Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                            assert!(
                                std::time::Instant::now() < deadline,
                                "fake server did not receive all expected requests"
                            );
                            thread::sleep(Duration::from_millis(2));
                        }
                        Err(_) => panic!("fake server accept failed"),
                    }
                };
                stream.set_nonblocking(false).unwrap();
                stream
                    .set_read_timeout(Some(Duration::from_secs(5)))
                    .unwrap();
                stream
                    .set_write_timeout(Some(Duration::from_secs(5)))
                    .unwrap();
                let request = read_request(&mut stream);
                let reply = handler(index, request, &base);
                let mut head = format!("HTTP/1.1 {} Test\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n", reply.status, reply.body.len());
                for (key, value) in reply.headers {
                    head.push_str(&format!("{key}: {value}\r\n"));
                }
                head.push_str("\r\n");
                if stream.write_all(head.as_bytes()).is_ok() {
                    let _ = stream.write_all(&reply.body);
                }
            }
            sender.send(()).unwrap();
        });
        Self { url, done, thread }
    }
    pub fn finish(self) {
        assert!(
            self.done.recv_timeout(Duration::from_secs(16)).is_ok(),
            "fake server failed"
        );
        assert!(self.thread.join().is_ok(), "fake server panicked");
    }
}
fn read_request(stream: &mut TcpStream) -> Request {
    let mut bytes = Vec::new();
    let mut byte = [0];
    while !bytes.ends_with(b"\r\n\r\n") {
        assert_eq!(stream.read(&mut byte).unwrap(), 1);
        bytes.push(byte[0]);
        assert!(bytes.len() < 64 * 1024);
    }
    let text = String::from_utf8(bytes).unwrap();
    let mut lines = text.split("\r\n");
    let mut first = lines.next().unwrap().split_whitespace();
    let method = first.next().unwrap().to_owned();
    let path = first.next().unwrap().to_owned();
    let headers: BTreeMap<_, _> = lines
        .filter_map(|line| line.split_once(':'))
        .map(|(k, v)| (k.to_ascii_lowercase(), v.trim().to_owned()))
        .collect();
    let len = headers
        .get("content-length")
        .map(|v| v.parse::<usize>().unwrap())
        .unwrap_or(0);
    assert!(len < 1024 * 1024);
    let mut body = vec![0; len];
    stream.read_exact(&mut body).unwrap();
    let body = if body.is_empty() {
        Value::Null
    } else {
        serde_json::from_slice(&body).unwrap()
    };
    Request {
        method,
        path,
        headers,
        body,
    }
}
pub fn token() -> String {
    hex::encode(rand::random::<[u8; 32]>())
}
pub fn connection(url: &str) -> Connection {
    Connection {
        url: url.into(),
        token_env: Some("HERDR_BOARD_TEST_MISSING".into()),
        token_file: None,
        can: Some("team/=read,post,label".into()),
        timeout: DurationValue(Duration::from_secs(2)),
        allow_insecure: false,
    }
}
pub fn client(url: &str) -> BoardClient {
    BoardClient::new(
        &connection(url),
        "test-agent",
        Secret::new(token()).unwrap(),
    )
    .unwrap()
}
pub fn discovery(url: &str) -> Value {
    json!({"version":"0.60.0","url":url,"audience":url,"team_id":"team","project_id":"project","sync":false})
}
pub fn me(owner: &str) -> Value {
    json!({"actor":format!("{owner}+test-agent"),"principal":owner,"profile":"test-agent","handle":"tester","can":{"team":["read","post","label"]}})
}
pub fn message(id: &str) -> Value {
    json!({"id":id,"channel":"team","text":"hello","thread":"internal-key","by":{"actor":"owner+test-agent","principal":"owner"},"createdAt":"2026-01-01T00:00:00.000Z","version":2,"revision":1,"author":{"handle":"tester"}})
}
pub fn manifest() -> &'static str {
    "version: 1\nname: team\nboard:\n  mode: external\n  connection: shared\n  channel: team\n  allowed_owners: [owner]\nagents:\n  scout:\n    profile: test-agent\n"
}
pub fn scope() -> Scope {
    Scope {
        board_url: "http://localhost/api/board".into(),
        team: "team".into(),
        channel: "team".into(),
        allowed_owners: vec!["owner".into()],
        acceptors: vec![],
        generation: 1,
        accepts: vec![],
        agent: "scout".into(),
        profile: "test-agent".into(),
        principal: "owner".into(),
    }
}
