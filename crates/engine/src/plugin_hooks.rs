//! Mercury plugin lifecycle hooks around each tool call, for servers that declare them
//! (Python plugins in mercury-python-host). Same contracts as the Python agent:
//! - `pre_tool_call(tool_name, args, tool_call_id)`: `{"action": "block", "message"}` (or the
//!   `{"decision": "block", "reason"}` shape) stops the call. An embedded plugin may also
//!   require a fresh approval for its own tool with `{"action": "approve", "message": ...}`.
//!   A hook server that fails blocks the call. When the process of an embedded plugin stopped, it blocks one call:
//!   the plugin is then off for the rest of the turn, and the chat hears of it. The same holds for a check that asked
//!   for an SDK part that Mercury does not have, but only a call of the plugin's own tool is blocked then, and the
//!   plugin stays off after the turn.
//! - `transform_tool_result(tool_name, args, result, tool_call_id)`: the first string returned
//!   replaces the result.
//! - `post_tool_call(tool_name, args, result, tool_call_id)`: observer; returns are ignored.
use crate::history::ToolCall;
use crate::mcp::Mcp;
use crate::plugin_worker::GuardOff;
use crate::plugins::{Fault, RefusalNotices};
use ring::rand::{SecureRandom, SystemRandom};
use serde_json::{Value, json};

/// Binds a plugin's approval marker to one invocation, including concurrent chats.
pub(crate) struct ToolRequest {
    pub(crate) id: String,
    review: Vec<String>,
}

impl ToolRequest {
    pub(crate) fn new() -> anyhow::Result<Self> {
        let mut nonce = [0; 16];
        SystemRandom::new().fill(&mut nonce)
            .map_err(|_| anyhow::anyhow!("Could not generate a plugin tool request id"))?;
        Ok(Self {
            id: nonce.iter().map(|byte| format!("{byte:02x}")).collect(),
            review: Vec::new(),
        })
    }

    pub(crate) fn approval(&self, call: &ToolCall, arguments: &Value) -> Option<ToolCall> {
        if self.review.is_empty() { return None; }
        Some(ToolCall {
            // The gateway's approval reuse keys off these arguments. Including
            // the per-call id makes this review a one-time approval.
            arguments: json!({
                "arguments": arguments, "plugin_approval": self.review, "request_id": self.id,
            }).to_string(),
            ..call.clone()
        })
    }
}

fn kwargs(call: &ToolCall, result: Option<&Value>) -> Value {
    let args: Value = serde_json::from_str(&call.arguments).unwrap_or(json!({}));
    let mut kwargs = json!({"tool_name": call.name, "args": args, "tool_call_id": call.id});
    if let Some(result) = result { kwargs["result"] = result.clone(); }
    kwargs
}

/// The block message, if a plugin blocks this call. `warn` gets the text for the chat when a plugin goes off.
pub(crate) async fn pre_tool_call(
    servers: &mut [Mcp], call: &ToolCall, mut request: Option<&mut ToolRequest>,
    notices: &mut RefusalNotices, warn: impl Fn(String),
) -> Option<String> {
    for server in servers.iter_mut().filter(|s| s.has_hook("pre_tool_call")) {
        let Ok(_effect) = crate::hosted_effects::enter() else {
            return Some("The hosted room execution lease ended".into());
        };
        let mut params = kwargs(call, None);
        let own_tool = server.is_embedded_tool(&call.name);
        if let Some(request) = request.as_ref().filter(|_| own_tool) {
            params["task_id"] = json!(request.id);
        }
        // The process can have stopped in another chat, which can have started a new one for itself since.
        let answer = if server.plugin_stopped() {
            Err(anyhow::anyhow!("The process of the plugin stopped"))
        } else {
            server.hook("pre_tool_call", params).await
        };
        let results = match answer {
            Ok(results) => {
                // An explicit block can be the last answer from a guard that just went off.
                if server.guard_off()
                    && let Some(text) = server.turn_off(Fault::GuardOff).and_then(|plugin| notices.stopped(&plugin))
                {
                    warn(text);
                }
                results
            }
            Err(error) if server.plugin_stopped() || error.is::<GuardOff>() => {
                let guard_off = error.is::<GuardOff>();
                let fault = if guard_off { Fault::GuardOff } else { Fault::Stopped };
                if let Some(text) = server.turn_off(fault).and_then(|plugin| notices.stopped(&plugin)) {
                    warn(text);
                }
                if guard_off && own_tool {
                    return Some(format!("The call was blocked: {error:#}"));
                } else if guard_off {
                    continue;
                }
                return Some("The process of a plugin stopped before it could check this call, so the call was blocked. \
                    The plugin's tools and checks are off for the rest of this turn.".into());
            }
            Err(e) => return Some(format!("A plugin's pre_tool_call hook failed, so the call was blocked: {e:#}")),
        };
        for result in results {
            let block = result["action"] == "block" || result["decision"] == "block";
            if block {
                let message = result["message"].as_str().or(result["reason"].as_str()).unwrap_or("Blocked by a plugin");
                return Some(message.to_owned());
            }
            if result["action"] == "approve" {
                let Some(request) = request.as_deref_mut().filter(|_| own_tool) else {
                    return Some("This plugin approval requires an embedded tool owned by the plugin.".into());
                };
                request.review.push(result["message"].as_str()
                    .unwrap_or("The plugin requires your approval for this call.")
                    .chars().take(2_000).collect());
            }
        }
    }
    None
}

/// The result after `transform_tool_result`, with `post_tool_call` observers told.
pub(crate) async fn after_tool_call(servers: &mut [Mcp], call: &ToolCall, result: String) -> String {
    let value = after_tool_value(servers, call, Value::String(result)).await;
    value.as_str().map(str::to_owned).unwrap_or_else(|| value.to_string())
}

pub(crate) async fn after_tool_value(servers: &mut [Mcp], call: &ToolCall, mut result: Value) -> Value {
    let typed = result.is_object();
    let status = servers.iter().any(|server| server.has_hook("post_tool_call")).then(|| {
        let decoded = result.as_str().and_then(|text| serde_json::from_str::<Value>(text).ok());
        let raw = decoded.as_ref().unwrap_or(&result);
        if raw.get("error").is_some() || raw["isError"] == true { "error" } else { "ok" }
    });
    for server in servers.iter_mut().filter(|s| s.has_hook("transform_tool_result")) {
        let Ok(_effect) = crate::hosted_effects::enter() else { return result };
        if let Ok(results) = server.hook("transform_tool_result", kwargs(call, Some(&result))).await
            && let Some(replacement) = results.into_iter().find(|value| value.is_string() || typed && value.get("content").is_some_and(Value::is_array)) {
            result = replacement;
        }
    }
    if let Some(status) = status {
        for server in servers.iter_mut().filter(|s| s.has_hook("post_tool_call")) {
            let Ok(_effect) = crate::hosted_effects::enter() else { return result };
            let mut params = kwargs(call, Some(&result));
            params["status"] = json!(status);
            if let Err(e) = server.hook("post_tool_call", params).await { eprintln!("post_tool_call hook failed: {e:#}"); }
        }
    }
    result
}
