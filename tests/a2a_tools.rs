//! Production-dispatch tests for the A2A client lane. Network behavior is
//! proven against a loopback fixture server; no external peer is contacted.

use hermes_agent_rs::home::ProfileHome;
use hermes_agent_rs::tools::{DispatchOutcome, DispatchRequest, DispatchStatus, ToolRuntime};
use serde_json::{json, Value};
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;

static COUNTER: AtomicU64 = AtomicU64::new(0);

fn temp_home(label: &str) -> ProfileHome {
    let n = COUNTER.fetch_add(1, Ordering::Relaxed);
    let root = std::env::temp_dir().join(format!("rume-a2a-{label}-{}-{n}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&root, std::fs::Permissions::from_mode(0o700)).unwrap();
    }
    let home =
        ProfileHome::resolve_from(Some("default"), Some(root.into_os_string()), None).unwrap();
    home.ensure().unwrap();
    home
}

fn dispatch(runtime: &ToolRuntime, tool: &str, args: Value) -> DispatchOutcome {
    runtime.dispatch(DispatchRequest::new(tool, &args.to_string()))
}

fn string_payload(outcome: &DispatchOutcome) -> String {
    let value: Value = serde_json::from_str(&outcome.content).expect("string payload is JSON");
    value.as_str().expect("payload is a string").to_owned()
}

fn write_config(home: &ProfileHome, body: &str) {
    std::fs::write(home.config_path(), body).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(home.config_path(), std::fs::Permissions::from_mode(0o600))
            .unwrap();
    }
}

fn read_request(stream: &mut TcpStream) -> String {
    let mut reader = BufReader::new(stream.try_clone().unwrap());
    let mut head = String::new();
    loop {
        let mut line = String::new();
        let read = reader.read_line(&mut line).unwrap();
        if read == 0 || line == "\r\n" {
            head.push_str(&line);
            break;
        }
        head.push_str(&line);
    }
    let content_length = head
        .lines()
        .find_map(|line| {
            let (name, value) = line.split_once(':')?;
            name.eq_ignore_ascii_case("content-length")
                .then(|| value.trim().parse::<usize>().ok())
                .flatten()
        })
        .unwrap_or(0);
    let mut body = vec![0u8; content_length];
    if content_length > 0 {
        reader.read_exact(&mut body).unwrap();
    }
    format!("{head}{}", String::from_utf8_lossy(&body))
}

fn request_host(request: &str) -> String {
    request
        .lines()
        .find_map(|line| {
            let (name, value) = line.split_once(':')?;
            name.eq_ignore_ascii_case("host")
                .then(|| value.trim().to_owned())
        })
        .unwrap_or_else(|| "127.0.0.1".to_owned())
}

/// Serve exactly `count` requests on a loopback port. `respond` receives the
/// full raw request and returns a JSON body.
fn serve(
    count: usize,
    respond: impl Fn(&str) -> String + Send + Sync + 'static,
) -> (String, Arc<Mutex<Vec<String>>>, JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap();
    let requests = Arc::new(Mutex::new(Vec::new()));
    let captured = Arc::clone(&requests);
    let handle = std::thread::spawn(move || {
        for _ in 0..count {
            let (mut stream, _) = listener.accept().unwrap();
            let request = read_request(&mut stream);
            captured.lock().unwrap().push(request.clone());
            let body = respond(&request);
            let response = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body.len(),
                body
            );
            stream.write_all(response.as_bytes()).unwrap();
        }
    });
    (format!("http://{address}"), requests, handle)
}

fn agent_card(request: &str) -> String {
    let host = request_host(request);
    json!({
        "name": "Echo",
        "description": "Echoes text",
        "url": format!("http://{host}/rpc"),
        "supportedInterfaces": [
            {"protocolBinding": "JSONRPC", "protocolVersion": "1.0", "url": format!("http://{host}/rpc")}
        ],
        "capabilities": {"streaming": false, "pushNotifications": false},
        "skills": [{"id": "echo", "name": "research", "description": "Echoes research tasks"}]
    })
    .to_string()
}

fn rpc_reply(_request: &str) -> String {
    json!({
        "jsonrpc": "2.0",
        "id": "task-fixture",
        "result": {
            "task": {
                "id": "task-fixture",
                "contextId": "ctx-round",
                "status": {
                    "state": "TASK_STATE_COMPLETED",
                    "message": {"role": "ROLE_AGENT", "parts": [{"text": "interim"}]}
                },
                "artifacts": [{"artifactId": "a1", "parts": [{"text": "final answer"}]}]
            }
        }
    })
    .to_string()
}

