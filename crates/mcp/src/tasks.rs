//! Long work answers with a handle (gapclose/design/A4-A5-A10-mcp.md A5.7, A2-A3 8): `job:<uuid>` for a kernel job,
//! `request:<uuid>` for an agent's request waiting for a person. A client that declared the tasks extension gets a
//! `CreateTaskResult` from `tools/call` and follows it with `tasks/get`; any other gets `{task: {...}}` and polls the
//! tool `get_task`. Ferrum never asks the client for input (`tasks/update` is refused).

use crate::Fail;
use ferrum_kernel::{Ctx, Error, Kernel};
use serde_json::{Value, json};
use uuid::Uuid;

/// The extension a client declares in `_meta`'s `io.modelcontextprotocol/clientCapabilities.extensions`.
pub(crate) const EXTENSION: &str = "io.modelcontextprotocol/tasks";
/// How long a task is kept (seven days), and how often a client should look.
const TTL_MS: u64 = 604_800_000;
const POLL_MS: u64 = 2_000;

/// Whether the request's client declared the tasks extension.
pub(crate) fn declared(params: &Value) -> bool {
    params["_meta"]["io.modelcontextprotocol/clientCapabilities"]["extensions"].get(EXTENSION).is_some()
}

/// The handle a tool's answer carries, if it is long work: its own `task`, a result `{job}`, a pending request.
pub(crate) fn handle_in(value: &Value) -> Option<String> {
    if let Some(t) = value.get("task").and_then(Value::as_str) {
        return Some(t.to_string());
    }
    if let Some(job) = value["result"].get("job").and_then(Value::as_str).and_then(|j| j.parse::<Uuid>().ok()) {
        return Some(format!("job:{job}"));
    }
    (value["request"]["status"] == json!("pending")).then(|| value["request"]["id"].as_str().map(|r| format!("request:{r}"))).flatten()
}

fn parse(handle: &str) -> Option<(&str, Uuid)> {
    let (kind, id) = handle.split_once(':')?;
    matches!(kind, "job" | "request").then_some(())?;
    Some((kind, id.parse().ok()?))
}

/// Task `handle` as its caller may follow it; none when it is not theirs (another person's is "no such task").
pub(crate) async fn get(k: &Kernel, ctx: &Ctx, handle: &str) -> Result<Option<Value>, Fail> {
    let Some((kind, id)) = parse(handle) else { return Ok(None) };
    let base = |status: &str, created: &Value, updated: &Value| json!({"taskId": handle, "status": status, "createdAt": created, "lastUpdatedAt": updated, "ttlMs": TTL_MS, "pollIntervalMs": POLL_MS});
    if kind == "job" {
        let Some(j) = k.task_job(ctx, id).await? else { return Ok(None) };
        let mut t = base("working", &j["created_at"], &j["updated_at"]);
        match j["status"].as_str().unwrap_or_default() {
            "queued" | "running" => {
                if let Some(p) = j["progress"].as_object().filter(|p| !p.is_empty()) {
                    t["statusMessage"] = json!(Value::Object(p.clone()).to_string());
                }
            }
            "done" => {
                t["status"] = json!("completed");
                t["result"] = j["result"].clone();
            }
            "failed" => {
                t["status"] = json!("failed");
                t["error"] = json!({"code": -32000, "message": j["last_error"]});
            }
            _ => t["status"] = json!("cancelled"),
        }
        return Ok(Some(t));
    }
    let r = match k.agent_request(ctx, id).await {
        Ok(r) => r,
        Err(Error::NotFound(_)) => return Ok(None),
        Err(e) => return Err(e.into()),
    };
    let mut t = base("working", &r["created_at"], &r["created_at"]);
    match r["status"].as_str().unwrap_or_default() {
        "pending" => t["statusMessage"] = json!("waiting for a person to decide"),
        "done" => {
            t["status"] = json!("completed");
            t["result"] = r["result"].clone();
        }
        "cancelled" => t["status"] = json!("cancelled"),
        other => {
            t["status"] = json!("failed");
            let why = r["failure"].as_str().or(r["comment"].as_str()).unwrap_or(other).to_string();
            t["error"] = json!({"code": -32000, "message": why});
        }
    }
    Ok(Some(t))
}

/// Asks task `handle` to stop: a job's cooperative cancel, a waiting request cancelled. The task after.
pub(crate) async fn cancel(k: &Kernel, ctx: &Ctx, handle: &str) -> Result<Option<Value>, Fail> {
    match parse(handle) {
        Some(("job", id)) => {
            k.cancel_task_job(ctx, id).await?;
        }
        Some((_, id)) => match k.cancel_agent_request(ctx, id).await {
            Ok(_) | Err(Error::Conflict(_)) => {}
            Err(Error::NotFound(_)) => return Ok(None),
            Err(e) => return Err(e.into()),
        },
        None => return Ok(None),
    }
    get(k, ctx, handle).await
}

/// What `tools/call` answers for long work: a `CreateTaskResult` for a client that declared the extension, else the
/// ordinary result with the task in it.
pub(crate) fn created(task: Value, declared: bool) -> Value {
    match declared {
        true => {
            let mut t = task;
            t["resultType"] = json!("task");
            t
        }
        false => json!({"task": task}),
    }
}
