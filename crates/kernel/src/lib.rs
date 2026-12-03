//! Ferrum kernel: a metadata-driven document engine on PostgreSQL.
//!
//! The `Kernel` owns the pool, the metadata registry and the hook registry. Everything a
//! tenant can do (CRUD, lifecycle, customization, automation) goes through it, with tenant
//! isolation enforced twice: by the code (scopes) and by Postgres row-level security.

pub mod access;
pub mod account;
pub mod action_link;
pub mod action_token;
pub mod actions;
pub mod agent;
pub mod agent_gate;
pub mod api;
pub mod api_usage;
pub mod approvals;
pub mod apps;
pub mod audit;
pub mod audit_sink;
pub mod auth;
pub mod authoring;
pub mod automation;
pub mod backfill;
pub mod brand;
pub mod bulk;
pub mod capability;
pub mod coedit;
pub mod collab;
pub mod collection;
pub mod companion;
pub mod connect;
pub mod connections;
pub mod controls;
pub mod ctx;
pub mod customer;
pub mod customize;
pub mod db;
pub mod ddl;
pub mod describe;
pub mod doc;
pub mod docfmt;
pub mod doctor;
pub mod documents;
pub mod door;
pub mod env;
pub mod error;
pub mod evidence;
pub mod export;
pub mod file_stream;
pub mod files;
pub mod gate;
pub mod guard;
pub mod helper;
pub mod history;
pub mod hooks;
pub mod identity;
pub mod jobs;
pub mod kms;
pub mod lang;
pub mod layout;
pub mod lifecycle;
mod links;
pub mod logic;
pub mod merge;
pub mod messages;
pub mod moves;
pub mod notify;
pub mod numbering;
pub mod oauth;
pub mod oidc;
pub mod outbound;
pub mod outbox;
pub mod pack;
pub mod passkey;
pub mod pdf;
pub mod plans;
pub mod portal_signup;
pub mod prefs;
pub mod print;
pub mod privacy;
pub mod process;
pub mod published;
pub mod query;
pub mod reach;
pub mod receipt;
pub mod recovery;
pub mod registry;
pub mod replica;
pub mod reporting;
pub mod resources;
pub mod retention;
pub mod richtext;
pub mod saga;
pub mod saml_logout;
pub mod sandbox;
pub mod scan;
pub mod schedule;
pub mod scim;
pub mod secret;
pub mod service;
pub mod settings;
pub mod share;
pub mod shell;
pub mod signup;
pub mod sso;
pub mod store;
pub mod support;
pub mod targets;
pub mod tenant;
pub mod twofactor;
pub mod upkeep;
pub mod value;
pub mod vault;
pub mod views;
pub mod webhooks;
pub mod webpush;
pub mod window;
pub mod workspace_move;
pub mod zones;
// The event feed agents and programs poll (A4-P5).
pub mod feed;

pub use ctx::{Access, Action, Ctx, Made, PermSet, Reach, edit_scope, export_scope, row_scope, view_scope};
pub use db::{Db, DbConfig, Trace, Tx, with_retry};
pub use error::{Error, FieldError, Result};
pub use ferrum_logic::calendar::Calendar;
pub use hooks::{ApprovalDecided, DocAccess, DocHook, DocHost, EventSink, HookCtx, HookRegistry, SinkUse, Site, SiteRequest, SiteResponse};
pub use process::load_calendar;
pub use query::{Filter, ListQuery, Op, Page};
pub use registry::Registry;

use async_trait::async_trait;
use dashmap::DashMap;
use ferrum_meta::Catalog;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::watch;
use uuid::Uuid;

/// A document: field name → canonical JSON value (child tables are arrays of row objects).
pub type Doc = serde_json::Map<String, serde_json::Value>;

/// Advisory lock: one replica's [`Kernel::maintenance`] at a time.
const MAINTENANCE_LOCK: i64 = 0x0FE2_207B;

#[async_trait]
pub trait Mailer: Send + Sync {
    async fn send(&self, to: &str, subject: &str, html: &str) -> Result<()>;

    /// Whether [`send_with`](Self::send_with) can attach files.
    fn can_attach(&self) -> bool {
        false
    }