fn a2a_responder(request: &str) -> String {
    if request.contains("/.well-known/agent-card.json") {
        agent_card(request)
    } else if request.contains("\"method\":\"SendMessage\"") {
        rpc_reply(request)
    } else {
        json!({"error": "not found"}).to_string()
    }
}

#[test]
fn a2a_list_and_history_read_the_profile_store() {
    let home = temp_home("list");
    write_config(
        &home,
        "a2a_agents:\n  echo:\n    url: http://127.0.0.1:9\n    capabilities: [research, code]\n",
    );
    let conversations = home.home.join("a2a_conversations");
    std::fs::create_dir_all(&conversations).unwrap();
    std::fs::write(
        conversations.join("ctx-demo.jsonl"),
        "{\"owner\":\"\",\"context_id\":\"ctx-demo\",\"ts\":1}\n\
         {\"ts\":2,\"role\":\"user\",\"text\":\"hello\",\"task_id\":\"t1\"}\n\
         not-json\n\
         {\"ts\":3,\"role\":\"agent\",\"text\":\"world\",\"task_id\":\"t1\"}\n",
    )
    .unwrap();

    let runtime = ToolRuntime::production_for_home(home.clone());
    let listed = dispatch(&runtime, "a2a_list", json!({}));
    assert_eq!(listed.status, DispatchStatus::Ok, "{}", listed.content);
    let text = string_payload(&listed);
    assert!(text.contains("Configured peers (1):"), "{text}");
    assert!(
        text.contains("  - echo: http://127.0.0.1:9 (auth: none) caps: research, code"),
        "{text}"
    );
    assert!(text.contains("Persisted conversations (1)"), "{text}");
    assert!(text.contains("  - ctx-demo"), "{text}");
    assert!(text.contains("Metrics:"), "{text}");

    let history = dispatch(&runtime, "a2a_history", json!({"context_id": "ctx-demo"}));
    assert_eq!(history.status, DispatchStatus::Ok);
    let text = string_payload(&history);
    assert!(
        text.contains("Conversation ctx-demo (last 2 messages):"),
        "{text}"
    );
    assert!(text.contains("[user] hello"), "{text}");
    assert!(text.contains("[agent] world"), "{text}");
    assert!(!text.contains("owner"), "{text}");

    let last = dispatch(
        &runtime,
        "a2a_history",
        json!({"context_id": "ctx-demo", "limit": 1}),
    );
    let text = string_payload(&last);
    assert!(text.contains("(last 1 messages)"), "{text}");
    assert!(!text.contains("[user] hello"), "{text}");

    let missing = dispatch(&runtime, "a2a_history", json!({"context_id": "ctx-none"}));
    assert_eq!(
        string_payload(&missing),
        "No persisted conversation for context 'ctx-none'."
    );
}

#[test]
fn a2a_call_refuses_unknown_and_unsupported_transports() {
    let home = temp_home("refuse");
    let runtime = ToolRuntime::production_for_home(home);

    let unknown = dispatch(
        &runtime,
        "a2a_call",
        json!({"agent": "nobody", "message": "hi"}),
    );
    assert_eq!(unknown.status, DispatchStatus::Ok);
    assert!(
        string_payload(&unknown).contains("unknown agent 'nobody'"),
        "{}",
        unknown.content
    );

    // An https peer is attempted through the TLS transport (there is no
    // plaintext refusal); a closed loopback port surfaces the connect failure.
    let https = dispatch(
        &runtime,
        "a2a_call",
        json!({"agent": "https://127.0.0.1:1/agent", "message": "hi"}),
    );
    let text = string_payload(&https);
    assert!(text.starts_with("Error: call to"), "{text}");
    assert!(text.contains("connect"), "{text}");
    assert!(!text.contains("not supported"), "{text}");

    let discovered = dispatch(
        &runtime,
        "a2a_discover",
        json!({"url": "https://127.0.0.1:1"}),
    );
    let text = string_payload(&discovered);
    assert!(text.starts_with("Error: could not reach"), "{text}");
    assert!(text.contains("connect"), "{text}");
    assert!(!text.contains("not supported"), "{text}");
}

