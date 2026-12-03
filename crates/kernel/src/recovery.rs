//! Two ways an old copy of the truth can do harm, and what stops each.
//!
//! **A restored database** holds work that was still waiting when the backup was taken: mail, webhooks,
//! jobs, and whatever apps had in hand. Some of it may have happened since, and nothing here can tell.
//! So when a server starts on a database that is not the one it knows, everything that reaches outside
//! stops, what was waiting is set aside where a person can see it, and it stays that way until a person
//! says it can go on. Nothing runs merely because its record came back.
//!
//! **One workspace** can need going back while the others do not. A restored copy, held apart, is the
//! place to take it from: only that workspace's rows change, in one transaction, and what has happened
//! since is not unlearned. See [`Kernel::extract_tenant`].
//!
//! **Two regions** can each believe they are the one that writes. A witness, a small database neither
//! region depends on for anything else, says who is. A region writes only while it knows it holds that,
//! and stops before anyone else can be given it, so there is no moment with two. A region that lost it
//! does not take it back by itself: its data is behind, and a person decides what becomes of it.

use crate::auth::notify_users;
use crate::{Ctx, Error, Kernel, Result, audit};
use crate::{Db, DbConfig};
use async_trait::async_trait;
use futures::TryStreamExt;
use serde_json::{Value, json};
use sqlx::AssertSqlSafe;
use sqlx::postgres::{PgConnectOptions, PgPool, PgPoolOptions};
use std::collections::{BTreeMap, BTreeSet};
use std::str::FromStr;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicI64, Ordering};
use std::time::{Duration, Instant};
use tokio::sync::watch;
use uuid::Uuid;

/// An app's own part of a restore: anything it had in hand may or may not have happened since.
#[async_trait]
pub trait Restored: Send + Sync {
    /// `tenant`: one workspace, when only it went back. Everyone's otherwise.
    async fn set_aside(&self, tx: &mut crate::Tx, tenant: Option<Uuid>) -> Result<u64>;

    /// Tables that record what has happened, which a workspace going back must not unlearn: a key
    /// revoked since stays revoked. They may refer to each other, and not to anything that goes back.
    fn kept(&self) -> &'static [&'static str] {
        &[]
    }
}

const NOTE: &str = "the database was restored: this may or may not have happened since, so a person decides";
/// What a whole database's hold adds to its reason ([`Kernel::set_aside`]).
const SIGNED_OUT: &str = "; everyone was signed out (every session, API key and refresh token revoked, every token version moved on): people sign in again";
/// How far a restore moves every person's token version on: past those of tokens signed since the backup was taken,
/// which a bearer token's version alone cannot tell from the backup's.
// ponytail: past any version a token since the backup could carry, unless someone's moved on a thousand times since; a
// not-before time checked with each token closes it for good.
const RESTORED_TOKEN_STEP: i32 = 1000;

/// What stays as it is when a workspace goes back, because it happened: the audit trail, and who was
/// let in, and what they did there; and what the people its data is about asked for and what the law
/// holds, which no copy undoes (FEO-078): legal holds and the versions kept under them, restrictions of
/// processing, and consent given or withdrawn.
const KEPT: &[&str] =
    &["audit_event", "support_grant", "support_access", "legal_hold", "held_version", "processing_restriction", "contact_consent", "privacy_erasure"];
/// How many rows go across at once.
const BATCH: usize = 1000;

/// Every table a workspace has rows in, with each column's name, type, and whether it is generated.
pub(crate) async fn shape(db: &Db) -> Result<BTreeMap<String, Vec<(String, String, bool)>>> {
    let rows: Vec<(String, String, String, bool)> = sqlx::query_as(
        "select c.table_name::text, c.column_name::text, c.udt_name::text, c.is_generated = 'ALWAYS' \
         from information_schema.columns c join information_schema.tables t on t.table_schema = c.table_schema and t.table_name = c.table_name \
         join pg_class r on r.relnamespace = 'public'::regnamespace and r.relname = c.table_name \
         where c.table_schema = 'public' and t.table_type = 'BASE TABLE' and not r.relispartition and exists \
           (select 1 from information_schema.columns x where x.table_schema = 'public' and x.table_name = c.table_name and x.column_name = 'tenant_id') \
         order by c.table_name, c.ordinal_position",
    )
    .fetch_all(&db.pool)
    .await?;
    let mut tables: BTreeMap<String, Vec<(String, String, bool)>> = BTreeMap::new();
    for (table, column, kind, generated) in rows {
        tables.entry(table).or_default().push((column, kind, generated));
    }
    Ok(tables)
}

/// Every reference a workspace's rows make, written out so that each broken one can be named: the tables are filled
/// with their foreign keys waiting for the commit (`copying`), because tables here refer to each other in circles.
pub(crate) async fn dangling(tx: &mut crate::Tx, tenant: Uuid, tables: &BTreeMap<String, Vec<(String, String, bool)>>) -> Result<Vec<String>> {
    let references: Vec<(String, String, String, Vec<String>, Vec<String>)> = sqlx::query_as(
        "select c.conname::text, c.conrelid::regclass::text, c.confrelid::regclass::text, \
         (select array_agg(a.attname::text order by k.ord) from unnest(c.conkey) with ordinality k(n, ord) join pg_attribute a on a.attrelid = c.conrelid and a.attnum = k.n), \
         (select array_agg(a.attname::text order by k.ord) from unnest(c.confkey) with ordinality k(n, ord) join pg_attribute a on a.attrelid = c.confrelid and a.attnum = k.n) \
         from pg_constraint c where c.contype = 'f' and c.connamespace = 'public'::regnamespace and c.conparentid = 0",
    )
    .fetch_all(&mut **tx)
    .await?;
    let mut broken = Vec::new();
    for (name, child, parent, from, to) in references {
        if !tables.contains_key(&child) {
            continue;
        }
        let set: Vec<String> = from.iter().map(|c| format!("c.\"{c}\" is not null")).collect();
        let same: Vec<String> = from.iter().zip(&to).map(|(c, p)| format!("p.\"{p}\" = c.\"{c}\"")).collect();
        let missing = format!(
            "select exists (select 1 from \"{child}\" c where c.tenant_id = $1 and {} and not exists (select 1 from \"{parent}\" p where {}))",
            set.join(" and "),
            same.join(" and ")
        );
        if sqlx::query_scalar::<_, bool>(AssertSqlSafe(missing)).bind(tenant).fetch_one(&mut **tx).await? {
            broken.push(name);
        }
    }
    Ok(broken)
}

/// Every column that names a workspace: tenant_id everywhere, and any other that refers to one.
pub(crate) async fn workspace_columns(db: &Db, tx: &mut crate::Tx) -> Result<Vec<(String, String)>> {
    let mut columns: Vec<(String, String)> = shape(db).await?.into_keys().map(|t| (t, "tenant_id".to_string())).collect();
    let others: Vec<(String, String)> = sqlx::query_as(
        "select c.conrelid::regclass::text, a.attname::text from pg_constraint c join pg_attribute a on a.attrelid = c.conrelid and a.attnum = c.conkey[1] \
         where c.contype = 'f' and c.confrelid = 'tenant'::regclass and cardinality(c.conkey) = 1 and a.attname <> 'tenant_id'",
    )
    .fetch_all(&mut **tx)
    .await?;
    columns.extend(others);
    Ok(columns)
}

/// Whether a copy may run here as the server's own role (D7): every foreign key can wait for the commit, and every
/// trigger stands aside while a copy runs, as a migrating server makes them (crate::ddl::copy_ready). Refused,
/// naming what is not, otherwise. No grant on session_replication_role is needed any more.
pub(crate) async fn may_copy(db: &Db) -> Result<()> {
    let mut conn = db.pool.acquire().await?;
    let (keys, triggers) = crate::ddl::not_ready(&mut conn).await?;
    if keys.is_empty() && triggers.is_empty() {
        return Ok(());
    }
    let named: Vec<String> = keys.iter().chain(&triggers).take(5).cloned().collect();
    Err(Error::Conflict(format!(
        "this database is not ready for a copy as the server's own role: {} foreign keys cannot wait for the commit and {} triggers do not \
         stand aside ({}). Start this build's server or run `ferrum task migrate`, which makes them so; the role must own those tables",
        keys.len(),
        triggers.len(),
        named.join(", ")
    )))
}

