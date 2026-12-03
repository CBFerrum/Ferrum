//! Personal-data requests for one person, named by email: an export of every record the installed
//! packages declare as theirs (`personal_data` in package manifests), of the files attached to those
//! records and of their login account, and the erasure of that data.
//!
//! A person is found under every address they have had (`person_identifier`), not only their
//! current one, and an answer names the installed packages that declare nothing, so a silence is
//! never taken for a search.
//!
//! Erasure blanks the declared fields of those records (a placeholder where a value is required),
//! deletes the files attached to them, takes the same fields' past values out of the records' audit
//! history (each event keeps its hash and place in the chain and records the redaction), takes the
//! records out of their events (the outbox's and webhook deliveries': such an event is not replayed)
//! and out of the gate's receipts of operations on them (the id and version stay), and
//! anonymizes and deactivates the person's login account, with what hangs off it: sessions, keys,
//! notifications, preferences, devices, and the workspace's stored exports, copies from before.
//! Records a package keeps for a stated reason (`retain`) are
//! exported and left, and the answer lists them, so nobody takes them for erased. Submitted
//! documents keep the copies of names they carry, as bookkeeping law requires; erasure reaches the
//! records the packages declare.
//!
//! Legal holds are separate from all of that: while one covers a person or a record, erasure and
//! deletion refuse it. They are about what must stay, not about what may be seen.
//!
//! Each erasure is journalled outside the database, in object storage, by ids and field names and
//! never by value. A database restored from a backup brings the erased data back, and
//! [`Kernel::reapply_erasure`] erases it again before anyone sees it.

use crate::auth::notify_users;
use crate::ctx::Ctx;
use crate::db::Tx;
use crate::ddl::q;
use crate::error::{Error, Result};
use crate::store::{entity_predicate, field_expr};
use crate::{Doc, Kernel, audit, outbox};
use ferrum_meta::{EffEntity, FieldDef, FieldType, PersonalDataDef};
use serde_json::{Value, json};
use sqlx::{Postgres, QueryBuilder};
use uuid::Uuid;

/// Published in an erasure's transaction, and written to [`JOURNAL_PREFIX`] once it has committed.
pub const ERASED_TOPIC: &str = "ferrum.privacy.erased";
/// Where erasures are journalled in object storage, one object each.
pub const JOURNAL_PREFIX: &str = "privacy-journal/";

/// Records of one person a declaration that erases may reach (more means the email is not one
/// person's), and one that retains them: a working life of attendance is still one person's.
const MAX_RECORDS: i64 = 1000;
const MAX_RETAINED: i64 = 20_000;

/// How long the assistant keeps what its tools gave the model (`assistant_message`): after that the hourly maintenance
/// blanks it, and the conversation stays ([`Kernel::purge_tool_results`]).
pub const TOOL_RESULT_DAYS: i32 = 90;

/// The assistant's messages that hold a tool result not blanked yet: the same text as the index
/// `assistant_message_results` (kernel baseline migration), so that it is used.
const HOLDS_RESULTS: &str =
    r#"role = 'user' and jsonb_path_exists(content, '$[*] ? (@.type == "tool_result" && !(@.content[0].text starts with "(removed"))')"#;

/// A message's content with the tool results `which` picks (SQL over the block `b`) blanked, saying `why`, and the rest
/// as it was: the conversation stays one the model takes back.
fn blanked(which: &str, why: &str) -> String {
    format!(
        "(select jsonb_agg(case when b->>'type' = 'tool_result' and {which} \
           then jsonb_set(b, '{{content}}', jsonb_build_array(jsonb_build_object('type', 'text', 'text', '{why}'))) else b end order by i) \
         from jsonb_array_elements(content) with ordinality e(b, i))"
    )
}

/// An app that keeps people's data in tables of its own, outside the entities it declares (a meeting's
/// transcript, say): it says what it holds of a person in their report, and erases it with their
/// erasure, in the same transaction, and again when a restore replays the erasure (FEO-016). `account`
/// is their user id in the workspace, when they have one; `emails` every address of theirs.
#[async_trait::async_trait]
pub trait PersonalHeld: Send + Sync {
    /// The app, as a report names it.
    fn app(&self) -> &'static str;
    /// What it holds of the person: one entry for each kind of thing, with what a person reading the
    /// report needs.
    async fn report(&self, tx: &mut Tx, tenant: Uuid, account: Option<Uuid>, emails: &[String]) -> Result<Vec<Value>>;
    /// Erases it, returning how much went. Doing it twice changes nothing.
    async fn erase(&self, tx: &mut Tx, tenant: Uuid, account: Option<Uuid>, emails: &[String], reason: &str) -> Result<u64>;
}

/// Who a personal-data request is about: their email, and what else names them on records that
/// hold no address.
#[derive(Debug, Default, Clone, serde::Deserialize)]
pub struct Person {
    pub email: String,
    /// Their phone number, however it is written: the records whose declared phone field has the
    /// same digits are theirs too.
    #[serde(default)]
    pub phone: Option<String>,
    /// Their name: the records whose declared name field holds it are listed as possibly theirs,
    /// for a person to judge. Finding someone by name alone is never enough to erase a record.
    #[serde(default)]
    pub name: Option<String>,
}

/// A phone number's digits, or nothing when none was given; too few to name anyone is refused.
fn phone_digits(phone: Option<&str>) -> Result<Option<String>> {
    let Some(p) = phone.map(str::trim).filter(|p| !p.is_empty()) else { return Ok(None) };
    let digits: String = p.chars().filter(char::is_ascii_digit).collect();
    if digits.len() < 6 || digits.len() > 20 {
        return Err(Error::field("phone", "give the phone number as it was recorded, its digits at least"));
    }
    Ok(Some(digits))
}

fn admin_only(ctx: &Ctx) -> Result<()> {
    if ctx.is_admin { Ok(()) } else { Err(Error::Forbidden("personal-data requests are for administrators".into())) }
}

pub(crate) fn checked_email(email: &str) -> Result<String> {
    let e = email.trim().to_lowercase();
    if e.len() > 254 || !e.contains('@') || e.chars().any(char::is_whitespace) {
        return Err(Error::field("email", "give the person's email address"));
    }
    Ok(e)
}

/// Every address `email` stands for: it, and if it is or was a person's, all of theirs.
pub(crate) async fn addresses(tx: &mut Tx, tenant: Uuid, email: &str) -> Result<Vec<String>> {
    let mut all: Vec<String> = sqlx::query_scalar(
        "with person as (select id from app_user where tenant_id = $1 and email = $2::citext \
           union select user_id from person_identifier where tenant_id = $1 and email = $2::citext) \
         select lower(email::text) from app_user where tenant_id = $1 and id in (select id from person) \
         union select lower(email::text) from person_identifier where tenant_id = $1 and user_id in (select id from person)",
    )
    .bind(tenant)
    .bind(email)
    .fetch_all(&mut **tx)
    .await?;
    if !all.iter().any(|a| a == email) {
        all.push(email.to_string());
    }
    all.sort();
    Ok(all)
}

