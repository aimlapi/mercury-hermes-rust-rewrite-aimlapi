//! End-to-end scenarios for the terminal client against a loopback provider.
//!
//! These complement the interactive PTY tests: each scenario drives the real
//! binary, a real profile gateway and a deterministic OpenAI-compatible
//! endpoint, then asserts what the user would observe on stdout or stderr.
use anyhow::{Result, ensure};
use axum::{Json, Router, http::header, routing::post};
use mercury_gateway::owner;
use serde_json::{Value, json};
use std::{path::Path, process::Stdio, time::Duration};
use tokio::{net::TcpListener, process::Command, time::timeout};

const EXE: &str = env!("CARGO_BIN_EXE_mercury-cli");
const LIMIT: Duration = Duration::from_secs(60);

fn last_user(request: &serde_json::Value) -> &str {
    request["messages"]
        .as_array()
        .and_then(|messages| {
            messages
                .iter()
                .rev()
                .find(|message| message["role"] == "user")
        })
        .and_then(|message| message["content"].as_str())
        .unwrap_or_default()
}

fn frame(payload: Value) -> String {
    format!("data: {payload}\n\n")
}

fn tool(index: u64, id: &str, name: &str, arguments: Value) -> Value {
    json!({
        "index": index,
        "id": id,
        "type": "function",
        "function": {"name": name, "arguments": arguments.to_string()},
    })
}

fn stream(chunks: &[&str], finish: Option<&str>) -> String {
    let mut body = String::new();
    for chunk in chunks {
        body.push_str(&frame(
            json!({"choices":[{"index":0,"delta":{"content":chunk}}]}),
        ));
    }
    body.push_str(&frame(
        json!({"choices":[{"index":0,"delta":{},"finish_reason":finish.unwrap_or("stop")}]}),
    ));
    body.push_str("data: [DONE]\n\n");
    body
}