/// A copy's own setting, in its transaction, in place of `session_replication_role = replica` (D7): on, the server's
/// triggers stand aside (each asks `ferrum.copy` in its WHEN) and foreign keys wait for the commit, where every one is
/// checked and anything that would point at nothing rolls the whole transaction back. Off, the triggers act again; the
/// foreign keys still wait for the commit. Nothing but a copy and its deletions sets it.
pub(crate) async fn copying(tx: &mut crate::Tx, on: bool) -> Result<()> {
    let sql = if on { "select set_config('ferrum.copy', 'on', true); set constraints all deferred" } else { "select set_config('ferrum.copy', 'off', true)" };
    sqlx::raw_sql(sql).execute(&mut **tx).await?;
    Ok(())
}

/// Deletes every row `columns` (table, column) names for `tenant`, in one statement, inside a copy's transaction: a
/// reference that refuses a deletion (ON DELETE RESTRICT, which cannot wait for the commit) is checked as the statement
/// ends, when the rows on both sides are gone, so the tables can refer to each other in circles. How many rows went.
pub(crate) async fn delete_rows(tx: &mut crate::Tx, columns: &[(String, String)], tenant: Uuid) -> Result<u64> {
    if columns.is_empty() {
        return Ok(0);
    }
    let each: Vec<String> = columns.iter().enumerate().map(|(i, (t, c))| format!("d{i} as (delete from \"{t}\" where \"{c}\" = $1 returning 1)")).collect();
    let counted: Vec<String> = (0..columns.len()).map(|i| format!("(select count(*) from d{i})")).collect();
    let n: i64 =
        sqlx::query_scalar(AssertSqlSafe(format!("with {} select {}", each.join(", "), counted.join(" + ")))).bind(tenant).fetch_one(&mut **tx).await?;
    Ok(n as u64)
}

/// What [`same_database`] found a copy to be, when it is no copy.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Same {
    /// The database the server runs on, under whatever address.
    This,
    /// A standby still following it.
    Following,
}

impl std::fmt::Display for Same {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Same::This => "this database",
            Same::Following => "a standby still following this database",
        })
    }
}

/// Whether `copy` is `live` itself (D7). A lock is taken on `live` and tried through `copy`'s connection: advisory locks
/// belong to one database, so only the same database refuses it, whatever its address and however it is reached (both
/// are a transaction's, so a pooler in between changes nothing). A snapshot, clone or branch of this database keeps
/// its identity (system identifier and database oid) and is still another database, so the identity is a second
/// opinion only where no copy can be: a standby in recovery, streaming, on this database's timeline ([`following`]),
/// which the lock does not see. When either side cannot say its identity, the lock alone decides.
pub async fn same_database(live: &Db, copy: &Db) -> Result<Option<Same>> {
    let key: i64 = rand::random();
    let mut held = live.pool.begin().await?;
    sqlx::query("select pg_advisory_xact_lock($1)").bind(key).execute(&mut *held).await?;
    let mut tried = copy.pool.begin().await?;
    let free: bool = sqlx::query_scalar("select pg_try_advisory_xact_lock($1)").bind(key).fetch_one(&mut *tried).await?;
    tried.rollback().await?;
    held.rollback().await?;
    if !free {
        return Ok(Some(Same::This));
    }
    type Seen = (i64, i32, sqlx::postgres::types::Oid, bool, bool);
    let ask = "select (select system_identifier from pg_control_system()), (select timeline_id from pg_control_checkpoint()), \
               (select oid from pg_database where datname = current_database()), pg_is_in_recovery(), pg_last_wal_receive_lsn() is not null";
    let here: std::result::Result<Seen, _> = sqlx::query_as(ask).fetch_one(&live.pool).await;
    let there: std::result::Result<Seen, _> = sqlx::query_as(ask).fetch_one(&copy.pool).await;
    Ok(match (here, there) {
        (Ok(h), Ok(t)) if following((h.0, h.1, h.2.0), (t.0, t.1, t.2.0), t.3, t.4) => Some(Same::Following),
        _ => None,
    })
}

/// The identity's second opinion: a copy with this database's identity and timeline, in recovery and streaming, is a
/// standby following it. A copy restored from a backup or a snapshot is promoted (or replays from an archive, not a
/// stream), so it is never this.
pub(crate) fn following(live: crate::moves::Identity, copy: crate::moves::Identity, recovering: bool, streaming: bool) -> bool {
    live == copy && recovering && streaming
}

impl Kernel {
    /// Deletes a closed workspace whose time to be kept has passed: its files, then every row it has, and
    /// last the workspace itself, leaving a record that it happened. Nothing goes while an app still holds
    /// something of it outside the database ([`crate::account::Leaving`]), and `confirm` has to be its slug.
    /// Without `apply` it says what would go and changes nothing.
    ///
    /// Files go first: one that cannot be deleted stops everything before any row goes, so running it again
    /// finishes the job rather than leaving files nobody can find.
    pub async fn delete_tenant(&self, slug: &str, confirm: &str, apply: bool, note: &str) -> Result<Value> {
        if confirm != slug {
            return Err(Error::field("confirm", "the workspace's slug, typed again"));
        }
        if note.trim().is_empty() {
            return Err(Error::field("note", "say why, for whoever reads the record later"));
        }
        let mut tx = self.db.system_tx().await?;
        let row: Option<(Uuid, String, Option<chrono::DateTime<chrono::Utc>>, Option<chrono::NaiveDate>)> =
            sqlx::query_as("select id, account_state, closed_at, retain_until from tenant where slug = $1").bind(slug).fetch_optional(&mut *tx).await?;
        let (tenant, state, closed_at, retain_until) = row.ok_or_else(|| Error::NotFound("workspace".into()))?;
        let (Some(closed_at), Some(retain_until), "closed") = (closed_at, retain_until, state.as_str()) else {
            return Err(Error::Conflict(format!("only a closed workspace is deleted, and {slug} is {state}")));
        };
        if retain_until >= chrono::Utc::now().date_naive() {
            return Err(Error::Conflict(format!("{slug} is kept until {retain_until}")));
        }
        let mut outside = Vec::new();
        for app in self.hooks.leaving() {
            outside.extend(app.held_outside(&mut tx, tenant).await?);
        }
        // A legal hold keeps its evidence through a workspace's deletion too (FEO-007): each is released first,
        // and each release is recorded, by whoever is entitled to make it.
        let holds: i64 =
            sqlx::query_scalar("select count(*) from legal_hold where tenant_id = $1 and released_at is null").bind(tenant).fetch_one(&mut *tx).await?;
        let files: Vec<(Uuid, String)> =
            sqlx::query_as("select id, storage_key from file_object where tenant_id = $1").bind(tenant).fetch_all(&mut *tx).await?;
        // The slugs it retired stay retired (below).
        let columns: Vec<_> = workspace_columns(&self.db, &mut tx).await?.into_iter().filter(|(t, _)| t != "tenant_slug_retired").collect();
        let mut rows = BTreeMap::new();
        for (table, column) in &columns {
            let n: i64 =
                sqlx::query_scalar(AssertSqlSafe(format!("select count(*) from \"{table}\" where \"{column}\" = $1"))).bind(tenant).fetch_one(&mut *tx).await?;
            if n > 0 {
                *rows.entry(table.clone()).or_insert(0) += n;
            }
        }
        tx.commit().await?;
        let mut said = json!({"workspace": slug, "closed_at": closed_at, "retain_until": retain_until, "rows": rows, "files": files.len(), "held_outside": outside, "legal_holds": holds, "deleted": false});
        if !apply {
            return Ok(said);
        }
        if !outside.is_empty() {
            return Err(Error::Conflict(format!("{slug} still has, outside this database: {}", outside.join("; "))));
        }
        if holds > 0 {
            return Err(Error::Conflict(format!("{holds} legal holds are in force in {slug}: release each first, which is recorded, then delete it")));
        }
        may_copy(&self.db).await?;
        let store = if files.is_empty() { None } else { Some(self.file_store()?) };
        let mut failed = Vec::new();
        for (id, key) in &files {
            if let Some(store) = store
                && let Err(e) = store.delete(key).await
            {
                failed.push(format!("{id}: {e}"));
            }
        }
        if !failed.is_empty() {
            return Err(Error::Unavailable(format!("{} files could not be deleted, so no row was: {}", failed.len(), failed.join("; "))));
        }
        let mut tx = self.db.system_tx().await?;
        sqlx::query("set local statement_timeout = 0").execute(&mut *tx).await?;
        copying(&mut tx, true).await?;
        // Its slug stays retired, with those it gave up before (passed over above), and its addresses are kept from every
        // other workspace (crate::shell).
        crate::shell::retire_slug(&mut tx, tenant).await?;
        crate::shell::quarantine_hosts(&mut tx, tenant, false).await?;
        delete_rows(&mut tx, &columns, tenant).await?;
        sqlx::query("delete from tenant where id = $1").bind(tenant).execute(&mut *tx).await?;
        crate::vault::drop_scope(&mut tx, tenant, "deleted").await?;
        sqlx::query("insert into tenant_deletion (id, slug, closed_at, retained_until, rows, files, note) values ($1, $2, $3, $4, $5, $6, $7)")
            .bind(tenant)
            .bind(slug)
            .bind(closed_at)
            .bind(retain_until)
            .bind(json!(rows))
            .bind(files.len() as i32)
            .bind(note)
            .execute(&mut *tx)
            .await?;
        tx.commit().await?;
        self.invalidate_tenant_users(tenant);
        self.hosts.clear();
        tracing::warn!(%tenant, slug, "a workspace was deleted");
        said["deleted"] = json!(true);
        Ok(said)
    }