/// The ids of the records each declaration reaches for these addresses: those found by an address
/// or a number first, then those that link to them.
async fn reached(ctx: &Ctx, tx: &mut Tx, emails: &[String], phone: Option<&str>) -> Result<Vec<(PersonalDataDef, Vec<Uuid>)>> {
    let mut out: Vec<(PersonalDataDef, Vec<Uuid>)> = Vec::new();
    for linked in [false, true] {
        for def in &ctx.schema.personal_data {
            let Some(ent) = ctx.schema.entity(&def.entity) else { continue };
            let to = ent.field(&def.match_field).filter(|f| f.ftype == FieldType::Link).and_then(|f| f.to.clone());
            if to.is_some() != linked {
                continue;
            }
            let mut qb: QueryBuilder<Postgres> = QueryBuilder::new(format!("select a.id from {} a where a.tenant_id = ", q(&ent.table)));
            qb.push_bind(ctx.tenant);
            if let Some((table, at)) = def.match_field.split_once('.') {
                // A record with a row of `table` holding their address.
                let Some((rows, expr)) = ent.children.get(table).and_then(|c| Some((c, field_expr(ctx.schema.entity(&c.entity)?, at, "c")?))) else {
                    continue;
                };
                qb.push(format!(
                    " and exists (select 1 from {} c where c.tenant_id = a.tenant_id and c.parent_id = a.id{} and lower(({expr})::text) = any(",
                    q(&rows.table),
                    rows.predicate("c")
                ))
                .push_bind(emails.to_vec())
                .push("))");
            } else if let Some(to) = to {
                let ids: Vec<Uuid> = out.iter().filter(|(d, _)| d.entity == to).flat_map(|(_, ids)| ids.iter().copied()).collect();
                let Some(expr) = field_expr(ent, &def.match_field, "a") else { continue };
                if ids.is_empty() {
                    continue;
                }
                qb.push(format!(" and ({expr}) = any(")).push_bind(ids).push(")");
            } else {
                let Some(expr) = field_expr(ent, &def.match_field, "a") else { continue };
                qb.push(format!(" and (lower(({expr})::text) = any(")).push_bind(emails.to_vec()).push(")");
                if let Some((e, digits)) = def.phone.as_deref().and_then(|f| field_expr(ent, f, "a")).zip(phone) {
                    qb.push(format!(" or regexp_replace(({e})::text, '[^0-9]', '', 'g') = ")).push_bind(digits.to_string());
                }
                qb.push(")");
            }
            for (field, v) in &def.condition {
                let Some(e) = field_expr(ent, field, "a") else { continue };
                let text = match v {
                    Value::String(s) => s.clone(),
                    other => other.to_string(),
                };
                qb.push(format!(" and ({e})::text = ")).push_bind(text);
            }
            let max = if def.retain.is_some() { MAX_RETAINED } else { MAX_RECORDS };
            qb.push(entity_predicate(ent, "a")).push(" order by a.id limit ").push_bind(max + 1);
            let ids: Vec<Uuid> = qb.build_query_scalar().fetch_all(&mut **tx).await?;
            if ids.len() as i64 > max {
                return Err(Error::invalid(format!("more than {max} {} records use this email; it does not name one person", ent.def.label)));
            }
            if !ids.is_empty() {
                out.push((def.clone(), ids));
            }
        }
    }
    Ok(out)
}

/// The rows of a record's table that hold one of these addresses, for a declaration that matches
/// rows (`table.field`); `None` for one that matches the record.
async fn rows_of(ctx: &Ctx, tx: &mut Tx, ent: &EffEntity, def: &PersonalDataDef, id: Uuid, emails: &[String]) -> Result<Option<(String, Vec<Uuid>)>> {
    let Some((table, at)) = def.match_field.split_once('.') else { return Ok(None) };
    let Some((rows, expr)) = ent.children.get(table).and_then(|c| Some((c, field_expr(ctx.schema.entity(&c.entity)?, at, "c")?))) else {
        return Ok(Some((table.to_string(), vec![])));
    };
    let ids: Vec<Uuid> = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
        "select c.id from {} c where c.tenant_id = $1 and c.parent_id = $2{} and lower(({expr})::text) = any($3) order by c.id",
        q(&rows.table),
        rows.predicate("c")
    )))
    .bind(ctx.tenant)
    .bind(id)
    .bind(emails)
    .fetch_all(&mut **tx)
    .await?;
    Ok(Some((table.to_string(), ids)))
}

/// Erases a person's rows of a record's table: the table in `erase` removes them, `table.field`
/// blanks that field in them. The record's own fields, its other rows and its files are not theirs
/// and stay; a table's changes are in the history by row id only, so there is nothing of them to
/// redact there.
async fn erase_rows(k: &Kernel, ctx: &Ctx, tx: &mut Tx, ent: &EffEntity, id: Uuid, table: &str, rows: &[Uuid], erase: &[String], reason: &str) -> Result<()> {
    let entity = &ent.def.name;
    let engine = Ctx::system(ctx.tenant, ctx.schema.clone());
    let Some((info, cent)) = ent.children.get(table).and_then(|c| Some((c, ctx.schema.entity(&c.entity)?))) else { return Ok(()) };
    let stored = info.table.clone();
    if erase.iter().any(|f| f == table) {
        sqlx::query(sqlx::AssertSqlSafe(format!(
            "delete from {} c where c.tenant_id = $1 and c.parent_id = $2 and c.id = any($3){}",
            q(&stored),
            info.predicate("c")
        )))
        .bind(ctx.tenant)
        .bind(id)
        .bind(rows)
        .execute(&mut **tx)
        .await?;
    } else {
        for row in rows {
            let mut values = Doc::new();
            for f in erase.iter().filter_map(|f| f.strip_prefix(table).and_then(|r| r.strip_prefix('.'))) {
                if let Some(fd) = cent.field(f) {
                    values.insert(f.to_string(), blank(fd, *row));
                }
            }
            k.set_child_values_tx(&engine, tx, entity, table, *row, values).await?;
        }
    }
    // The record's events carried its rows as they were.
    forget_copies(tx, ctx.tenant, entity, id).await?;
    audit::record(tx, ctx, entity, id, "erase_personal_data", None, json!({"table": table, "rows": rows.len(), "fields": erase, "reason": reason})).await?;
    Ok(())
}

/// Records whose number is the one asked for with or without a country code (the digits of one end
/// with the other's, seven at least), apart from those already reached: possibly the person's,
/// never erased for it.
async fn numbered(ctx: &Ctx, tx: &mut Tx, digits: &str, reached: &[(PersonalDataDef, Vec<Uuid>)]) -> Result<Vec<Value>> {
    let mut out = Vec::new();
    if digits.len() < 7 {
        return Ok(out);
    }
    for def in ctx.schema.personal_data.iter().filter(|d| d.phone.is_some()) {
        let Some(ent) = ctx.schema.entity(&def.entity) else { continue };
        let Some(expr) = def.phone.as_deref().and_then(|f| field_expr(ent, f, "a")) else { continue };
        let held = format!("regexp_replace(({expr})::text, '[^0-9]', '', 'g')");
        let mut qb: QueryBuilder<Postgres> = QueryBuilder::new(format!("select a.id, ({expr})::text from {} a where a.tenant_id = ", q(&ent.table)));
        qb.push_bind(ctx.tenant).push(format!(" and length({held}) >= 7 and {held} <> ")).push_bind(digits.to_string());
        qb.push(format!(" and ({held} like '%' || "))
            .push_bind(digits.to_string())
            .push(" or ")
            .push_bind(digits.to_string())
            .push(format!(" like '%' || {held})"));
        qb.push(entity_predicate(ent, "a")).push(" order by a.id limit 50");
        let found: Vec<(Uuid, String)> = qb.build_query_as().fetch_all(&mut **tx).await?;
        let known = reached.iter().filter(|r| r.0.entity == def.entity).flat_map(|r| r.1.iter()).collect::<Vec<_>>();
        let label = ent.def.label.clone();
        out.extend(
            found.into_iter().filter(|(id, _)| !known.contains(&id)).map(|(id, held)| json!({"entity": def.entity, "label": label, "id": id, "phone": held})),
        );
    }
    Ok(out)
}

/// Records whose declared name field holds `name` (case and spacing aside), whole or as one of the
/// names it lists (a table for two, the people a photograph shows: `Ann Smith, Pat Lee`), apart from
/// those already reached: possibly the person's, never erased for it.
async fn named(ctx: &Ctx, tx: &mut Tx, name: &str, reached: &[(PersonalDataDef, Vec<Uuid>)]) -> Result<Vec<Value>> {
    let wanted = name.split_whitespace().collect::<Vec<_>>().join(" ").to_lowercase();
    let mut out = Vec::new();
    for def in ctx.schema.personal_data.iter().filter(|d| d.name.is_some()) {
        let Some(ent) = ctx.schema.entity(&def.entity) else { continue };
        let Some(expr) = def.name.as_deref().and_then(|f| field_expr(ent, f, "a")) else { continue };
        let held = format!("regexp_replace(lower(btrim(({expr})::text)), '\\s+', ' ', 'g')");
        let mut qb: QueryBuilder<Postgres> = QueryBuilder::new(format!("select a.id, ({expr})::text from {} a where a.tenant_id = ", q(&ent.table)));
        qb.push_bind(ctx.tenant)
            .push(format!(" and ({held} = "))
            .push_bind(wanted.clone())
            .push(" or ")
            .push_bind(wanted.clone())
            .push(format!(" = any(regexp_split_to_array({held}, '\\s*[,;]\\s*')))"));
        qb.push(entity_predicate(ent, "a")).push(" order by a.id limit 50");
        let found: Vec<(Uuid, String)> = qb.build_query_as().fetch_all(&mut **tx).await?;
        let known = reached.iter().filter(|r| r.0.entity == def.entity).flat_map(|r| r.1.iter()).collect::<Vec<_>>();
        let label = ent.def.label.clone();
        out.extend(
            found.into_iter().filter(|(id, _)| !known.contains(&id)).map(|(id, held)| json!({"entity": def.entity, "label": label, "id": id, "name": held})),
        );
    }
    Ok(out)
}

