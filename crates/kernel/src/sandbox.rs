//! A sandbox: a copy of a live workspace under a new id and name, for trying an upgrade or a change safely
//! (docs/operations.md, "A sandbox of a workspace"). It is made with the move's copier (workspace_move.rs) from one
//! snapshot of the source, which is neither frozen nor changed.
//!
//! The mark (`tenant.sandbox_of`, with `sandbox_from` and `sandbox_until`) is written with the sandbox's own row, in the
//! transaction that copies every other row, so no row of it exists without the mark; and no update can change the mark
//! (a trigger refuses it). For a marked workspace nothing reaches outside: every place that does asks
//! [`Kernel::outward`], which fails closed (a workspace it cannot find, or a database it cannot ask, sends nothing).
//! What the sandbox queues for outside is set aside, saying why, where administrators look: dead events and dead
//! webhook deliveries; jobs that try fail with the same reason. Nothing set aside goes later: the mark never goes.
//!
//! What would let it act as the live workspace anywhere is not copied, or copied blank: integration secrets, API keys,
//! sessions, grants, the live workspace's addresses, and the ids by which the outside world calls the live workspace's
//! connections, channels and sign-in providers (new ids here). What people need to sign in travels: passwords, second
//! factors (the sandbox's vault keeps each, by its rule) and recovery codes.

use crate::recovery::{copying, delete_rows, may_copy, same_database, shape, workspace_columns};
use crate::workspace_move::{EachRow, LEFT_BEHIND, MoveSource, SEALED_FORM, Shape, copy_rows, named, renumber_events, system};
use crate::{Ctx, Db, DbConfig, Error, Kernel, Result, audit};
use chrono::NaiveDate;
use serde_json::{Map, Value, json};
use sqlx::AssertSqlSafe;
use std::collections::{BTreeSet, HashMap};
use std::sync::{Arc, LazyLock, RwLock};
use uuid::Uuid;

/// What a sandbox's outward work fails with, and the reason what it queued for outside is set aside with.
pub const SANDBOX: &str = "sandbox: this workspace is a sandbox, and nothing it does reaches outside";

/// The longest a sandbox is kept, from the day it is made.
pub const MAX_DAYS: i64 = 90;

/// What a sandbox does not copy, besides what a move leaves behind: history that is the live workspace's own (the audit
/// trail, legal holds), work waiting to go out (events, deliveries, jobs, process runs), the ways in that are the live
/// workspace's (addresses, API keys, passkeys, action links, support grants, sign-ups in progress), and secrets kept
/// whole (an app's sealed fields, OAuth tokens, the SAML key, the published lists' key: each is made anew when needed).
const NOT_COPIED: &[&str] = &[
    "api_key",
    // The customer door's keys and handles (A11 2.3.3): a sandbox's keys are made there, `pk_test_`.
    "publishable_key",
    "record_handle",
    // What keys did (API-6): the live workspace's, not the sandbox's.
    "api_call",
    "api_usage",
    "api_deprecated_use",
    "change_confirmation",
    "audit_event",
    "audit_anchor",
    "legal_hold",
    "held_version",
    "outbox",
    "webhook_delivery",
    "event_chain",
    "event_receipt",
    "idempotency_key",
    "job",
    "logic_run",
    "logic_attempt",
    "logic_wait",
    "logic_signal",
    "logic_task",
    "logic_task_decision",
    "logic_effect",
    "tenant_host",
    "tenant_slug_retired",
    "passkey",
    "portal_signup",
    "action_link",
    // A chat answer's token (crate::action_token): a way in to the live workspace.
    "action_token",
    "support_grant",
    "support_access",
    "sso_logout_seen",
    "record_secret",
    "conn_token",
    "conn_file_address",
    "saml_sp_key",
    "published_key",
    "saml_enc_key",
    // A companion's client and the sign-ins through it (crate::oidc): a sandbox signs nobody in to a program outside.
    "oauth_companion",
    "oidc_sign_in",
    // An agent's days are the live workspace's history (A2-A3 F10); its requests and spend too, with what they hold of
    // people (review L8).
    "agent_day",
    "agent_request",
    "agent_spend",
];

/// Tables whose rows the outside world calls by their id alone (a provider's callback, a channel's inbound messages,
/// a sign-in's return): a sandbox's get new ids, so that nothing meant for the live workspace lands in it.
const NEW_IDS: &[&str] = &["connection", "conn", "message_channel", "sso_provider"];

/// Outbox topics that reach outside: mail, notification mail, pushes to devices.
fn outward_topic(topic: &str) -> bool {
    [crate::outbox::MAIL_TOPIC, crate::notify::MAIL_TOPIC, crate::webpush::PUSH_TOPIC].contains(&topic)
}

static SEALED: LazyLock<regex::Regex> = LazyLock::new(|| regex::Regex::new(SEALED_FORM).expect("sealed form"));

