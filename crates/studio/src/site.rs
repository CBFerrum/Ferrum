//! HTTP endpoints under `/api/app/studio/` (signed-in users; there are no public ones).
//!
//! | Method & path | Body / query → response |
//! |---|---|
//! | `POST /query` | a spec → `{columns, rows, totals, meta}` |
//! | `GET /fields/{entity}` | groupable/aggregatable fields, functions, buckets |
//! | `GET /sources` | built-in report catalog (chart sources) and readable entities |
//! | `GET /reports`, `/charts`, `/cards`, `/dashboards`, `/spaces` | records the caller may open (`?module=`, `?entity=`, `?package=`) |
//! | `GET\|POST /reports/{id}/run` | `{filters?, search?, sort?, limit?, from?, to?}` → `{report, data}` |
//! | `GET\|POST /reports/{id}/export` | same, `format=csv` → a CSV file |
//! | `GET\|POST /charts/{id}/data`, `/cards/{id}/data` | runtime settings, `dashboard?` + `values?` |
//! | `POST /charts/preview`, `/cards/preview` | `{record, filter_defs?, values?, ...}` for the builder |
//! | `GET\|POST /dashboards/{id}/data` | `{values?, fresh?}` (dashboard filter values; read again now) → every widget |
//! | `GET /spaces/{id}/data` | every block, resolved for the caller |
//!
//! | `GET /catalog` | `?q=&entity=&effect=` → `{capabilities, events}` the caller may use (docs/logic) |
//! | `GET /portal/entities` | `{entities, menus, other}`: what the caller's portal roles reach, with what they may do, and the portal menus holding it (docs/builder) |
//! | `GET /catalog/{id}` | one capability |
//! | `POST /catalog/{id}/invoke` | `{input, effect_key?, version?}` (or an `Idempotency-Key` header) → its receipt |
//!
//! Solutions, runs, tasks and calendars: [`crate::logic`].
//!
//! GET variants take the same settings as query parameters (`filters`, `values`, `sort` as JSON).

use crate::builder::{self, CARD, CHART, DASHBOARD, REPORT, Runtime, SPACE, WidgetRequest};
use crate::query;
use crate::run::run;
use crate::spec::Spec;
use async_trait::async_trait;
use ferrum_kernel::capability::Invocation;
use ferrum_kernel::{Access, Action, Ctx, Error, Kernel, Result, Site, SiteRequest, SiteResponse};
use ferrum_meta::EntityKind;
use serde_json::{Map, Value, json};
use uuid::Uuid;

pub struct StudioSite;

fn ok(v: Value) -> SiteResponse {
    SiteResponse::json(200, &v)
}

fn uuid(seg: &str) -> Result<Uuid> {
    seg.parse().map_err(|_| Error::NotFound("record".into()))
}

fn body(req: &SiteRequest) -> Result<Value> {
    if req.body.iter().all(u8::is_ascii_whitespace) {
        return Ok(Value::Null);
    }
    serde_json::from_slice(&req.body).map_err(|e| Error::invalid(format!("the request body must be JSON: {e}")))
}

fn param<'a>(req: &'a SiteRequest, k: &str) -> Option<&'a str> {
    req.query.get(k).and_then(Value::as_str).map(str::trim).filter(|v| !v.is_empty())
}

/// The request's settings: the JSON body, or for GET the query parameters (JSON-valued ones
/// parsed).
fn settings(req: &SiteRequest) -> Result<Value> {
    if req.method != "GET" {
        return body(req);
    }
    let mut m = Map::new();
    for (k, v) in &req.query {
        let Some(text) = v.as_str() else { continue };
        let value = match k.as_str() {
            "format" => continue,
            "filters" | "values" | "sort" => serde_json::from_str(text).map_err(|e| Error::field(k, format!("must be JSON: {e}")))?,
            "limit" => json!(text.parse::<u32>().map_err(|_| Error::field("limit", "must be a whole number"))?),
            _ => json!(text),
        };
        m.insert(k.clone(), value);
    }
    Ok(Value::Object(m))
}

fn kind(seg: &str) -> Option<&'static str> {
    Some(match seg {
        "reports" => REPORT,
        "charts" => CHART,
        "cards" => CARD,
        "dashboards" => DASHBOARD,
        "spaces" => SPACE,
        _ => return None,
    })
}

/// What can feed a chart: the built-in reports and the entities the caller can query.
fn sources(ctx: &Ctx) -> Value {
    let entities: Vec<Value> = ctx
        .schema
        .entities
        .values()
        .filter(|e| !e.table.is_empty() && !matches!(e.def.kind, EntityKind::Child | EntityKind::Ledger))
        .filter(|e| ctx.perms.access(&e.def.name, Action::Read) != Access::None)
        .map(|e| json!({"name": e.def.name, "label": e.def.label, "module": e.def.module}))
        .collect();
    json!({"builtin": ferrum_domain::reports::catalog_for(ctx), "entities": entities})
}

/// The capabilities and events this caller may use (docs/logic): `q` narrows by words in an id or label,
/// `entity` to one entity, `effect` to one effect class.
fn catalog(k: &Kernel, ctx: &Ctx, req: &SiteRequest) -> Value {
    let q = param(req, "q").map(str::to_lowercase);
    let entity = param(req, "entity");
    let effect = param(req, "effect");
    let matches = |id: &str, label: &str| q.as_deref().is_none_or(|q| id.contains(q) || label.to_lowercase().contains(q));
    let capabilities: Vec<Value> = k
        .catalog(ctx)
        .into_iter()
        .filter(|c| entity.is_none_or(|e| c.entity.as_deref() == Some(e)))
        .filter(|c| effect.is_none_or(|e| serde_json::to_value(c.effect).ok().and_then(|v| v.as_str().map(|s| s == e)).unwrap_or(false)))
        .filter(|c| matches(&c.id, &c.label))
        .filter_map(|c| serde_json::to_value(c).ok())
        .collect();
    let events: Vec<Value> = k
        .events(ctx)
        .into_iter()
        .filter(|e| entity.is_none_or(|n| e["entity"].as_str() == Some(n)))
        .filter(|e| matches(e["id"].as_str().unwrap_or_default(), e["label"].as_str().unwrap_or_default()))
        .collect();
    json!({"capabilities": capabilities, "events": events})
}