/// A record's placeholder tag: the random tail of its id (the head of a v7 id is its time).
fn tag(id: Uuid) -> String {
    id.simple().to_string()[24..].to_string()
}

/// A placeholder email naming no one, unique per record (unique email fields stay unique).
fn erased_email(id: Uuid) -> String {
    format!("erased-{}@erased.invalid", id.simple())
}

/// What an erased field holds: nothing, or a placeholder (that names no one) where one is required.
fn blank(f: &FieldDef, id: Uuid) -> Value {
    if !f.required {
        return Value::Null;
    }
    let token = tag(id);
    match f.ftype {
        FieldType::Email => json!(erased_email(id)),
        FieldType::Phone => json!("000"),
        FieldType::Url => json!("https://erased.invalid"),
        FieldType::Date => json!("1900-01-01"),
        FieldType::Json => json!({}),
        FieldType::Decimal | FieldType::Currency | FieldType::Percent | FieldType::Int => json!(0),
        _ => json!(format!("Erased {token}")),
    }
}

/// Takes `fields` out of a record's audit history; returns how many events held them.
/// The person's addresses wherever they sit in the workspace's history, an app's payload naming who
/// did something (`by`), say: the event's actor already says who, so the address goes, and each
/// event keeps its hash and records the redaction.
async fn redact_addresses(tx: &mut Tx, ctx: &Ctx, emails: &[String], reason: &str) -> Result<u64> {
    fn scrub(v: &mut Value, emails: &[String]) -> bool {
        match v {
            Value::String(s) if emails.iter().any(|e| s.eq_ignore_ascii_case(e)) => {
                *v = json!("[erased]");
                true
            }
            // Every one of them, not only the first.
            Value::Array(a) => {
                let mut hit = false;
                for x in a {
                    hit |= scrub(x, emails);
                }
                hit
            }
            Value::Object(o) => {
                let mut hit = false;
                for x in o.values_mut() {
                    hit |= scrub(x, emails);
                }
                hit
            }
            _ => false,
        }
    }
    let like: Vec<String> = emails.iter().map(|e| format!("%\"{}\"%", e.replace('\\', "\\\\").replace('%', "\\%").replace('_', "\\_"))).collect();
    let found: Vec<(i64, Value)> = sqlx::query_as("select id, diff from audit_event where tenant_id = $1 and diff::text ilike any($2)")
        .bind(ctx.tenant)
        .bind(&like)
        .fetch_all(&mut **tx)
        .await?;
    let note = json!([{"addresses": emails.len(), "by": ctx.user, "at": chrono::Utc::now().to_rfc3339(), "reason": reason}]);
    let mut done = 0;
    for (id, mut diff) in found {
        if scrub(&mut diff, emails) {
            sqlx::query("update audit_event set diff = $3, redacted = coalesce(redacted, '[]'::jsonb) || $4::jsonb where tenant_id = $1 and id = $2")
                .bind(ctx.tenant)
                .bind(id)
                .bind(&diff)
                .bind(&note)
                .execute(&mut **tx)
                .await?;
            done += 1;
        }
    }
    Ok(done)
}

async fn redact(tx: &mut Tx, ctx: &Ctx, entity: &str, record: Uuid, fields: &[String], reason: &str) -> Result<u64> {
    let note = json!([{"fields": fields, "by": ctx.user, "at": chrono::Utc::now().to_rfc3339(), "reason": reason}]);
    let done = sqlx::query(
        "update audit_event set redacted = coalesce(redacted, '[]'::jsonb) || $5::jsonb, \
           diff = (select jsonb_object_agg(k, case when k = any($4) then '[\"[erased]\", \"[erased]\"]'::jsonb else v end) from jsonb_each(diff) as d(k, v)) \
         where tenant_id = $1 and entity = $2 and record_id = $3 and jsonb_typeof(diff) = 'object' and diff ?| $4",
    )
    .bind(ctx.tenant)
    .bind(entity)
    .bind(record)
    .bind(fields)
    .bind(note)
    .execute(&mut **tx)
    .await?;
    Ok(done.rows_affected())
}

/// What the platform keeps of a record elsewhere goes. Its events' (`doc`, `was`), from the outbox and from every webhook
/// delivery of them, handled, waiting or dead: each says it was erased instead, and is not replayed (crate::outbox). The
/// receipts of operations on it (crate::capability): the id and version stay, which is all a repeat of the key answers
/// with besides the record as it now is. A retention rule's deletion goes through here too (crate::retention).
pub(crate) async fn forget_copies(tx: &mut Tx, tenant: Uuid, entity: &str, record: Uuid) -> Result<()> {
    sqlx::query(
        "update outbox set payload = payload - 'doc' - 'was' || '{\"erased\": true}' \
         where tenant_id = $1 and record_id = $2 and entity = $3 and payload ?| array['doc', 'was']",
    )
    .bind(tenant)
    .bind(record)
    .bind(entity)
    .execute(&mut **tx)
    .await?;
    sqlx::query(
        "update webhook_delivery set payload = payload - 'doc' - 'was' || '{\"erased\": true}' \
         where tenant_id = $1 and record_id = $2::text and payload->>'entity' = $3 and payload ?| array['doc', 'was']",
    )
    .bind(tenant)
    .bind(record)
    .bind(entity)
    .execute(&mut **tx)
    .await?;
    sqlx::query(
        "update logic_effect set result = jsonb_strip_nulls(jsonb_build_object('id', result->'id', 'version', result->'version')) \
         where tenant_id = $1 and record_id = $2 and record_entity = $3",
    )
    .bind(tenant)
    .bind(record)
    .bind(entity)
    .execute(&mut **tx)
    .await?;
    Ok(())
}

/// What the assistant's tools read of these records, in anyone's conversation: each tool result that names one of them
/// by id is blanked, the conversation kept. The model's words and the person's are not searched.
async fn forget_tool_results(tx: &mut Tx, tenant: Uuid, ids: &[Uuid]) -> Result<()> {
    if ids.is_empty() {
        return Ok(());
    }
    let like: Vec<String> = ids.iter().map(|id| format!("%{id}%")).collect();
    sqlx::query(sqlx::AssertSqlSafe(format!(
        "update assistant_message set content = {} where tenant_id = $1 and {HOLDS_RESULTS} and content::text like any($2)",
        blanked("b::text like any($2)", "(removed: it held a record since erased)")
    )))
    .bind(tenant)
    .bind(&like)
    .execute(&mut **tx)
    .await?;
    Ok(())
}

/// The ids an erasure's journal names: each record's, or the rows it took from one.
fn journalled(records: &[Value]) -> Vec<Uuid> {
    let id = |v: &Value| v.as_str().and_then(|s| s.parse().ok());
    records
        .iter()
        .flat_map(|r| match r["rows"].as_array() {
            Some(rows) => rows.iter().filter_map(id).collect(),
            None => id(&r["id"]).into_iter().collect::<Vec<_>>(),
        })
        .collect()
}

/// A record's files: id, name and storage key.
async fn attached(tx: &mut Tx, tenant: Uuid, entity: &str, record: Uuid) -> Result<Vec<(Uuid, String, String)>> {
    Ok(sqlx::query_as("select id, file_name, storage_key from file_object where tenant_id = $1 and entity = $2 and record_id = $3 order by id")
        .bind(tenant)
        .bind(entity)
        .bind(record)
        .fetch_all(&mut **tx)
        .await?)
}

