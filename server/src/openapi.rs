//! OpenAPI 3.1 document generated at request time from the caller's effective schema, so every
//! customization and installed package appears in the API contract immediately.

use ferrum_kernel::{Access, Action, Ctx};
use ferrum_meta::{EffEntity, EntityKind, FieldDef, FieldType};
use serde_json::{Map, Value, json};

fn field_schema(f: &FieldDef) -> Value {
    let mut s = match f.ftype {
        FieldType::Int => json!({"type": "integer", "format": "int64"}),
        FieldType::Decimal | FieldType::Currency | FieldType::Percent => {
            json!({"type": "string", "format": "decimal", "pattern": "^-?[0-9]+(\\.[0-9]+)?$", "description": "Exact decimal as a string"})
        }
        FieldType::Date => json!({"type": "string", "format": "date"}),
        FieldType::Datetime => json!({"type": "string", "format": "date-time"}),
        FieldType::Check => json!({"type": "boolean"}),
        FieldType::Link => json!({"type": "string", "format": "uuid", "description": format!("Id of a {}", f.to.clone().unwrap_or_default())}),
        FieldType::Json => json!({}),
        FieldType::Secret => {
            json!({"type": ["string", "boolean", "null"], "writeOnly": true, "description": "Write-only secret: text sets it, null removes it; reads show true when set"})
        }
        FieldType::Select => json!({"type": "string", "enum": f.options}),
        FieldType::Email => json!({"type": "string", "format": "email"}),
        FieldType::Url => json!({"type": "string", "format": "uri"}),
        FieldType::Table => json!({"type": "array", "items": {"$ref": format!("#/components/schemas/{}", f.of.clone().unwrap_or_default())}}),
        _ => json!({"type": "string"}),
    };
    if let Value::Object(m) = &mut s {
        if let Some(d) = &f.description {
            m.insert("description".into(), json!(d));
        }
        if f.read_only || f.computed.is_some() {
            m.insert("readOnly".into(), json!(true));
        }
        if let Some(l) = f.max_length {
            m.insert("maxLength".into(), json!(l));
        }
    }
    s
}

/// `ops` with only the operations the caller may call (`may`), or nothing when none is left.
fn only(mut ops: Value, may: &[(&str, bool)]) -> Option<Value> {
    let m = ops.as_object_mut()?;
    for (op, ok) in may {
        if !ok {
            m.remove(*op);
        }
    }
    m.keys().any(|k| ["get", "post", "patch", "delete"].contains(&k.as_str())).then_some(ops)
}

/// The record as `ctx` reads it: the fields it may read (openapi-rights).
fn entity_schema(ctx: &Ctx, e: &EffEntity) -> Value {
    let mut props = Map::new();
    if e.def.kind != EntityKind::Child {
        for (k, t) in [("id", "uuid"), ("created_at", "date-time"), ("updated_at", "date-time")] {
            props.insert(k.into(), json!({"type": "string", "format": t, "readOnly": true}));
        }
        props.insert("number".into(), json!({"type": ["string", "null"], "readOnly": true}));
        props.insert("version".into(), json!({"type": "integer", "readOnly": true}));
        props.insert("docstatus".into(), json!({"type": "integer", "enum": [0, 1, 2], "readOnly": true}));
    } else {
        props.insert("id".into(), json!({"type": "string", "format": "uuid"}));
    }
    let mut required = Vec::new();
    for f in e.def.fields.iter().filter(|f| ctx.perms.can_read_field(&e.def.name, f)) {
        props.insert(f.name.clone(), field_schema(f));
        if f.required && f.default.is_none() && f.default_expr.is_none() {
            required.push(f.name.clone());
        }
    }
    json!({"type": "object", "title": e.def.label, "properties": props, "required": required})
}