#[async_trait]
impl Site for StudioSite {
    async fn handle(&self, k: &Kernel, req: SiteRequest) -> Result<SiteResponse> {
        let Some(ctx) = req.user.as_ref() else { return Err(Error::NotFound("page".into())) };
        let path: Vec<&str> = req.path.split('/').filter(|p| !p.is_empty()).collect();
        // Customer solutions, their runs and people's tasks (docs/logic/studio.md).
        if let Some(answer) = crate::logic::handle(k, ctx, &req, &path).await {
            return answer;
        }
        let m = req.method.as_str();
        Ok(match (m, path.as_slice()) {
            ("POST", ["query"]) => ok(run(k, ctx, &Spec::parse(&body(&req)?)?).await?),
            ("GET", ["fields", entity]) => ok(query::fields(ctx, entity)?),
            ("GET", ["sources"]) => ok(sources(ctx)),
            ("GET", [seg]) if kind(seg).is_some() => {
                ok(builder::list(k, ctx, kind(seg).unwrap_or(REPORT), param(&req, "module"), param(&req, "entity"), param(&req, "package")).await?)
            }
            ("GET" | "POST", ["reports", id, "run"]) => ok(builder::run_report(k, ctx, uuid(id)?, &Runtime::parse(&settings(&req)?)?).await?),
            ("GET" | "POST", ["reports", id, "export"]) => {
                let format = param(&req, "format").unwrap_or("csv");
                if !matches!(format, "csv" | "xlsx") {
                    return Err(Error::field("format", format!("unknown format '{format}'; use csv or xlsx")));
                }
                let (label, data) = builder::export_report(k, ctx, uuid(id)?, &Runtime::parse(&settings(&req)?)?).await?;
                let stem: String = label.chars().map(|c| if c.is_ascii_alphanumeric() || c == '-' { c } else { '_' }).collect();
                let (content_type, body) = match format {
                    "xlsx" => ("application/vnd.openxmlformats-officedocument.spreadsheetml.sheet", crate::run::xlsx(&data, &label)?),
                    _ => ("text/csv; charset=utf-8", crate::run::csv(&data).into_bytes()),
                };
                SiteResponse {
                    status: 200,
                    content_type: content_type.into(),
                    headers: vec![
                        ("content-disposition".into(), format!("attachment; filename=\"{stem}-{}.{format}\"", ctx.today())),
                        ("cache-control".into(), "no-store".into()),
                    ],
                    body,
                }
            }
            ("POST", [seg @ ("charts" | "cards"), "preview"]) => {
                let entity = kind(seg).unwrap_or(CHART);
                ok(builder::widget_data(k, ctx, entity, None, &WidgetRequest::parse(&body(&req)?)?).await?)
            }
            ("GET" | "POST", [seg @ ("charts" | "cards"), id, "data"]) => {
                let entity = kind(seg).unwrap_or(CHART);
                ok(builder::widget_data(k, ctx, entity, Some(uuid(id)?), &WidgetRequest::parse(&settings(&req)?)?).await?)
            }
            ("GET" | "POST", ["dashboards", id, "data"]) => {
                let s = settings(&req)?;
                let values = match s.get("values") {
                    None | Some(Value::Null) => Map::new(),
                    Some(Value::Object(o)) => o.clone(),
                    Some(_) => return Err(Error::field("values", "must be an object of dashboard filter values")),
                };
                if let Some(extra) = s.as_object().and_then(|o| o.keys().find(|k| !matches!(k.as_str(), "values" | "fresh"))) {
                    return Err(Error::field(extra, "unknown setting; send dashboard filter values as {\"values\": {...}}"));
                }
                let fresh = matches!(s.get("fresh"), Some(Value::Bool(true))) || s.get("fresh").and_then(Value::as_str) == Some("true");
                ok(builder::dashboard_read(k, ctx, uuid(id)?, &values, fresh).await?)
            }
            ("GET", ["spaces", id, "data"]) => ok(builder::space_data(k, ctx, uuid(id)?).await?),
            ("GET", ["catalog"]) => ok(catalog(k, ctx, &req)),
            // The portal's generic pages (docs/builder/decisions.md BD-02): what the caller's portal roles reach,
            // and the workspace's portal menus holding it (docs/builder/portal.md).
            ("GET", ["portal", "entities"]) => ok(k.portal_menus(ctx).await?),
            ("GET", ["catalog", id]) => ok(serde_json::to_value(k.capability(ctx, id)?).unwrap_or(Value::Null)),
            ("POST", ["catalog", id, "invoke"]) => {
                let b = body(&req)?;
                let mut inv = Invocation::new(*id, b.get("input").cloned().unwrap_or(json!({})));
                // The logical effect's key: the body's, or the Idempotency-Key header a REST client sends.
                inv.effect_key =
                    b.get("effect_key").and_then(Value::as_str).or_else(|| req.headers.get("idempotency-key").and_then(Value::as_str)).map(str::to_string);
                inv.version = b.get("version").and_then(Value::as_str).map(str::to_string);
                ok(serde_json::to_value(k.invoke(ctx, inv).await?).unwrap_or(Value::Null))
            }
            _ => return Err(Error::NotFound("endpoint".into())),
        })
    }
}