/// Blanks `fields` of a record and everything else an erasure takes from it. Returns how many audit
/// events held those fields and how many files went. Deterministic, so that replaying a journal
/// leaves what the erasure left.
async fn erase_record(k: &Kernel, ctx: &Ctx, tx: &mut Tx, ent: &EffEntity, id: Uuid, fields: &[String], reason: &str) -> Result<(u64, u64)> {
    let entity = &ent.def.name;
    let engine = Ctx::system(ctx.tenant, ctx.schema.clone());
    let mut values = Doc::new();
    let mut secrets: Vec<crate::secret::SecretChange> = Vec::new();
    for f in fields {
        match ent.field(f) {
            Some(fd) if fd.ftype == FieldType::Table => k.set_child_rows_tx(&engine, tx, entity, f, id, vec![]).await?,
            // A declared secret is deleted from the vault, and the record shows none set.
            Some(fd) if fd.ftype == FieldType::Secret => secrets.push((f.clone(), None)),
            Some(fd) => {
                values.insert(f.clone(), blank(fd, id));
            }
            None => {}
        }
    }
    if !values.is_empty() {
        k.set_values_tx(&engine, tx, entity, id, values).await?;
    }
    k.write_secrets(&engine, tx, ent, id, &secrets).await?;
    let events = redact(tx, ctx, entity, id, fields, reason).await?;
    forget_copies(tx, ctx.tenant, entity, id).await?;
    // What runs keep of the record goes too, and stays gone when a runtime reports a run again (FLC-OPS-006).
    let runs = crate::process::erase_run_copies(tx, ctx.tenant, entity, id, fields).await?;
    let files = attached(tx, ctx.tenant, entity, id).await?;
    if !files.is_empty() {
        let ids: Vec<Uuid> = files.iter().map(|f| f.0).collect();
        let keys: Vec<String> = files.iter().map(|f| f.2.clone()).collect();
        sqlx::query("delete from file_object where tenant_id = $1 and id = any($2)").bind(ctx.tenant).bind(&ids).execute(&mut **tx).await?;
        outbox::release_objects(tx, ctx.tenant, &keys).await?;
    }
    audit::record(tx, ctx, entity, id, "erase_personal_data", None, json!({"fields": fields, "reason": reason, "files": files.len(), "run_copies": runs}))
        .await?;
    Ok((events, files.len() as u64))
}

impl Kernel {
    /// What the assistant's tools gave the model more than [`TOOL_RESULT_DAYS`] ago, blanked: hourly, from
    /// [`Kernel::maintenance`].
    pub(crate) async fn purge_tool_results(&self) -> Result<u64> {
        let sql = format!(
            "update assistant_message set content = {} where ctid = any(array(select ctid from assistant_message where {HOLDS_RESULTS} \
               and created_at < now() - make_interval(days => {TOOL_RESULT_DAYS}) and not ferrum_workspace_held(tenant_id) limit {}))",
            blanked("true", &format!("(removed: kept {TOOL_RESULT_DAYS} days)")),
            crate::db::PURGE_BATCH
        );
        self.db
            .in_batches(|tx| {
                let sql = sql.clone();
                Box::pin(async move { Ok(sqlx::query(sqlx::AssertSqlSafe(sql)).execute(&mut **tx).await?.rows_affected()) })
            })
            .await
    }

    /// Blanks the fields a package declares personal on one record: a retention rule's work.
    pub(crate) async fn anonymize_record(&self, sys: &Ctx, entity: &str, id: Uuid, reason: &str) -> Result<()> {
        let ent = self.entity(sys, entity)?;
        let fields: Vec<String> = sys.schema.personal_data.iter().filter(|d| d.entity == entity).flat_map(|d| d.erase.iter().cloned()).collect();
        let mut tx = self.db.system_tenant_tx(sys.tenant).await?;
        erase_record(self, sys, &mut tx, &ent, id, &fields, reason).await?;
        tx.commit().await?;
        Ok(())
    }
}

/// Blanks the receipts the person's account acted on or approved, of operations on entities that declare personal data:
/// what such a result kept (an approver's address, a customer's name) goes; the key and the digest stay, so a repeat
/// still answers once, with `{"erased": true}`. A record's own receipts are stripped by [`forget_copies`].
async fn erase_receipts_of(tx: &mut Tx, ctx: &Ctx, account: Uuid) -> Result<u64> {
    let entities: Vec<String> = ctx.schema.personal_data.iter().map(|d| d.entity.clone()).collect();
    let snakes: Vec<String> = entities.iter().map(|e| ferrum_meta::snake(e)).collect();
    Ok(sqlx::query(
        "update logic_effect set result = '{\"erased\": true}'::jsonb \
         where tenant_id = $1 and (actor = $2 or approved_by = $2) and (record_entity = any($3) or split_part(capability, '.', 2) = any($4))",
    )
    .bind(ctx.tenant)
    .bind(account)
    .bind(&entities)
    .bind(&snakes)
    .execute(&mut **tx)
    .await?
    .rows_affected())
}

/// Anonymizes and deactivates a login account, with everything that hangs off it. What the person
/// did stays, under a name that names no one.
async fn erase_account(tx: &mut Tx, ctx: &Ctx, id: Uuid, reason: &str) -> Result<()> {
    let tenant = ctx.tenant;
    sqlx::query(
        "update app_user set email = $3, full_name = $4, password_hash = null, is_active = false, settings = '{}', token_version = token_version + 1, \
         totp_set = false, totp_enabled_at = null, totp_last_step = null, sso_subject = null, scim_external_id = null, identity_id = null, updated_at = now() \
         where tenant_id = $1 and id = $2",
    )
    .bind(tenant)
    .bind(id)
    .bind(erased_email(id))
    .bind(format!("Erased user {}", tag(id)))
    .execute(&mut **tx)
    .await?;
    // Their second factor goes from the vault with it.
    crate::vault::kept::forget(tx, &crate::vault::kept::Place::totp(tenant, id)).await?;
    // What was shared with them goes, and their waiting line changes (S9-2); their reporting links stay, pointing at the
    // anonymised account.
    sqlx::query("delete from record_share where tenant_id = $1 and user_id = $2").bind(tenant).bind(id).execute(&mut **tx).await?;
    sqlx::query("delete from manager_change where tenant_id = $1 and (user_id = $2 or manager_id = $2)").bind(tenant).bind(id).execute(&mut **tx).await?;
    // Their agents are revoked for good, under names that name no one (A2-A3 F9); their keys go with theirs below.
    sqlx::query(
        "update agent set state = 'revoked', revoked_at = coalesce(revoked_at, now()), revoked_by = coalesce(revoked_by, $3), paused_by = null, \
         name = 'Erased agent ' || right(replace(id::text, '-', ''), 8), oauth_redirect = null, updated_at = now() where tenant_id = $1 and owner_id = $2",
    )
    .bind(tenant)
    .bind(id)
    .bind((!ctx.user.is_nil()).then_some(ctx.user))
    .execute(&mut **tx)
    .await?;
    // Their agents' requests: those waiting cancelled, and what each kept of its input emptied (A2-A3 F9, AG-7).
    sqlx::query(
        "update agent_request set input = '{}', input_gone = true, status = case when status = 'pending' then 'cancelled' else status end, \
         ended_at = coalesce(ended_at, now()) where tenant_id = $1 and owner_id = $2",
    )
    .bind(tenant)
    .bind(id)
    .execute(&mut **tx)
    .await?;
    // Their names, and their keys', go from the audit trail and the activity page too, as a passkey's do (AG-1-2-fix 4).
    let agents: Vec<Uuid> =
        sqlx::query_scalar("select id from agent where tenant_id = $1 and owner_id = $2").bind(tenant).bind(id).fetch_all(&mut **tx).await?;
    for agent in agents {
        redact(tx, ctx, "Agent", agent, &["name".to_string()], reason).await?;
    }
    // A passkey's name ("Pat's phone") went into its history when they added it, also for one
    // removed since; it goes from there too.
    let passkeys: Vec<Uuid> =
        sqlx::query_scalar("select distinct record_id from audit_event where tenant_id = $1 and entity = 'Passkey' and action = 'add' and actor = $2")
            .bind(tenant)
            .bind(id)
            .fetch_all(&mut **tx)
            .await?;
    for passkey in passkeys {
        redact(tx, ctx, "Passkey", passkey, &["name".to_string()], reason).await?;
    }
    // Where they signed in from, and with what browser: the events stay, without them.
    redact(tx, ctx, crate::gate::SIGN_IN, id, &["address".to_string(), "user_agent".to_string()], reason).await?;
    // What they read (crate::controls): the events stay, without the address they read from.
    let note = json!([{"fields": ["address"], "by": ctx.user, "at": chrono::Utc::now().to_rfc3339(), "reason": reason}]);
    sqlx::query(
        "update audit_event set redacted = coalesce(redacted, '[]'::jsonb) || $4::jsonb, diff = diff || '{\"address\": \"[erased]\"}'::jsonb \
         where tenant_id = $1 and entity = $2 and actor = $3 and jsonb_typeof(diff->'address') = 'string'",
    )
    .bind(tenant)
    .bind(crate::audit::ACCESS_ENTITY)
    .bind(id)
    .bind(&note)
    .execute(&mut **tx)
    .await?;
    // After the update: the trigger has just filed the old address.
    for table in [
        "user_role",
        "user_scope",
        "person_identifier",
        "user_session",
        "api_key",
        "notification",
        "notification_pref",
        "ui_pref",
        "push_subscription",
        "user_recovery_code",
        "passkey",
        "scim_group_member",
        "sign_in_code",
        "sign_in_failure",
        "known_device",
        // Their conversations with the assistant, with every message in them.
        "assistant_thread",
    ] {
        sqlx::query(sqlx::AssertSqlSafe(format!("delete from {table} where tenant_id = $1 and user_id = $2"))).bind(tenant).bind(id).execute(&mut **tx).await?;
    }
    sqlx::query("update oauth_refresh set revoked_at = now() where tenant_id = $1 and user_id = $2 and revoked_at is null")
        .bind(tenant)
        .bind(id)
        .execute(&mut **tx)
        .await?;
    notify_users(tx, tenant, Some(id)).await?;
    audit::record_admin(tx, ctx, "User", id, "erase_personal_data", None, json!({"reason": reason})).await
}