pub fn spec(ctx: &Ctx) -> Value {
    let mut paths = Map::new();
    let mut schemas = Map::new();
    let err = json!({"description": "Error", "content": {"application/json": {"schema": {"$ref": "#/components/schemas/Error"}}}});
    // Only what the caller reaches (openapi-rights): the entities it reads, with the fields it reads and the operations it
    // may call, and the actions it may run (one a rule names included).
    for e in ctx.schema.entities.values() {
        if e.def.kind == EntityKind::Child {
            continue;
        }
        let n = &e.def.name;
        let may = |a: Action| ctx.perms.access(n, a) != Access::None;
        let actions: Vec<_> = e.def.actions.iter().filter(|a| ferrum_kernel::ctx::action_gate(ctx, e, a).is_ok()).collect();
        if !may(Action::Read) && actions.is_empty() {
            continue;
        }
        if may(Action::Read) {
            schemas.insert(n.clone(), entity_schema(ctx, e));
            for f in e.def.fields.iter().filter(|f| f.ftype == FieldType::Table && ctx.perms.can_read_field(n, f)) {
                if let Some(c) = f.of.as_deref().and_then(|c| ctx.schema.entity(c)) {
                    schemas.insert(c.def.name.clone(), entity_schema(ctx, c));
                }
            }
        }
        let r = json!({"$ref": format!("#/components/schemas/{}", e.def.name)});
        let list = only(
            json!({
                "get": {"tags": [n], "summary": format!("List {}", e.def.label), "parameters": [
                    {"name": "filters", "in": "query", "schema": {"type": "string"}, "description": "JSON: [[field, op, value], ...]"},
                    {"name": "fields", "in": "query", "schema": {"type": "string"}}, {"name": "sort", "in": "query", "schema": {"type": "string"}},
                    {"name": "limit", "in": "query", "schema": {"type": "integer", "maximum": 500}}, {"name": "cursor", "in": "query", "schema": {"type": "string"}},
                    {"name": "search", "in": "query", "schema": {"type": "string"}}, {"name": "count", "in": "query", "schema": {"type": "boolean"}}],
                    "responses": {"200": {"description": "Page", "content": {"application/json": {"schema": {"type": "object", "properties": {
                        "rows": {"type": "array", "items": r}, "next_cursor": {"type": "string"}, "total": {"type": "integer"}}}}}}, "default": err}},
                "post": {"tags": [n], "summary": format!("Create {}", e.def.label),
                    "parameters": [{"name": "Idempotency-Key", "in": "header", "schema": {"type": "string"}}],
                    "requestBody": {"required": true, "content": {"application/json": {"schema": r}}},
                    "responses": {"201": {"description": "Created", "content": {"application/json": {"schema": r}}}, "default": err}},
            }),
            &[("get", may(Action::Read)), ("post", may(Action::Create))],
        );
        if let Some(list) = list {
            paths.insert(format!("/api/v1/{n}"), list);
        }
        let one = only(
            json!({
                "parameters": [{"name": "id", "in": "path", "required": true, "schema": {"type": "string", "format": "uuid"}}],
                "get": {"tags": [n], "responses": {"200": {"description": "Record", "content": {"application/json": {"schema": r}}}, "default": err}},
                "patch": {"tags": [n], "parameters": [{"name": "If-Match", "in": "header", "schema": {"type": "string"}, "description": "\"v<version>\""}],
                    "requestBody": {"content": {"application/json": {"schema": r}}}, "responses": {"200": {"description": "Updated"}, "default": err}},
                "delete": {"tags": [n], "responses": {"204": {"description": "Deleted"}, "default": err}},
            }),
            &[("get", may(Action::Read)), ("patch", may(Action::Write)), ("delete", may(Action::Delete))],
        );
        if let Some(one) = one {
            paths.insert(format!("/api/v1/{n}/{{id}}"), one);
        }
        if e.def.submittable {
            for (op, _) in [("submit", Action::Submit), ("cancel", Action::Cancel), ("amend", Action::Create)].into_iter().filter(|(_, a)| may(*a)) {
                paths.insert(
                    format!("/api/v1/{n}/{{id}}/{op}"),
                    json!({"post": {"tags": [n], "parameters": [
                    {"name": "id", "in": "path", "required": true, "schema": {"type": "string", "format": "uuid"}}],
                    "responses": {"200": {"description": op}, "default": err}}}),
                );
            }
        }
        for a in actions {
            if a.collection {
                paths.insert(
                    format!("/api/v1/{n}/_actions/{}", a.name),
                    json!({"post": {"tags": [n], "summary": a.label,
                    "requestBody": {"content": {"application/json": {"schema": ferrum_kernel::capability::params_schema(&a.params)}}},
                    "responses": {"200": {"description": "Action result"}, "default": err}}}),
                );
                continue;
            }
            paths.insert(
                format!("/api/v1/{n}/{{id}}/actions/{}", a.name),
                json!({"post": {"tags": [n], "summary": a.label, "parameters": [
                {"name": "id", "in": "path", "required": true, "schema": {"type": "string", "format": "uuid"}}],
                "requestBody": {"content": {"application/json": {"schema": ferrum_kernel::capability::params_schema(&a.params)}}},
                "responses": {"200": {"description": "Action result"}, "default": err}}}),
            );
        }
    }
    schemas.insert(
        "Error".into(),
        json!({"type": "object", "properties": {
        "error": {"type": "string"}, "message": {"type": "string"},
        "fields": {"type": "array", "items": {"type": "object", "properties": {"field": {"type": "string"}, "message": {"type": "string"}}}}}}),
    );
    // What a webhook of the caller's receives (S14-1): one entry per topic it may subscribe to, the record as its owner
    // reads it when the delivery goes (none for `deleted`).
    let mut webhooks = Map::new();
    let header = |name: &str, about: &str| json!({"name": name, "in": "header", "required": true, "schema": {"type": "string"}, "description": about});
    for e in ferrum_kernel::webhooks::record_events(ctx) {
        let mut props = json!({
            "entity": {"const": e.entity}, "id": {"type": "string", "format": "uuid"}, "event": {"const": e.kind},
            "actor": {"type": ["string", "null"], "format": "uuid"}, "request_id": {"type": ["string", "null"]},
            "at": {"type": "string", "format": "date-time"},
        });
        if e.kind != "deleted" {
            props["doc"] = json!({"$ref": format!("#/components/schemas/{}", e.entity)});
        }
        webhooks.insert(
            format!("{}.{}", e.entity, e.kind),
            json!({"post": {"tags": [e.entity], "summary": format!("{} {}", e.label, e.kind), "parameters": [
                header("X-Ferrum-Event", "The topic"), header("X-Ferrum-Delivery", "The delivery's id, the same when it is sent again"),
                header("X-Ferrum-Signature", "t=<ts>,v1=<hex HMAC-SHA256 of '<ts>.<body>'> with the webhook's secret")],
                "requestBody": {"required": true, "content": {"application/json": {"schema": {"type": "object", "properties": props,
                    "required": ["entity", "id", "event"]}}}},
                "responses": {"2XX": {"description": "Received"}, "410": {"description": "Gone: a person's webhook is turned off"}}}}),
        );
    }
    json!({
        "openapi": "3.1.0",
        "info": {"title": "Ferrum API", "version": env!("CARGO_PKG_VERSION"), "description": "Generated from this tenant's effective metadata."},
        "security": [{"bearer": []}],
        "paths": paths,
        "webhooks": webhooks,
        "components": {"schemas": schemas, "securitySchemes": {"bearer": {"type": "http", "scheme": "bearer", "description": "Session token or API key (fk_...)"}}},
    })
}