    /// Sends with files attached. Mailers that cannot attach refuse, so nothing goes out without them.
    async fn send_with(&self, to: &str, subject: &str, html: &str, attachments: &[MailAttachment]) -> Result<()> {
        if attachments.is_empty() {
            return self.send(to, subject, html).await;
        }
        Err(Error::Unavailable("this mailer cannot attach files".into()))
    }
}

/// The server's mailer, its refusals without the recipient's address: a mail server's answer often quotes it, and a
/// refusal is kept in the outbox's error and the server's log (TP-S1).
struct Unaddressed(Arc<dyn Mailer>);

impl Unaddressed {
    fn hide(e: Error, to: &str) -> Error {
        e.redact(&[to.to_string(), to.to_lowercase()])
    }
}

#[async_trait]
impl Mailer for Unaddressed {
    async fn send(&self, to: &str, subject: &str, html: &str) -> Result<()> {
        self.0.send(to, subject, html).await.map_err(|e| Self::hide(e, to))
    }

    fn can_attach(&self) -> bool {
        self.0.can_attach()
    }

    async fn send_with(&self, to: &str, subject: &str, html: &str, attachments: &[MailAttachment]) -> Result<()> {
        self.0.send_with(to, subject, html, attachments).await.map_err(|e| Self::hide(e, to))
    }
}

/// A file attached to an e-mail.
#[derive(Debug, Clone)]
pub struct MailAttachment {
    pub file_name: String,
    pub content_type: String,
    pub data: Vec<u8>,
}

#[derive(Debug, Clone)]
pub struct KernelSettings {
    /// Allow webhooks to private/loopback addresses (development only).
    pub webhooks_allow_private: bool,
    /// Hosts the operator lets connections reach on a private address or over plain http
    /// (`FERRUM_CONNECTION_HOSTS`, comma-separated): a service inside the operator's own network.
    pub connection_hosts: Vec<String>,
    /// The largest stored file a connection sends in chunks (`FERRUM_CONNECTION_UPLOAD_MB`; 25 MB unless the operator
    /// says): read a chunk at a time, never whole.
    pub connection_upload_bytes: u64,
    /// Allow single sign-on providers on private addresses, and over plain http (an identity
    /// provider inside the operator's own network; development).
    pub sso_allow_private: bool,
    /// How long a user's roles/permissions are cached per replica.
    pub ctx_ttl: Duration,
    /// Processed outbox events and delivered webhooks are kept this long.
    pub event_retention_days: i32,
    /// The ClamAV daemon uploads pass through (`host:port`); without one they are stored unscanned.
    pub clamd: Option<String>,
    /// The scanner's `StreamMaxLength`: files past it are stored unscanned.
    pub clamd_max_bytes: u64,
    /// Base URL of a Gotenberg-compatible PDF renderer; without it there are no PDFs.
    pub pdf_url: Option<String>,
    /// The web app's address as people reach it (`PUBLIC_URL`), for links in mail.
    pub public_url: Option<String>,
    /// The push services the server sends notifications to (webpush.rs): hosts (their subdomains
    /// too), or exact origins such as `http://127.0.0.1:9000`.
    pub push_services: Vec<String>,
    /// Who push services may contact about this server's pushes (`mailto:` or `https:`); the
    /// public address when it is https.
    pub push_contact: Option<String>,
    /// Treat a new timeline as a restore, which it can be. Turn off only where failover is synchronous,
    /// so that promoting a replica loses nothing and a person need not look (docs/operations.md, "Any PostgreSQL").
    /// Applies at once ([`Kernel::live`]): the identity is looked at again every minute.
    pub hold_on_timeline: bool,
    /// The operator's audit sink (`FERRUM_AUDIT_SINK_URL`, crate::audit_sink); none: nothing is sent.
    pub audit_sink: Option<audit_sink::Sink>,
    /// The accounts host (`accounts.{base}`), where sign-ins may come back to as well as to a
    /// workspace's own hosts and the public address.
    pub accounts_host: Option<String>,
    /// The origin other services call back (`https://{FERRUM_HOOKS_HOST}`), when it is set on its
    /// own; else they call the public address ([`KernelSettings::callback_base`]).
    pub hooks_url: Option<String>,
    /// The passkeys' relying party for the hosts under it (`FERRUM_PASSKEY_RP`); none: each host is
    /// its own ([`crate::passkey::rp_for`]).
    pub passkey_rp: Option<String>,
    /// The host every link that leaves the system for a person goes through (`FERRUM_LINK_HOST`):
    /// `/go/{workspace}/{s|p}/…` there leads on to the workspace's current host ([`Kernel::person_link`]).
    pub link_host: Option<String>,
    /// The operator's plans by name: each a set of quotas ([`plans`]).
    pub plans: serde_json::Map<String, serde_json::Value>,
    /// Who may make a workspace of their own ([`signup`]).
    pub signup: signup::SignupPolicy,
    /// How long a chain of events may grow before it is stopped and kept as a dead event saying why:
    /// steps from the change that started it, and events that followed from that change (FLC-HOOK-008).
    pub chain_depth: i16,
    pub chain_events: i32,
    /// A durable process runtime runs this installation's processes (crates/process): releases compile under
    /// the Full Process profile. Without one, a solution with a process is refused (docs/logic/profiles.md).
    pub process_runtime: bool,
    /// Records one retention rule reaches in a daily run; the next run continues after them.
    pub retention_daily_records: usize,
    /// Migrate the database and sync the schema as the kernel boots (the default). Off, boot changes no schema and
    /// refuses to start on a database `ferrum task migrate` has not brought to this build ([`Kernel::boot`]).
    pub migrate_at_start: bool,
    /// How long a released host keeps serving the people already signed in there (`FERRUM_HOST_LEAVING_DAYS`),
    /// so that what their browsers keep for it can be sent, before it redirects ([`Kernel::release_host`]); 0: none.
    pub host_leaving_days: i64,
    /// How a domain of a workspace's own is proven before it opens anything (`FERRUM_DOMAIN_PROOF`, [`shell::DomainProof`]).
    pub domain_proof: shell::DomainProof,
    /// The DNS servers asked for a domain's record (`FERRUM_DNS_RESOLVERS`); none: the system's.
    pub dns_resolvers: Vec<std::net::SocketAddr>,
    /// The operator's sandbox command every file helper runs inside, as words (the server reads it from
    /// [`helper::SANDBOX_FILE`]); none: every helper is refused ([`Kernel::run_helper`]).
    pub helper_sandbox: Option<Vec<String>>,
}

