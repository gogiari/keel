//! Out-of-band line-delimited JSON (NDJSON) TCP control server on 127.0.0.1 for `keel dt`.
//! Request: `{"cmd":"tree",...}\n` -> Response: one JSON object per line.
//! Strictly external IPC — never touches the zero-copy V8<->Rust DOM runtime boundary.

use std::io::{BufRead, BufReader, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::mpsc;
use std::time::Duration;

use winit::event_loop::EventLoopProxy;

use crate::UserEvent;

pub struct DevRequest {
    pub cmd: String,
    pub args: serde_json::Value,
    pub reply: mpsc::Sender<serde_json::Value>,
}

#[derive(Clone)]
pub enum DevtoolsSink {
    EventLoop(EventLoopProxy<UserEvent>),
    Channel(mpsc::Sender<UserEvent>),
}

impl DevtoolsSink {
    fn send(&self, event: UserEvent) -> bool {
        match self {
            Self::EventLoop(proxy) => proxy.send_event(event).is_ok(),
            Self::Channel(tx) => tx.send(event).is_ok(),
        }
    }
}

pub fn spawn(port: u16, sink: DevtoolsSink) -> std::io::Result<u16> {
    let listener = TcpListener::bind(("127.0.0.1", port))?;
    let bound = listener.local_addr()?.port();
    std::thread::Builder::new()
        .name("keel-devtools".into())
        .spawn(move || {
            for stream in listener.incoming().flatten() {
                let sink = sink.clone();
                std::thread::spawn(move || {
                    let _ = serve(stream, sink);
                });
            }
        })?;
    Ok(bound)
}

fn serve(stream: TcpStream, sink: DevtoolsSink) -> std::io::Result<()> {
    let mut writer = stream.try_clone()?;
    for line in BufReader::new(stream).lines() {
        let line = line?;
        if line.trim().is_empty() {
            continue;
        }
        let response = match serde_json::from_str::<serde_json::Value>(&line) {
            Ok(req) => {
                let cmd = req
                    .get("cmd")
                    .and_then(|c| c.as_str())
                    .unwrap_or("")
                    .to_string();
                let (tx, rx) = mpsc::channel();
                let ev = UserEvent::Devtools(DevRequest {
                    cmd,
                    args: req,
                    reply: tx,
                });
                if !sink.send(ev) {
                    serde_json::json!({ "ok": false, "error": "app is shutting down" })
                } else {
                    rx.recv_timeout(Duration::from_secs(30))
                        .unwrap_or_else(|_| serde_json::json!({ "ok": false, "error": "timeout" }))
                }
            }
            Err(e) => {
                serde_json::json!({ "ok": false, "error": format!("invalid JSON request: {e}") })
            }
        };
        writeln!(writer, "{response}")?;
        writer.flush()?;
    }
    Ok(())
}