/// Whether an active hold covers a person under any of these addresses.
async fn person_held(tx: &mut Tx, tenant: Uuid, emails: &[String]) -> Result<bool> {
    Ok(sqlx::query_scalar("select exists (select 1 from legal_hold where tenant_id = $1 and released_at is null and lower(email::text) = any($2))")
        .bind(tenant)
        .bind(emails)
        .fetch_one(&mut **tx)
        .await?)
}

/// Whether an active hold covers this record.
pub(crate) async fn record_held(tx: &mut Tx, tenant: Uuid, entity: &str, record: Uuid) -> Result<bool> {
    Ok(sqlx::query_scalar("select exists (select 1 from legal_hold where tenant_id = $1 and released_at is null and entity = $2 and record_id = $3)")
        .bind(tenant)
        .bind(entity)
        .bind(record)
        .fetch_one(&mut **tx)
        .await?)
}

/// The records of the people under a legal hold, under any address they have had, as an erasure would
/// find them: by entity, those found.
pub(crate) async fn held_people_records(ctx: &Ctx, tx: &mut Tx) -> Result<Vec<(String, Vec<Uuid>)>> {
    let people: Vec<String> =
        sqlx::query_scalar("select distinct lower(email::text) from legal_hold where tenant_id = $1 and released_at is null and email is not null")
            .bind(ctx.tenant)
            .fetch_all(&mut **tx)
            .await?;
    if people.is_empty() {
        return Ok(vec![]);
    }
    let mut emails = Vec::new();
    for person in &people {
        emails.extend(addresses(tx, ctx.tenant, person).await?);
    }
    emails.sort();
    emails.dedup();
    Ok(reached(ctx, tx, &emails, None).await?.into_iter().map(|(d, ids)| (d.entity, ids)).filter(|(_, ids)| !ids.is_empty()).collect())
}

/// Whether a legal hold covers this record: one placed on it, or one on a person whose record it is.
// ponytail: finds every held person's records to answer for one; narrow it to this entity's
// declarations if deleting while many people are held gets slow.
pub(crate) async fn held(ctx: &Ctx, tx: &mut Tx, entity: &str, record: Uuid) -> Result<bool> {
    Ok(record_held(tx, ctx.tenant, entity, record).await? || held_people_records(ctx, tx).await?.iter().any(|(e, ids)| e == entity && ids.contains(&record)))
}

impl Kernel {
    /// Everything the installed packages keep about the person with this email, under any address
    /// they have had, and their login account (administrators only).
    pub async fn personal_data(&self, ctx: &Ctx, email: &str) -> Result<Value> {
        self.personal_data_of(ctx, &Person { email: email.into(), ..Default::default() }).await
    }

    /// [`Self::personal_data`], also by phone number, with the records holding their name listed
    /// apart (`possibly`) for a person to judge.
    pub async fn personal_data_of(&self, ctx: &Ctx, person: &Person) -> Result<Value> {
        admin_only(ctx)?;
        let email = checked_email(&person.email)?;
        let phone = phone_digits(person.phone.as_deref())?;
        let mut tx = self.db.tenant_tx(ctx.tenant).await?;
        let emails = addresses(&mut tx, ctx.tenant, &email).await?;
        let mut records = Vec::new();
        let reached = reached(ctx, &mut tx, &emails, phone.as_deref()).await?;
        let theirs: Vec<(String, Uuid)> = reached.iter().flat_map(|(d, ids)| ids.iter().map(|i| (d.entity.clone(), *i))).collect();
        let mut possibly = match person.name.as_deref().map(str::trim).filter(|n| !n.is_empty()) {
            Some(name) => named(ctx, &mut tx, name, &reached).await?,
            None => vec![],
        };
        if let Some(digits) = phone.as_deref() {
            for found in numbered(ctx, &mut tx, digits, &reached).await? {
                if !possibly.iter().any(|p| p["entity"] == found["entity"] && p["id"] == found["id"]) {
                    possibly.push(found);
                }
            }
        }
        for (def, ids) in reached {
            let label = ctx.schema.entity(&def.entity).map(|e| e.def.label.clone()).unwrap_or_else(|| def.entity.clone());
            let ent = self.entity(ctx, &def.entity)?;
            for id in ids {
                let mut data = self.get_tx(ctx, &mut tx, &def.entity, id, false).await?;
                // Matched by its rows: those rows are theirs, not the record or anyone else's rows.
                if let Some((table, rows)) = rows_of(ctx, &mut tx, &ent, &def, id, &emails).await? {
                    let theirs: Vec<Value> = data
                        .get(&table)
                        .and_then(Value::as_array)
                        .into_iter()
                        .flatten()
                        .filter(|r| r.get("id").and_then(Value::as_str).and_then(|i| i.parse::<Uuid>().ok()).is_some_and(|i| rows.contains(&i)))
                        .cloned()
                        .collect();
                    let title = ent.def.title_field.as_deref().and_then(|t| data.get(t).cloned());
                    data = Doc::from_iter([("id".to_string(), json!(id)), (table.clone(), Value::Array(theirs))]);
                    if let (Some(t), Some(v)) = (ent.def.title_field.as_deref(), title) {
                        data.insert(t.to_string(), v);
                    }
                    records.push(
                        json!({"entity": def.entity, "label": label, "id": id, "number": null, "erases": def.erase, "retained_because": def.retain, "files": [],
                        "table": table, "rows": rows.len(), "data": data}),
                    );
                    continue;
                }
                let files: Vec<Value> =
                    attached(&mut tx, ctx.tenant, &def.entity, id).await?.into_iter().map(|(id, name, _)| json!({"id": id, "file_name": name})).collect();
                records.push(json!({"entity": def.entity, "label": label, "id": id, "number": data.get("number"), "erases": def.erase, "retained_because": def.retain, "files": files, "data": data}));
            }
        }
        let account: Option<Value> = sqlx::query_scalar(
            "select jsonb_build_object('id', id, 'email', email, 'full_name', full_name, 'is_active', is_active, 'is_admin', is_admin, \
               'created_at', created_at, 'last_login_at', last_login_at, \
               'roles', coalesce((select jsonb_agg(role order by role) from user_role r where r.tenant_id = u.tenant_id and r.user_id = u.id), '[]'::jsonb), \
               'held_by_every_portal_person', coalesce((select jsonb_agg(d.name order by d.name) from role d \
                 where d.tenant_id = u.tenant_id and d.portal and d.portal_default and u.kind = 'portal'), '[]'::jsonb), \
               'held_by_every_member', coalesce((select jsonb_agg(d.name order by d.name) from role d \
                 where d.tenant_id = u.tenant_id and d.member_default and not d.portal and u.kind = 'member'), '[]'::jsonb)) \
             from app_user u where tenant_id = $1 and lower(email::text) = any($2)",
        )
        .bind(ctx.tenant)
        .bind(&emails)
        .fetch_optional(&mut *tx)
        .await?;
        let held = person_held(&mut tx, ctx.tenant, &emails).await?;
        // What apps keep of them in tables of their own.
        let account_id = account.as_ref().and_then(|a| a["id"].as_str()).and_then(|i| i.parse::<Uuid>().ok());
        // Their sign-ins and sessions' ends, with the addresses and browsers they came from.
        let sign_ins: Vec<Value> = match account_id {
            Some(id) => {
                sqlx::query_scalar(
                    "select jsonb_build_object('at', at, 'action', action, 'details', diff) from audit_event \
                     where tenant_id = $1 and entity = $2 and record_id = $3 order by id",
                )
                .bind(ctx.tenant)
                .bind(crate::gate::SIGN_IN)
                .bind(id)
                .fetch_all(&mut *tx)
                .await?
            }
            None => vec![],
        };
        // What they read of marked entities (crate::controls), and the reads of their own records: when, how and which.
        let theirs_ids: Vec<String> = records.iter().filter_map(|r| r["id"].as_str().map(String::from)).collect();
        let reads: Vec<Value> = sqlx::query_scalar(
            "select jsonb_build_object('at', at, 'action', action, 'details', diff, 'mine', actor = $3) from audit_event \
             where tenant_id = $1 and entity = $2 and (actor = $3 or diff->>'record' = any($4)) order by id",
        )
        .bind(ctx.tenant)
        .bind(crate::audit::ACCESS_ENTITY)
        .bind(account_id)
        .bind(&theirs_ids)
        .fetch_all(&mut *tx)
        .await?;
        // Their agents (A2-A3 F9): what each is called, and when it was made, last used and revoked.
        let agents: Vec<Value> = sqlx::query_scalar(
            "select jsonb_build_object('id', id, 'name', name, 'state', state, 'created_at', created_at, 'last_used_at', last_used_at, \
               'revoked_at', revoked_at) from agent where tenant_id = $1 and owner_id = $2 order by created_at",
        )
        .bind(ctx.tenant)
        .bind(account_id)
        .fetch_all(&mut *tx)
        .await?;
        // Of the reads of their records, who read them is the workspace's, not theirs.
        let (read, read_of_theirs): (Vec<Value>, Vec<Value>) = reads.into_iter().partition(|r| r["mine"] == json!(true));
        let read_of_theirs: Vec<Value> = read_of_theirs
            .into_iter()
            .map(|r| json!({"at": r["at"], "action": r["action"], "entity": r["details"]["entity"], "record": r["details"]["record"]}))
            .collect();
        let mut apps = Vec::new();
        for app in self.hooks.personal_held() {
            for held in app.report(&mut tx, ctx.tenant, account_id, &emails).await? {
                apps.push(json!({"app": app.app(), "held": held}));
            }
        }
        // The messages sent to them (messages.rs).
        for held in crate::messages::held_report(&mut tx, ctx.tenant, account_id, &emails, phone.as_deref()).await? {
            apps.push(json!({"app": "messages", "held": held}));
        }
        // What connections keep of them: calls they made or about their records, deliveries naming them, their sign-ins.
        for held in crate::connections::personal::held_report(&mut tx, ctx.tenant, account_id, &emails, &theirs).await? {
            apps.push(json!({"app": "connections", "held": held}));
        }
        // Which of their addresses proved themselves here (N9), and when.
        let lower: Vec<String> = emails.iter().map(|e| e.trim().to_lowercase()).collect();
        let proven: Vec<Value> = sqlx::query_scalar(
            "select jsonb_build_object('address', address, 'proven_at', proven_at, 'how', how) from proven_address where tenant_id = $1 and address = any($2) order by address",
        )
        .bind(ctx.tenant)
        .bind(&lower)
        .fetch_all(&mut *tx)
        .await?;
        tx.rollback().await?;
        // Sandboxes of this workspace hold a copy of what it held of them when each was made (sandbox.rs).
        let sandboxes = self.sandboxes_of(ctx.tenant).await?;
        Ok(json!({
            "email": email, "addresses": emails, "phone": phone, "records": records, "possibly": possibly, "account": account, "held": held,
            "proven_addresses": proven, "sign_ins": sign_ins, "reads": read, "reads_of_their_records": read_of_theirs, "agents": agents, "apps": apps, "not_searched": ctx.schema.undeclared_personal_data, "sandboxes": sandboxes,
        }))
    }

