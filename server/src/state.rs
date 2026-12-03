//! Process-wide state shared by handlers (stored in Loco's `SharedStore`).

use crate::error::ApiError;
use ferrum_kernel::{Db, Error, Kernel};
use loco_rs::app::AppContext;
use serde::Deserialize;
use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::{Duration, Instant};
use tokio::sync::watch;

fn default_packages_dir() -> String {
    "packages".into()
}
fn default_clamav_max_mb() -> u64 {
    25
}

fn default_db_max() -> u32 {
    20
}
fn default_upload_max() -> usize {
    25 * 1024 * 1024
}
fn default_direct_upload_max() -> u64 {
    2 * 1024 * 1024 * 1024
}
/// How far back the database's backups reach unless an operator says otherwise: the Helm chart's own retention, 30 days.
fn default_backup_days() -> u64 {
    30
}

fn default_true() -> bool {
    true
}

fn default_user_requests() -> u32 {
    3000
}
fn default_address_requests() -> u32 {
    6000
}
fn default_proxy_hops() -> usize {
    1
}
fn default_files_dir() -> String {
    "storage".into()
}
fn default_direct_link_seconds() -> u64 {
    60
}

/// The `settings:` section of `config/<env>.yaml`.
#[derive(Debug, Clone, Deserialize)]
pub struct Settings {
    #[serde(default = "default_packages_dir")]
    pub packages_dir: String,
    #[serde(default = "default_db_max")]
    pub db_max_connections: u32,
    /// Required (as `X-Ferrum-Bootstrap-Token`) to create tenants over HTTP. Empty disables the endpoint.
    #[serde(default)]
    pub bootstrap_token: String,
    #[serde(default)]
    pub webhooks_allow_private: bool,
    /// Single sign-on providers may sit on private addresses and speak plain http (an identity
    /// provider inside the operator's network).
    #[serde(default)]
    pub sso_allow_private: bool,
    /// Requests a user (or one of their API keys) may make per minute on each replica; 0: no limit.
    #[serde(default = "default_user_requests")]
    pub user_requests_per_minute: u32,
    /// Requests one client address may make per minute on each replica, counted for requests that
    /// have one (`proxy_hops`); 0: no limit.
    #[serde(default = "default_address_requests")]
    pub address_requests_per_minute: u32,
    /// One workspace's requests that run at once on each replica. The rest wait their turn, and are
    /// refused after five seconds. Unset: half of `db_max_connections`, at least 2. 0: no limit.
    #[serde(default)]
    pub tenant_requests: Option<u32>,
    /// Test-mode sandboxes a workspace's administrator may ask for at a screen, live at once (API-7, A11 2.10); 0 (the
    /// default): none, and the sandbox routes answer 404.
    #[serde(default)]
    pub workspace_sandboxes: u32,
    /// Proxies in front that append to `X-Forwarded-For` (none: 0; the gateway: 1; a CDN or load
    /// balancer before it: 2): whose entry is the client's address, or with none the connection's.
    #[serde(default = "default_proxy_hops")]
    pub proxy_hops: usize,
    /// Run outbox/webhook/maintenance loops in this process.
    #[serde(default = "default_true")]
    pub run_background: bool,
    /// Migrate the database as the server starts (`FERRUM_MIGRATE_AT_START`, default on). Off, it checks that
    /// `ferrum task migrate` has and refuses to start when it has not.
    #[serde(default = "default_true")]
    pub migrate_at_start: bool,
    #[serde(default = "default_upload_max")]
    pub upload_max_bytes: usize,
    /// Largest file the browser may upload straight to S3, or in parts through the server
    /// (`POST /api/files/uploads`). Completing one reads it back once to record its hash.
    #[serde(default = "default_direct_upload_max")]
    pub direct_upload_max_bytes: u64,
    /// Local directory for uploaded files when no S3 bucket is configured: development and tests only (crate::store::decide).
    #[serde(default = "default_files_dir")]
    pub files_dir: String,
    #[serde(default)]
    pub s3_bucket: String,
    #[serde(default)]
    pub s3_region: String,
    /// Endpoint of an S3-compatible store (MinIO, Cloudflare R2, Wasabi, DigitalOcean Spaces,
    /// GCS interoperability...); empty means AWS S3. Credentials come from `AWS_ACCESS_KEY_ID`,
    /// `AWS_SECRET_ACCESS_KEY` and optionally `AWS_SESSION_TOKEN`.
    #[serde(default)]
    pub s3_endpoint: String,
    /// Days a deleted file stays in object storage before it goes: as long as backups reach by default (0: at once, an
    /// installation without backups to restore).
    #[serde(default = "default_backup_days")]
    pub files_delete_after_days: u64,
    /// How many days back the database's backups reach (0: not said), for the doctor.
    #[serde(default = "default_backup_days")]
    pub backup_reach_days: u64,
    /// Downloads answer with a short-lived link signed for the object store (crate::controllers::system).
    #[serde(default)]
    pub files_direct_links: bool,
    /// How long such a link works, in seconds (at most 300).
    #[serde(default = "default_direct_link_seconds")]
    pub files_direct_link_seconds: u64,
    /// A command printing the key of the vault's `kms` slot: a KMS's own tool (`FERRUM_SECRET_KEY_COMMAND`;
    /// crates/kernel/src/kms.rs).
    #[serde(default)]
    pub secret_key_command: String,
    /// The OpenBao or Vault Transit key of the vault's `kms` slot, `https://host:8200/<mount>/<key>`
    /// (`FERRUM_KMS_TRANSIT`).
    #[serde(default)]
    pub kms_transit: String,
    /// The ClamAV daemon uploads pass through, `host:port` (`FERRUM_CLAMAV_ADDR`); empty: none.
    #[serde(default)]
    pub clamav_addr: String,
    /// The scanner's `StreamMaxLength` in MiB (`FERRUM_CLAMAV_MAX_MB`): files past it stay unscanned.
    #[serde(default = "default_clamav_max_mb")]
    pub clamav_max_mb: u64,
    /// When set (or the vault holds one), `/metrics` requires `Authorization: Bearer <token>`; in production, while none
    /// is set, `/metrics` answers nobody.
    #[serde(default)]
    pub metrics_token: String,
    /// `FERRUM_OPERATOR_TOKEN`: the operator's routes (`/api/operator/…`, in a zone with `operator: true`) require it
    /// as `X-Ferrum-Operator-Token` until the vault holds one. Empty: they answer nobody.
    #[serde(default)]
    pub operator_token: String,
    /// Base URL of a Gotenberg-compatible service that lays print formats out as PDFs.
    #[serde(default)]
    pub pdf_url: String,
    #[serde(default)]
    pub apps: AppsSettings,
    /// Shape A of docs/plan/apps-ui.md: the slug of the one workspace every host of this server
    /// serves (a single-workspace install). Empty: a host leads to the workspace it is registered
    /// for, and on other hosts the workspace is chosen at sign-in (shape A′).
    #[serde(default)]
    pub default_workspace: String,
    /// Interfaces of compiled-in apps: a directory holding one directory of built files per app
    /// id (`{ui_dir}/{app}/index.html`), registered as interface releases at boot.
    #[serde(default)]
    pub ui_dir: String,
    /// How long a browser stays signed in (days).
    #[serde(default = "default_session_days")]
    pub session_days: u32,
    /// Where the web app's image offers the shell's and its apps' built interfaces
    /// (`http://web:8080/_releases/`); fetched at start-up and every ten minutes.
    #[serde(default)]
    pub ui_source: String,
    /// The domain isolated apps get origins of their own under, `{app}--{workspace}.{apps_base}`
    /// (docs/plan/apps-ui.md §7.1, shape D): a site apart from the workspaces' hosts (another
    /// registrable domain, or one in the Public Suffix List), its wildcard DNS name and
    /// certificate pointing here. Empty: isolated apps run in sandboxed frames instead.
    #[serde(default)]
    pub apps_base: String,
    /// Shapes B and C (docs/plan/apps-ui.md §7.1): the cluster's base domain. Each workspace is at
    /// `{slug}.{base}`, people sign in once at `accounts.{base}`, and outside callers use
    /// `hooks.{base}`; a host the cluster does not know leads nowhere. Empty: shapes A and A′.
    #[serde(default)]
    pub base_domain: String,
    /// The host where people sign in once, as their Ferrum account (`FERRUM_ACCOUNTS_HOST`), with
    /// or without a base domain: every host of every workspace hands sign-in to it. Empty:
    /// `accounts.{base}` with a base domain, else none (each host signs in on its own).
    #[serde(default)]
    pub accounts_host: String,
    /// The host other services call back (`FERRUM_HOOKS_HOST`): webhooks, connectors' sign-in
    /// returns, files they pull. Empty: `hooks.{base}` with a base domain (pages only; connectors
    /// still use `PUBLIC_URL` there, as before), else `PUBLIC_URL`'s host.
    #[serde(default)]
    pub hooks_host: String,
    /// The passkeys' relying party (`FERRUM_PASSKEY_RP`), a domain: passkeys made on it or on a
    /// host under it are made for it, so they work on every host under it. Empty: each host is
    /// its own relying party. A passkey always keeps the one it was made for.
    #[serde(default)]
    pub passkey_rp: String,
    /// The host every emailed, notified or printed link goes through (`FERRUM_LINK_HOST`):
    /// `https://{it}/go/{workspace}/{s|p}/…` leads on to the workspace's current host. Empty:
    /// links name the workspace's host, as before.
    #[serde(default)]
    pub link_host: String,
    /// This cluster's region (`eu`, `in`…), as the directory names it.
    #[serde(default)]
    pub region: String,
    /// The other regions' accounts hosts, `name=https://accounts.example.eu`, comma-separated:
    /// the sign-in page offers them, and a workspace not found here is looked for there.
    #[serde(default)]
    pub regions: String,
    /// Development only (`FERRUM_DEV_UI`): administrators may point an app's pages at their Vite
    /// server on this machine (`ferrum-app dev --ui`), served behind the real session, bar and
    /// bootstrap, with hot reload. Never on a server people use.
    #[serde(default)]
    pub dev_ui: bool,
    /// The push services notifications are sent to (`FERRUM_PUSH_SERVICES`), comma-separated:
    /// hosts (their subdomains too) or exact origins. Empty: the browsers' own (Chrome, Edge,
    /// Firefox, Safari).
    #[serde(default)]
    pub push_services: String,
    /// Who push services may contact about this server's pushes (`FERRUM_PUSH_CONTACT`, `mailto:`
    /// or `https:`). Empty: the server's address when it is https.
    #[serde(default)]
    pub push_contact: String,
    /// Zones (`FERRUM_ZONES`, docs/operations.md, "Zones"): JSON, zone name → rule. Empty: one
    /// unnamed zone admitting everyone, as before.
    #[serde(default)]
    pub zones: String,
    /// The zone this replica is pinned to (`FERRUM_ZONE`). Empty: decided per request.
    #[serde(default)]
    pub zone: String,
    /// The zone of a request no host or network places (`FERRUM_ZONE_DEFAULT`). Empty: none.
    #[serde(default)]
    pub zone_default: String,
    /// `enforce` (empty) or `report` (`FERRUM_ZONE_MODE`).
    #[serde(default)]
    pub zone_mode: String,
    /// Where every workspace's audit events are sent (`FERRUM_AUDIT_SINK_URL`, docs/operations.md, "Sending the
    /// audit log elsewhere"). Empty: nothing is sent.
    #[serde(default)]
    pub audit_sink_url: String,
    /// The key its batches are signed with (`FERRUM_AUDIT_SINK_SECRET`, else the vault's).
    #[serde(default)]
    pub audit_sink_secret: String,
    /// What the vault gave the start where the environment sets nothing: the object store's keys, the model provider's
    /// key (crate::secrets). Never shown.
    #[serde(skip)]
    pub revealed: crate::secrets::Revealed,
    /// `FERRUM_DATABASE_DIRECT_URL`: PostgreSQL itself, for LISTEN, session locks and migrations, when `DATABASE_URL` is
    /// a pooler in transaction mode. Empty: `DATABASE_URL`.
    #[serde(default)]
    pub database_direct_url: String,
    /// `FERRUM_DATABASE_READ_URL`: a replica reports and exports may read from. Empty: none.
    #[serde(default)]
    pub database_read_url: String,
    /// `FERRUM_DATABASE_DIRECT_HOST`: PostgreSQL itself as `host[:port]`, reached with `DATABASE_URL`'s role, password,
    /// database and TLS options (D7). `database_direct_url`, when set, wins.
    #[serde(default)]
    pub database_direct_host: String,
    /// `FERRUM_DATABASE_READ_HOST`: a read replica as `host[:port]`, as the direct host. `database_read_url` wins.
    #[serde(default)]
    pub database_read_host: String,
    /// The direct and read hosts given in `DATABASE_URL` itself (`ferrum_direct_host`, `ferrum_read_host`), taken out of
    /// it as the configuration loads (`App::load_config`): as trusted as the address.
    #[serde(default)]
    pub database_address: ferrum_kernel::db::AddressHosts,
    /// `FERRUM_DATABASE_READ_MAX_LAG_SECS`: past this replay lag, they read from the primary.
    #[serde(default = "default_read_max_lag")]
    pub database_read_max_lag_secs: u64,
    /// `FERRUM_HOST_LEAVING_DAYS`: how long a released address keeps serving the people already signed in there,
    /// so that what their browsers keep for it can be sent, before it redirects. 0: it redirects at once.
    #[serde(default = "default_host_leaving_days")]
    pub host_leaving_days: u32,
    /// `FERRUM_DOMAIN_PROOF`: `points` or `record` (ferrum_kernel::shell::DomainProof). Empty: `record` with a base domain,
    /// else `points`.
    #[serde(default)]
    pub domain_proof: String,
    /// `FERRUM_DNS_RESOLVERS`: the DNS servers asked for a domain's record, comma-separated. Empty: the system's.
    #[serde(default)]
    pub dns_resolvers: String,
}