// ── One app's API, for one audience (gapclose/design/A11-app-apis.md 2.4 "Per-app OpenAPI"; API-7) ──

/// The envelope version a per-app document names (`x-ferrum-api-version`).
pub const API_VERSION: &str = "2026-12-01";

/// Whether operation `c` is documented, and answered, as a `GET` for `audience`: a query, and for a caller outside only
/// one that declares `cache` (the customer door takes no other `GET`; a customer always asks with `POST`).
pub fn as_get(c: &ferrum_kernel::capability::Capability, audience: ferrum_meta::api::Audience, cache: Option<u16>) -> bool {
    use ferrum_kernel::capability::Effect;
    use ferrum_meta::api::Audience;
    matches!(c.effect, Effect::Query | Effect::Pure)
        && match audience {
            Audience::Staff => true,
            Audience::Anyone => cache.is_some(),
            Audience::Customer => false,
        }
}

/// `GET` query parameters for `input`: `id`, then each parameter by name, typed as declared (an object or array one as
/// JSON text).
fn query_parameters(input: &Value) -> Vec<Value> {
    let required = |s: &Value, n: &str| s["required"].as_array().is_some_and(|r| r.iter().any(|x| x == n));
    let one = |name: &str, s: &Value, req: bool| match s["type"].as_str() {
        Some("object" | "array") => json!({"name": name, "in": "query", "required": req, "content": {"application/json": {"schema": s}}}),
        _ => json!({"name": name, "in": "query", "required": req, "schema": s}),
    };
    let mut out = Vec::new();
    if let Some(id) = input["properties"].get("id") {
        out.push(one("id", id, required(input, "id")));
    }
    let params = &input["properties"]["params"];
    for (n, s) in params["properties"].as_object().into_iter().flatten() {
        out.push(one(n, s, required(params, n)));
    }
    // A list's input: its parts by name (`filters` as JSON text).
    for part in ["filters", "sort", "limit", "cursor", "q"] {
        if let Some(s) = input["properties"].get(part) {
            out.push(one(part, s, false));
        }
    }
    out
}