    /// Erases the person's data (administrators only; `reason` names the request): see the module
    /// documentation. An administrator account is refused, as is the caller's own, and anyone under
    /// a legal hold. A record under one is left and listed.
    pub async fn erase_personal_data(&self, ctx: &Ctx, email: &str, reason: &str) -> Result<Value> {
        self.erase_personal_data_of(ctx, &Person { email: email.into(), ..Default::default() }, reason).await
    }

    /// [`Self::erase_personal_data`], also of the records their phone number reaches. A name reaches
    /// nothing here: records found by it alone are for a person to judge.
    pub async fn erase_personal_data_of(&self, ctx: &Ctx, person: &Person, reason: &str) -> Result<Value> {
        admin_only(ctx)?;
        let email = checked_email(&person.email)?;
        let phone = phone_digits(person.phone.as_deref())?;
        let reason = reason.trim();
        if reason.is_empty() || reason.chars().count() > 500 {
            return Err(Error::field("reason", "say why (the request's reference, say), at most 500 characters"));
        }
        // OAuth's tables are the server's, outside any workspace; every statement names the tenant.
        let mut tx = self.db.system_tenant_tx(ctx.tenant).await?;
        // One erasure at a time in a workspace, and none while an export reads where they stand.
        sqlx::query("select pg_advisory_xact_lock(hashtextextended('ferrum.erasure ' || $1::text, 0))").bind(ctx.tenant).execute(&mut *tx).await?;
        let emails = addresses(&mut tx, ctx.tenant, &email).await?;
        if person_held(&mut tx, ctx.tenant, &emails).await? {
            return Err(Error::Conflict("a legal hold covers this person; release it first".into()));
        }
        let account: Option<(Uuid, bool)> =
            sqlx::query_as("select id, is_admin from app_user where tenant_id = $1 and lower(email::text) = any($2) for update")
                .bind(ctx.tenant)
                .bind(&emails)
                .fetch_optional(&mut *tx)
                .await?;
        if let Some((id, is_admin)) = account {
            if id == ctx.user {
                return Err(Error::invalid("you cannot erase your own account"));
            }
            if is_admin {
                return Err(Error::invalid("this person is an administrator; take that away first"));
            }
            // The calls they made as a customer through the door (API-6): what was buffered is written first, then gone.
            self.flush_api_usage().await?;
            sqlx::query("delete from api_call where tenant_id = $1 and customer = $2").bind(ctx.tenant).bind(id).execute(&mut *tx).await?;
        }
        let (mut erased, mut retained, mut held, mut journal, mut events, mut files) = (Vec::new(), Vec::new(), Vec::new(), Vec::new(), 0u64, 0u64);
        for (def, ids) in reached(ctx, &mut tx, &emails, phone.as_deref()).await? {
            let ent = self.entity(ctx, &def.entity)?;
            for id in ids {
                if let Some(why) = &def.retain {
                    retained.push(json!({"entity": def.entity, "id": id, "because": why}));
                    continue;
                }
                if record_held(&mut tx, ctx.tenant, &def.entity, id).await? {
                    held.push(json!({"entity": def.entity, "id": id}));
                    continue;
                }
                if let Some((table, rows)) = rows_of(ctx, &mut tx, &ent, &def, id, &emails).await? {
                    erase_rows(self, ctx, &mut tx, &ent, id, &table, &rows, &def.erase, reason).await?;
                    erased.push(json!({"entity": def.entity, "id": id, "table": table, "rows": rows.len()}));
                    // By row id: the journal holds no address.
                    journal.push(json!({"entity": def.entity, "id": id, "fields": def.erase, "table": table, "rows": rows}));
                    continue;
                }
                let (e, f) = erase_record(self, ctx, &mut tx, &ent, id, &def.erase, reason).await?;
                events += e;
                files += f;
                erased.push(json!({"entity": def.entity, "id": id}));
                journal.push(json!({"entity": def.entity, "id": id, "fields": def.erase}));
            }
        }
        let account = account.map(|a| a.0);
        if let Some(id) = account {
            erase_account(&mut tx, ctx, id, reason).await?;
            erase_receipts_of(&mut tx, ctx, id).await?;
        }
        forget_tool_results(&mut tx, ctx.tenant, &journalled(&journal)).await?;
        // What apps keep of them in tables of their own goes with it.
        let mut apps = Vec::new();
        for app in self.hooks.personal_held() {
            let n = app.erase(&mut tx, ctx.tenant, account, &emails, reason).await?;
            if n > 0 {
                apps.push(json!({"app": app.app(), "erased": n}));
            }
        }
        // The messages sent to them, by id in the journal.
        let messages = crate::messages::erase_held(&mut tx, ctx.tenant, account, &emails, phone.as_deref()).await?;
        if !messages.is_empty() {
            apps.push(json!({"app": "messages", "erased": messages.len()}));
        }
        // Their addresses' proofs (N9): a later sender asks again, and finds none.
        let lower: Vec<String> = emails.iter().map(|e| e.trim().to_lowercase()).collect();
        sqlx::query("delete from proven_address where tenant_id = $1 and address = any($2)").bind(ctx.tenant).bind(&lower).execute(&mut *tx).await?;
        // What connections keep of them; their own sign-ins' tokens go here, and are revoked once this commits.
        let records: Vec<(String, Uuid)> = erased.iter().filter_map(|e| Some((e["entity"].as_str()?.to_string(), e["id"].as_str()?.parse().ok()?))).collect();
        let conns = crate::connections::personal::erase_held(self, &mut tx, ctx.tenant, account, &emails, &records).await?;
        if conns.calls + conns.inbound > 0 || !conns.sign_ins.is_empty() {
            apps.push(json!({"app": "connections", "erased": conns.calls + conns.inbound + conns.sign_ins.len() as u64}));
        }
        // Their opt-outs keep stopping promotional messages, under a keyed digest of the address (BD-20).
        let choices = crate::messages::choices_of(&mut tx, ctx.tenant, &emails, phone.as_deref()).await?;
        let opt_outs = crate::messages::erase_choices(self, &mut tx, ctx.tenant, &choices).await?;
        // Their addresses in the history's payloads (who did what, as apps write it) go as well.
        if !erased.is_empty() || account.is_some() {
            events += redact_addresses(&mut tx, ctx, &emails, reason).await?;
        }
        // A stored export of the workspace is a copy from before: it goes too.
        let exports = if erased.is_empty() && account.is_none() { 0 } else { crate::export::drop_exports(&mut tx, ctx.tenant, None).await? };
        // By id and field name only: it outlives the data, and must not hold what it erased. Kept here too,
        // for a workspace taken back to an older copy to erase again (FEO-078).
        let entry = json!({"account": account, "records": journal, "reason": reason, "messages": messages, "opt_outs": opt_outs});
        if !journal.is_empty() || account.is_some() || !apps.is_empty() || !opt_outs.is_empty() {
            sqlx::query("insert into privacy_erasure (tenant_id, erasure) values ($1, $2)").bind(ctx.tenant).bind(&entry).execute(&mut *tx).await?;
        }
        outbox::enqueue(&mut tx, ctx.tenant, ERASED_TOPIC, None, None, entry).await?;
        tx.commit().await?;
        if let Some(id) = account {
            self.invalidate_user(ctx.tenant, id);
        }
        let revoked = match account {
            Some(_) if !conns.sign_ins.is_empty() => self.revoke_erased(ctx, conns.sign_ins).await,
            _ => vec![],
        };
        // What this did not reach: the sandboxes of this workspace still hold their copy, to delete or make again.
        let sandboxes = self.sandboxes_of(ctx.tenant).await?;
        Ok(json!({
            "sign_ins_revoked": revoked,
            "email": email, "addresses": emails, "phone": phone, "erased": erased, "retained": retained, "held": held, "account_erased": account.is_some(),
            "audit_events_redacted": events, "files_deleted": files, "exports_deleted": exports, "apps": apps, "not_searched": ctx.schema.undeclared_personal_data,
            "sandboxes": sandboxes,
        }))
    }