    /// What this database is now, against what it was. Safe on every replica at once.
    pub(crate) async fn notice_restore(&self) -> Result<()> {
        let (system, timeline, oid): (i64, i32, sqlx::postgres::types::Oid) = sqlx::query_as(
            "select (select system_identifier from pg_control_system()), (select timeline_id from pg_control_checkpoint()), \
             (select oid from pg_database where datname = current_database())",
        )
        .fetch_one(&self.db.pool)
        .await?;
        // Writable through a planned move's fence: a copy adopts the move here (moves.rs).
        let mut tx = self.db.system_tx_through_move().await?;
        let known: Option<(i64, i32, sqlx::postgres::types::Oid)> =
            sqlx::query_as("select system_identifier, timeline, database_oid from platform_incarnation for update").fetch_optional(&mut *tx).await?;
        if let crate::moves::Start::Done = self.notice_move(&mut tx, (system, timeline, oid.0)).await? {
            tx.commit().await?;
            return Ok(());
        }
        let Some((was_system, was_timeline, was_oid)) = known else {
            // Born with the restore marker (0): there is nothing it could be behind yet.
            sqlx::query(
                "insert into platform_incarnation (system_identifier, timeline, database_oid, restore_marker) values ($1, $2, $3, 0) on conflict do nothing",
            )
            .bind(system)
            .bind(timeline)
            .bind(oid)
            .execute(&mut *tx)
            .await?;
            tx.commit().await?;
            return Ok(());
        };
        self.compare_identity(&mut tx, (was_system, was_timeline, was_oid), (system, timeline, oid)).await?;
        tx.commit().await?;
        Ok(())
    }

    /// The identity looked at again while the server runs (D7): a failover, or a database swapped in under a running
    /// server, is noticed within a minute as at a start, with `hold_on_timeline` as it is now (it applies at once). A
    /// planned move's mark, or a database that takes no changes here, is left to the move's own steps.
    pub(crate) async fn notice_identity(&self) -> Result<()> {
        if self.db.fenced() {
            return Ok(());
        }
        let (system, timeline, oid): (i64, i32, sqlx::postgres::types::Oid) = sqlx::query_as(
            "select (select system_identifier from pg_control_system()), (select timeline_id from pg_control_checkpoint()), \
             (select oid from pg_database where datname = current_database())",
        )
        .fetch_one(&self.db.pool)
        .await?;
        let mut tx = self.db.system_tx().await?;
        let free: bool = sqlx::query_scalar("select current_setting('transaction_read_only') = 'off' and not exists (select 1 from platform_move)")
            .fetch_one(&mut *tx)
            .await?;
        let known: Option<(i64, i32, sqlx::postgres::types::Oid)> = if free {
            sqlx::query_as("select system_identifier, timeline, database_oid from platform_incarnation for update").fetch_optional(&mut *tx).await?
        } else {
            None
        };
        match known {
            Some(was) => {
                self.compare_identity(&mut tx, was, (system, timeline, oid)).await?;
                tx.commit().await?;
            }
            None => tx.rollback().await?,
        }
        Ok(())
    }

    /// Holds as after a restore when the database is not the one recorded (`was`), or is on a new timeline and
    /// `hold_on_timeline` says so; otherwise records a new timeline.
    async fn compare_identity(
        &self,
        tx: &mut crate::Tx,
        was: (i64, i32, sqlx::postgres::types::Oid),
        now: (i64, i32, sqlx::postgres::types::Oid),
    ) -> Result<()> {
        let ((was_system, was_timeline, was_oid), (system, timeline, oid)) = (was, now);
        let moved = was_system != system || was_oid != oid;
        let rewound = was_timeline != timeline && self.live().hold_on_timeline;
        if !moved && !rewound {
            if was_timeline != timeline {
                sqlx::query("update platform_incarnation set timeline = $1").bind(timeline).execute(&mut **tx).await?;
            }
            return Ok(());
        }
        let because = if moved { "this is not the database this server knew" } else { "this database moved to a new timeline" };
        tracing::error!(because, "a restore was noticed: everything that reaches outside is held until a person releases it");
        sqlx::query(
            "update platform_incarnation set system_identifier = $1, timeline = $2, database_oid = $3, held_since = now(), held_because = $4, \
             released_at = null, released_by = null, released_note = null",
        )
        .bind(system)
        .bind(timeline)
        .bind(oid)
        .bind(because)
        .execute(&mut **tx)
        .await?;
        self.set_aside(tx, None).await?;
        Ok(())
    }

