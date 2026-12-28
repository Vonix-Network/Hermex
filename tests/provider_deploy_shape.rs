//! Regression: named OpenAI-compatible custom providers (Deploy) reject an explicit empty
//! `tools: []` array with HTTP 400 ("tools must contain at least one tool"). Tools must be
//! omitted when no tool definitions are attached, while non-empty tool lists stay intact.

use hermes_agent_rs::provider::{
    LocalOpenAiProvider, Provider, ProviderMessage, ProviderToolCallingRequest,
};
use serde_json::Value;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpListener;
use std::sync::{Arc, Mutex};
use std::thread;

fn capture_once() -> (String, Arc<Mutex<Option<Value>>>, thread::JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback");
    let port = listener.local_addr().unwrap().port();
    let captured = Arc::new(Mutex::new(None));
    let sink = Arc::clone(&captured);
    let handle = thread::spawn(move || {
        let Ok((stream, _)) = listener.accept() else {
            return;
        };
        let mut reader = BufReader::new(stream.try_clone().unwrap());
        let mut request_line = String::new();
        let _ = reader.read_line(&mut request_line);
        let mut length = 0usize;
        loop {
            let mut line = String::new();
            if reader.read_line(&mut line).unwrap_or(0) == 0 || line.trim().is_empty() {
                break;
            }
            if let Some((name, value)) = line.split_once(':') {
                if name.eq_ignore_ascii_case("content-length") {
                    length = value.trim().parse().unwrap_or(0);
                }
            }
        }
        let mut body = vec![0u8; length];
        let _ = reader.read_exact(&mut body);
        *sink.lock().unwrap() = serde_json::from_slice::<Value>(&body).ok();
        let payload = r#"{"id":"fixture","object":"chat.completion","model":"deepseek-ai/deepseek-v4.1-flash-1214","choices":[{"index":0,"message":{"role":"assistant","content":"OK"},"finish_reason":"stop"}],"usage":{"prompt_tokens":1,"completion_tokens":1,"total_tokens":2}}"#;
        let response = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
            payload.len(),
            payload
        );
        let mut stream = stream;
        let _ = stream.write_all(response.as_bytes());
        let _ = stream.flush();
    });
    (format!("http://127.0.0.1:{port}/api/v1"), captured, handle)
}

#[test]
fn empty_tools_are_omitted_for_local_openai_compatible_requests() {
    let (base, captured, handle) = capture_once();
    let provider = LocalOpenAiProvider::new(&base, "deepseek-ai/deepseek-v4.1-flash-1214");
    let messages = vec![ProviderMessage::user("Reply with exactly OK")];
    let request = ProviderToolCallingRequest {
        model: "deepseek-ai/deepseek-v4.1-flash-1214",
        messages: &messages,
        tools: &[],
        system: None,
    };
    let response = provider
        .execute_tool_calling(&request)
        .expect("empty-tools request succeeds");
    assert_eq!(response.content, "OK");
    handle.join().expect("fixture thread");
    let body = captured
        .lock()
        .unwrap()
        .clone()
        .expect("captured request body");
    assert_eq!(body["model"], "deepseek-ai/deepseek-v4.1-flash-1214");
    assert_eq!(body["stream"], false);
    assert!(
        body.get("tools").is_none(),
        "empty tools must be omitted, body: {body}"
    );
}

#[test]
fn non_empty_tools_are_preserved() {
    let (base, captured, handle) = capture_once();
    let provider = LocalOpenAiProvider::new(&base, "deepseek-ai/deepseek-v4.1-flash-1214");
    let messages = vec![ProviderMessage::user("use a tool")];
    let tools = vec![serde_json::json!({
        "type": "function",
        "function": {
            "name": "echo",
            "description": "echo text",
            "parameters": {"type": "object", "properties": {"text": {"type": "string"}}}
        }
    })];
    let request = ProviderToolCallingRequest {
        model: "deepseek-ai/deepseek-v4.1-flash-1214",
        messages: &messages,
        tools: &tools,
        system: None,
    };
    provider
        .execute_tool_calling(&request)
        .expect("tools request succeeds");
    handle.join().expect("fixture thread");
    let body = captured
        .lock()
        .unwrap()
        .clone()
        .expect("captured request body");
    assert_eq!(body["tools"].as_array().map(Vec::len), Some(1));
    assert_eq!(body["tools"][0]["function"]["name"], "echo");
}