/// Whether `s` has the form of a sealed value (as the move's scan for them, workspace_move.rs).
fn looks_sealed(s: &str) -> bool {
    SEALED.is_match(s) && !s.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

/// Every string in `v` with the form of a sealed value made empty; how many.
fn blank_sealed(v: &mut Value) -> u64 {
    match v {
        Value::String(s) if looks_sealed(s) => {
            s.clear();
            1
        }
        Value::Array(a) => a.iter_mut().map(blank_sealed).sum(),
        Value::Object(o) => o.values_mut().map(blank_sealed).sum(),
        _ => 0,
    }
}

/// Every string in `v` (and every key of an object) rewritten: one that is an id in `ids` becomes its new id, and the
/// workspace's id anywhere inside one (a file's key, a path) becomes the new workspace's.
fn rewrite(v: &mut Value, ids: &HashMap<String, String>, workspace: (&str, &str)) {
    let again = |s: &str| match ids.get(s) {
        Some(new) => Some(new.clone()),
        None => s.contains(workspace.0).then(|| s.replace(workspace.0, workspace.1)),
    };
    match v {
        Value::String(s) => {
            if let Some(new) = again(s) {
                *s = new;
            }
        }
        Value::Array(a) => a.iter_mut().for_each(|x| rewrite(x, ids, workspace)),
        Value::Object(o) => {
            let old = std::mem::take(o);
            for (k, mut x) in old {
                rewrite(&mut x, ids, workspace);
                o.insert(again(&k).unwrap_or(k), x);
            }
        }
        _ => {}
    }
}

/// Whether each workspace may reach outside, by id, once known: a workspace's mark is set with its row and never changes.
static KNOWN: LazyLock<RwLock<HashMap<Uuid, bool>>> = LazyLock::new(Default::default);

tokio::task_local! {
    /// The workspace whose background work is in hand (an event's handlers, a job, an app's upkeep): what [`Kernel::vetted_client`]
    /// asks about when it is not told.
    static IN_HAND: Uuid;
}

/// Runs `f` as work of `tenant`: anything it calls outside through the kernel's clients asks whether `tenant` may.
pub fn in_hand<F: std::future::Future>(tenant: Uuid, f: F) -> tokio::task::futures::TaskLocalFuture<Uuid, F> {
    IN_HAND.scope(tenant, f)
}

tokio::task_local! {
    /// A dry run in hand (A4-A5-A10 A5.5, `Kernel::invoke_dry`): its transaction is rolled back, so nothing that would
    /// outlive it (a call outside, a secret, a stored object) is done.
    static DRY_RUN: ();
}

/// Runs `f` as a dry run: every door outside, the vault's writing verbs and the file store refuse.
pub fn dry_run<F: std::future::Future>(f: F) -> tokio::task::futures::TaskLocalFuture<(), F> {
    DRY_RUN.scope((), f)
}

/// Whether the work in hand is a dry run.
pub fn dry_running() -> bool {
    DRY_RUN.try_with(|_| ()).is_ok()
}

/// Refused (409 `dry_run_outside`) inside a dry run: `what` would outlive its rollback.
pub(crate) fn not_dry(what: &str) -> Result<()> {
    match dry_running() {
        true => Err(Error::Refused { code: "dry_run_outside", status: 409, message: format!("a dry run reaches nothing outside: {what}"), pointer: None }),
        false => Ok(()),
    }
}

tokio::task_local! {
    /// In the hourly maintenance ([`Kernel::maintenance`]), which goes through every workspace in turn: the one whose
    /// transaction it opened last.
    static UPKEEP: Arc<std::sync::Mutex<Option<Uuid>>>;
}

/// Runs the hourly maintenance (one pass over every workspace): a call it makes outside is asked about the workspace
/// whose transaction it opened last, so a sandbox's turn sends nothing and a live workspace's next turn still does. An
/// app's upkeep is one workspace's work, run under [`in_hand`] (server/src/packages.rs).
pub fn upkeep<F: std::future::Future>(f: F) -> tokio::task::futures::TaskLocalFuture<Arc<std::sync::Mutex<Option<Uuid>>>, F> {
    UPKEEP.scope(Arc::default(), f)
}

/// Notes that the work in hand serves `tenant`: a request (every workspace it has served), the hourly maintenance's
/// turn (this one from now). Called where a request's context is made and where a workspace's transaction opens.
pub fn serving(tenant: Uuid) {
    crate::db::Trace::serving(tenant);
    let _ = UPKEEP.try_with(|u| {
        if let Ok(mut u) = u.lock() {
            *u = Some(tenant);
        }
    });
}

/// Every workspace the work in hand acts for, as far as anything says: an event's, a job's or an app's upkeep's, a
/// request's, the hourly maintenance's turn. None at all (start-up, an operator's task): the installation's own work. A lock it cannot read gives the nil
/// id, which no workspace has, so the check refuses.
pub(crate) fn served() -> Vec<Uuid> {
    let mut all: Vec<Uuid> = IN_HAND.try_with(|t| *t).ok().into_iter().collect();
    all.extend(crate::db::Trace::served().unwrap_or_default());
    if let Ok(u) = UPKEEP.try_with(|u| u.lock().map(|u| *u).unwrap_or(Some(Uuid::nil()))) {
        all.extend(u);
    }
    all
}

/// Test mode's blanks (A11 2.10): by table, every field the workspace's `personal_data` declarations erase and every
/// text field of each entity that declares personal data (its lines' too); and those entities, whose comments go too.
fn personal_columns(schema: &ferrum_meta::Schema) -> (HashMap<String, BTreeSet<String>>, BTreeSet<String>) {
    use ferrum_meta::FieldType;
    let texty = |f: &ferrum_meta::FieldDef| matches!(f.ftype, FieldType::Data | FieldType::Text | FieldType::Markdown | FieldType::Email | FieldType::Phone);
    let (mut out, mut entities): (HashMap<String, BTreeSet<String>>, BTreeSet<String>) = Default::default();
    for d in &schema.personal_data {
        let Some(e) = schema.entity(&d.entity) else { continue };
        entities.insert(e.def.name.clone());
        let mut add = |table: &str, cols: Vec<String>| out.entry(table.to_string()).or_default().extend(cols);
        let own: Vec<String> =
            d.erase.iter().filter(|f| !f.contains('.')).cloned().chain(e.def.fields.iter().filter(|f| texty(f)).map(|f| f.name.clone())).collect();
        add(&e.table, own);
        for f in e.def.fields.iter().filter(|f| f.ftype == FieldType::Table) {
            let Some(child) = f.of.as_deref().and_then(|c| schema.entity(c)) else { continue };
            let declared = d.erase.iter().filter_map(|x| x.split_once('.')).filter(|(t, _)| *t == f.name).map(|(_, c)| c.to_string());
            let cols: Vec<String> = declared.chain(child.def.fields.iter().filter(|x| texty(x)).map(|x| x.name.clone())).collect();
            if !child.table.is_empty() {
                add(&child.table, cols);
            }
        }
    }
    (out, entities)
}

/// What `copy_workspace` is asked to do.
pub struct Copy {
    /// The source's installation; `None`: this one (`from:here`).
    pub from: Option<MoveSource>,
    /// The last day the sandbox is for (at most [`MAX_DAYS`] from today).
    pub until: NaiveDate,
    /// This installation's base domain: the sandbox answers at `{slug}.{base}`.
    pub base_domain: Option<String>,
    /// Columns (`table.column`) that hold text with the form of a sealed value which is not one: kept as they are.
    pub not_sealed: Vec<String>,
    /// Carry on with a sandbox whose rows are here and whose files may not all be.
    pub resume: bool,
    /// Tests: stop as a crash would.
    pub halt: Option<Halt>,
    /// A test-mode sandbox an administrator asked for (A11 2.10, API-7): every field declared personal blanked, every
    /// text field of an entity that declares personal data blanked too (and its comments), no file copied.
    pub without_personal: bool,
}

/// Where a test's copy stops, as a crash would.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Halt {
    /// Every row written, not committed.
    BeforeCommit,
    /// Rows committed, no file copied.
    BeforeFiles,
}