    /// Puts what was waiting where a person can see it, so that nothing runs because its record came back; and signs
    /// everyone out (of one workspace, or all), so that nothing revoked since the backup works again: every token version
    /// moves on, and every session, API key and OAuth refresh token is revoked. Passwords stay as the database has them,
    /// so people, administrators first, sign in again with theirs (or by single sign-on); integrations need new keys.
    ///
    /// It is one transaction with the hold, however long it takes: 300,000 waiting events took 11 s on a laptop, and a
    /// statement cut short by the 15 s every transaction is given would leave the restore neither held nor set aside, and
    /// a start that cannot finish. Batches would let a replica that dies part way leave restored events to go out on release.
    async fn set_aside(&self, tx: &mut crate::Tx, tenant: Option<Uuid>) -> Result<()> {
        sqlx::query("set local statement_timeout = 0").execute(&mut **tx).await?;
        sqlx::query("update outbox set dead = true, last_error = $1, available_at = least(available_at, now()) where processed_at is null and not dead and ($2::uuid is null or tenant_id = $2)")
            .bind(NOTE)
            .bind(tenant)
            .execute(&mut **tx)
            .await?;
        sqlx::query(
            "update job set status = 'failed', last_error = $1, finished_at = now(), lease_token = null \
             where status in ('queued', 'running') and ($2::uuid is null or tenant_id = $2)",
        )
        .bind(NOTE)
        .bind(tenant)
        .execute(&mut **tx)
        .await?;
        sqlx::query(
            "update webhook_delivery set status = 'dead', last_error = $1 where status not in ('delivered', 'dead') and ($2::uuid is null or tenant_id = $2)",
        )
        .bind(NOTE)
        .bind(tenant)
        .execute(&mut **tx)
        .await?;
        sqlx::query("update app_user set token_version = token_version + $1 where ($2::uuid is null or tenant_id = $2)")
            .bind(RESTORED_TOKEN_STEP)
            .bind(tenant)
            .execute(&mut **tx)
            .await?;
        for table in ["user_session", "api_key", "oauth_refresh"] {
            sqlx::query(AssertSqlSafe(format!("update {table} set revoked_at = now() where revoked_at is null and ($1::uuid is null or tenant_id = $1)")))
                .bind(tenant)
                .execute(&mut **tx)
                .await?;
        }
        match tenant {
            Some(t) => notify_users(tx, t, None).await?,
            // Every replica forgets everyone it knows; the hold says why.
            None => {
                sqlx::query("select pg_notify($1, 'all')").bind(crate::auth::USERS_CHANNEL).execute(&mut **tx).await?;
                sqlx::query("update platform_incarnation set held_because = held_because || $1").bind(SIGNED_OUT).execute(&mut **tx).await?;
            }
        }
        for app in self.hooks.restored() {
            app.set_aside(tx, tenant).await?;
        }
        Ok(())
    }

