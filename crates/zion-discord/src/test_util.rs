//! Local sockets for transport tests. Nothing here dials Discord.

use futures_util::{Sink, SinkExt, Stream, StreamExt};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio_tungstenite::tungstenite::Message;

pub fn set_token(name: &str, value: &str) {
    // Safety: callers pass a test-specific variable name and do not unset it.
    // `set_var` is unsafe because unsynchronized C getenv can race; Rust's
    // environment lock covers `std::env::var`.
    unsafe { std::env::set_var(name, value) }
}

pub struct HttpRequest {
    pub head: String,
    pub body: String,
}

impl HttpRequest {
    pub fn target(&self) -> &str {
        self.head.lines().next().unwrap_or("")
    }
}

pub fn http_header<'a>(head: &'a str, name: &str) -> Option<&'a str> {
    for line in head.split("\r\n") {
        if let Some((key, value)) = line.split_once(':') {
            if key.eq_ignore_ascii_case(name) {
                return Some(value.trim());
            }
        }
    }
    None
}

pub async fn read_http_request(stream: &mut TcpStream) -> Option<HttpRequest> {
    let mut buf = Vec::new();
    let mut tmp = [0u8; 2048];
    loop {
        if let Some(split) = header_end(&buf) {
            let head = String::from_utf8_lossy(&buf[..split.saturating_sub(4)]).into_owned();
            let len = content_length(&head);
            while buf.len() < split + len {
                let n = stream.read(&mut tmp).await.ok()?;
                if n == 0 {
                    break;
                }
                buf.extend_from_slice(&tmp[..n]);
            }
            let end = (split + len).min(buf.len());
            let body = String::from_utf8_lossy(&buf[split..end]).into_owned();
            return Some(HttpRequest { head, body });
        }
        let n = stream.read(&mut tmp).await.ok()?;
        if n == 0 {
            return None;
        }
        buf.extend_from_slice(&tmp[..n]);
        if buf.len() > 1024 * 1024 {
            return None;
        }
    }
}

pub async fn write_http_response(
    stream: &mut TcpStream,
    status: u16,
    headers: &[(&str, &str)],
    body: &str,
) {
    let reason = match status {
        200 => "OK",
        429 => "Too Many Requests",
        404 => "Not Found",
        _ => "Error",
    };
    let mut text = format!(
        "HTTP/1.1 {status} {reason}\r\nContent-Length: {}\r\nConnection: close\r\n",
        body.len()
    );
    for (name, value) in headers {
        text.push_str(name);
        text.push_str(": ");
        text.push_str(value);
        text.push_str("\r\n");
    }
    text.push_str("\r\n");
    text.push_str(body);
    let _ = stream.write_all(text.as_bytes()).await;
}

fn header_end(buf: &[u8]) -> Option<usize> {
    buf.windows(4)
        .position(|window| window == b"\r\n\r\n")
        .map(|index| index + 4)
}

fn content_length(head: &str) -> usize {
    http_header(head, "content-length")
        .and_then(|value| value.parse().ok())
        .unwrap_or(0)
}

pub async fn recv_ws_text<S>(socket: &mut S) -> Option<String>
where
    S: Stream<Item = Result<Message, tokio_tungstenite::tungstenite::Error>>
        + Sink<Message, Error = tokio_tungstenite::tungstenite::Error>
        + Unpin,
{
    while let Some(message) = socket.next().await {
        match message.ok()? {
            Message::Text(text) => return Some(text),
            Message::Ping(payload) => {
                if socket.send(Message::Pong(payload)).await.is_err() {
                    return None;
                }
            }
            Message::Close(_) => return None,
            _ => {}
        }
    }
    None
}

pub async fn send_ws_text<S>(socket: &mut S, text: &str) -> bool
where
    S: Sink<Message, Error = tokio_tungstenite::tungstenite::Error> + Unpin,
{
    socket.send(Message::text(text)).await.is_ok()
}