fn default_read_max_lag() -> u64 {
    10
}

fn default_session_days() -> u32 {
    14
}

fn default_host_leaving_days() -> u32 {
    14
}

/// Who may upload app bundles (`settings.apps.uploads`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Deserialize, serde::Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Uploads {
    /// Uploads are refused.
    #[default]
    Off,
    /// Sandboxed apps without tables, visible only in the uploading workspace.
    Private,
    /// Any app; it becomes available to every workspace of the cluster.
    Cluster,
}

/// `settings.apps`: app stores, trusted signing keys and uploads (docs/operations.md).
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub struct AppsSettings {
    /// Store base URLs, comma-separated; empty means no store.
    pub registries: String,
    /// Trusted keys, comma-separated `store:<base64>` / `publisher:<base64>`.
    pub trusted_keys: String,
    pub uploads: Uploads,
    /// Accept uploads that no trusted key signed (development).
    pub allow_unsigned_uploads: bool,
}

impl Settings {
    pub fn from_ctx(ctx: &AppContext) -> loco_rs::Result<Settings> {
        let raw = ctx.config.settings.clone().unwrap_or_else(|| serde_json::json!({}));
        serde_json::from_value(raw).map_err(|e| loco_rs::Error::Message(format!("invalid settings: {e}")))
    }
}