    /// Takes one workspace back to what a restored copy holds, and leaves every other workspace alone.
    /// The copy is a database restored somewhere apart from this one, at the version this one runs. Without
    /// `apply` this only compares, and changes nothing.
    ///
    /// It happens in one transaction, with the workspace suspended first so that nobody is writing to it:
    /// if it stops part way, nothing has changed, the workspace is still suspended, and it can run again.
    /// Referential triggers are off in that transaction, and every reference is checked before it commits.
    ///
    /// Going back does not unlearn what has happened. [`KEPT`] tables and each app's own stay as they are.
    /// Nobody who cannot get in now can get in afterwards: passwords, second factors and deactivations stay
    /// as they are now, passkeys removed since stay removed, and every session and API key stops working.
    /// Roles and everything else are as they were in the copy. Every erasure the workspace has made is done again
    /// before the transaction commits, so what was erased since the copy stays erased (FEO-078).
    pub async fn extract_tenant(&self, ctx: &Ctx, source_url: &str, apply: bool, note: &str) -> Result<Value> {
        if !ctx.is_admin {
            return Err(Error::Forbidden("administrator access required".into()));
        }
        if note.trim().is_empty() {
            return Err(Error::field("note", "say why"));
        }
        let tenant = ctx.tenant;
        let source =
            Db::connect(DbConfig { url: source_url.to_string(), max_connections: 2, direct_url: Some(source_url.to_string()), ..Default::default() }).await?;
        if let Some(same) = same_database(&self.db, &source).await? {
            return Err(Error::Conflict(format!("that is {same}, not a copy of it")));
        }
        let mut tx = source.system_tx().await?;
        let there: Option<Uuid> = sqlx::query_scalar("select id from tenant where id = $1").bind(tenant).fetch_optional(&mut *tx).await?;
        tx.commit().await?;
        if there.is_none() {
            return Err(Error::Conflict("that copy does not hold this workspace".into()));
        }
        let (here, copy) = (shape(&self.db).await?, shape(&source).await?);
        let differ: Vec<&str> = here.keys().chain(copy.keys()).filter(|t| here.get(*t) != copy.get(*t)).map(String::as_str).collect();
        if !differ.is_empty() {
            return Err(Error::Conflict(format!("that copy is of another version: bring it to this one first ({})", differ.join(", "))));
        }
        let kept: BTreeSet<&str> = KEPT.iter().copied().chain(self.hooks.restored().iter().flat_map(|app| app.kept().iter().copied())).collect();
        let back: Vec<&String> = here.keys().filter(|t| !kept.contains(t.as_str())).collect();
        may_copy(&self.db).await?;
        // What stays may not refer to what goes back in a way that acts by itself (cascades, sets null, refuses): the
        // deletion would change or stop what stays, which turning triggers off used to hide. The kernel's kept tables refer
        // only to each other, and an app's must too (Restored::kept).
        let acting: Vec<String> = sqlx::query_scalar(
            "select format('%s.%I', conrelid::regclass, conname) from pg_constraint where contype = 'f' and conparentid = 0 \
             and confdeltype in ('c', 'n', 'd', 'r') and conrelid::regclass::text = any($1) and confrelid::regclass::text = any($2) order by 1",
        )
        .bind(kept.iter().map(|t| t.to_string()).collect::<Vec<_>>())
        .bind(back.iter().map(|t| t.to_string()).collect::<Vec<_>>())
        .fetch_all(&self.db.pool)
        .await?;
        if !acting.is_empty() {
            return Err(Error::Conflict(format!(
                "what a workspace keeps refers to what goes back in a way that would change it, so nothing was changed: {}",
                acting.join(", ")
            )));
        }

        // What is about to change, however far this goes.
        let mut tables = Vec::with_capacity(back.len());
        let mut expected = BTreeMap::new();
        for t in &back {
            let count = AssertSqlSafe(format!("select count(*) from \"{t}\" where tenant_id = $1"));
            let mut tx = source.system_tx().await?;
            let in_copy: i64 = sqlx::query_scalar(count).bind(tenant).fetch_one(&mut *tx).await?;
            tx.commit().await?;
            let mut tx = self.db.system_tx().await?;
            let now: i64 =
                sqlx::query_scalar(AssertSqlSafe(format!("select count(*) from \"{t}\" where tenant_id = $1"))).bind(tenant).fetch_one(&mut *tx).await?;
            tx.commit().await?;
            expected.insert(t.as_str(), in_copy);
            if now != 0 || in_copy != 0 {
                tables.push(json!({"table": t, "now": now, "in_copy": in_copy}));
            }
        }
        // What went out after the copy was taken, which the copy does not know of: payments taken, messages
        // sent, deliveries made. Not undone; listed for a person to reconcile, here and in the audit trail,
        // within the outbox's keep window (`outbox_keep_days`).
        let mut tx = source.system_tx().await?;
        let seen: Option<chrono::DateTime<chrono::Utc>> =
            sqlx::query_scalar("select max(processed_at) from outbox where tenant_id = $1").bind(tenant).fetch_one(&mut *tx).await?;
        tx.commit().await?;
        let mut tx = self.db.system_tx().await?;
        let since: Vec<(String, i64)> = sqlx::query_as(
            "select topic, count(*) from outbox where tenant_id = $1 and not dead and processed_at > coalesce($2, '-infinity'::timestamptz) \
             group by topic order by topic",
        )
        .bind(tenant)
        .bind(seen)
        .fetch_all(&mut *tx)
        .await?;
        tx.commit().await?;
        let went_out: Vec<Value> = since.into_iter().map(|(topic, count)| json!({"topic": topic, "count": count})).collect();
        // The copy's newest trail moment, and access taken away here since (S9-2): ended and removed shares and changed
        // reporting links, done again after the copy comes back, in order, so removed access stays removed.
        let mut tx = source.system_tx().await?;
        let restored_to: Option<chrono::DateTime<chrono::Utc>> =
            sqlx::query_scalar("select max(at) from audit_event where tenant_id = $1").bind(tenant).fetch_one(&mut *tx).await?;
        tx.commit().await?;
        let mut tx = self.db.system_tx().await?;
        let redo: Vec<(String, Uuid, Option<Value>)> = sqlx::query_as(
            "select action, record_id, diff from audit_event where tenant_id = $1 and at > coalesce($2, '-infinity'::timestamptz) \
             and action in ('unshare', 'share_ended', 'set_manager') order by id",
        )
        .bind(tenant)
        .bind(restored_to)
        .fetch_all(&mut *tx)
        .await?;
        tx.commit().await?;
        if !apply {
            return Ok(json!({"applied": false, "tables": tables, "kept": kept, "went_out_since": went_out}));
        }

        let mut tx = self.db.system_tx().await?;
        // The objects this workspace's files name now: the copy's others may be gone from the store.
        let stored: BTreeSet<String> =
            sqlx::query_scalar("select storage_key from file_object where tenant_id = $1").bind(tenant).fetch_all(&mut *tx).await?.into_iter().collect();
        let was: String = sqlx::query_scalar("update tenant t set status = 'suspended' from tenant o where o.id = t.id and t.id = $1 returning o.status")
            .bind(tenant)
            .fetch_one(&mut *tx)
            .await?;
        notify_users(&mut tx, tenant, None).await?;
        tx.commit().await?;

        let mut tx = self.db.system_tx().await?;
        let mut from = source.system_tx().await?;
        sqlx::query("set local statement_timeout = 0").execute(&mut *tx).await?;
        sqlx::query("set local statement_timeout = 0").execute(&mut *from).await?;
        copying(&mut tx, true).await?;
        let people: Value = sqlx::query_scalar(
            "select coalesce(jsonb_agg(jsonb_build_object('id', id, 'password_hash', password_hash, 'totp_set', totp_set, \
             'totp_enabled_at', totp_enabled_at, 'is_active', is_active)), '[]') from app_user where tenant_id = $1",
        )
        .bind(tenant)
        .fetch_one(&mut *tx)
        .await?;
        let version: i32 =
            sqlx::query_scalar("select coalesce(max(token_version), 0) + 1 from app_user where tenant_id = $1").bind(tenant).fetch_one(&mut *tx).await?;
        let passkeys: Vec<Uuid> = sqlx::query_scalar("select id from passkey where tenant_id = $1").bind(tenant).fetch_all(&mut *tx).await?;

        let going: Vec<(String, String)> = back.iter().map(|t| (t.to_string(), "tenant_id".to_string())).collect();
        delete_rows(&mut tx, &going, tenant).await?;
        for t in &back {
            let columns: Vec<String> = here[*t].iter().filter(|(_, _, generated)| !generated).map(|(c, _, _)| format!("\"{c}\"")).collect();
            let columns = columns.join(", ");
            let insert = format!("insert into \"{t}\" ({columns}) overriding system value select {columns} from jsonb_populate_recordset(null::\"{t}\", $1)");
            let read = AssertSqlSafe(format!("select to_jsonb(x) from \"{t}\" x where tenant_id = $1"));
            let mut rows = sqlx::query_scalar::<_, Value>(read).bind(tenant).fetch(&mut *from);
            let mut waiting = Vec::new();
            loop {
                let row = rows.try_next().await?;
                let end = row.is_none();
                waiting.extend(row);
                if !waiting.is_empty() && (end || waiting.len() >= BATCH) {
                    sqlx::query(AssertSqlSafe(insert.clone())).bind(Value::Array(std::mem::take(&mut waiting))).execute(&mut *tx).await?;
                }
                if end {
                    break;
                }
            }
            drop(rows);
            let arrived: i64 =
                sqlx::query_scalar(AssertSqlSafe(format!("select count(*) from \"{t}\" where tenant_id = $1"))).bind(tenant).fetch_one(&mut *tx).await?;
            if Some(&arrived) != expected.get(t.as_str()) {
                return Err(Error::Internal(format!("{t}: {arrived} rows arrived of {:?}", expected.get(t.as_str()))));
            }
        }
        let broken = dangling(&mut tx, tenant, &here).await?;
        if !broken.is_empty() {
            return Err(Error::Conflict(format!("this would leave references to nothing, so nothing was changed: {}", broken.join(", "))));
        }

        sqlx::query(
            "update app_user u set password_hash = p.password_hash, totp_set = p.totp_set, totp_enabled_at = p.totp_enabled_at, is_active = p.is_active \
             from jsonb_to_recordset($2) as p(id uuid, password_hash text, totp_set boolean, totp_enabled_at timestamptz, is_active boolean) \
             where u.tenant_id = $1 and u.id = p.id",
        )
        .bind(tenant)
        .bind(&people)
        .execute(&mut *tx)
        .await?;
        sqlx::query("update app_user set token_version = $2 where tenant_id = $1").bind(tenant).bind(version).execute(&mut *tx).await?;
        sqlx::query("delete from passkey where tenant_id = $1 and not (id = any($2))").bind(tenant).bind(&passkeys).execute(&mut *tx).await?;
        // Sessions, keys and refresh tokens are revoked with what was waiting.
        self.set_aside(&mut tx, Some(tenant)).await?;
        // Erasures since the copy was taken stay done: each one this workspace made is erased again before
        // anyone sees what came back, with the triggers on again, so that what keeps derived copies sees it.
        copying(&mut tx, false).await?;
        sqlx::query("select set_config('ferrum.tenant_id', $1, true)").bind(tenant.to_string()).execute(&mut *tx).await?;
        let erasures: Vec<Value> =
            sqlx::query_scalar("select erasure from privacy_erasure where tenant_id = $1 order by id").bind(tenant).fetch_all(&mut *tx).await?;
        let system = Ctx::system(tenant, self.registry.schema(tenant).await?);
        let mut erased_again = 0;
        for erasure in &erasures {
            erased_again += self.erase_again(&mut tx, &system, erasure).await?.0;
        }
        for (action, record, diff) in &redo {
            let diff = diff.clone().unwrap_or(Value::Null);
            match action.as_str() {
                "set_manager" => {
                    let manager = diff.get("manager").and_then(Value::as_str).and_then(|s| s.parse::<Uuid>().ok());
                    // A loop the copy's links would make with this one is left to the repair's pending change.
                    sqlx::query("savepoint ferrum_redo").execute(&mut *tx).await?;
                    match sqlx::query("update app_user set manager_id = $3, manager_source = $4 where tenant_id = $1 and id = $2")
                        .bind(tenant)
                        .bind(record)
                        .bind(manager)
                        .bind(diff.get("source").and_then(Value::as_str).unwrap_or(crate::reporting::ADMIN))
                        .execute(&mut *tx)
                        .await
                    {
                        Ok(_) => sqlx::query("release savepoint ferrum_redo").execute(&mut *tx).await?,
                        Err(_) => sqlx::query("rollback to savepoint ferrum_redo").execute(&mut *tx).await?,
                    };
                }
                _ => {
                    let share = diff.pointer("/share/share").and_then(Value::as_str).and_then(|s| s.parse::<Uuid>().ok());
                    sqlx::query("delete from record_share where tenant_id = $1 and id = $2").bind(tenant).bind(share).execute(&mut *tx).await?;
                }
            }
        }
        // `restored_to`: what the copy recorded last; "as of" refuses the interval this restore undid (S9-3).
        let done = json!({"note": note, "tables": tables, "kept": kept, "erasures": erasures.len(), "erased_again": erased_again,
            "went_out_since": went_out, "restored_to": restored_to, "access_removed_again": redo.len()});
        audit::record_admin(&mut tx, ctx, "Tenant", tenant, "platform.tenant_restored", None, done).await?;
        sqlx::query("update tenant set status = $2 where id = $1").bind(tenant).bind(&was).execute(&mut *tx).await?;
        notify_users(&mut tx, tenant, None).await?;
        tx.commit().await?;
        from.rollback().await?;
        self.invalidate_tenant_users(tenant);
        // A line that now differs from the declaring app's records waits as a pending change (S9-1): asked, never applied.
        // ponytail: walks every workspace's line; one workspace's when restores of many are measured slow.
        if let Err(e) = self.repair_reporting_lines().await {
            tracing::warn!(%tenant, "reporting lines after a restore: {e}");
        }
        let files = self.check_restored_files(ctx, tenant, &stored).await?;
        Ok(json!({
            "applied": true, "status": was, "tables": tables, "kept": kept, "erasures": erasures.len(), "erased_again": erased_again, "files": files,
            "went_out_since": went_out,
        }))
    }