impl Kernel {
    /// Whether `tenant` may reach outside: refused for a sandbox, and for a workspace this cannot find. Every place that
    /// sends something out of the installation for a workspace asks this first. An agent's call reaches nothing outside
    /// (what leaves is queued, and goes after it commits); its queued work only while the stop rule lets it on and its run
    /// allows `external`, asked now (A2-A3 2.4 row 12, 2.7.7 `outward`).
    pub async fn outward(&self, tenant: Uuid) -> Result<()> {
        not_dry("a call outside the installation")?;
        self.sandbox_outward(tenant).await?;
        let Some(run) = crate::db::Trace::run() else {
            // An agent's request with no run (its reads: a query action, a preview, a calculation) reaches nothing
            // outside (review M1): what leaves goes through the gate, as a change, and is queued.
            if crate::db::Trace::agent().is_some() {
                return Err(Error::Refused {
                    code: "agent_outside",
                    status: 403,
                    message: "an agent's read reaches nothing outside the installation".into(),
                    pointer: None,
                });
            }
            return Ok(());
        };
        if !run.queued {
            return Err(Error::Refused {
                code: "agent_outside",
                status: 403,
                message: "outside work is queued and sent after the change commits".into(),
                pointer: None,
            });
        }
        let mut tx = self.db.tenant_tx(tenant).await?;
        let stop = crate::agent::stop_rule(&mut tx, tenant, run.agent, &run.setting(), &BTreeSet::from([ferrum_meta::agents::Class::External])).await?;
        tx.commit().await?;
        match stop {
            crate::agent::Stop::Go(_) => Ok(()),
            crate::agent::Stop::Wait(why) => Err(Error::Wait(why, 300)),
            crate::agent::Stop::End(why) => Err(Error::Forbidden(why)),
        }
    }

    async fn sandbox_outward(&self, tenant: Uuid) -> Result<()> {
        let known = KNOWN.read().ok().and_then(|k| k.get(&tenant).copied());
        let live = match known {
            Some(live) => Some(live),
            None => {
                let mut tx = self.db.system_tx().await?;
                let live: Option<bool> =
                    sqlx::query_scalar("select sandbox_of is null from tenant where id = $1").bind(tenant).fetch_optional(&mut *tx).await?;
                tx.commit().await?;
                if let (Some(l), Ok(mut k)) = (live, KNOWN.write()) {
                    k.insert(tenant, l);
                }
                live
            }
        };
        if live == Some(true) { Ok(()) } else { Err(Error::Forbidden(SANDBOX.into())) }
    }

    /// Why an event is set aside instead of handled, if it is: it would reach outside, for a sandbox.
    pub(crate) async fn sandbox_holds(&self, ev: &crate::outbox::Event) -> Result<Option<String>> {
        if !outward_topic(&ev.topic) {
            return Ok(None);
        }
        match self.outward(ev.tenant_id).await {
            Ok(()) => Ok(None),
            Err(Error::Forbidden(why)) => Ok(Some(why)),
            Err(e) => Err(e),
        }
    }

    /// Sets an event aside, dead, saying why, where administrators look (`dead_events`); a replay is asked again.
    pub(crate) async fn set_event_aside(&self, id: i64, lease: chrono::DateTime<chrono::Utc>, why: &str) -> Result<()> {
        let mut tx = self.db.system_tx().await?;
        sqlx::query("update outbox set dead = true, last_error = $2, available_at = now() where id = $1 and available_at = $3")
            .bind(id)
            .bind(why)
            .bind(lease)
            .execute(&mut *tx)
            .await?;
        tx.commit().await?;
        Ok(())
    }

    /// Sets aside, dead, the webhook deliveries an event of a sandbox has just made.
    pub(crate) async fn set_deliveries_aside(&self, ev: &crate::outbox::Event) -> Result<()> {
        if let Err(Error::Forbidden(why)) = self.outward(ev.tenant_id).await {
            let mut tx = self.db.system_tx().await?;
            sqlx::query("update webhook_delivery set status = 'dead', last_error = $3, updated_at = now() where tenant_id = $1 and outbox_id = $2 and status = 'pending'")
                .bind(ev.tenant_id)
                .bind(ev.id)
                .bind(why)
                .execute(&mut *tx)
                .await?;
            tx.commit().await?;
        }
        Ok(())
    }

    /// A sandbox's mark, for the shell's bootstrap: `{of, until, name}` (the source's slug, last day, and name when it is held here); `None` for a live workspace.
    pub async fn sandbox_mark(&self, tenant: Uuid) -> Result<Option<Value>> {
        let mut tx = self.db.system_tx().await?;
        // The source's name too when it is held here (a copy from another installation has only its slug).
        let row: Option<(Option<String>, Option<NaiveDate>, Option<String>)> =
            sqlx::query_as("select t.sandbox_from, t.sandbox_until, s.name from tenant t left join tenant s on s.id = t.sandbox_of where t.id = $1")
                .bind(tenant)
                .fetch_optional(&mut *tx)
                .await?;
        tx.commit().await?;
        Ok(match row {
            Some((Some(of), Some(until), name)) => Some(json!({"of": of, "until": until, "name": name})),
            _ => None,
        })
    }

