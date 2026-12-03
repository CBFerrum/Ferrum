//! The event feed's tools (gapclose/design/A4-A5-A10-mcp.md A5.8): `list_events`, `subscribe` and `poll_events`, over
//! the kernel's feed (`ferrum_kernel::feed`). Events carry ids, never a record's values; an agent that receives HTTP keeps
//! the outbound webhooks instead.

use crate::ToolProvider;
use crate::tools::tool;
use ferrum_kernel::feed::{MAX_EVENTS, MAX_WAIT_MS};
use ferrum_kernel::{Ctx, Error, Kernel};
use serde_json::{Value, json};

/// The feed's three tools, served beside the built-in ones.
pub(crate) struct Events;

#[async_trait::async_trait]
impl ToolProvider for Events {
    fn agent_use(&self, name: &str) -> crate::AgentUse {
        match name {
            "list_events" | "subscribe" | "poll_events" => crate::AgentUse::Read,
            _ => crate::AgentUse::No,
        }
    }

    fn tools(&self, _: &Ctx) -> Vec<Value> {
        let mut out = vec![
            tool(
                "list_events",
                "List events you may follow",
                "The events of this workspace you may follow: each readable entity's (created, updated, deleted, submitted...) and those apps declare, with their topic and, for an app's event, its payload schema.",
                json!({}),
                &[],
                true,
                false,
                true,
            ),
            tool(
                "subscribe",
                "Start following events",
                "A cursor at the newest events, for poll_events. Without topics it follows every event you may follow. A cursor stops working when the workspace moves or is restored, or when the events after it are no longer kept (cursor_expired): subscribe again.",
                json!({"topics": {"type": "array", "items": {"type": "string"}, "description": "Topics from list_events, e.g. SalesInvoice.submitted"}}),
                &[],
                true,
                false,
                true,
            ),
            tool(
                "poll_events",
                "Read the next events",
                "The events after the cursor that you may see now, oldest first, and next_cursor for the next poll. Events name a record (entity, record_id), never its values: read it with get_record. With wait_ms it waits up to that long for an event when none is there yet.",
                json!({
                    "cursor": {"type": "string", "description": "From subscribe, or next_cursor of the previous poll"},
                    "limit": {"type": "integer", "minimum": 1, "maximum": MAX_EVENTS, "description": "Default 50"},
                    "wait_ms": {"type": "integer", "minimum": 0, "maximum": MAX_WAIT_MS, "description": "How long to wait for an event when none is there; default 0"},
                }),
                &["cursor"],
                true,
                false,
                false,
            ),
        ];
        // What each answers, as every built-in tool says (`structuredContent`).
        let event = json!({"type": "object", "properties": {"id": {"type": "string"}, "topic": {"type": "string"}, "entity": {"type": ["string", "null"]},
            "record_id": {"type": ["string", "null"]}, "at": {"type": "string"}, "payload": {}}, "required": ["id", "topic"]});
        for t in &mut out {
            t["outputSchema"] = match t["name"].as_str() {
                Some("list_events") => {
                    json!({"type": "object", "properties": {"events": {"type": "array", "items": {"type": "object"}}}, "required": ["events"]})
                }
                Some("subscribe") => json!({"type": "object", "properties": {"cursor": {"type": "string"}}, "required": ["cursor"]}),
                _ => {
                    json!({"type": "object", "properties": {"events": {"type": "array", "items": event}, "next_cursor": {"type": "string"}}, "required": ["events", "next_cursor"]})
                }
            };
        }
        out
    }

    async fn call(&self, k: &Kernel, ctx: &Ctx, name: &str, args: &Value) -> Option<Result<Value, Error>> {
        Some(match name {
            "list_events" => Ok(json!({"events": k.events(ctx)})),
            "subscribe" => {
                let topics = match args.get("topics") {
                    None | Some(Value::Null) => Ok(vec![]),
                    Some(t) => serde_json::from_value::<Vec<String>>(t.clone()).map_err(|_| Error::field("topics", "a list of topics")),
                };
                match topics {
                    Ok(topics) => k.feed_head(ctx, &topics).await.map(|cursor| json!({"cursor": cursor})),
                    Err(e) => Err(e),
                }
            }
            "poll_events" => match args.get("cursor").and_then(Value::as_str).filter(|c| !c.trim().is_empty()) {
                None => Err(Error::invalid("argument 'cursor' is required")),
                Some(cursor) => {
                    let limit = args.get("limit").and_then(Value::as_u64).map(|l| l.min(u64::from(MAX_EVENTS)) as u32);
                    k.poll(ctx, cursor, limit, args.get("wait_ms").and_then(Value::as_u64)).await
                }
            },
            _ => return None,
        })
    }
}