/// App `app`'s API for `audience` (A11 2.4): one path per operation the caller may call (`operationId` its id), a
/// query as `GET` with one query parameter per input field where the door takes one, else `POST {input, version?}`; a
/// change requires `Idempotency-Key`; `200` the receipt with `result` the operation's output (as cut for that audience),
/// `304` for a cacheable one, `default` the error; `deprecated` with `x-ferrum-sunset`; `x-ferrum-capability`. Relative
/// paths are the same under both doors; `base` is the door's.
pub async fn app_spec(
    k: &ferrum_kernel::Kernel,
    ctx: &Ctx,
    app: &str,
    title: &str,
    version: &str,
    audience: ferrum_meta::api::Audience,
    base: &str,
) -> ferrum_kernel::Result<Value> {
    use ferrum_meta::api::Audience;
    let ops = k.app_operations(ctx, app, audience).await?;
    let contract = |id: &str| -> Option<ferrum_meta::ActionContract> {
        let mut parts = id.splitn(3, '.');
        let (pkg, seg, op) = (parts.next()?, parts.next()?, parts.next()?);
        let e = ctx.schema.entities.values().find(|e| e.package == pkg && ferrum_kernel::capability::snake(&e.def.name) == seg)?;
        e.def.actions.iter().find(|a| a.name == op)?.contract.clone()
    };
    let mut paths = Map::new();
    for (c, input, output) in ops {
        let declared = contract(&c.id);
        let cache = declared.as_ref().and_then(|d| d.cache);
        let get = as_get(&c, audience, cache);
        let receipt = json!({"allOf": [{"$ref": "#/components/schemas/Receipt"}, {"type": "object", "properties": {"result": output}}]});
        let mut responses = Map::from_iter([("200".to_string(), json!({"description": "The receipt", "content": {"application/json": {"schema": receipt}}}))]);
        if get && cache.is_some() {
            responses.insert("304".into(), json!({"description": "Not modified: the caller holds this answer (If-None-Match)"}));
        }
        responses
            .insert("default".into(), json!({"description": "A refusal", "content": {"application/json": {"schema": {"$ref": "#/components/schemas/Error"}}}}));
        let mut op = json!({
            "operationId": c.id,
            "summary": c.label,
            "responses": responses,
            "x-ferrum-capability": {"effect": c.effect, "audience": audience, "cache": cache, "idempotency": c.idempotency},
        });
        if let Some(d) = c.description.as_ref() {
            op["description"] = json!(d);
        }
        let mut parameters = Vec::new();
        if get {
            parameters.extend(query_parameters(&input));
        } else {
            op["requestBody"] = json!({"required": true, "content": {"application/json": {"schema": {
                "type": "object", "required": ["input"], "properties": {"input": input, "version": {"type": "string"}}
            }}}});
        }
        if c.effect.changes() {
            parameters
                .push(json!({"name": "Idempotency-Key", "in": "header", "required": true, "schema": {"type": "string", "minLength": 8, "maxLength": 100}}));
        }
        if audience != Audience::Staff {
            parameters.push(json!({"name": "Ferrum-Handle", "in": "header", "required": false, "schema": {"type": "string"}}));
        }
        op["parameters"] = json!(parameters);
        if let Some(d) = declared.as_ref().filter(|d| d.deprecated_since.is_some() || d.deprecated.is_some()) {
            op["deprecated"] = json!(true);
            op["x-ferrum-sunset"] = json!(d.sunset);
        }
        paths.insert(format!("/capabilities/{}/invoke", c.id), json!({if get { "get" } else { "post" }: op}));
    }
    Ok(json!({
        "openapi": "3.1.0",
        "info": {"title": format!("{title} API"), "version": version, "x-ferrum-api-version": API_VERSION},
        "servers": [{"url": base}],
        "paths": paths,
        "components": {"schemas": {
            "Receipt": {"type": "object", "required": ["capability", "version", "repeated", "result"], "properties": {
                "capability": {"type": "string"}, "version": {"type": "string"}, "idempotency_key": {"type": "string"},
                "repeated": {"type": "boolean"}, "result": {}, "answered_once": {"type": "string"},
                "handle": {"type": "object"}, "next_cursor": {"type": ["string", "null"]}
            }},
            "Error": {"type": "object", "required": ["error", "message"], "properties": {
                "error": {"type": "string"}, "message": {"type": "string"}, "pointer": {"type": "string"}, "fields": {"type": "array"}
            }}
        }},
    }))
}