    /// The sandboxes of a workspace held here, which still hold a copy of its people's data: slug and last day each.
    pub async fn sandboxes_of(&self, tenant: Uuid) -> Result<Vec<Value>> {
        let mut tx = self.db.system_tx().await?;
        let rows: Vec<Value> = sqlx::query_scalar(
            "select jsonb_build_object('workspace', slug, 'until', sandbox_until) from tenant where sandbox_of = $1 order by sandbox_until, slug",
        )
        .bind(tenant)
        .fetch_all(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(rows)
    }

    /// Ends every sandbox of a workspace here past its last day (review N3): the hourly maintenance deletes it, its copy and
    /// its files ([`Kernel::delete_sandbox`]), so none outlives the end of `sandbox_until` by more than an hour. One that cannot be deleted
    /// now is tried again the next day; the others go on. A copy from another installation (no `sandbox_of`) is the
    /// operator's to delete, as before.
    pub async fn end_sandboxes(&self) -> Result<u64> {
        let mut tx = self.db.system_tx().await?;
        let ended: Vec<String> =
            sqlx::query_scalar("select slug from tenant where sandbox_of is not null and sandbox_until < current_date order by sandbox_until, slug")
                .fetch_all(&mut *tx)
                .await?;
        tx.commit().await?;
        let (mut n, mut failed) = (0, None);
        for slug in ended {
            match self.delete_sandbox(&slug).await {
                Ok(_) => n += 1,
                Err(e) => failed = Some(e),
            }
        }
        failed.map_or(Ok(n), Err)
    }

    /// Sandboxes kept past their last day (the doctor says so; the upkeep deletes a copy of a workspace here): slug and last day.
    pub async fn expired_sandboxes(&self) -> Result<Vec<(String, NaiveDate)>> {
        let mut tx = self.db.system_tx().await?;
        let rows = sqlx::query_as("select slug, sandbox_until from tenant where sandbox_until < current_date order by sandbox_until, slug")
            .fetch_all(&mut *tx)
            .await?;
        tx.commit().await?;
        Ok(rows)
    }

    /// `copy_workspace`: makes the sandbox `new_slug` of the workspace `slug`, here, from the source `c.from` names (or
    /// this installation). The source is read in one snapshot and nothing of it changes. Says what it does through `say`.
    pub async fn copy_workspace(&self, slug: &str, new_slug: &str, c: &Copy, say: &(dyn Fn(&str) + Send + Sync)) -> Result<Value> {
        let new_slug = new_slug.trim().to_lowercase();
        let today = chrono::Utc::now().date_naive();
        if c.until <= today || c.until > today + chrono::Duration::days(MAX_DAYS) {
            return Err(Error::field("until", format!("a day after today and at most {MAX_DAYS} days ahead: a sandbox is a second copy of people's data")));
        }
        crate::tenant::check_slug(&new_slug)?;
        // An older build does not know the mark, and would send for the sandbox.
        if let Some(rec) = &self.booted.guest {
            return Err(Error::Conflict(format!(
                "this build is older than the one that migrated this database ({}): a sandbox needs every replica on this build",
                rec.build
            )));
        }
        let (events, jobs) = self.waiting_for_newer().await?;
        if events + jobs > 0 {
            return Err(Error::Conflict("work waits for a newer build than this one: an upgrade or a rollback is going on. Finish or undo it first".into()));
        }
        let remote = match &c.from {
            Some(f) => Some(Db::connect(DbConfig { url: f.url.clone(), max_connections: 3, direct_url: Some(f.url.clone()), ..Default::default() }).await?),
            None => None,
        };
        let source = remote.as_ref().unwrap_or(&self.db);
        let same = match &remote {
            Some(r) => same_database(&self.db, r).await?,
            None => None,
        };
        let result = if let Some(same) = same {
            Err(Error::Conflict(format!("that is {same}: say from:here for a sandbox beside the live workspace")))
        } else {
            self.sandboxing(source, slug, &new_slug, c, say).await
        };
        if let Some(r) = remote {
            r.close().await;
        }
        result
    }

    async fn sandboxing(&self, source: &Db, slug: &str, new_slug: &str, c: &Copy, say: &(dyn Fn(&str) + Send + Sync)) -> Result<Value> {
        let from_here = c.from.is_none();
        let mut tx = system(source).await?;
        let found: Option<(Uuid, bool, bool)> = sqlx::query_as(
            "select id, sandbox_of is not null, exists (select 1 from workspace_move m where m.workspace = t.id and m.finished_at is null and m.state <> 'arrived') \
             from tenant t where slug = $1",
        )
        .bind(slug)
        .fetch_optional(&mut *tx)
        .await?;
        tx.commit().await?;
        let (tenant, sandbox, moving) = found.ok_or_else(|| Error::NotFound(format!("workspace {slug} at the source")))?;
        if sandbox {
            return Err(Error::Conflict(format!("{slug} is a sandbox itself: copy the live workspace, so that its erasures name every copy")));
        }
        if moving {
            return Err(Error::Conflict(format!("{slug} is moving to another installation, or has moved: copy it where it lives")));
        }
        if slug == crate::identity::DIRECTORY {
            return Err(Error::Conflict("the accounts directory is not copied".into()));
        }
        // Where its files are read: the source's storage, or this one's when they share it.
        let store = c.from.as_ref().and_then(|f| f.files.clone()).or_else(|| self.files.get().cloned());
        // One already here by that name: the same source's, carried on with resume; anything else is taken.
        let mut tx = self.db.system_tx().await?;
        let here: Option<(Uuid, Option<Uuid>)> =
            sqlx::query_as("select id, sandbox_of from tenant where slug = $1").bind(new_slug).fetch_optional(&mut *tx).await?;
        let retired: bool = sqlx::query_scalar("select exists (select 1 from tenant_slug_retired where slug = $1)").bind(new_slug).fetch_one(&mut *tx).await?;
        tx.commit().await?;
        match (here, c.resume) {
            (Some((id, Some(of))), true) if of == tenant => {
                if from_here {
                    crate::vault::sandbox_secrets(self, tenant, id).await?;
                }
                self.carry_files(id, store.as_ref(), Some(tenant), say).await?;
                say(&format!("{new_slug} is whole: every file it names is here"));
                return Ok(json!({"workspace": new_slug, "sandbox": id, "of": slug, "resumed": true}));
            }
            (Some((_, Some(of))), false) if of == tenant => {
                return Err(Error::Conflict(format!(
                    "{new_slug} is a sandbox of {slug} already: resume:yes carries on copying its files, or delete_sandbox removes it"
                )));
            }
            (Some(_), _) => return Err(Error::Conflict(format!("{new_slug} is taken here by another workspace"))),
            (None, true) => return Err(Error::Conflict(format!("no sandbox {new_slug} of {slug} is here: nothing to resume"))),
            (None, false) if retired => return Err(Error::Conflict(format!("{new_slug} was another workspace's name, and still leads there"))),
            (None, false) => {}
        }
        let host = c.base_domain.as_ref().map(|b| format!("{new_slug}.{}", b.trim().trim_matches('.').to_ascii_lowercase()));
        if let Some(h) = &host {
            let mut tx = self.db.system_tx().await?;
            let taken: bool = sqlx::query_scalar("select exists (select 1 from tenant_host where host = $1)").bind(h).fetch_one(&mut *tx).await?;
            tx.commit().await?;
            if taken {
                return Err(Error::Conflict(format!("the address {h} is taken here")));
            }
        }
        // The checks a move makes: one build, the same apps, nothing it cannot renumber, nothing named elsewhere.
        let tables = if from_here { shape(&self.db).await? } else { self.one_build(source).await? };
        if !from_here {
            self.apps_here(source, tenant, slug).await?;
        }
        let left: Vec<&str> = LEFT_BEHIND.iter().chain(NOT_COPIED).copied().collect();
        let copied: Shape = tables.iter().filter(|(t, _)| !left.contains(&t.as_str())).map(|(t, c)| (t.clone(), c.clone())).collect();
        self.counters_carried(&copied, source, tenant).await?;
        self.unique_across(&copied).await?;
        may_copy(&self.db).await?;
        self.named_outside(source, tenant, slug, &tables).await?;

        let new = Uuid::now_v7();
        let mut src = source.pool.begin().await?;
        sqlx::query("set transaction isolation level repeatable read, read only").execute(&mut *src).await?;
        sqlx::query("select set_config('ferrum.system', 'on', true), set_config('statement_timeout', '0', true)").execute(&mut *src).await?;
        let taken_at: chrono::DateTime<chrono::Utc> = sqlx::query_scalar("select now()").fetch_one(&mut *src).await?;
        let mut tx = self.db.system_tx().await?;
        sqlx::query("set local statement_timeout = 0").execute(&mut *tx).await?;
        copying(&mut tx, true).await?;
        // New ids for what the outside world calls by id.
        let mut ids: HashMap<String, String> = HashMap::new();
        for t in NEW_IDS.iter().filter(|t| copied.contains_key(**t)) {
            let old: Vec<Uuid> =
                sqlx::query_scalar(AssertSqlSafe(format!("select id from \"{t}\" where tenant_id = $1"))).bind(tenant).fetch_all(&mut *src).await?;
            ids.extend(old.into_iter().map(|o| (o.to_string(), Uuid::now_v7().to_string())));
        }
        let (was, now) = (tenant.to_string(), new.to_string());
        // The mark first, with the sandbox's own row: no row of it exists without it.
        let Value::Object(mut workspace) = sqlx::query_scalar("select to_jsonb(t) from tenant t where id = $1").bind(tenant).fetch_one(&mut *src).await? else {
            return Err(Error::Internal("a workspace that is not a row".into()));
        };
        let name = text(&workspace, "name").to_string();
        let required_sso = workspace.get("settings").and_then(|s| s.get("require_sso")) == Some(&json!(true));
        let mut settings = workspace.remove("settings").unwrap_or_else(|| json!({}));
        rewrite(&mut settings, &ids, (&was, &now));
        if let Some(s) = settings.as_object_mut() {
            // Single sign-on cannot work with its secret blank: people sign in with their passwords here.
            s.remove("require_sso");
        }
        let from_where = match &c.from {
            Some(f) => format!("{slug} at {}", named(&f.url)),
            None => slug.to_string(),
        };
        workspace.extend([
            ("id".into(), json!(new)),
            ("slug".into(), json!(new_slug)),
            ("name".into(), json!(format!("{} (sandbox)", name.chars().take(189).collect::<String>()))),
            ("settings".into(), settings),
            ("created_at".into(), json!(chrono::Utc::now())),
            ("sandbox_of".into(), json!(tenant)),
            ("sandbox_from".into(), json!(from_where)),
            ("sandbox_until".into(), json!(c.until)),
        ]);
        sqlx::query("insert into tenant select * from jsonb_populate_record(null::tenant, $1)").bind(Value::Object(workspace)).execute(&mut *tx).await?;
        let mut blanked: BTreeSet<String> = BTreeSet::new();
        let (mut carried, mut emptied) = (0u64, 0u64);
        // Test mode: by table, the columns blanked (A11 2.10); the entities whose comments go too.
        let (personal, personal_entities) = match c.without_personal {
            true => personal_columns(&*self.registry.schema(tenant).await?),
            false => Default::default(),
        };
        let events = HashMap::new();
        let mut each = |t: &str, row: &mut Map<String, Value>| -> Result<()> {
            // A value sealed outside the vault (by code the platform does not know) is blanked, never carried.
            for (column, v) in row.iter_mut() {
                let kept = c.not_sealed.iter().any(|n| n.split_once('.') == Some((t, column.as_str())));
                if !kept && blank_sealed(v) > 0 {
                    blanked.insert(format!("{t}.{column}"));
                }
            }
            let mut whole = Value::Object(std::mem::take(row));
            rewrite(&mut whole, &ids, (&was, &now));
            let Value::Object(r) = whole else { unreachable!("an object stays one") };
            *row = r;
            renumber_events(t, row, &events);
            if let Some(columns) = personal.get(t) {
                for col in columns {
                    if row.get(col).is_some_and(|v| !v.is_null()) {
                        row.insert(col.clone(), Value::Null);
                        emptied += 1;
                    }
                    if let Some(Value::Object(ext)) = row.get_mut("ext")
                        && ext.remove(col).is_some()
                    {
                        emptied += 1;
                    }
                }
            }
            if t == "comment" && row.get("entity").and_then(Value::as_str).is_some_and(|e| personal_entities.contains(e)) {
                for col in ["body", "html", "text"] {
                    if row.get(col).is_some_and(|v| !v.is_null()) {
                        row.insert(col.into(), json!(""));
                    }
                }
            }
            if t == "agent" && row.get("state") != Some(&json!("revoked")) {
                row.insert("state".into(), json!("revoked"));
                row.insert("revoked_at".into(), json!(chrono::Utc::now()));
            }
            // A column set to `to`, counted where it held something: a secret's flag set off, its value being one the
            // sandbox's vault does not have (by its rule).
            let mut blank = |column: &str, to: Value| {
                if row.get(column).is_some_and(|v| !v.is_null() && *v != to) {
                    row.insert(column.into(), to);
                    emptied += 1;
                }
            };
            match t {
                // What signing in needs: the second factor, which the sandbox's vault keeps by its rule (crate::vault::kept).
                // Ferrum accounts stay behind. (A webhook's secret is made anew there, by its rule: nobody has seen it.)
                "app_user" => {
                    blank("identity_id", Value::Null);
                    if row.get("totp_set") == Some(&Value::Bool(true)) {
                        carried += 1;
                    }
                }
                "connection" => {
                    blank("has_credentials", json!(false));
                    blank("account_key", Value::Null);
                }
                "conn" | "message_channel" => blank("has_secrets", json!(false)),
                // Agents are copied revoked (above) and bound to no client (A2-A3 F10): no agent acts in a sandbox.
                "agent" => {
                    blank("oauth_client", Value::Null);
                    blank("oauth_redirect", Value::Null);
                }
                "sso_provider" => blank("has_client_secret", json!(false)),
                // A sandbox's work is judged by the zone its own requests arrive in, not the one the live workspace's did.
                "approval_request" => {
                    blank("secret_params", json!([]));
                    blank("zone", Value::Null);
                }
                "message_send" => blank("pending", Value::Null),
                "plugin" => {
                    if let Some(Value::Object(config)) = row.get_mut("config") {
                        for v in config.values_mut().filter(|v| v.get(crate::vault::PLUGIN_VAULT).is_some()) {
                            *v = Value::Null;
                            emptied += 1;
                        }
                    }
                }
                // A file is the sandbox's own only under a key that names it: deleting the sandbox never reaches the source's.
                "file_object" => {
                    let key = text_opt(row, "storage_key").unwrap_or_default();
                    if !key.contains(&now) {
                        return Err(Error::Conflict(format!("a file is kept under {key}, which does not name the workspace: a sandbox does not copy it yet")));
                    }
                }
                _ => {}
            }
            Ok(())
        };
        let each: &mut EachRow<'_> = &mut each;
        let result = Box::pin(copy_rows(&mut src, &mut tx, (tenant, new), &tables, &left, false, each)).await?;
        if let Some(h) = &host {
            sqlx::query(
                "insert into tenant_host (host, tenant_id, kind, target, is_primary, verify_token, verified_at) values ($1, $2, 'subdomain', 'shell', true, '', now())",
            )
            .bind(h)
            .bind(new)
            .execute(&mut *tx)
            .await?;
        }
        copying(&mut tx, false).await?;
        let rows: i64 = result.values().filter_map(|v| v["rows"].as_i64()).sum();
        let blanked: Vec<String> = blanked.into_iter().collect();
        let record = json!({
            "of": from_where, "workspace": tenant, "taken_at": taken_at, "until": c.until, "rows": rows,
            "second_factors_carried": carried, "secrets_blanked": emptied, "blanked_columns": blanked, "single_sign_on_required": false,
            "single_sign_on_was_required": required_sso, "not_copied": NOT_COPIED,
        });
        let ctx = Ctx::system(new, Arc::new(ferrum_meta::Schema::default()));
        audit::record_admin(&mut tx, &ctx, "Platform", Uuid::nil(), "platform.sandbox_created", None, record).await?;
        if c.halt == Some(Halt::BeforeCommit) {
            return Err(Error::Unavailable("halted before the copy committed".into()));
        }
        tx.commit().await?;
        src.rollback().await?;
        if let Ok(mut k) = KNOWN.write() {
            k.insert(new, false);
        }
        self.hosts.clear();
        say(&format!("{new_slug} is a sandbox of {from_where}, as it was at {taken_at}, until {}: {rows} rows copied", c.until));
        say(&format!("{carried} second factors carried; {emptied} secrets blanked (connections, channels, sign-in providers, plugins, webhooks)"));
        if !blanked.is_empty() {
            say(&format!(
                "values with the form of a sealed one were blanked in {}: if one holds no sealed value, copy again with not_sealed:{}",
                blanked.join(", "),
                blanked.join(",")
            ));
        }
        if required_sso {
            say(
                "single sign-on was required there: here it is not (its secret is blank), so people sign in with their passwords; an administrator sets one for whoever has none",
            );
        }
        say(&match &host {
            Some(h) => format!("it answers at {h}; nothing it does reaches outside"),
            None => format!("it has no address of its own: sign in with the workspace name {new_slug}; nothing it does reaches outside"),
        });
        if from_here {
            let s = crate::vault::sandbox_secrets(self, tenant, new).await?;
            say(&format!(
                "its vault, with keys of its own: {} secrets kept, {} made anew, {} left blank, as each one's rule says",
                s["kept"], s["regenerated"], s["blank"]
            ));
        } else {
            say("its vault is empty: the source's secrets open only with the source's keys, so set them here again");
        }
        if c.halt == Some(Halt::BeforeFiles) {
            return Ok(json!({"workspace": new_slug, "sandbox": new, "halted": "before files"}));
        }
        // Test mode copies no file: an attachment there opens as not in this copy.
        if c.without_personal {
            say("no file was copied: a test-mode sandbox holds no one's documents");
            return Ok(json!({"workspace": new_slug, "sandbox": new, "of": from_where, "until": c.until, "rows": rows, "host": host, "files": false}));
        }
        self.carry_files(new, store.as_ref(), Some(tenant), say).await?;
        Ok(json!({"workspace": new_slug, "sandbox": new, "of": from_where, "until": c.until, "rows": rows, "host": host, "blanked": blanked}))
    }

    /// Refuses a table copied that holds a key unique across workspaces (other than those given new ids): its rows
    /// would meet the source's in this database, or another sandbox's.
    async fn unique_across(&self, copied: &Shape) -> Result<()> {
        let mut tx = self.db.system_tx().await?;
        let tables: Vec<String> = sqlx::query_scalar(
            "select distinct r.relname::text from pg_index i join pg_class r on r.oid = i.indrelid \
             where r.relnamespace = 'public'::regnamespace and i.indisunique \
               and not exists (select 1 from pg_attribute a where a.attrelid = r.oid and a.attnum = any(i.indkey) and a.attname = 'tenant_id')",
        )
        .fetch_all(&mut *tx)
        .await?;
        tx.commit().await?;
        let across: Vec<&String> = tables.iter().filter(|t| copied.contains_key(*t) && !NEW_IDS.contains(&t.as_str())).collect();
        if across.is_empty() {
            Ok(())
        } else {
            Err(Error::Conflict(format!(
                "{} hold keys unique across workspaces, which a sandbox does not copy yet",
                across.iter().map(|t| t.as_str()).collect::<Vec<_>>().join(", ")
            )))
        }
    }

    /// `delete_sandbox`: deletes a sandbox (never a live workspace): its files, then every row it has, then itself.
    pub async fn delete_sandbox(&self, slug: &str) -> Result<Value> {
        let mut tx = self.db.system_tx().await?;
        let found: Option<(Uuid, Option<Uuid>)> =
            sqlx::query_as("select id, sandbox_of from tenant where slug = $1").bind(slug).fetch_optional(&mut *tx).await?;
        tx.commit().await?;
        let (tenant, of) = found.ok_or_else(|| Error::NotFound(format!("workspace {slug}")))?;
        if of.is_none() {
            return Err(Error::Conflict(format!("{slug} is a live workspace, not a sandbox: delete_sandbox deletes only sandboxes")));
        }
        may_copy(&self.db).await?;
        let mut tx = self.db.system_tx().await?;
        let keys: Vec<String> = sqlx::query_scalar("select storage_key from file_object where tenant_id = $1").bind(tenant).fetch_all(&mut *tx).await?;
        tx.commit().await?;
        let own = tenant.to_string();
        if !keys.is_empty() {
            let store = self.file_store()?;
            // Only under keys that name the sandbox: never a file of the workspace it copies.
            for key in keys.iter().filter(|k| k.contains(&own)) {
                store.delete(key).await?;
            }
        }
        let mut tx = self.db.system_tx().await?;
        sqlx::query("set local statement_timeout = 0").execute(&mut *tx).await?;
        copying(&mut tx, true).await?;
        let columns = workspace_columns(&self.db, &mut tx).await?;
        let rows = delete_rows(&mut tx, &columns, tenant).await?;
        sqlx::query("delete from tenant where id = $1 and sandbox_of is not null").bind(tenant).execute(&mut *tx).await?;
        crate::vault::drop_scope(&mut tx, tenant, "sandbox_deleted").await?;
        tx.commit().await?;
        self.hosts.clear();
        self.registry.invalidate(tenant);
        self.invalidate_tenant_users(tenant);
        tracing::warn!(%tenant, slug, "a sandbox was deleted");
        Ok(json!({"workspace": slug, "rows": rows, "files": keys.len()}))
    }
}

fn text<'a>(row: &'a Map<String, Value>, k: &str) -> &'a str {
    row.get(k).and_then(Value::as_str).unwrap_or_default()
}