/// How many of one workspace's requests run at once on this replica. The rest wait their turn, so a
/// workspace that floods the server holds the database connections its share allows and no more, and
/// everyone else has the others. One that waits past its turn is refused, said in the log with whose it
/// was, and counted.
pub struct Shares {
    each: usize,
    wait: Duration,
    held: std::sync::Mutex<std::collections::HashMap<uuid::Uuid, Arc<tokio::sync::Semaphore>>>,
    pub refused: std::sync::atomic::AtomicU64,
}

/// A request's turn among its workspace's: `Auth` takes it, and the server keeps it until the response is
/// made, so a socket or a stream that goes on afterwards holds none. With it, how long it waited.
#[derive(Clone, Default)]
pub struct Place(Arc<std::sync::OnceLock<(tokio::sync::OwnedSemaphorePermit, Duration)>>);

impl Place {
    pub fn waited(&self) -> Option<Duration> {
        self.0.get().map(|(_, waited)| *waited)
    }
}

impl Shares {
    pub fn new(each: u32, wait: Duration) -> Shares {
        Shares { each: each as usize, wait, held: Default::default(), refused: Default::default() }
    }

    /// Waits for one of `tenant`'s turns and keeps it in `place`.
    pub async fn take(&self, place: &Place, tenant: uuid::Uuid) -> Result<(), Error> {
        if self.each == 0 || place.0.get().is_some() {
            return Ok(());
        }
        let turns = {
            let mut held = self.held.lock().unwrap_or_else(|e| e.into_inner());
            if held.len() > 10_000 {
                held.retain(|_, turns| turns.available_permits() < self.each);
            }
            held.entry(tenant).or_insert_with(|| Arc::new(tokio::sync::Semaphore::new(self.each))).clone()
        };
        let asked = Instant::now();
        match tokio::time::timeout(self.wait, turns.acquire_owned()).await {
            Ok(Ok(turn)) => {
                let _ = place.0.set((turn, asked.elapsed()));
                Ok(())
            }
            _ => {
                self.refused.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                tracing::warn!(%tenant, share = self.each, "a workspace's request waited past its turn and was refused");
                Err(Error::TooManyRequests(format!("this workspace has {} requests running on this server already; try again in a moment", self.each)))
            }
        }
    }
}