impl KernelSettings {
    /// Where other services call back (an OAuth connector's return address, the addresses they pull
    /// files from): the hooks host when it is set, else the public address; none without either.
    /// Every callback address the kernel builds starts with it.
    pub fn callback_base(&self) -> Option<String> {
        self.hooks_url.as_deref().or(self.public_url.as_deref()).map(|u| u.trim().trim_end_matches('/').to_string()).filter(|u| !u.is_empty())
    }
}

#[cfg(test)]
mod callback_tests {
    #[test]
    fn callbacks_come_to_the_hooks_host_when_it_is_set() {
        let mut s = super::KernelSettings { public_url: Some("https://erp.acme.com/".into()), ..Default::default() };
        assert_eq!(s.callback_base().as_deref(), Some("https://erp.acme.com"), "as before");
        s.hooks_url = Some("https://hooks.acme.com".into());
        assert_eq!(s.callback_base().as_deref(), Some("https://hooks.acme.com"));
        assert_eq!(super::KernelSettings::default().callback_base(), None);
    }
}

impl Default for KernelSettings {
    fn default() -> Self {
        KernelSettings {
            webhooks_allow_private: false,
            connection_hosts: Vec::new(),
            connection_upload_bytes: 25 << 20,
            sso_allow_private: false,
            ctx_ttl: Duration::from_secs(30),
            event_retention_days: 30,
            clamd: None,
            clamd_max_bytes: 25 << 20,
            pdf_url: None,
            helper_sandbox: None,
            public_url: None,
            push_services: webpush::PUSH_SERVICES.iter().map(|s| s.to_string()).collect(),
            push_contact: None,
            hold_on_timeline: true,
            audit_sink: None,
            accounts_host: None,
            hooks_url: None,
            passkey_rp: None,
            link_host: None,
            plans: serde_json::Map::new(),
            signup: signup::SignupPolicy::default(),
            chain_depth: 8,
            chain_events: 1000,
            process_runtime: false,
            retention_daily_records: 5000,
            migrate_at_start: true,
            host_leaving_days: 14,
            domain_proof: shell::DomainProof::Points,
            dns_resolvers: Vec::new(),
        }
    }
}