    /// The files a workspace taken back to a copy names that it did not name before, checked against the
    /// store: those whose bytes are gone (deleted since the copy) are listed for a person, here and in the
    /// audit trail, since their records came back without them. Without a store, they are only counted.
    async fn check_restored_files(&self, ctx: &Ctx, tenant: Uuid, stored: &BTreeSet<String>) -> Result<Value> {
        let mut tx = self.db.system_tx().await?;
        let back: Vec<(Uuid, String, String)> =
            sqlx::query_as("select id, storage_key, file_name from file_object where tenant_id = $1 order by id").bind(tenant).fetch_all(&mut *tx).await?;
        tx.commit().await?;
        let back: Vec<_> = back.into_iter().filter(|(_, key, _)| !stored.contains(key)).collect();
        let Ok(store) = self.file_store() else {
            return Ok(json!({"checked": 0, "unchecked": back.len(), "missing": []}));
        };
        let checked = back.len();
        let missing: Vec<Value> = absent(store, back.into_iter().map(|(id, key, name)| ((id, name), key)).collect())
            .await?
            .into_iter()
            .map(|(id, name)| json!({"id": id, "name": name}))
            .collect();
        let files = json!({"checked": checked, "unchecked": 0, "missing": missing});
        if !missing.is_empty() {
            let mut tx = self.db.system_tenant_tx(tenant).await?;
            audit::record_admin(&mut tx, ctx, "Tenant", tenant, "platform.tenant_restored_files_missing", None, files.clone()).await?;
            tx.commit().await?;
        }
        Ok(files)
    }

    /// Files the database names that storage lacks: workspaces' files (one workspace's, with `tenant`) and, for the whole
    /// installation, app bundles. `Files::Newest(n)`: the newest n files and every bundle, for the doctor; `Files::All`:
    /// everything, a page of 500 at a time. Each one missing goes to `missing` as it is found, so nothing is collected;
    /// returns how many were checked.
    pub async fn check_files(&self, tenant: Option<Uuid>, which: Files, mut missing: impl FnMut(MissingFile)) -> Result<u64> {
        let store = self.file_store()?;
        let mut checked = 0u64;
        let mut after: Option<(Uuid, Uuid)> = None;
        loop {
            let mut tx = self.db.system_tx().await?;
            let page: Vec<(Uuid, Uuid, String, String)> = match which {
                Files::Newest(n) => sqlx::query_as(
                    "select tenant_id, id, storage_key, file_name from file_object where ($1::uuid is null or tenant_id = $1) order by created_at desc limit $2",
                )
                .bind(tenant)
                .bind(n as i64)
                .fetch_all(&mut *tx)
                .await?,
                Files::All => sqlx::query_as(
                    "select tenant_id, id, storage_key, file_name from file_object where ($1::uuid is null or tenant_id = $1) \
                     and ($2::uuid is null or (tenant_id, id) > ($2, $3)) order by tenant_id, id limit 500",
                )
                .bind(tenant)
                .bind(after.map(|a| a.0))
                .bind(after.map(|a| a.1))
                .fetch_all(&mut *tx)
                .await?,
            };
            tx.commit().await?;
            let last = page.last().map(|(t, id, ..)| (*t, *id));
            let len = page.len();
            checked += len as u64;
            for ((tenant, id), name) in absent(store, page.into_iter().map(|(t, id, key, name)| (((t, id), name), key)).collect()).await? {
                missing(MissingFile { tenant: Some(tenant), id: id.to_string(), name });
            }
            if matches!(which, Files::Newest(_)) || len < 500 {
                break;
            }
            after = last;
        }
        if tenant.is_none() {
            let mut tx = self.db.system_tx().await?;
            let bundles: Vec<(Uuid, String, String, String)> =
                sqlx::query_as("select id, app_id, version, bundle_key from app_release where bundle_key is not null").fetch_all(&mut *tx).await?;
            tx.commit().await?;
            checked += bundles.len() as u64;
            for (id, name) in absent(store, bundles.into_iter().map(|(id, app, version, key)| ((id, format!("app {app} {version}")), key)).collect()).await? {
                missing(MissingFile { tenant: None, id: id.to_string(), name });
            }
        }
        Ok(checked)
    }

    /// Whether a restore is waiting for a person (a planned move apart).
    pub async fn restore_held(&self) -> Result<bool> {
        Ok(sqlx::query_scalar("select exists (select 1 from platform_incarnation where held_since is not null)").fetch_one(&self.db.pool).await?)
    }

    /// Whether a restore is waiting for a person, or a move is planned (moves.rs), or this replica started and has not yet
    /// compared the database with the restore marker in a store that answers. Everything that reaches outside asks this
    /// first.
    /// The loops that claim work (events, webhook deliveries, jobs) ask [`Kernel::marker_waiting`] here and the rest in
    /// their claim's own statement (`not exists (... platform_incarnation where held_since is not null) and not exists
    /// (... platform_move)`), so an idle look is one statement.
    pub async fn holding(&self) -> Result<bool> {
        if self.marker.waiting.load(Ordering::SeqCst) {
            return Ok(true);
        }
        Ok(sqlx::query_scalar("select exists (select 1 from platform_incarnation where held_since is not null) or exists (select 1 from platform_move)")
            .fetch_one(&self.db.pool)
            .await?)
    }

    /// The part of [`Kernel::holding`] this process knows without asking the database: it started and has not yet
    /// compared the database with the restore marker.
    pub(crate) fn marker_waiting(&self) -> bool {
        self.marker.waiting.load(Ordering::SeqCst)
    }

    /// A person has looked at what came back. What was set aside stays where it is, to replay or not.
    pub async fn release_hold(&self, ctx: &Ctx, note: &str) -> Result<()> {
        if !ctx.is_admin {
            return Err(Error::Forbidden("administrator access required".into()));
        }
        if note.trim().is_empty() {
            return Err(Error::field("note", "say what was checked"));
        }
        let mut tx = self.db.system_tx().await?;
        let held: bool = sqlx::query_scalar("select exists (select 1 from platform_incarnation where held_since is not null)").fetch_one(&mut *tx).await?;
        if !held {
            return Err(Error::Conflict("nothing is held".into()));
        }
        sqlx::query("update platform_incarnation set held_since = null, held_because = null, released_at = now(), released_by = $1, released_note = $2")
            .bind((!ctx.user.is_nil()).then_some(ctx.user))
            .bind(note)
            .execute(&mut *tx)
            .await?;
        tx.commit().await?;
        let mut tx = self.db.tenant_tx(ctx.tenant).await?;
        audit::record_admin(&mut tx, ctx, "Platform", Uuid::nil(), "platform.restore_released", None, serde_json::json!({"note": note})).await?;
        tx.commit().await?;
        // Every open run says where it stands, so a history ahead of what came back names what is missing.
        self.recheck_logic_runs().await?;
        Ok(())
    }
}

/// Which files [`Kernel::check_files`] looks at.
#[derive(Debug, Clone, Copy)]
pub enum Files {
    Newest(u32),
    All,
}

/// A file the database names that storage lacks: never its contents.
#[derive(Debug, Clone, serde::Serialize)]
pub struct MissingFile {
    /// None for an app bundle.
    pub tenant: Option<Uuid>,
    pub id: String,
    pub name: String,
}

/// Which of `files` (each with its storage key) the store lacks, asking 16 at a time.
async fn absent<T>(store: &Arc<dyn crate::files::FileStore>, files: Vec<(T, String)>) -> Result<Vec<T>> {
    use futures::StreamExt;
    let found: Vec<Result<Option<T>>> =
        futures::stream::iter(files).map(|(t, key)| async move { Ok(if store.exists(&key).await? { None } else { Some(t) }) }).buffered(16).collect().await;
    found.into_iter().filter_map(Result::transpose).collect()
}