/// Fixed-window limiter, its count shared by every replica on the database (`rate_window`) or kept by this replica
/// alone. The replica's own count turns a flood away before it reaches the database, and is bounded whatever callers
/// send (docs/builder/decisions.md BD-86).
pub struct RateLimiter {
    name: &'static str,
    window: Duration,
    /// Changed while the server runs for the per-replica budgets ([`RateLimiter::set_max`]).
    max: AtomicU32,
    counts: std::sync::Mutex<Counts>,
    /// Where the count is shared; without it the limit is the replica's own.
    db: Option<Db>,
}

/// How many keys one generation of a limiter's count holds; past it a new key counts in its network's bucket.
const KEYS: usize = 20_000;
/// How many networks' buckets a generation holds besides; past them every new key counts in one bucket.
const NETS: usize = 5_000;

/// A replica's own count of a limiter's keys (BD-86): this window's generation and the one before, each holding at
/// most [`KEYS`] keys and [`NETS`] networks' buckets. At each window's end the one before is dropped whole and this one
/// takes its place, so no request scans anything and nothing grows with what callers send. A key's own window (a start
/// and a count) moves into this generation when it is next counted, so a window is exactly as long as before.
struct Counts {
    /// When this generation began.
    began: Instant,
    now: HashMap<String, (Instant, u32)>,
    before: HashMap<String, (Instant, u32)>,
    /// Map lookups and inserts made, for the test that each call makes a fixed few.
    #[cfg(test)]
    touched: u64,
}