fn text_opt(row: &Map<String, Value>, k: &str) -> Option<String> {
    row.get(k).and_then(Value::as_str).filter(|s| !s.is_empty()).map(str::to_string)
}

// ── Sandboxes an administrator asks for at a screen (A11 2.10 "Test mode is the sandbox"; API-7) ──

/// The job that makes one.
pub const SANDBOX_KIND: &str = "sandbox.copy";
/// The longest a sandbox asked for at a screen lasts.
pub const ASKED_DAYS: i64 = 30;

/// Copies a workspace into a test-mode sandbox (`{from, as, until, base_domain}`), as its administrator asked.
pub(crate) struct SandboxJob;

#[async_trait::async_trait]
impl crate::jobs::JobHandler for SandboxJob {
    fn kind(&self) -> &'static str {
        SANDBOX_KIND
    }

    fn title(&self) -> &'static str {
        "Sandbox"
    }

    async fn run(&self, k: &Kernel, job: &crate::jobs::Job) -> Result<Value> {
        let p = &job.payload;
        let s = |key: &str| p[key].as_str().map(str::to_string).ok_or_else(|| Error::invalid(format!("a sandbox job without {key}")));
        let until: NaiveDate = s("until")?.parse().map_err(|_| Error::invalid("a sandbox job's until"))?;
        let copy = Copy {
            from: None,
            until,
            base_domain: p["base_domain"].as_str().map(str::to_string),
            not_sealed: vec![],
            resume: false,
            halt: None,
            without_personal: true,
        };
        let quiet = |_: &str| {};
        k.copy_workspace(&s("from")?, &s("as")?, &copy, &quiet).await
    }

    fn timeout(&self) -> std::time::Duration {
        std::time::Duration::from_secs(3600)
    }
}

