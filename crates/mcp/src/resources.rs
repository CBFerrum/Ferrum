//! Resources and prompts.

use crate::tools::{entity_of, overview};
use crate::{Fail, ToolProvider};
use ferrum_kernel::describe::{describe, entity_schema};
use ferrum_kernel::{Access, Action, Ctx, Kernel};
use ferrum_meta::EntityKind;
use serde_json::{Value, json};
use uuid::Uuid;

/// A parameter a resource or prompt request needs (a protocol error when it is not there).
fn param<'a>(params: &'a Value, name: &str) -> Result<&'a str, Fail> {
    params.get(name).and_then(Value::as_str).filter(|v| !v.trim().is_empty()).ok_or_else(|| Fail::Rpc(-32602, format!("argument '{name}' is required")))
}

pub(crate) async fn resources(k: &Kernel, ctx: &Ctx, providers: &[&dyn ToolProvider]) -> Value {
    let mut list = vec![json!({"uri": "ferrum://overview", "name": "Overview", "mimeType": "application/json",
        "description": "Your user, packages, modules, entities and reports"})];
    for e in ctx.schema.entities.values() {
        if e.def.kind != EntityKind::Child && ctx.perms.access(&e.def.name, Action::Read) != Access::None {
            list.push(json!({"uri": format!("ferrum://entity/{}", e.def.name), "name": e.def.label, "mimeType": "application/json",
                "description": format!("Schema of {}", e.def.label)}));
        }
    }
    // Apps' guides (A5.10), and anything else a host serves.
    for p in providers {
        list.extend(p.resources(k, ctx).await);
    }
    json!({"resources": list})
}

pub(crate) async fn read_resource(k: &Kernel, ctx: &Ctx, params: &Value, providers: &[&dyn ToolProvider]) -> Result<Value, Fail> {
    let uri = param(params, "uri")?;
    for p in providers {
        if let Some(read) = p.read(k, ctx, uri).await {
            return Ok(read?);
        }
    }
    let rest = uri.strip_prefix("ferrum://").ok_or_else(|| Fail::Rpc(-32602, format!("unknown resource {uri}")))?;
    let parts: Vec<&str> = rest.split('/').collect();
    let value = match parts.as_slice() {
        ["overview"] => overview(ctx),
        ["entity", name] => {
            let ent = entity_of(ctx, name)?;
            json!({"entity": describe(ctx, &ent), "json_schema": entity_schema(ctx, &ent, 0)})
        }
        ["record", entity, id] => {
            let id: Uuid = id.parse().map_err(|_| Fail::Rpc(-32602, "record id must be a UUID".into()))?;
            Value::Object(k.get(ctx, entity, id, true).await?)
        }
        _ => return Err(Fail::Rpc(-32602, format!("unknown resource {uri}"))),
    };
    Ok(json!({"contents": [{"uri": uri, "mimeType": "application/json", "text": serde_json::to_string_pretty(&value).unwrap_or_default()}]}))
}

// ───────────────────────────── prompts ─────────────────────────────

const PROMPTS: &[(&str, &str, &[(&str, &str, bool)], &str)] = &[(
    "explain-record",
    "Explain a record: what it is, its lifecycle and its history",
    &[("entity", "Entity name", true), ("id", "Record id", true)],
    "Explain {entity} {id}: read it with get_record, describe its status and what it posted or affected, and summarise \
         its history from get_audit_trail.",
)];

pub(crate) async fn prompts(k: &Kernel, ctx: &Ctx, providers: &[&dyn ToolProvider]) -> Value {
    let mut list: Vec<Value> = PROMPTS
        .iter()
        .map(|(name, description, args, _)| {
            json!({
                "name": name,
                "description": description,
                "arguments": args.iter().map(|(n, d, r)| json!({"name": n, "description": d, "required": r})).collect::<Vec<_>>(),
            })
        })
        .collect();
    // Apps' guides (A5.10): `{app}-guide`.
    for p in providers {
        list.extend(p.prompts(k, ctx).await);
    }
    json!({"prompts": list})
}

pub(crate) async fn get_prompt(k: &Kernel, ctx: &Ctx, params: &Value, providers: &[&dyn ToolProvider]) -> Result<Value, Fail> {
    let name = param(params, "name")?;
    let given = params.get("arguments").filter(|a| a.is_object()).cloned().unwrap_or_else(|| json!({}));
    for p in providers {
        if let Some(prompt) = p.prompt(k, ctx, name, &given).await {
            return Ok(prompt?);
        }
    }
    let (_, description, args, template) = PROMPTS.iter().find(|p| p.0 == name).ok_or_else(|| Fail::Rpc(-32602, format!("unknown prompt {name}")))?;
    let given = params.get("arguments").and_then(Value::as_object).cloned().unwrap_or_default();
    let mut text = template.to_string();
    for (arg_name, _, required) in args.iter() {
        let value = given.get(*arg_name).and_then(Value::as_str).unwrap_or_default();
        if *required && value.is_empty() {
            return Err(Fail::Rpc(-32602, format!("prompt argument '{arg_name}' is required")));
        }
        // An optional argument not given is left out, never filled with a guess.
        text = text.replace(&format!("{{{arg_name}}}"), value);
    }
    Ok(json!({"description": description, "messages": [{"role": "user", "content": {"type": "text", "text": text}}]}))
}