impl Counts {
    fn new() -> Counts {
        Counts {
            began: Instant::now(),
            now: HashMap::new(),
            before: HashMap::new(),
            #[cfg(test)]
            touched: 0,
        }
    }

    /// One more for `key`, if this generation has room for it within `room` entries (one already counted always has).
    fn count(&mut self, key: &str, room: usize, window: Duration, at: Instant) -> Option<u32> {
        #[cfg(test)]
        {
            self.touched += 1;
        }
        let fresh = |e: &(Instant, u32)| at.duration_since(e.0) < window;
        if let Some(e) = self.now.get_mut(key) {
            if !fresh(e) {
                *e = (at, 0);
            }
            e.1 += 1;
            return Some(e.1);
        }
        if self.now.len() >= room {
            return None;
        }
        #[cfg(test)]
        {
            self.touched += 1;
        }
        let carried = self.before.get(key).filter(|e| fresh(e)).copied().unwrap_or((at, 0));
        let e = self.now.entry(key.to_string()).or_insert(carried);
        e.1 += 1;
        Some(e.1)
    }
}

impl RateLimiter {
    fn with(name: &'static str, window: Duration, max: u32, db: Option<Db>) -> Self {
        RateLimiter { name, window, max: AtomicU32::new(max), counts: std::sync::Mutex::new(Counts::new()), db }
    }