#[test]
fn a2a_call_round_trip_persists_the_real_exchange() {
    let (base, requests, handle) = serve(2, a2a_responder);
    let home = temp_home("call");
    write_config(
        &home,
        &format!(
            "a2a_agents:\n  echo:\n    url: {base}\n    capabilities: [research]\n    timeout: 5\n"
        ),
    );
    let runtime = ToolRuntime::production_for_home(home.clone());

    let outcome = dispatch(
        &runtime,
        "a2a_call",
        json!({
            "agent": "echo",
            "message": "please research this",
            "context_id": "ctx-round"
        }),
    );
    assert_eq!(outcome.status, DispatchStatus::Ok, "{}", outcome.content);
    let text = string_payload(&outcome);
    assert!(
        text.starts_with("[echo · context ctx-round · completed]"),
        "{text}"
    );
    assert!(text.contains("final answer"), "{text}");

    let requests = requests.lock().unwrap().clone();
    assert_eq!(requests.len(), 2, "{requests:?}");
    assert!(
        requests[0].starts_with("GET /.well-known/agent-card.json"),
        "{:?}",
        requests[0]
    );
    assert!(
        requests[1].starts_with("POST /rpc HTTP/1.1"),
        "{:?}",
        requests[1]
    );
    assert!(
        requests[1].contains("\"method\":\"SendMessage\""),
        "{:?}",
        requests[1]
    );
    assert!(
        requests[1].contains("please research this"),
        "{:?}",
        requests[1]
    );

    let history = dispatch(&runtime, "a2a_history", json!({"context_id": "ctx-round"}));
    let text = string_payload(&history);
    assert!(text.contains("[user] please research this"), "{text}");
    assert!(text.contains("[agent] final answer"), "{text}");
    handle.join().unwrap();
}

#[test]
fn a2a_discover_summarizes_a_real_card() {
    let (base, requests, handle) = serve(1, agent_card);
    let home = temp_home("discover");
    let runtime = ToolRuntime::production_for_home(home);

    let outcome = dispatch(&runtime, "a2a_discover", json!({"url": base}));
    assert_eq!(outcome.status, DispatchStatus::Ok);
    let text = string_payload(&outcome);
    assert!(text.contains("Agent: Echo"), "{text}");
    assert!(text.contains("Description: Echoes text"), "{text}");
    assert!(text.contains("Protocol: JSONRPC v1.0"), "{text}");
    assert!(
        text.contains("Streaming: false  Push: false  Auth required: no"),
        "{text}"
    );
    assert!(text.contains("Skills (1):"), "{text}");
    assert!(
        text.contains("  - research: Echoes research tasks"),
        "{text}"
    );
    assert_eq!(requests.lock().unwrap().len(), 1);
    handle.join().unwrap();
}

#[test]
fn a2a_orchestrate_matches_capabilities_and_fans_out() {
    let (base, _requests, handle) = serve(4, a2a_responder);
    let home = temp_home("orchestrate");
    write_config(
        &home,
        &format!(
            "a2a_agents:\n  alpha:\n    url: {base}\n    capabilities: [research]\n  beta:\n    url: {base}\n    capabilities: [research]\n  gamma:\n    url: {base}\n    capabilities: [code]\n"
        ),
    );
    let runtime = ToolRuntime::production_for_home(home);

    let outcome = dispatch(
        &runtime,
        "a2a_orchestrate",
        json!({"capability": "research", "message": "fan out"}),
    );
    assert_eq!(outcome.status, DispatchStatus::Ok, "{}", outcome.content);
    let text = string_payload(&outcome);
    assert!(
        text.contains("Orchestrated 'research' to 2 peer(s):"),
        "{text}"
    );
    let alpha = text.find("--- alpha ---").expect("alpha present");
    let beta = text.find("--- beta ---").expect("beta present");
    assert!(alpha < beta, "results are sorted by peer name: {text}");
    assert!(!text.contains("--- gamma ---"), "{text}");

    let unmatched = dispatch(
        &runtime,
        "a2a_orchestrate",
        json!({"capability": "video", "message": "nope"}),
    );
    assert_eq!(
        string_payload(&unmatched),
        "Error: no configured peers advertise capability 'video'."
    );
    handle.join().unwrap();
}

#[test]
fn a2a_requires_a_bound_profile() {
    let runtime = ToolRuntime::production();
    let outcome = dispatch(&runtime, "a2a_list", json!({}));
    assert_ne!(outcome.status, DispatchStatus::Ok);
    assert!(
        outcome.content.contains("profile home is not bound"),
        "{}",
        outcome.content
    );
}