/// Where the restore marker is kept in object storage, beside the journals (privacy.rs, lifecycle.rs): one object for
/// each database identity (system identifier and database oid). A snapshot, clone or branch keeps its original's
/// identity, so it reads the counter its original wrote; two databases sharing a store never read each other's.
pub const MARKER_PREFIX: &str = "restore-marker/";

/// How often a replica looks at the restore marker ([`Kernel::spawn_restore_marker`]). The counter moves on at most every
/// 30 seconds, whichever replica looks: a restore to less than a minute or so before the store's last write is not
/// seen by the marker (the identity and the timeline still see most of those).
pub const MARKER_EVERY: Duration = Duration::from_secs(60);

/// What this process knows of the restore marker (D7).
pub(crate) struct Marker {
    /// The highest counter this process has seen in the database (-1: none yet): one below it went back in time.
    seen: AtomicI64,
    /// The server asked for a look as it started, and the store has not answered one since: outward work waits
    /// ([`Kernel::holding`]) rather than go out from a database nobody has compared yet.
    waiting: AtomicBool,
    /// When the store last answered, and the counter then.
    last: std::sync::Mutex<Option<(chrono::DateTime<chrono::Utc>, i64)>>,
}

impl Default for Marker {
    fn default() -> Self {
        Marker { seen: AtomicI64::new(-1), waiting: AtomicBool::new(false), last: Default::default() }
    }
}

/// What one look at the restore marker found.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case", tag = "marker", content = "detail")]
pub enum MarkerSaid {
    /// No object store (development, tests): nothing to compare with; the identity alone notices restores.
    NoStore,
    /// The database takes no changes here (a region without the right to write, a planned move's fence): nothing moves.
    Fenced,
    /// The store did not answer: nothing was compared this time, and nothing is held for it.
    StoreDown(String),
    /// The database is level with the store, or ahead of it: its counter now.
    Level(i64),
    /// The database came up behind: held, as a restore is, until a person releases it.
    Held(String),
}

/// Why `now` (the database's counter; None before the marker) is behind, if it is: behind what this process saw while it
/// ran, or behind the store's (`stored`). A database born with the marker (0) is behind no store: it adopts its counter.
pub(crate) fn behind(now: Option<i64>, seen: i64, stored: Option<i64>) -> Option<String> {
    let n = now.unwrap_or(-1);
    let said = |c: Option<i64>| c.map_or_else(|| "missing (a database from before the marker)".to_string(), |c| c.to_string());
    if n < seen {
        return Some(format!("this database's restore marker is {}, and this server saw {seen} while it ran: it went back in time", said(now)));
    }
    match stored {
        Some(v) if n < v && now != Some(0) => {
            Some(format!("this database's restore marker is {}, and object storage's is {v}: it was taken back in time", said(now)))
        }
        _ => None,
    }
}

impl Kernel {
    /// The server, as it starts: one look at the restore marker; until a look has reached the store, outward work waits.
    pub async fn watch_restore_marker(&self) -> Result<MarkerSaid> {
        let said = self.restore_marker().await?;
        self.marker.waiting.store(matches!(said, MarkerSaid::StoreDown(_)), Ordering::SeqCst);
        Ok(said)
    }

    /// Whether outward work waits for the store to answer a first look, and the store's last answer (when, and the
    /// counter): for the doctor.
    pub fn restore_marker_state(&self) -> (bool, Option<(chrono::DateTime<chrono::Utc>, i64)>) {
        (self.marker.waiting.load(Ordering::SeqCst), self.marker.last.lock().ok().and_then(|l| *l))
    }

    /// One look at the restore marker: the store's counter read first, then the database's under its row's lock, so that
    /// a healthy database is never found behind (it is always written first, and only moves forward). Behind the store,
    /// or behind what this process saw, it is held exactly as a restore its identity gives away is. Otherwise, at most
    /// every 30 seconds, it moves on: the database's counter first (committed), then the store's. Safe on every replica
    /// at once: the row's lock puts them one after another, and a store write that lands late only leaves the store
    /// behind, which holds nothing.
    pub async fn restore_marker(&self) -> Result<MarkerSaid> {
        let Some(store) = self.files.get() else { return Ok(MarkerSaid::NoStore) };
        if self.db.fenced() {
            return Ok(MarkerSaid::Fenced);
        }
        let (system, oid): (i64, sqlx::postgres::types::Oid) =
            sqlx::query_as("select (select system_identifier from pg_control_system()), (select oid from pg_database where datname = current_database())")
                .fetch_one(&self.db.pool)
                .await?;
        let key = format!("{MARKER_PREFIX}{system}-{}.json", oid.0);
        let stored = match store.get(&key).await {
            Ok(bytes) => serde_json::from_slice::<Value>(&bytes)
                .ok()
                .and_then(|v| v["counter"].as_i64())
                .map(Some)
                .ok_or_else(|| Error::Conflict(format!("{key} in object storage is not a restore marker this server wrote"))),
            Err(Error::NotFound(_)) => Ok(None),
            Err(e) => Err(e),
        };
        let mut tx = self.db.system_tx().await?;
        let read_only: bool = sqlx::query_scalar("select current_setting('transaction_read_only') = 'on'").fetch_one(&mut *tx).await?;
        let row: Option<(Option<i64>, bool, bool)> = if read_only {
            None
        } else {
            sqlx::query_as(
                "select restore_marker, restore_marker_at is null or restore_marker_at < now() - interval '30 seconds', held_since is not null \
                 from platform_incarnation for update",
            )
            .fetch_optional(&mut *tx)
            .await?
        };
        let Some((now, due, held)) = row else {
            tx.rollback().await?;
            return Ok(MarkerSaid::Fenced);
        };
        let seen = self.marker.seen.load(Ordering::SeqCst);
        if let Some(why) = behind(now, seen, stored.as_ref().ok().copied().flatten()) {
            let to = now.unwrap_or(0).max(seen).max(stored.as_ref().ok().copied().flatten().unwrap_or(0));
            tracing::error!(because = %why, "a restore was noticed: everything that reaches outside is held until a person releases it");
            sqlx::query(
                "update platform_incarnation set held_since = now(), held_because = $1, released_at = null, released_by = null, released_note = null, \
                 restore_marker = $2",
            )
            .bind(&why)
            .bind(to)
            .execute(&mut *tx)
            .await?;
            self.set_aside(&mut tx, None).await?;
            tx.commit().await?;
            self.marker.seen.fetch_max(to, Ordering::SeqCst);
            return Ok(MarkerSaid::Held(why));
        }
        let n = now.unwrap_or(0);
        let stored = match stored {
            Ok(v) => v,
            Err(e) => {
                tx.commit().await?;
                self.marker.seen.fetch_max(n, Ordering::SeqCst);
                return Ok(MarkerSaid::StoreDown(e.to_string()));
            }
        };
        // A held database does not move it on: a restored copy started beside the live one must not push the live one's
        // marker past it.
        let at = if !held && (due || stored.is_none() || now.is_none() || now == Some(0)) {
            let next = n.max(stored.unwrap_or(0)).max(seen) + 1;
            sqlx::query("update platform_incarnation set restore_marker = $1, restore_marker_at = now()").bind(next).execute(&mut *tx).await?;
            tx.commit().await?;
            self.marker.seen.fetch_max(next, Ordering::SeqCst);
            let body = json!({"counter": next, "at": chrono::Utc::now(), "database": format!("{system}-{}", oid.0)});
            if let Err(e) = store.put(&key, &serde_json::to_vec(&body).map_err(Error::internal)?).await {
                return Ok(MarkerSaid::StoreDown(e.to_string()));
            }
            next
        } else {
            tx.commit().await?;
            self.marker.seen.fetch_max(n, Ordering::SeqCst);
            n
        };
        if let Ok(mut last) = self.marker.last.lock() {
            *last = Some((chrono::Utc::now(), at));
        }
        self.marker.waiting.store(false, Ordering::SeqCst);
        Ok(MarkerSaid::Level(at))
    }