    /// The newest erasure in a workspace, read once any under way has committed: an export that sees
    /// it change while it runs may hold what was erased.
    pub(crate) async fn last_erasure(&self, tenant: Uuid) -> Result<Option<i64>> {
        let mut tx = self.db.tenant_tx(tenant).await?;
        sqlx::query("select pg_advisory_xact_lock_shared(hashtextextended('ferrum.erasure ' || $1::text, 0))").bind(tenant).execute(&mut *tx).await?;
        let last =
            sqlx::query_scalar("select max(id) from outbox where tenant_id = $1 and topic = $2").bind(tenant).bind(ERASED_TOPIC).fetch_one(&mut *tx).await?;
        tx.commit().await?;
        Ok(last)
    }

    /// Writes an erasure's journal entry to object storage ([`ERASED_TOPIC`]'s handler). Named by the
    /// event, so a retry writes the same object.
    pub(crate) async fn journal_erasure(&self, tenant: Uuid, event: i64, payload: &Value) -> Result<()> {
        let Some(store) = self.files.get() else {
            tracing::warn!(%tenant, "no object storage: this erasure is not journalled, and a restore would bring it back");
            return Ok(());
        };
        let entry = json!({"tenant": tenant, "at": chrono::Utc::now().to_rfc3339(), "erasure": payload});
        let body = serde_json::to_vec(&entry).map_err(Error::internal)?;
        store.put(&format!("{JOURNAL_PREFIX}{tenant}/{event}.json"), &body).await
    }

    /// Erases again what one journal entry names, after a database has been restored from a backup
    /// older than the erasure. Run it before people or integrations reach the restored data. Records
    /// the backup does not have are skipped, and running it twice changes nothing.
    pub async fn reapply_erasure(&self, key: &str) -> Result<usize> {
        let store = self.files.get().ok_or_else(|| Error::Unavailable("no file storage is configured".into()))?;
        let entry: Value = serde_json::from_slice(&store.get(key).await?).map_err(Error::internal)?;
        let tenant: Uuid = entry["tenant"].as_str().and_then(|t| t.parse().ok()).ok_or_else(|| Error::internal(format!("{key} names no workspace")))?;
        let exists: Option<Uuid> = {
            let mut tx = self.db.system_tx().await?;
            sqlx::query_scalar("select id from tenant where id = $1").bind(tenant).fetch_optional(&mut *tx).await?
        };
        if exists.is_none() {
            return Ok(0);
        }
        let ctx = Ctx::system(tenant, self.registry.schema(tenant).await?);
        let mut tx = self.db.system_tenant_tx(tenant).await?;
        let (done, account) = self.erase_again(&mut tx, &ctx, &entry["erasure"]).await?;
        tx.commit().await?;
        if let Some(id) = account {
            self.invalidate_user(tenant, id);
        }
        Ok(done)
    }