    /// `name` keeps this limiter's counts apart from other limiters'.
    pub fn shared(name: &'static str, window: Duration, max: u32, db: Db) -> Self {
        RateLimiter::with(name, window, max, Some(db))
    }

    /// Counted on this replica only: cheap enough for every request.
    pub fn local_only(name: &'static str, window: Duration, max: u32) -> Self {
        RateLimiter::with(name, window, max, None)
    }

    /// A new budget, from the next request on (a setting changed, or the pool's replicas did).
    pub fn set_max(&self, max: u32) {
        self.max.store(max, Ordering::Relaxed);
    }

    /// The budget as it stands.
    pub fn max(&self) -> u32 {
        self.max.load(Ordering::Relaxed)
    }

    /// The replica's own count of `key` (`local_only` limiters), for a request from network `net`
    /// ([`crate::extract::net`]). `key` is built from `net` and values already checked, never from what the caller sent
    /// as it came (BD-86).
    pub fn check_local(&self, net: &str, key: &str) -> Result<(), Error> {
        let max = self.max();
        if max > 0 && self.local(net, key) > max {
            return Err(Error::TooManyRequests(format!("more than {max} requests a minute; slow down")));
        }
        Ok(())
    }

    /// [`RateLimiter::check_local`], then the count every replica shares, written only for a request this replica
    /// admitted: a refused flood writes nothing.
    pub async fn check(&self, net: &str, key: &str) -> Result<(), Error> {
        let refused = || Err(Error::TooManyRequests("too many requests; slow down".into()));
        let max = self.max();
        if self.local(net, key) > max {
            return refused();
        }
        let Some(db) = &self.db else { return Ok(()) };
        match db.count_hit(&format!("{}|{key}", self.name), self.window).await {
            Ok(n) if n > i64::from(max) => refused(),
            Ok(_) => Ok(()),
            // The replica's own count still applies; a database hiccup must not lock everyone out.
            Err(e) => {
                tracing::warn!("shared rate limit unavailable: {e}");
                Ok(())
            }
        }
    }

    /// [`RateLimiter::check`] for the request's network ([`crate::extract::client_net`]) and `what`, a constant or a value
    /// already checked (a workspace found, a person signed in): counted as `{network}|{what}`.
    pub async fn check_from(&self, headers: &axum::http::HeaderMap, what: &str) -> Result<(), Error> {
        let net = crate::extract::client_net(headers);
        self.check(&net, &format!("{net}|{what}")).await
    }

    #[cfg(test)]
    fn entries(&self) -> usize {
        let c = self.counts.lock().unwrap_or_else(|e| e.into_inner());
        c.now.len() + c.before.len()
    }

    #[cfg(test)]
    fn touched(&self) -> u64 {
        self.counts.lock().unwrap_or_else(|e| e.into_inner()).touched
    }