async fn model(Json(request): Json<Value>) -> ([(header::HeaderName, &'static str); 1], String) {
    let text = last_user(&request);
    let tools = request["messages"]
        .as_array()
        .map(|messages| {
            messages
                .iter()
                .filter(|message| message["role"] == "tool")
                .count()
        })
        .unwrap_or_default();
    if text.contains("two tools") {
        let body = if tools == 2 {
            stream(&["both tools ran"], Some("stop"))
        } else {
            let calls = json!([
                tool(0, "clock", "get_current_time", json!({})),
                tool(
                    1,
                    "list",
                    "list_directory",
                    json!({"path": ".", "limit": 3})
                ),
            ]);
            let mut body = frame(
                json!({"choices":[{"index":0,"delta":{"tool_calls":calls},"finish_reason":"tool_calls"}]}),
            );
            body.push_str("data: [DONE]\n\n");
            body
        };
        return ([(header::CONTENT_TYPE, "text/event-stream")], body);
    }
    if text.contains("json body") {
        // The endpoint ignores the requested stream and answers with JSON.
        let body = json!({
            "id":"fixture","object":"chat.completion","model":"fixture-model",
            "choices":[{"index":0,"message":{"role":"assistant","content":"plain json"},"finish_reason":"stop"}],
        });
        return (
            [(header::CONTENT_TYPE, "application/json")],
            body.to_string(),
        );
    }
    if text.contains("empty answer") {
        return (
            [(header::CONTENT_TYPE, "text/event-stream")],
            stream(&[], Some("stop")),
        );
    }
    if text.contains("breaks midway") {
        let mut body = frame(json!({"choices":[{"index":0,"delta":{"content":"partial text"}}]}));
        body.push_str(&frame(
            json!({"error":{"message":"fixture stream failure","type":"server_error"}}),
        ));
        return ([(header::CONTENT_TYPE, "text/event-stream")], body);
    }
    (
        [(header::CONTENT_TYPE, "text/event-stream")],
        stream(&["Hello ", "terminal"], Some("stop")),
    )
}

async fn fixture() -> Result<String> {
    let socket = TcpListener::bind("127.0.0.1:0").await?;
    let url = format!("http://{}/v1", socket.local_addr()?);
    let app = Router::new().route("/v1/chat/completions", post(model));
    tokio::spawn(async move { axum::serve(socket, app).await.unwrap() });
    Ok(url)
}

fn binary(root: &Path, url: &str) -> Command {
    let mut command = Command::new(EXE);
    command
        .kill_on_drop(true)
        .stdin(Stdio::null())
        .current_dir(root)
        .env_clear()
        .env("HOME", root)
        .env("PATH", std::env::var_os("PATH").unwrap_or_default())
        .env("MERCURY_DATA_DIR", root)
        .env("MERCURY_BASE_URL", url)
        .env("MERCURY_MODEL", "fixture-model")
        .env("NO_PROXY", "127.0.0.1")
        .arg("--data-dir")
        .arg(root);
    command
}

async fn stop(root: &Path) -> Result<()> {
    if let Some(connection) = owner::discover(root).await? {
        connection.stop().await?;
    }
    Ok(())
}

async fn ask(root: &Path, url: &str, prompt: &str) -> Result<std::process::Output> {
    let output = timeout(LIMIT, binary(root, url).args(["-q", prompt]).output()).await??;
    Ok(output)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn two_tool_calls_in_one_message_both_execute() -> Result<()> {
    let profile = tempfile::tempdir()?;
    let url = fixture().await?;
    let root = profile.path();
    let result = async {
        let output = ask(root, &url, "run two tools").await?;
        let stdout = String::from_utf8(output.stdout)?;
        let stderr = String::from_utf8(output.stderr)?;
        assert!(output.status.success(), "terminal failed: {stderr}");
        assert!(stdout.contains("both tools ran"), "{stdout:?}");
        anyhow::Ok(())
    }
    .await;
    stop(root).await?;
    result
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn json_body_provider_reports_the_stream_mismatch() -> Result<()> {
    let profile = tempfile::tempdir()?;
    let url = fixture().await?;
    let root = profile.path();
    let result = async {
        let output = ask(root, &url, "reply with a json body").await?;
        let stderr = String::from_utf8(output.stderr)?;
        assert!(!output.status.success(), "a non-SSE endpoint must fail");
        assert!(
            stderr.contains("server-sent event stream"),
            "unhelpful error: {stderr:?}"
        );
        anyhow::Ok(())
    }
    .await;
    stop(root).await?;
    result
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn empty_stream_fails_with_an_actionable_error() -> Result<()> {
    let profile = tempfile::tempdir()?;
    let url = fixture().await?;
    let root = profile.path();
    let result = async {
        let output = ask(root, &url, "empty answer").await?;
        let stderr = String::from_utf8(output.stderr)?;
        assert!(!output.status.success(), "an empty answer must not pass");
        assert!(
            stderr.contains("usable answer"),
            "unclear empty-answer error: {stderr:?}"
        );
        // The same profile must still serve a normal turn.
        let retry = ask(root, &url, "say hello").await?;
        let retry_out = String::from_utf8(retry.stdout)?;
        assert!(
            retry.status.success(),
            "{}",
            String::from_utf8(retry.stderr)?
        );
        assert!(retry_out.contains("Hello terminal"), "{retry_out:?}");
        anyhow::Ok(())
    }
    .await;
    stop(root).await?;
    result
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn mid_stream_error_keeps_partial_text_and_recovers() -> Result<()> {
    let profile = tempfile::tempdir()?;
    let url = fixture().await?;
    let root = profile.path();
    let result = async {
        let output = ask(root, &url, "start then breaks midway").await?;
        let stdout = String::from_utf8(output.stdout)?;
        let stderr = String::from_utf8(output.stderr)?;
        assert!(!output.status.success(), "an interrupted stream must fail");
        assert!(
            stdout.contains("partial text"),
            "partial text lost: {stdout:?}"
        );
        ensure!(!stderr.trim().is_empty(), "provider failure was silent");
        let retry = ask(root, &url, "say hello").await?;
        let retry_out = String::from_utf8(retry.stdout)?;
        assert!(
            retry.status.success(),
            "{}",
            String::from_utf8(retry.stderr)?
        );
        assert!(retry_out.contains("Hello terminal"), "{retry_out:?}");
        anyhow::Ok(())
    }
    .await;
    stop(root).await?;
    result
}