/// The refusal of a start with `migrate_at_start` off on a database that is behind this build.
fn not_migrated(what: &str) -> Error {
    Error::Invalid(format!(
        "the database is not ready for this build: {what}. Run `ferrum task migrate` with this build and the same environment, \
         or start with FERRUM_MIGRATE_AT_START=true to migrate as the server starts"
    ))
}

/// What booting did to the database (`ferrum task migrate` prints it).
#[derive(Debug, Default, Clone)]
pub struct BootReport {
    /// Versions of the SQL migrations it applied.
    pub migrations: Vec<i64>,
    pub schema: ddl::SyncReport,
    /// A newer build migrated the database and lets this one run on it: this one changed nothing ([`window`]).
    pub guest: Option<window::Recorded>,
}

pub struct Kernel {
    pub db: Db,
    pub booted: BootReport,
    pub registry: Arc<Registry>,
    pub hooks: HookRegistry,
    pub settings: KernelSettings,
    pub mailer: Option<Arc<dyn Mailer>>,
    pub(crate) users: DashMap<(Uuid, Uuid), (Arc<auth::CtxCore>, Instant)>,
    /// Browser sessions checked recently: (tenant, session) → (what a valid one adds, when checked).
    pub(crate) sessions: DashMap<(Uuid, Uuid), (Option<(Uuid, shell::SessionState)>, Instant)>,
    /// Host names looked up recently → where they lead.
    pub(crate) hosts: DashMap<String, (shell::HostRoute, Option<String>, shell::HostShown, Instant, u64)>,
    pub(crate) files: std::sync::OnceLock<Arc<dyn files::FileStore>>,
    /// This kernel, for what must own it ([`Kernel::shared`]).
    me: std::sync::Weak<Kernel>,
    /// The directory workspace, once known (identity.rs).
    pub(crate) directory: std::sync::OnceLock<Uuid>,
    /// The server's VAPID key, once read (webpush.rs).
    pub(crate) vapid: tokio::sync::OnceCell<Arc<webpush::Vapid>>,
    /// Submits, cancels, actions and workflow steps that did not go through, since the process
    /// started: (package, entity, operation, kind) → how many ([`Kernel::failures`]).
    pub(crate) failures: std::sync::Mutex<std::collections::BTreeMap<(String, String, String, &'static str), u64>>,
    /// What service targets take as now when a test pins it (targets.rs).
    pub(crate) clock: std::sync::Mutex<Option<chrono::DateTime<chrono::Utc>>>,
    /// This replica's zone settings (crate::zones), set by the server once checked: work a request
    /// queued in a zone is done in it by name, against these ([`Kernel::set_zones`]).
    pub(crate) zones: std::sync::RwLock<Arc<zones::Zones>>,
    /// The settings as they are now ([`Kernel::live`]): `settings` with those that apply at once changed since the start.
    pub(crate) live: std::sync::RwLock<Arc<KernelSettings>>,
    /// The platform's keys from the vault for what it keys or seals outside it, as this process holds them
    /// (crate::vault::keyed).
    pub(crate) keyed: vault::Ring,
    /// What this process knows of the restore marker (recovery.rs).
    pub(crate) marker: recovery::Marker,
    /// The event dispatcher's and the webhook sender's turns at the pool ([`db::background_connections`]): a claim, an
    /// event or a webhook's secret holds one while it holds a connection, so that their fan-out never takes the pool.
    pub(crate) background: tokio::sync::Semaphore,
    /// The event sinks at work on this replica, and their share of those turns (outbox.rs).
    pub(crate) sinks: outbox::Sinks,
    /// Agents shut out of this kernel as a build without them shuts them out (crate::agent::Kernel::close_agents).
    pub(crate) agents_closed: std::sync::atomic::AtomicBool,
    /// Calls counted and logged through the doors, waiting to be written (crate::api_usage; flushed each minute by
    /// [`Kernel::spawn_usage_flush`]).
    pub(crate) usage: api_usage::Usage,
}

impl Kernel {
    /// Counts an operation on a record that did not go through: `refused` when its own rules said
    /// no (a posting with no account to post to, a stale version), `fault` when something broke.
    /// Who may not do it, or a record that is not there, is not the operation failing.
    pub(crate) fn tally(&self, ctx: &Ctx, entity: &str, operation: &str, e: &Error) {
        let kind = match e {
            Error::NotFound(_) | Error::Forbidden(_) | Error::Unauthorized(_) | Error::TooManyRequests(_) | Error::Wait(..) => return,
            Error::Validation(_) | Error::Invalid(_) | Error::Conflict(_) | Error::Retryable(_) => "refused",
            _ => "fault",
        };
        let package = ctx.schema.entity(entity).map(|e| e.package.clone()).unwrap_or_default();
        if kind == "fault" {
            tracing::warn!(%package, %entity, %operation, "an operation failed: {e}");
        }
        if let Ok(mut f) = self.failures.lock() {
            *f.entry((package, entity.to_string(), operation.to_string(), kind)).or_default() += 1;
        }
    }