impl Kernel {
    /// Asks for a test-mode sandbox of the caller's workspace (A11 2.12 `POST /api/admin/sandboxes {as, until}`): an
    /// administrator at a screen, where the operator lets a workspace have `allowed` live sandboxes (0: none, 404); `as`
    /// a free workspace name, `until` a day after today and at most 30 days ahead. Queued as a job: `{job}`.
    pub async fn request_sandbox(&self, ctx: &Ctx, name: &str, until: NaiveDate, allowed: u32, base_domain: Option<String>) -> Result<Value> {
        ctx.person_only("asking for a sandbox")?;
        if !ctx.is_admin {
            return Err(Error::Forbidden("only administrators ask for a sandbox".into()));
        }
        if allowed == 0 {
            return Err(Error::NotFound("sandboxes".into()));
        }
        let today = chrono::Utc::now().date_naive();
        if until <= today || until > today + chrono::Duration::days(ASKED_DAYS) {
            return Err(Error::field("until", format!("a day after today and at most {ASKED_DAYS} days ahead")));
        }
        let name = name.trim().to_lowercase();
        crate::tenant::check_slug(&name).map_err(|_| Error::field("as", "a workspace name: small letters, digits and dashes"))?;
        let mut tx = self.db.system_tx().await?;
        let (slug, live, taken): (String, i64, bool) = sqlx::query_as(
            // Every sandbox not yet deleted counts, an ended one too until the upkeep deletes it (review N3).
            "select t.slug, (select count(*) from tenant s where s.sandbox_of = t.id), \
               exists (select 1 from tenant x where x.slug = $2) or exists (select 1 from tenant_slug_retired r where r.slug = $2) \
             from tenant t where t.id = $1",
        )
        .bind(ctx.tenant)
        .bind(&name)
        .fetch_one(&mut *tx)
        .await?;
        tx.commit().await?;
        if self.sandbox_mark(ctx.tenant).await?.is_some() {
            return Err(Error::Conflict("a sandbox is not copied again: ask from the live workspace".into()));
        }
        if live >= i64::from(allowed) {
            return Err(Error::Conflict(format!("this workspace has the {allowed} sandboxes it may have: delete one first")));
        }
        if taken {
            return Err(Error::Conflict(format!("{name} is taken")));
        }
        let mut tx = self.db.tenant_tx(ctx.tenant).await?;
        let job = crate::jobs::enqueue(
            &mut tx,
            ctx.tenant,
            Some(ctx.user),
            crate::jobs::NewJob::new(SANDBOX_KIND, json!({"from": slug, "as": name, "until": until, "base_domain": base_domain})),
        )
        .await?;
        audit::record_admin(&mut tx, ctx, "Platform", Uuid::nil(), "platform.sandbox_asked", None, json!({"as": name, "until": until})).await?;
        tx.commit().await?;
        Ok(json!({"job": job}))
    }