    /// One more for `key`, or, with the generation full, for its network's bucket, or for the bucket of everyone
    /// past them: a flood of new keys is counted as one caller and never grows the table.
    fn local(&self, net: &str, key: &str) -> u32 {
        let at = Instant::now();
        let mut c = self.counts.lock().unwrap_or_else(|e| e.into_inner());
        let since = at.duration_since(c.began);
        if since >= self.window {
            // ponytail: the generation dropped here is freed by this request, at most KEYS + NETS entries once a window.
            let ended = std::mem::take(&mut c.now);
            c.before = if since >= self.window * 2 { HashMap::new() } else { ended };
            c.began = at;
        }
        let window = self.window;
        if let Some(n) = c.count(key, KEYS, window, at) {
            return n;
        }
        if let Some(n) = c.count(&format!("*{net}"), KEYS + NETS, window, at) {
            return n;
        }
        c.count("*", usize::MAX, window, at).unwrap_or(u32::MAX)
    }
}

#[derive(Clone)]
pub struct AppState {
    pub kernel: Arc<Kernel>,
    pub plugins: Arc<ferrum_plugins::PluginHost>,
    pub live: Arc<crate::live::LiveHub>,
    /// Documents open for live editing on this replica.
    pub docs: Arc<crate::coedit::Docs>,
    pub settings: Settings,
    pub shutdown: Arc<watch::Sender<bool>>,
    pub background: Arc<tokio::sync::Mutex<Vec<tokio::task::JoinHandle<()>>>>,
    /// The keys that sign sessions and API tokens (crate::sessions).
    pub sessions: Arc<crate::sessions::Sessions>,
    pub jwt_expiration: u64,
    /// The platform's own vault handle, as the registry gave it to the server (crate::secrets).
    pub vault: ferrum_kernel::vault::Vault,
    /// Whether the vault was open as the server started: without it, the platform's secrets are the environment's alone.
    pub vault_open: bool,
    pub login_limiter: Arc<RateLimiter>,
    /// Documents a user may email per minute.
    pub mail_limiter: Arc<RateLimiter>,
    /// Requests per minute a client may make to a workspace's public pages and endpoints.
    pub public_limiter: Arc<RateLimiter>,
    /// Requests per minute a user may make (on this replica), whatever the token.
    pub user_limiter: Arc<RateLimiter>,
    pub address_limiter: Arc<RateLimiter>,
    pub shares: Arc<Shares>,
    /// The customer door's budgets and turns (crate::controllers::client_api, A11 2.8).
    pub door: Arc<crate::controllers::client_api::Door>,
    pub apps: Arc<crate::appmgr::AppManager>,
    pub objects: Arc<crate::objects::Objects>,
    /// App pages, interface releases and browser sessions (docs/plan/apps-ui.md).
    pub shell: Arc<crate::shell::Shell>,
    /// The assistant's turns under way on this replica, and the operator's settings for it.
    pub assistant: Arc<crate::assistant::Assistant>,
    /// The zone settings, checked at start (crate::zone).
    pub zones: Arc<ferrum_kernel::zones::Zones>,
    /// The settings while the server runs (docs/operations.md, "Settings in the database"): `settings` is as at the start;
    /// what applies at once is read from here.
    pub live_settings: Arc<crate::settings::Live>,
}