    /// The failures [`Self::tally`] counted, in order: (package, entity, operation, kind, count).
    pub fn failures(&self) -> Vec<(String, String, String, &'static str, u64)> {
        self.failures.lock().map(|f| f.iter().map(|((p, e, o, k), n)| (p.clone(), e.clone(), o.clone(), *k, *n)).collect()).unwrap_or_default()
    }

    /// Counts a request for `key` against `max` per fixed `window`, across every replica, and
    /// refuses it past the limit (`message` says why). For apps' public endpoints; keys should
    /// name the app, e.g. `bookings|{tenant}|{ip}`.
    pub async fn rate_limit(&self, key: &str, window: std::time::Duration, max: u32, message: &str) -> Result<()> {
        if self.db.count_hit(key, window).await? > i64::from(max) {
            return Err(Error::TooManyRequests(message.into()));
        }
        Ok(())
    }

    /// Migrates the kernel schema, syncs entity tables for the catalog, and returns a ready kernel.
    pub async fn boot(db: Db, catalog: Catalog, mut hooks: HookRegistry, settings: KernelSettings, mailer: Option<Arc<dyn Mailer>>) -> Result<Arc<Kernel>> {
        // Customer logic's rules run in every workspace's saves, after the apps' own hooks (logic.rs).
        hooks.register("*", Arc::new(logic::TenantRules));
        // Active releases' processes start on, and wait for, the workspace's events (process.rs).
        hooks.add_event_sink(Arc::new(process::Processes));
        hooks.settle().map_err(|problems| Error::Invalid(format!("hooks cannot run as registered: {}", problems.join("; "))))?;
        // Superusers and BYPASSRLS roles ignore row-level security, which would silently remove
        // tenant isolation. Refuse to run that way.
        let (superuser, bypass): (bool, bool) =
            sqlx::query_as("select rolsuper, rolbypassrls from pg_roles where rolname = current_user").fetch_one(&db.pool).await?;
        if superuser || bypass {
            return Err(Error::Invalid(
                "the database role is a superuser or has BYPASSRLS, which bypasses row-level security and with it tenant \
                 isolation; connect as an ordinary role that owns the database (see docs/operations.md)"
                    .into(),
            ));
        }
        let mut booted = BootReport::default();
        // The platform's packages plus those of apps made available on this cluster.
        let combine = |db: &Db| {
            let db = db.clone();
            let own = catalog.packages().cloned().collect::<Vec<_>>();
            async move {
                let (full, skipped) = Registry::combine(&own, Registry::app_packages(&db).await?);
                for (app, why) in skipped {
                    tracing::error!(app = %app, "app left out of the catalog: {why}");
                }
                Ok::<_, Error>(full)
            }
        };
        // The two-version window (window.rs): a database a newer build migrated is first asked whether this build may run on
        // it, as a guest that changes nothing; only a database that is this build's or behind it is migrated or checked.
        let full;
        if settings.migrate_at_start {
            // Held until the schema is synced: two builds of different ages starting together each decide on what the
            // other left, never between its migrating and its recording.
            let mut deciding = window::Deciding::lock(&db).await?;
            let decided = async {
                match deciding.standing(&db).await? {
                    window::Standing::Refused(why) => Err(Error::Invalid(why)),
                    window::Standing::Guest(rec) => {
                        let full = combine(&db).await?;
                        window::admit(&db, &full, rec).await?;
                        booted.guest = Some(rec);
                        Ok(full)
                    }
                    window::Standing::Level => {
                        let before = db.applied_migrations().await?;
                        db.migrate().await?;
                        booted.migrations = db.applied_migrations().await?.into_iter().filter(|v| !before.contains(v)).collect();
                        let full = combine(&db).await?;
                        // Records this build's date and COMPATIBLE_FROM too, even when nothing else changed.
                        booted.schema = ddl::sync(&db, &full, false).await?;
                        if !booted.schema.skipped {
                            tracing::info!(statements = booted.schema.statements, sql = ?booted.schema.sql_files_applied, warnings = booted.schema.warnings.len(), "schema synced");
                        }
                        // What lets a copy of a workspace run as this ordinary role (D7; ddl::copy_ready).
                        for problem in ddl::copy_ready(&db).await? {
                            tracing::warn!("a copy of a workspace could not be made ready here: {problem}");
                        }
                        Ok(full)
                    }
                }
            }
            .await;
            deciding.release().await;
            full = decided?;
        } else {
            // Another step has brought the database here (`ferrum task migrate`): this only checks that it did.
            let mut conn = db.pool.acquire().await?;
            let standing = window::standing_here(&mut conn, &db).await?;
            drop(conn);
            match standing {
                window::Standing::Refused(why) => return Err(Error::Invalid(why)),
                window::Standing::Guest(rec) => {
                    full = combine(&db).await?;
                    window::admit(&db, &full, rec).await?;
                    booted.guest = Some(rec);
                }
                window::Standing::Level => {
                    let pending = db.pending_migrations().await?;
                    if !pending.is_empty() {
                        return Err(not_migrated(&format!(
                            "{} of this build's database migrations are not applied (the first is {})",
                            pending.len(),
                            pending[0]
                        )));
                    }
                    full = combine(&db).await?;
                    if !ddl::is_current(&db, &full).await? {
                        return Err(not_migrated("the schema was last synced for other packages than this build's"));
                    }
                }
            }
        }
        // The vault, when it could not be opened before its tables were there (crate::vault::open).
        vault::finish(&db).await?;
        // The audit trail's months, before anything is served: a server stopped for months, or a database restored from
        // long ago, would otherwise refuse every save until the hourly maintenance made them.
        audit::ensure_months(&db).await?;
        // A partition without its table's policies (made some other way than ferrum_create_partition, by any app) reads as
        // empty to the system, and a dump would leave its rows out without a word: no start while one exists.
        let unguarded: Vec<String> = sqlx::query_scalar("select ferrum_partitions_without_policies()").fetch_all(&db.pool).await?;
        if !unguarded.is_empty() {
            return Err(Error::Invalid(format!(
                "these partitions do not carry their table's row-level security policies, so a dump would leave out their rows: {}. \
                 The app that made them must make its partitions with ferrum_create_partition; give each its table's policies to start",
                unguarded.join(", ")
            )));
        }
        if booted.guest.is_some() || !settings.migrate_at_start {
            ddl::words(&full)?;
        }
        if let Some(rec) = booted.guest {
            tracing::warn!(
                newer = %rec.build,
                this = %window::build_date(),
                "a newer build has migrated the database: this server runs on it as a guest, and leaves the schema, the start-up steps and the newer build's work alone"
            );
        }
        db.ask_moves();
        let registry = Arc::new(Registry::new(&catalog, Arc::new(full), db.clone(), hooks.owned_packages()));
        let live = std::sync::RwLock::new(Arc::new(settings.clone()));
        let background = tokio::sync::Semaphore::new(db::background_connections(db.config.max_connections) as usize);
        let kernel = Arc::new_cyclic(|me| Kernel {
            me: me.clone(),
            db,
            booted,
            registry,
            hooks,
            settings,
            mailer: mailer.map(|m| Arc::new(Unaddressed(m)) as Arc<dyn Mailer>),
            users: DashMap::new(),
            sessions: DashMap::new(),
            hosts: DashMap::new(),
            files: std::sync::OnceLock::new(),
            directory: std::sync::OnceLock::new(),
            vapid: tokio::sync::OnceCell::new(),
            failures: Default::default(),
            clock: Default::default(),
            zones: Default::default(),
            live,
            keyed: vault::Ring::default(),
            marker: Default::default(),
            background,
            sinks: Default::default(),
            agents_closed: Default::default(),
            usage: Default::default(),
        });
        kernel.notice_restore().await?;
        // A package that gained a dependency installs it where the package is (BD-81): by the build that migrated.
        if kernel.settings.migrate_at_start
            && kernel.booted.guest.is_none()
            && let Err(e) = kernel.close_installed_packages().await
        {
            tracing::warn!("installing packages' new dependencies: {e}");
        }
        Ok(kernel)
    }