    /// Erases again, in `tx`, what one erasure's journal entry (`{account, records, reason}`) names: records
    /// that are not there are skipped, and doing it twice changes nothing. Returns how many records and
    /// accounts it erased, and the account, whose cached sign-in goes once `tx` commits.
    pub(crate) async fn erase_again(&self, tx: &mut Tx, ctx: &Ctx, erasure: &Value) -> Result<(usize, Option<Uuid>)> {
        let tenant = ctx.tenant;
        let reason = erasure["reason"].as_str().unwrap_or("erased before this restore");
        let mut done = 0;
        // The journal holds no address; what came back holds them again, and says which to take out
        // of the history's payloads once more.
        let mut addresses: std::collections::BTreeSet<String> = std::collections::BTreeSet::new();
        for r in erasure["records"].as_array().into_iter().flatten() {
            let (Some(entity), Some(id)) = (r["entity"].as_str(), r["id"].as_str().and_then(|i| i.parse::<Uuid>().ok())) else { continue };
            let Ok(ent) = self.entity(ctx, entity) else { continue };
            let Ok(doc) = self.get_tx(ctx, tx, entity, id, false).await else {
                continue;
            };
            for def in ctx.schema.personal_data.iter().filter(|d| d.entity == entity && !d.match_field.contains('.')) {
                if let Some(a) = doc.get(&def.match_field).and_then(Value::as_str).filter(|a| a.contains('@')) {
                    addresses.insert(a.to_lowercase());
                }
            }
            let fields: Vec<String> = r["fields"].as_array().into_iter().flatten().filter_map(|f| f.as_str().map(str::to_string)).collect();
            match r["table"].as_str() {
                Some(table) => {
                    let rows: Vec<Uuid> = r["rows"].as_array().into_iter().flatten().filter_map(|i| i.as_str().and_then(|i| i.parse().ok())).collect();
                    erase_rows(self, ctx, tx, &ent, id, table, &rows, &fields, reason).await?;
                }
                None => {
                    erase_record(self, ctx, tx, &ent, id, &fields, reason).await?;
                }
            }
            done += 1;
        }
        let account = erasure["account"].as_str().and_then(|i| i.parse::<Uuid>().ok());
        if let Some(id) = account {
            let present: Option<String> =
                sqlx::query_scalar("select email::text from app_user where tenant_id = $1 and id = $2").bind(tenant).bind(id).fetch_optional(&mut **tx).await?;
            if let Some(email) = present.filter(|e| !e.ends_with("@erased.invalid")) {
                addresses.extend(self::addresses(tx, tenant, &email.to_lowercase()).await?);
                erase_account(tx, ctx, id, reason).await?;
                done += 1;
            }
            // The receipts a restore brought back, whether or not the account still needed erasing (review M8).
            erase_receipts_of(tx, ctx, id).await?;
        }
        let addresses: Vec<String> = addresses.into_iter().collect();
        forget_tool_results(tx, tenant, &journalled(erasure["records"].as_array().map(Vec::as_slice).unwrap_or_default())).await?;
        // What apps keep in tables of their own, as the restore brought it back.
        for app in self.hooks.personal_held() {
            done += app.erase(tx, tenant, account, &addresses, reason).await? as usize;
        }
        // What connections kept of them, as the restore brought it back: their calls, deliveries and sign-ins (already
        // revoked at the provider when the erasure first ran).
        let records: Vec<(String, Uuid)> = erasure["records"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|r| Some((r["entity"].as_str()?.to_string(), r["id"].as_str()?.parse().ok()?)))
            .collect();
        let conns = crate::connections::personal::erase_held(self, tx, tenant, account, &addresses, &records).await?;
        done += (conns.calls + conns.inbound) as usize + conns.sign_ins.len();
        if !addresses.is_empty() {
            redact_addresses(tx, ctx, &addresses, reason).await?;
        }
        // Choices the restore brought back with their addresses: those the erasure took, known by their marks.
        let marks: Vec<String> = erasure["opt_outs"].as_array().into_iter().flatten().filter_map(|m| m.as_str().map(str::to_string)).collect();
        if !marks.is_empty() {
            let back: Vec<(String, String, bool)> = sqlx::query_as(
                "select email::text, channel, granted from contact_consent where tenant_id = $1 and purpose = 'marketing' and email::text not like 'erased:%'",
            )
            .bind(tenant)
            .fetch_all(&mut **tx)
            .await?;
            let mut taken = Vec::new();
            for (a, c, granted) in back {
                if self.erased_marks(tenant, &c, &a).await?.iter().any(|m| marks.contains(m)) {
                    taken.push((a, c, granted));
                }
            }
            done += crate::messages::erase_choices(self, tx, tenant, &taken).await?.len();
        }
        let sends: Vec<Uuid> = erasure["messages"].as_array().into_iter().flatten().filter_map(|i| i.as_str()?.parse().ok()).collect();
        done +=
            sqlx::query("delete from message_send where tenant_id = $1 and id = any($2)").bind(tenant).bind(&sends).execute(&mut **tx).await?.rows_affected()
                as usize;
        // The backup's stored exports are from before the erasure; their objects went with it.
        crate::export::drop_exports(tx, tenant, None).await?;
        Ok((done, account))
    }

    /// Holds a person (`email`) or a record (`record`) against erasure and deletion, until released
    /// (administrators only).
    pub async fn place_legal_hold(&self, ctx: &Ctx, email: Option<&str>, record: Option<(&str, Uuid)>, reason: &str) -> Result<Uuid> {
        admin_only(ctx)?;
        let reason = reason.trim();
        if reason.is_empty() || reason.chars().count() > 500 {
            return Err(Error::field("reason", "say why (the matter's reference, say), at most 500 characters"));
        }
        if email.is_some() == record.is_some() {
            return Err(Error::field("email", "hold one person or one record"));
        }
        let email = email.map(checked_email).transpose()?;
        if let Some((entity, _)) = record {
            self.entity(ctx, entity)?;
        }
        let id = Uuid::now_v7();
        let mut tx = self.db.tenant_tx(ctx.tenant).await?;
        sqlx::query("insert into legal_hold (tenant_id, id, email, entity, record_id, reason, created_by) values ($1, $2, $3, $4, $5, $6, $7)")
            .bind(ctx.tenant)
            .bind(id)
            .bind(&email)
            .bind(record.map(|r| r.0))
            .bind(record.map(|r| r.1))
            .bind(reason)
            .bind(ctx.user)
            .execute(&mut *tx)
            .await?;
        audit::record_admin(&mut tx, ctx, "LegalHold", id, "place", None, json!({"reason": reason})).await?;
        tx.commit().await?;
        Ok(id)
    }

    pub async fn release_legal_hold(&self, ctx: &Ctx, id: Uuid) -> Result<()> {
        admin_only(ctx)?;
        let mut tx = self.db.tenant_tx(ctx.tenant).await?;
        let done = sqlx::query("update legal_hold set released_at = now(), released_by = $3 where tenant_id = $1 and id = $2 and released_at is null")
            .bind(ctx.tenant)
            .bind(id)
            .bind(ctx.user)
            .execute(&mut *tx)
            .await?;
        if done.rows_affected() == 0 {
            return Err(Error::NotFound("active legal hold".into()));
        }
        // The versions kept while the record was held go with its last hold: their purpose has ended.
        let forgotten = sqlx::query(
            "delete from held_version v using legal_hold h where h.tenant_id = $1 and h.id = $2 and v.tenant_id = h.tenant_id \
             and v.entity = h.entity and v.record_id = h.record_id and not exists (select 1 from legal_hold o where o.tenant_id = h.tenant_id \
             and o.released_at is null and o.entity = h.entity and o.record_id = h.record_id)",
        )
        .bind(ctx.tenant)
        .bind(id)
        .execute(&mut *tx)
        .await?
        .rows_affected();
        audit::record_admin(&mut tx, ctx, "LegalHold", id, "release", None, json!({"versions_forgotten": forgotten})).await?;
        tx.commit().await?;
        Ok(())
    }

    /// A held record as it was before each change made to it while held, newest first (FEO-007): what an
    /// app's own SQL changed or blanked is still there. Administrators only.
    pub async fn held_versions(&self, ctx: &Ctx, entity: &str, record: Uuid) -> Result<Vec<Value>> {
        admin_only(ctx)?;
        let mut tx = self.db.tenant_tx(ctx.tenant).await?;
        let rows: Vec<Value> = sqlx::query_scalar(
            "select jsonb_build_object('saved_at', saved_at, 'row', row - 'tenant_id') from held_version \
             where tenant_id = $1 and entity = $2 and record_id = $3 order by saved_at desc",
        )
        .bind(ctx.tenant)
        .bind(entity)
        .bind(record)
        .fetch_all(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(rows)
    }

    pub async fn legal_holds(&self, ctx: &Ctx) -> Result<Vec<Value>> {
        admin_only(ctx)?;
        let mut tx = self.db.tenant_tx(ctx.tenant).await?;
        let rows: Vec<Value> = sqlx::query_scalar(
            "select jsonb_build_object('id', id, 'email', email, 'entity', entity, 'record_id', record_id, 'reason', reason, \
               'created_by', created_by, 'created_at', created_at, 'released_at', released_at) from legal_hold where tenant_id = $1 order by id desc",
        )
        .bind(ctx.tenant)
        .fetch_all(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(rows)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn blanks_name_no_one() {
        let field = |ftype: &str, required: bool| serde_json::from_value::<FieldDef>(json!({"name": "x", "type": ftype, "required": required})).unwrap();
        let id: Uuid = "01a188cd-673f-74ad-a6cc-9223b5f1802e".parse().unwrap();
        assert_eq!(blank(&field("data", false), id), Value::Null);
        assert_eq!(blank(&field("data", true), id), json!("Erased b5f1802e"));
        assert_eq!(blank(&field("email", true), id), json!("erased-01a188cd673f74ada6cc9223b5f1802e@erased.invalid"));
        // Records made in the same minute share the head of their ids, never the whole id.
        let twin: Uuid = "01a188cd-673f-74ad-a6cc-0000000000ff".parse().unwrap();
        assert_ne!(blank(&field("email", true), id), blank(&field("email", true), twin));
        assert!(checked_email(" Pat@Example.TEST ").is_ok_and(|e| e == "pat@example.test"));
        assert!(checked_email("not an email").is_err());
    }
}