pub fn app_state(ctx: &AppContext) -> Result<AppState, ApiError> {
    ctx.shared_store.get::<AppState>().ok_or_else(|| ApiError(Error::Unavailable("server is still starting".into())))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn a_workspace_waits_for_itself_and_nobody_waits_for_it() {
        let shares = Shares::new(2, Duration::from_millis(200));
        let (a, b) = (uuid::Uuid::now_v7(), uuid::Uuid::now_v7());
        let mut held = vec![Place::default(), Place::default()];
        for place in &held {
            shares.take(place, a).await.unwrap();
        }
        let started = Instant::now();
        assert!(matches!(shares.take(&Place::default(), a).await, Err(Error::TooManyRequests(_))), "a third waits, then is refused");
        assert!(started.elapsed() >= Duration::from_millis(200));
        assert_eq!(shares.refused.load(std::sync::atomic::Ordering::Relaxed), 1, "and counted");
        let started = Instant::now();
        shares.take(&Place::default(), b).await.expect("another workspace does not wait behind it");
        assert!(started.elapsed() < Duration::from_millis(50));
        let one = held.pop().unwrap();
        let give_back = async {
            tokio::time::sleep(Duration::from_millis(50)).await;
            drop(one);
        };
        let next = Place::default();
        let (taken, ()) = tokio::join!(shares.take(&next, a), give_back);
        assert!(taken.is_ok(), "a turn given back lets the next one in");
        assert!(next.waited().is_some_and(|w| w >= Duration::from_millis(40)), "and it says how long it waited: {:?}", next.waited());
        let twice = Place::default();
        shares.take(&twice, b).await.unwrap();
        shares.take(&twice, b).await.unwrap();
        let other = Place::default();
        shares.take(&other, b).await.expect("a request takes one turn, however often it asks");
        let off = Shares::new(0, Duration::from_millis(10));
        let kept: Vec<Place> = (0..100).map(|_| Place::default()).collect();
        for place in &kept {
            off.take(place, a).await.expect("0 is no limit");
        }
    }

    #[test]
    fn a_flood_of_new_keys_keeps_the_limiter_bounded_and_constant_time() {
        // A million keys made up by one network, as fast as they come: the count holds at most two generations of 20,000
        // keys, 5,000 networks' buckets and one for everyone past them, and no call touches more than a fixed few entries.
        let l = RateLimiter::local_only("public", Duration::from_secs(60), 300);
        for i in 0..1_000_000u32 {
            let before = l.touched();
            let _ = l.check_local("203.0.113.0/24", &format!("203.0.113.0/24|{i}"));
            assert!(l.touched() - before <= 6, "call {i} touched {} entries", l.touched() - before);
            assert!(l.entries() <= 50_002, "{} entries after {i} keys", l.entries());
        }
        // Counted as one caller: the flooding network's next new key shares its refused bucket; another network's is its own.
        assert!(l.check_local("203.0.113.0/24", "203.0.113.0/24|one-more").is_err());
        assert!(l.check_local("198.51.100.0/24", "198.51.100.0/24|first").is_ok());
    }

    #[test]
    fn legitimate_limits_are_unchanged() {
        // A key's window is its own: counted late in one generation, it keeps its count into the next until it ends.
        let l = RateLimiter::local_only("user", Duration::from_secs(3), 2);
        std::thread::sleep(Duration::from_millis(1800));
        assert!(l.check_local("local", "t|k").is_ok(), "its window starts here");
        std::thread::sleep(Duration::from_millis(1500));
        assert!(l.check_local("local", "t|k").is_ok(), "its second, in a new generation, within its own window");
        assert!(l.check_local("local", "t|k").is_err(), "its third within its own window is refused");
        std::thread::sleep(Duration::from_millis(1800));
        assert!(l.check_local("local", "t|k").is_ok(), "its window ended: a new one");
    }

    #[test]
    fn a_users_budget_is_counted_per_window() {
        let l = RateLimiter::local_only("user", Duration::from_secs(60), 3);
        for _ in 0..3 {
            assert!(l.check_local("local", "t|alice").is_ok());
        }
        assert!(matches!(l.check_local("local", "t|alice"), Err(Error::TooManyRequests(_))));
        assert!(l.check_local("local", "t|bob").is_ok(), "per user");
        let off = RateLimiter::local_only("user", Duration::from_secs(60), 0);
        assert!((0..10_000).all(|_| off.check_local("local", "t|alice").is_ok()), "0 turns it off");
        let short = RateLimiter::local_only("user", Duration::from_millis(30), 1);
        assert!(short.check_local("local", "k").is_ok() && short.check_local("local", "k").is_err());
        std::thread::sleep(Duration::from_millis(40));
        assert!(short.check_local("local", "k").is_ok(), "a new window");
    }
}