    /// This kernel, owned: for what must hold it for as long as it lives (a WebDAV file system, which must be
    /// `'static`).
    pub fn shared(&self) -> Arc<Kernel> {
        self.me.upgrade().expect("a kernel is only reached through the Arc it was booted into")
    }

    /// Cache invalidation (metadata, users) — every replica that serves requests needs these, or it
    /// keeps answering from stale permissions and schemas.
    pub fn spawn_listeners(self: &Arc<Self>, shutdown: watch::Receiver<bool>) -> Vec<tokio::task::JoinHandle<()>> {
        vec![self.registry.spawn_listener(shutdown.clone()), self.spawn_user_listener(shutdown)]
    }

    /// Background work: outbox, webhooks, scheduled automations, jobs, maintenance. Safe to run concurrently on many replicas
    /// (no single point of failure); replicas that only serve requests may skip it.
    pub fn spawn_background(self: &Arc<Self>, shutdown: watch::Receiver<bool>) -> Vec<tokio::task::JoinHandle<()>> {
        let maintenance = {
            let k = self.clone();
            let mut shutdown = shutdown.clone();
            tokio::spawn(async move {
                loop {
                    if let Err(e) = crate::sandbox::upkeep(k.maintenance()).await {
                        tracing::warn!("maintenance failed: {e}");
                    }
                    tokio::select! {
                        _ = shutdown.changed() => return,
                        _ = tokio::time::sleep(Duration::from_secs(3600)) => {}
                    }
                }
            })
        };
        vec![
            self.spawn_outbox_dispatcher(shutdown.clone()),
            self.spawn_webhook_sender(shutdown.clone()),
            self.spawn_schedule_scanner(shutdown.clone()),
            self.spawn_job_runner(shutdown.clone()),
            // Apps told, within seconds, that a sign-in to their companion ended (crate::oidc).
            self.spawn_openid_sweep(shutdown),
            maintenance,
        ]
    }