    /// The caller's workspace's sandboxes (`GET /api/admin/sandboxes`): `{allowed, sandboxes: [{slug, address, created_at,
    /// ends_at, state}]}`, `state` `copying` while its job runs, `ready`, or `ended` past its last day. Administrators.
    pub async fn sandboxes(&self, ctx: &Ctx, allowed: u32, base_domain: Option<&str>) -> Result<Value> {
        if !ctx.is_admin {
            return Err(Error::Forbidden("only administrators see sandboxes".into()));
        }
        if allowed == 0 {
            return Err(Error::NotFound("sandboxes".into()));
        }
        let mut tx = self.db.system_tx().await?;
        let made: Vec<(String, chrono::DateTime<chrono::Utc>, NaiveDate)> =
            sqlx::query_as("select slug, created_at, sandbox_until from tenant where sandbox_of = $1 order by created_at")
                .bind(ctx.tenant)
                .fetch_all(&mut *tx)
                .await?;
        let copying: Vec<(serde_json::Value, chrono::DateTime<chrono::Utc>)> =
            sqlx::query_as("select payload, created_at from job where tenant_id = $1 and kind = $2 and status in ('queued', 'running')")
                .bind(ctx.tenant)
                .bind(SANDBOX_KIND)
                .fetch_all(&mut *tx)
                .await?;
        tx.commit().await?;
        let address = |slug: &str| base_domain.map(|b| format!("https://{slug}.{}", b.trim_matches('.')));
        let today = chrono::Utc::now().date_naive();
        let mut out: Vec<Value> = made
            .into_iter()
            .map(|(slug, at, until)| {
                json!({"slug": slug, "address": address(&slug), "created_at": at, "ends_at": until, "state": if until < today { "ended" } else { "ready" }})
            })
            .collect();
        for (p, at) in copying {
            let slug = p["as"].as_str().unwrap_or_default().to_string();
            if !out.iter().any(|s| s["slug"] == slug.as_str()) {
                out.push(json!({"slug": slug, "address": address(&slug), "created_at": at, "ends_at": p["until"], "state": "copying"}));
            }
        }
        Ok(json!({"allowed": allowed, "sandboxes": out}))
    }