    /// What a replica looks at again every minute: the identity (with `hold_on_timeline` as it is now), then the marker.
    pub async fn look_again(&self) -> Result<MarkerSaid> {
        self.notice_identity().await?;
        self.restore_marker().await
    }

    /// Looks at the identity and the restore marker every [`MARKER_EVERY`], on every replica (the server, once it serves).
    pub fn spawn_restore_marker(self: &Arc<Self>, mut shutdown: watch::Receiver<bool>) -> tokio::task::JoinHandle<()> {
        let k = self.clone();
        tokio::spawn(async move {
            loop {
                tokio::select! {
                    _ = shutdown.changed() => return,
                    _ = tokio::time::sleep(MARKER_EVERY) => {}
                }
                match k.look_again().await {
                    Ok(MarkerSaid::StoreDown(e)) => {
                        tracing::warn!("the restore marker could not be read or written in object storage (tried again in a minute): {e}")
                    }
                    Ok(_) => {}
                    Err(e) => tracing::warn!("looking at the restore marker failed (tried again in a minute): {e}"),
                }
            }
        })
    }
}

/// Who holds the right to write, as a witness has it.
pub struct Authority {
    witness: PgPool,
    cluster: String,
    region: String,
    ttl: Duration,
}

impl Authority {
    pub async fn connect(url: &str, cluster: &str, region: &str, ttl: Duration) -> Result<Authority> {
        let options = PgConnectOptions::from_str(url).map_err(|e| Error::Invalid(format!("the witness address: {e}")))?;
        let witness = PgPoolOptions::new().max_connections(2).acquire_timeout(ttl / 4).connect_lazy_with(options);
        Ok(Authority { witness, cluster: cluster.to_string(), region: region.to_string(), ttl })
    }

    /// Who holds it now, asking only (a region whose time ran out holds nothing).
    pub async fn holder(&self) -> Result<Option<String>> {
        let there: bool = sqlx::query_scalar("select to_regclass('ferrum_authority') is not null").fetch_one(&self.witness).await?;
        if !there {
            return Ok(None);
        }
        Ok(sqlx::query_scalar("select holder from ferrum_authority where cluster = $1 and expires_at > now()")
            .bind(&self.cluster)
            .fetch_optional(&self.witness)
            .await?)
    }

    /// Takes it if nobody has it or the holder's time ran out, or keeps it. The epoch rises only when
    /// it changes hands. `None`: someone else holds it.
    pub async fn hold(&self) -> Result<Option<i64>> {
        sqlx::raw_sql("create table if not exists ferrum_authority (cluster text primary key, holder text not null, epoch bigint not null, expires_at timestamptz not null)")
            .execute(&self.witness)
            .await?;
        Ok(sqlx::query_scalar(
            "insert into ferrum_authority (cluster, holder, epoch, expires_at) values ($1, $2, 1, now() + make_interval(secs => $3)) \
             on conflict (cluster) do update set holder = excluded.holder, expires_at = excluded.expires_at, \
               epoch = ferrum_authority.epoch + case when ferrum_authority.holder = excluded.holder then 0 else 1 end \
             where ferrum_authority.holder = excluded.holder or ferrum_authority.expires_at < now() returning epoch",
        )
        .bind(&self.cluster)
        .bind(&self.region)
        .bind(self.ttl.as_secs_f64())
        .fetch_optional(&self.witness)
        .await?)
    }
}

impl Kernel {
    /// Writes only while the witness says so. It starts fenced, and fences itself a quarter of the way
    /// before its time runs out, measured from before it asked, so that by the time anyone else can be
    /// given the authority this region has already stopped.
    pub fn spawn_authority(self: &Arc<Self>, authority: Authority, mut shutdown: watch::Receiver<bool>) -> tokio::task::JoinHandle<()> {
        self.db.fence(true);
        let k = self.clone();
        tokio::spawn(async move {
            let (ttl, mut valid_until) = (authority.ttl, None::<Instant>);
            loop {
                let asked = Instant::now();
                match tokio::time::timeout(ttl / 3, authority.hold()).await {
                    Ok(Ok(Some(epoch))) => match k.may_write_at(epoch).await {
                        Ok(true) => valid_until = Some(asked + ttl - ttl / 4),
                        Ok(false) => {
                            tracing::error!(epoch, "this region lost its authority and its data is behind: a person decides what becomes of it");
                            valid_until = None;
                        }
                        Err(e) => tracing::warn!("could not read this region's epoch: {e}"),
                    },
                    Ok(Ok(None)) => valid_until = None,
                    Ok(Err(e)) => tracing::warn!("the witness did not answer: {e}"),
                    Err(_) => tracing::warn!("the witness did not answer in time"),
                }
                k.db.fence(valid_until.is_none_or(|until| Instant::now() >= until));
                tokio::select! {
                    _ = shutdown.changed() => return,
                    _ = tokio::time::sleep(ttl / 8) => {}
                }
            }
        })
    }

    /// Whether this database may carry on at `epoch`: it never held one, or it held this one.
    async fn may_write_at(&self, epoch: i64) -> Result<bool> {
        let held: i64 = sqlx::query_scalar("select authority_epoch from platform_incarnation").fetch_one(&self.db.pool).await?;
        if held == epoch {
            return Ok(true);
        }
        if held != 0 {
            return Ok(false);
        }
        sqlx::query("update platform_incarnation set authority_epoch = $1").bind(epoch).execute(&self.db.pool).await?;
        Ok(true)
    }

    /// A person's decision that this region, rebuilt or not, is the one to write at whatever epoch comes next.
    pub async fn accept_authority(&self, ctx: &Ctx, note: &str) -> Result<()> {
        if !ctx.is_admin {
            return Err(Error::Forbidden("administrator access required".into()));
        }
        if note.trim().is_empty() {
            return Err(Error::field("note", "say why this region's data is good"));
        }
        sqlx::query("update platform_incarnation set authority_epoch = 0").execute(&self.db.pool).await?;
        Ok(())
    }
}

#[cfg(test)]
mod same_tests {
    use super::following;

    #[test]
    fn only_a_standby_streaming_on_this_timeline_is_this_database_by_its_identity() {
        let here = (7, 2, 16384);
        assert!(following(here, here, true, true), "a standby following this database");
        assert!(!following(here, here, false, false), "a snapshot, clone or branch, promoted: a genuine copy");
        assert!(!following(here, here, true, false), "a backup still replaying from the archive, paused: a genuine copy");
        assert!(!following(here, (7, 3, 16384), true, true), "a standby of a copy promoted onto another timeline");
        assert!(!following(here, (8, 2, 16384), true, true), "another cluster's standby");
    }
}

#[cfg(test)]
mod marker_tests {
    use super::behind;

    #[test]
    fn behind_the_store_or_what_was_seen_and_nothing_else() {
        assert_eq!(behind(Some(5), 5, Some(5)), None, "level");
        assert_eq!(behind(Some(6), 5, Some(5)), None, "ahead: written first");
        assert_eq!(behind(None, -1, None), None, "from before the marker, nothing written yet: the first look writes it");
        assert_eq!(behind(Some(0), -1, Some(9)), None, "born with it on a store that had one: it adopts it");
        assert!(behind(Some(4), -1, Some(5)).unwrap().contains("object storage's is 5"));
        assert!(behind(None, -1, Some(5)).unwrap().contains("from before the marker"), "a backup older than the marker");
        assert!(behind(Some(3), 7, None).unwrap().contains("saw 7"), "the store gone and the database swapped under a running server");
        assert!(behind(Some(0), 7, Some(9)).unwrap().contains("saw 7"), "born again under a running server");
        assert!(behind(None, 2, None).is_some());
    }
}