    /// Hourly, on one replica at a time (one that finds another running it leaves it): make the audit trail's next months
    /// ([`audit::ensure_months`]), anchor yesterday's audit trail,
    /// queue retention, close what has expired, purge what is past its time (each purge in batches, [`Db::in_batches`]).
    /// Each step stands alone: one that fails is logged by its name and the next still runs, every hour; the error at
    /// the end names those that failed.
    pub async fn maintenance(&self) -> Result<()> {
        // The try-lock of a transaction kept open (on one connection of the pool, through a pooler too) while the steps
        // run on others, past the 60-second idle limit; it ends with the round, or with this process.
        let mut lock = self.db.pool.begin().await?;
        let mine: bool =
            sqlx::query_scalar("select pg_try_advisory_xact_lock($1) and set_config('idle_in_transaction_session_timeout', '0', true) is not null")
                .bind(MAINTENANCE_LOCK)
                .fetch_one(&mut *lock)
                .await?;
        if !mine {
            return Ok(());
        }
        let failed = self.maintenance_steps().await;
        let _ = lock.rollback().await;
        if failed.is_empty() { Ok(()) } else { Err(Error::Internal(format!("maintenance steps failed: {}", failed.join(", ")))) }
    }

    async fn maintenance_steps(&self) -> Vec<&'static str> {
        let mut failed = Vec::new();
        let mut step = |name: &'static str, done: Result<u64>| {
            done.map_err(|e| {
                tracing::warn!(step = name, "maintenance: {e}");
                failed.push(name);
            })
            .unwrap_or(0)
        };
        let yesterday = chrono::Utc::now().date_naive() - chrono::Duration::days(1);
        step("making the audit trail's next months", audit::ensure_months(&self.db).await);
        step("anchoring yesterday's audit trail", audit::anchor_day(&self.db, yesterday).await.map(|n| n as u64));
        step("queueing retention", self.queue_retention().await.map(|_| 0));
        step("recording usage", self.record_usage().await.map(|_| 0));
        step("closing expired support access", self.expire_support().await);
        step("removing ended role grants", self.expire_roles().await);
        step("ending what lapsed agents left waiting", self.end_lapsed_agents_waiting().await);
        step("expiring and emptying agents' requests", self.agent_requests_upkeep().await);
        step("starting backfills", self.start_backfills().await.map(|n| n as u64));
        step("telling administrators of narrowed field groups", self.tell_of_narrowed_groups().await);
        step("settling message deliveries that stopped mid-call", self.settle_stalled_messages().await);
        step("the vault's upkeep", vault::upkeep(self).await.map(|_| 0));
        step("queueing rescans of stored files", self.queue_rescans().await);
        step("deleting sandboxes past their last day", self.end_sandboxes().await);
        // Once a day (S9-1, decided): what declared reporting lines say and the applied links do not, asked as pending
        // changes; never applied, never at boot (a restore runs it at its end).
        step("ending shares", self.end_shares().await);
        step("turning on history", self.turn_on_histories().await);
        if chrono::Timelike::hour(&chrono::Utc::now()) == 2 {
            step("asking for reporting-line changes", self.repair_reporting_lines().await);
        }
        let purged = step("purging events", self.purge_old_events(self.settings.event_retention_days).await)
            + step("purging operation receipts", self.purge_receipts().await)
            + step("purging the customer door's old handles", self.purge_handles().await)
            + step("the API's calls: written, kept 7 days, bodies 24 hours; deprecated uses told", self.api_upkeep().await)
            + step("blanking the assistant's old tool results", self.purge_tool_results().await)
            + step("purging OAuth codes, tokens and clients", self.oauth_purge().await)
            + step("purging OpenID codes and sign-ins", self.openid_purge().await)
            + step("purging sessions", self.purge_sessions().await)
            + step("purging exports and jobs", self.purge_exports().await)
            + step("purging connection events", self.purge_connection_events().await)
            + step("purging connection logs", self.purge_connections().await)
            + step("purging public file addresses", self.purge_public_files().await)
            + step("purging schedule occurrences", self.prune_occurrences().await)
            + step("purging agents' old days", self.purge_agent_days().await);
        if purged > 0 {
            tracing::info!(purged, "old events purged");
        }
        let digests = step("queueing notification digests", self.send_digests().await.map(|n| n as u64));
        if digests > 0 {
            tracing::info!(digests, "notification digests queued");
        }
        failed
    }

    /// The settings as they are now: those that apply at once (docs/operations.md, "Settings in the database") as the
    /// server last set them, the rest as at the start ([`Kernel::settings`]).
    pub fn live(&self) -> Arc<KernelSettings> {
        self.live.read().unwrap_or_else(|e| e.into_inner()).clone()
    }

    /// The server, when a setting that applies at once changed: `settings` in place of those it had.
    pub fn set_live(&self, settings: KernelSettings) {
        *self.live.write().unwrap_or_else(|e| e.into_inner()) = Arc::new(settings);
    }

    /// Readiness: database reachable and migrations applied.
    pub async fn health(&self) -> Result<()> {
        self.db.ping().await
    }
}