    /// Deletes sandbox `slug` of the caller's workspace (`DELETE /api/admin/sandboxes/{slug}`): an administrator at a
    /// screen; only a sandbox of this workspace.
    pub async fn delete_own_sandbox(&self, ctx: &Ctx, slug: &str) -> Result<()> {
        ctx.person_only("deleting a sandbox")?;
        if !ctx.is_admin {
            return Err(Error::Forbidden("only administrators delete a sandbox".into()));
        }
        let mut tx = self.db.system_tx().await?;
        let mine: bool = sqlx::query_scalar("select exists (select 1 from tenant where slug = $1 and sandbox_of = $2)")
            .bind(slug)
            .bind(ctx.tenant)
            .fetch_one(&mut *tx)
            .await?;
        tx.commit().await?;
        if !mine {
            return Err(Error::NotFound(format!("sandbox {slug}")));
        }
        self.delete_sandbox(slug).await.map(|_| ())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ids_are_rewritten_and_sealed_values_blanked() {
        let (a, b, conn, fresh) = (Uuid::now_v7(), Uuid::now_v7(), Uuid::now_v7(), Uuid::now_v7());
        let ids = HashMap::from([(conn.to_string(), fresh.to_string())]);
        let key = crate::secret::SecretKey::new([3; 32]);
        let sealed = key.seal("label", "s3cret").unwrap();
        let mut v = json!({"tenant_id": a, "storage_key": format!("tenants/{a}/x"), "conn_id": conn, "by": {conn.to_string(): [a]}, "note": "plain",
                           "hash": "0123456789abcdef0123456789abcdef0123456789abcdef", "token": sealed});
        assert_eq!(blank_sealed(&mut v), 1, "the sealed value alone: not a hex digest, not plain words");
        rewrite(&mut v, &ids, (&a.to_string(), &b.to_string()));
        assert_eq!(v["tenant_id"], json!(b));
        assert_eq!(v["storage_key"], json!(format!("tenants/{b}/x")));
        assert_eq!(v["conn_id"], json!(fresh));
        assert_eq!(v["by"][fresh.to_string()], json!([b]), "keys too");
        assert_eq!(v["token"], json!(""));
        assert_eq!(v["note"], json!("plain"));
    }
}
