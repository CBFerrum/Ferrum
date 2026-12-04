//! The customer door over HTTP (gapclose/design/A11-app-apis.md 2.4, 2.6.2, 2.8, 2.14.7, 2.14.10; API-4):
//! `/api/pk/{publishable key}/…`, what a customer-facing app's browser or mobile app calls. In front of
//! `Kernel::customer_door` it does what is HTTP's: the key's shape and fetch metadata, the key from the replica's cache
//! (an unknown key only within its network's budget), the caller's address (a renderer's named visitor only with the
//! key's renderer secret, R20), the (key, network) count, CORS by the key's origins only and never a cookie (R10), the
//! body's bounds and pace, the turns that keep strangers off staff's connections (R19), and the answer's headers.

use crate::error::{ApiError, ApiResult};
use crate::state::{AppState, RateLimiter, app_state};
use axum::Json;
use axum::body::Body;
use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, HeaderValue, Method, StatusCode, header};
use axum::response::{IntoResponse, Response};
use ferrum_kernel::Error;
use ferrum_kernel::door::{DoorRequest, PublishableKey, key_shaped};
use loco_rs::app::AppContext;
use loco_rs::controller::Routes;
use serde_json::{Value, json};
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::sync::{OwnedSemaphorePermit, Semaphore};
use uuid::Uuid;

/// The envelope versions served (A11 2.10): one, until a second exists.
pub const API_VERSIONS: &[&str] = &["2026-12-01"];
/// The door's largest body (A11 2.8 "Bounds").
const MAX_BODY: usize = 64 * 1024;
/// Body bytes in flight, per workspace and for the replica (A11 2.8 "Budgets").
const WORKSPACE_BODY_BYTES: usize = 1024 * 1024;
const REPLICA_BODY_BYTES: usize = 8 * 1024 * 1024;
/// Bodies one network sends at once, per replica.
const NETWORK_BODIES: usize = 2;
/// A body is read within this long, at no less than [`MIN_PACE`] bytes a second once begun.
const BODY_SECS: u64 = 10;
const MIN_PACE: usize = 8 * 1024;
/// How long a workspace's door turn is waited for.
const TURN_WAIT: Duration = Duration::from_secs(2);
/// How long a network's next request waits for its one turn (review M6): a shared address queues, briefly.
const NETWORK_WAIT: Duration = Duration::from_secs(1);
/// How long the replica remembers a key, found or not.
const KEY_TTL: Duration = Duration::from_secs(30);
/// Keys the replica remembers at most; past it the cache starts again (a flood of unknown keys cannot grow it).
const KEYS_KEPT: usize = 10_000;

/// What the replica keeps for the door (A11 2.8, 2.11): every count on RL-1's bounded counter, every turn a semaphore.
pub struct Door {
    /// 20 lookups a minute of a key the replica has not seen, per network (before any read).
    unknown: RateLimiter,
    /// Calls per (key, network), the replica's share; the exact count is `rate_window`'s.
    per_key: RateLimiter,
    keys: Mutex<HashMap<String, (Instant, Option<PublishableKey>)>>,
    /// All workspaces' doors together: a quarter of the replica's database connections.
    replica: Arc<Semaphore>,
    /// One workspace's door: half its requests' share, apart from its staff's turns.
    each: usize,
    /// Per workspace: its pool, its two anonymous-read turns, and its visitors' changes' turns (review M6).
    workspaces: Mutex<HashMap<Uuid, Pools>>,
    /// One turn at a time per (workspace, network), waited for briefly.
    networks: Mutex<HashMap<(Uuid, String), Arc<Semaphore>>>,
    /// Body bytes in flight per workspace, per network bodies, and the replica's.
    bodies: Arc<Mutex<Bodies>>,
    /// Requests shed, by bound (`ferrum_api_door_shed_total{bound}`).
    pub shed: Mutex<HashMap<&'static str, u64>>,
    /// Visitors' cacheable answers (API-6, R17).
    pub cache: crate::api_cache::MicroCache,
}

#[derive(Clone)]
struct Pools {
    pool: Arc<Semaphore>,
    reads: Arc<Semaphore>,
    posts: Arc<Semaphore>,
}

/// Which of a workspace's door turns a request takes beside its pool (A11 2.11, review M6).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Lane {
    /// A visitor's uncached read (`GET`): the workspace's two anonymous-read turns.
    Read,
    /// A visitor's `POST` (a change, or a query no cache answers): turns of their own, so reads cannot hold them.
    Post,
    /// A signed-in customer: the pool alone.
    Customer,
}

#[derive(Default)]
struct Bodies {
    workspace: HashMap<Uuid, usize>,
    network: HashMap<String, usize>,
    replica: usize,
}

impl Door {
    pub fn new(db_max_connections: u32, tenant_requests: u32) -> Door {
        Door {
            unknown: RateLimiter::local_only("door-unknown", Duration::from_secs(60), 20),
            per_key: RateLimiter::local_only("door-key", Duration::from_secs(60), 3000),
            keys: Mutex::new(HashMap::new()),
            replica: Arc::new(Semaphore::new((db_max_connections / 4).max(1) as usize)),
            // Never more than half of all doors' turns: one workspace's flood leaves the others theirs (A11 2.8).
            each: ((tenant_requests / 2).max(2)).min((db_max_connections / 8).max(1)) as usize,
            workspaces: Mutex::new(HashMap::new()),
            networks: Mutex::new(HashMap::new()),
            bodies: Arc::new(Mutex::new(Bodies::default())),
            shed: Mutex::new(HashMap::new()),
            cache: Default::default(),
        }
    }

    /// Turns one workspace's door has (half its requests' share).
    pub fn workspace_turns(&self) -> usize {
        self.each
    }

    /// Turns all workspaces' doors have together on this replica (a quarter of its database connections).
    pub fn replica_turns(&self) -> usize {
        self.replica.available_permits()
    }

    fn shed(&self, bound: &'static str) {
        *self.shed.lock().unwrap_or_else(|e| e.into_inner()).entry(bound).or_default() += 1;
    }

    /// The workspace's door pool, its two anonymous-read turns and its visitors' changes' turns (a quarter of the pool,
    /// at least two).
    fn pools(&self, tenant: Uuid) -> Pools {
        let mut w = self.workspaces.lock().unwrap_or_else(|e| e.into_inner());
        if w.len() > 10_000 {
            w.retain(|_, p| p.pool.available_permits() < self.each);
        }
        w.entry(tenant)
            .or_insert_with(|| Pools {
                pool: Arc::new(Semaphore::new(self.each)),
                reads: Arc::new(Semaphore::new(2)),
                posts: Arc::new(Semaphore::new((self.each / 4).max(2))),
            })
            .clone()
    }

    /// The one turn of (workspace, network).
    fn network(&self, tenant: Uuid, net: &str) -> Arc<Semaphore> {
        let mut n = self.networks.lock().unwrap_or_else(|e| e.into_inner());
        if n.len() > 10_000 {
            // Held or waited for: a permit or a waiter keeps another reference.
            n.retain(|_, s| Arc::strong_count(s) > 1);
        }
        n.entry((tenant, net.to_string())).or_insert_with(|| Arc::new(Semaphore::new(1))).clone()
    }
}

/// The turns a request holds while it works, given back when it is answered.
pub struct Turns {
    _replica: OwnedSemaphorePermit,
    _network: OwnedSemaphorePermit,
    _pool: OwnedSemaphorePermit,
    _lane: Option<OwnedSemaphorePermit>,
}

/// Body bytes held while a body is read and worked on.
pub struct BodyHold {
    bodies: Arc<Mutex<Bodies>>,
    tenant: Uuid,
    net: String,
    bytes: usize,
}

impl BodyHold {
    /// Holds `n` more bytes of the workspace's and the replica's in flight: 429 past the workspace's, 503 past the
    /// replica's (the hold keeps what it had; it is released when the refusal drops it).
    fn reserve(&mut self, st: &AppState, n: usize) -> ApiResult<()> {
        let mut b = self.bodies.lock().unwrap_or_else(|e| e.into_inner());
        if b.workspace.get(&self.tenant).copied().unwrap_or(0) + n > WORKSPACE_BODY_BYTES {
            drop(b);
            st.door.shed("bodies");
            return Err(refused("busy", 429, "too many requests in flight here; try again in a moment"));
        }
        if b.replica + n > REPLICA_BODY_BYTES {
            drop(b);
            st.door.shed("replica_bodies");
            return Err(ApiError(Error::Unavailable("this server is busy; try again in a moment".into())));
        }
        b.replica += n;
        *b.workspace.entry(self.tenant).or_default() += n;
        self.bytes += n;
        Ok(())
    }
}

impl Drop for BodyHold {
    fn drop(&mut self) {
        let mut b = self.bodies.lock().unwrap_or_else(|e| e.into_inner());
        b.replica = b.replica.saturating_sub(self.bytes);
        if let Some(w) = b.workspace.get_mut(&self.tenant) {
            *w = w.saturating_sub(self.bytes);
        }
        if let Some(n) = b.network.get_mut(&self.net) {
            *n = n.saturating_sub(1);
        }
    }
}

fn refused(code: &'static str, status: u16, message: impl Into<String>) -> ApiError {
    ApiError(Error::Refused { code, status, message: message.into(), pointer: None })
}

fn not_found() -> ApiError {
    refused("not_found", 404, "there is no such key here")
}

/// The key from the replica's cache; an unknown one is looked up only within its network's budget (A11 2.14.10 step 2).
async fn key_of(st: &AppState, door: &Door, value: &str, net: &str) -> ApiResult<PublishableKey> {
    if !key_shaped(value) {
        return Err(not_found());
    }
    // The guard is dropped before any await (a held std guard makes every route's future not Send).
    let cached = door.keys.lock().unwrap_or_else(|e| e.into_inner()).get(value).cloned();
    if let Some((at, kept)) = cached
        && at.elapsed() < KEY_TTL
    {
        match kept {
            None => return Err(not_found()),
            // Kept only while the workspace's schema version is the one it was read at (review L2): revoking or changing a
            // key bumps it, so every route sees that at its next request, not only `invoke`.
            Some(k) if st.kernel.registry.schema(k.tenant_id).await?.version == k.meta_version => return Ok(k),
            Some(_) => {}
        }
    }
    if door.unknown.check_local(net, &format!("{net}|unknown")).is_err() {
        door.shed("unknown_keys");
        return Err(not_found());
    }
    let found = st.kernel.publishable_key(value).await?;
    let mut keys = door.keys.lock().unwrap_or_else(|e| e.into_inner());
    if keys.len() >= KEYS_KEPT {
        keys.clear();
    }
    keys.insert(value.to_string(), (Instant::now(), found.clone()));
    found.ok_or_else(not_found)
}

/// The caller's address (A11 2.14.7 `address`, R20): a renderer's named visitor only with the key's renderer secret
/// (or the one it replaced, within its overlap), from its trusted networks when it has them; otherwise the peer.
pub fn address(headers: &HeaderMap, key: &PublishableKey) -> String {
    let peer = crate::extract::client_ip(headers);
    let Some(secret) = headers.get("ferrum-renderer").and_then(|v| v.to_str().ok()) else { return peer };
    let digest = <sha2::Sha256 as sha2::Digest>::digest(secret.as_bytes()).to_vec();
    let current = key.renderer_hash.as_deref() == Some(digest.as_slice());
    let old = key.renderer_old_hash.as_deref() == Some(digest.as_slice()) && key.renderer_old_until.is_some_and(|u| chrono::Utc::now() < u);
    let trusted = key.trusted_networks.as_ref().is_none_or(|nets| {
        peer.parse::<std::net::IpAddr>().is_ok_and(|ip| nets.iter().filter_map(|n| ferrum_kernel::zones::Net::parse(n)).any(|n| n.contains(ip)))
    });
    let named = headers.get("ferrum-client-address").and_then(|v| v.to_str().ok()).and_then(|v| v.trim().parse::<std::net::IpAddr>().ok());
    match named {
        Some(ip) if (current || old) && trusted => ip.to_canonical().to_string(),
        _ => peer,
    }
}

/// CORS (A11 2.14.7, R10): headers for an origin on the key's list; a preflight from one; `None` for no origin. An origin
/// not on the key, a page on another site and a renderer header from a browser are refused before any work.
fn cors(headers: &HeaderMap, method: &Method, key: &PublishableKey) -> Result<Option<String>, ApiError> {
    if headers.get("sec-fetch-mode").is_some_and(|m| m.as_bytes() != b"cors") {
        return Err(refused("origin", 403, "a page on another site cannot call this key"));
    }
    let origin = headers.get(header::ORIGIN).and_then(|v| v.to_str().ok()).map(str::to_string);
    if headers.contains_key("ferrum-renderer") && (origin.is_some() || headers.keys().any(|k| k.as_str().starts_with("sec-fetch-"))) {
        return Err(refused("origin", 403, "a browser is not a renderer"));
    }
    match origin {
        Some(o) if key.origins.iter().any(|k| k == &o) => Ok(Some(o)),
        Some(_) => Err(refused("origin", 403, "this key does not answer that origin")),
        None if method == Method::OPTIONS => Err(refused("origin", 403, "a preflight names its origin")),
        None => Ok(None),
    }
}

/// What a door route answers, its refusals included, with CORS for the key's origin (review L10).
fn answered(origin: Option<String>, r: ApiResult<Response>) -> ApiResult<Response> {
    Ok(with_cors(r.unwrap_or_else(IntoResponse::into_response), origin.as_deref()))
}

fn with_cors(mut res: Response, origin: Option<&str>) -> Response {
    let h = res.headers_mut();
    // Never a cookie, either way (R10).
    h.remove(header::SET_COOKIE);
    if let Some(o) = origin.and_then(|o| HeaderValue::from_str(o).ok()) {
        h.insert(header::ACCESS_CONTROL_ALLOW_ORIGIN, o);
        h.append(header::VARY, HeaderValue::from_static("Origin"));
        h.insert(header::ACCESS_CONTROL_EXPOSE_HEADERS, HeaderValue::from_static("etag, retry-after, deprecation, sunset, x-request-id, ferrum-version"));
    }
    res
}

/// A preflight from one of the key's origins: 204 with what the door takes; anything else 403 with no CORS header.
async fn preflight(State(app): State<AppContext>, Path(path): Path<Vec<(String, String)>>, headers: HeaderMap) -> ApiResult<Response> {
    let st = app_state(&app)?;
    let value = path.iter().find(|(k, _)| k == "key").map(|(_, v)| v.clone()).unwrap_or_default();
    let net = crate::extract::client_net(&headers);
    let key = key_of(&st, &st.door, &value, &net).await?;
    let origin = cors(&headers, &Method::OPTIONS, &key)?;
    let mut res = StatusCode::NO_CONTENT.into_response();
    let h = res.headers_mut();
    if let Some(o) = origin.as_deref().and_then(|o| HeaderValue::from_str(o).ok()) {
        h.insert(header::ACCESS_CONTROL_ALLOW_ORIGIN, o);
        h.insert(header::VARY, HeaderValue::from_static("Origin"));
        h.insert(header::ACCESS_CONTROL_ALLOW_METHODS, HeaderValue::from_static("GET, POST"));
        h.insert(
            header::ACCESS_CONTROL_ALLOW_HEADERS,
            HeaderValue::from_static("authorization, content-type, idempotency-key, ferrum-handle, ferrum-guard, ferrum-version"),
        );
        h.insert(header::ACCESS_CONTROL_MAX_AGE, HeaderValue::from_static("600"));
    }
    Ok(res)
}

/// What the door knows of a request before its turn: the key, the address and its network, the CORS origin.
struct Front {
    key: PublishableKey,
    ip: String,
    net: String,
    origin: Option<String>,
    version: &'static str,
}

/// Steps 1-4 of A11 2.14.10, all in memory but a key the replica has not seen.
async fn front(st: &AppState, value: &str, method: &Method, headers: &HeaderMap) -> ApiResult<Front> {
    let peer_net = crate::extract::client_net(headers);
    let key = key_of(st, &st.door, value, &peer_net).await?;
    if !st.shell.answers_for(headers, key.tenant_id).await? {
        return Err(not_found());
    }
    let origin = cors(headers, method, &key)?;
    let ip = address(headers, &key);
    let net = crate::extract::net(&ip);
    if st.door.per_key.check_local(&net, &format!("{}|{net}", key.id)).is_err() {
        st.door.shed("key_network");
        return Err(ApiError(Error::TooManyRequests("too many calls from here; slow down".into())));
    }
    let version = envelope_version(headers)?;
    Ok(Front { key, ip, net, origin, version })
}

/// The envelope version a request asks for (`Ferrum-Version`; none: the newest), on both doors (A11 2.10): an unknown one
/// is 400 `api_version` naming those served.
pub fn envelope_version(headers: &HeaderMap) -> ApiResult<&'static str> {
    match headers.get("ferrum-version").and_then(|v| v.to_str().ok()) {
        None => Ok(API_VERSIONS[0]),
        Some(v) => {
            API_VERSIONS.iter().find(|s| **s == v).copied().ok_or_else(|| refused("api_version", 400, format!("versions served: {}", API_VERSIONS.join(", "))))
        }
    }
}

/// An app's title and version as its manifest names them (the per-app document's `info`), or its id.
pub(crate) async fn app_named(st: &AppState, tenant: Uuid, app: &str) -> (String, String) {
    let apps = st.apps.shell_apps(tenant).await.unwrap_or_default();
    apps.into_iter().find(|a| a.id == app).map_or_else(|| (app.to_string(), "0.0.0".to_string()), |a| (a.manifest.name.clone(), a.version.clone()))
}

/// `GET /api/pk/{key}/openapi.json?app={app}` (A11 2.4): the app's operations a visitor (with a customer token: the
/// customer) may call through this key, cut as the door cuts them.
async fn document(
    State(app): State<AppContext>,
    Path(value): Path<String>,
    Query(q): Query<HashMap<String, String>>,
    headers: HeaderMap,
) -> ApiResult<Response> {
    let st = app_state(&app)?;
    let f = front(&st, &value, &Method::GET, &headers).await?;
    let origin = f.origin.clone();
    answered(
        origin,
        async {
            let id = q.get("app").cloned().ok_or_else(|| ApiError(Error::field("app", "the app whose operations to describe")))?;
            if f.key.apps.as_ref().is_some_and(|apps| !apps.contains(&id)) {
                return Err(refused("not_found", 404, format!("there is no app {id} here")));
            }
            let customer = customer_of(&st, &headers, &f.key).await?;
            let audience = if customer.is_some() { ferrum_meta::api::Audience::Customer } else { ferrum_meta::api::Audience::Anyone };
            let ctx = ferrum_kernel::Ctx::system(f.key.tenant_id, st.kernel.registry.schema(f.key.tenant_id).await?);
            let host = headers.get(header::HOST).and_then(|v| v.to_str().ok()).unwrap_or_default();
            let (title, version) = app_named(&st, f.key.tenant_id, &id).await;
            let doc = crate::openapi::app_spec(&st.kernel, &ctx, &id, &title, &version, audience, &format!("https://{host}/api/pk/{}", f.key.key))
                .await
                .map_err(|_| refused("not_found", 404, format!("there is no app {id} here")))?;
            Ok::<_, ApiError>(Json(doc).into_response())
        }
        .await,
    )
}

/// The signed-in customer of the request (A11 2.7 "Tokens"), or none for a visitor: a customer access token of this key's
/// (`validate_customer`: never a staff token, a cookie or another key's), its session read on every request. A credential
/// this door does not take is 401, never read as another.
pub(crate) async fn customer_of(st: &AppState, headers: &HeaderMap, key: &PublishableKey) -> ApiResult<Option<ferrum_kernel::Ctx>> {
    let Some(auth) = headers.get(header::AUTHORIZATION).and_then(|v| v.to_str().ok()) else { return Ok(None) };
    let unauthorized = || ApiError(Error::Unauthorized("sign in again".into()));
    let token = auth.strip_prefix("Bearer ").ok_or_else(unauthorized)?;
    let claims = st.sessions.validate_customer(token).await.ok_or_else(unauthorized)?;
    let text = |k: &str| claims.claims.get(k).and_then(Value::as_str).map(str::to_string);
    let user: Uuid = claims.pid.parse().map_err(|_| unauthorized())?;
    let tenant: Uuid = text("tenant").and_then(|t| t.parse().ok()).ok_or_else(unauthorized)?;
    let sid: Uuid = text("csid").and_then(|t| t.parse().ok()).ok_or_else(unauthorized)?;
    let tv = claims.claims.get("tv").and_then(Value::as_i64).ok_or_else(unauthorized)? as i32;
    // Its own key's door only (R12).
    if text("client_id").as_deref() != Some(key.key.as_str()) || tenant != key.tenant_id {
        return Err(unauthorized());
    }
    st.kernel.customer_session_holds(key, user, sid, tv).await?;
    let ctx = st.kernel.customer_ctx(tenant, user, Some(tv), format!("door-{sid}"), None).await?;
    Ok(Some(ctx))
}

/// The session `csid` of the request's customer token (for sign-out), after [`customer_of`] admitted it.
fn session_of_token(st: &AppState, headers: &HeaderMap) -> Option<Uuid> {
    let token = headers.get(header::AUTHORIZATION)?.to_str().ok()?.strip_prefix("Bearer ")?;
    let _ = st;
    let body = token.split('.').nth(1)?;
    let raw = base64::Engine::decode(&base64::engine::general_purpose::URL_SAFE_NO_PAD, body).ok()?;
    serde_json::from_slice::<Value>(&raw).ok()?.get("csid")?.as_str()?.parse().ok()
}

/// A customer's access token for session `s` of key `key` (A11 2.14.8): 600 seconds, `aud: "customer"`.
pub fn customer_token(st: &AppState, key: &PublishableKey, s: &ferrum_kernel::customer::CustomerSession) -> ApiResult<String> {
    let mut claims = serde_json::Map::new();
    claims.insert("tenant".into(), json!(key.tenant_id));
    claims.insert("tv".into(), json!(s.token_version));
    claims.insert(crate::sessions::AUDIENCE.into(), json!("customer"));
    claims.insert("client_id".into(), json!(key.key));
    claims.insert("csid".into(), json!(s.session));
    Ok(st.sessions.sign(600, s.user.to_string(), claims)?)
}

/// The token answer (A11 2.7 step 5), never cached.
fn tokens(st: &AppState, key: &PublishableKey, s: &ferrum_kernel::customer::CustomerSession, email: &str, name: &str) -> ApiResult<Response> {
    let access = customer_token(st, key, s)?;
    let mut res = Json(json!({"access_token": access, "token_type": "Bearer", "expires_in": 600, "refresh_token": s.refresh_token, "customer": {"email": email, "name": name}}))
        .into_response();
    res.headers_mut().insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    Ok(res)
}

/// One answer for every failure of a code or a token (A11 2.7): 400 `invalid_grant`.
fn invalid_grant() -> ApiError {
    refused("invalid_grant", 400, "that code is wrong or has expired; ask for a new one")
}

#[derive(serde::Deserialize)]
struct TokenForm {
    grant_type: String,
    code: Option<String>,
    redirect_uri: Option<String>,
    code_verifier: Option<String>,
    refresh_token: Option<String>,
}

/// `POST /api/pk/{key}/token` (form): a hosted sign-in's code, or a refresh token, of this key only (R12).
async fn token(State(app): State<AppContext>, Path(value): Path<String>, headers: HeaderMap, axum::Form(form): axum::Form<TokenForm>) -> ApiResult<Response> {
    let st = app_state(&app)?;
    let f = front(&st, &value, &Method::POST, &headers).await?;
    let origin = f.origin.clone();
    // Its refusals too carry CORS, so the page can read them (review L10).
    answered(
        origin,
        async {
            st.login_limiter.check(&f.net, &format!("{}|pk-token", f.net)).await?;
            let ua = headers.get(header::USER_AGENT).and_then(|v| v.to_str().ok()).unwrap_or_default();
            let session = match form.grant_type.as_str() {
                "authorization_code" => {
                    let (Some(code), Some(redirect), Some(verifier)) = (form.code.as_deref(), form.redirect_uri.as_deref(), form.code_verifier.as_deref())
                    else {
                        return Err(invalid_grant());
                    };
                    let (user, _) = st.kernel.redeem_customer_code(&f.key, code, redirect, verifier).await.map_err(|_| invalid_grant())?;
                    let session = st.kernel.open_customer_session(&f.key, user, ua, &f.ip).await?;
                    st.kernel.customer_code_opened(code, session.session).await?;
                    session
                }
                "refresh_token" => st.kernel.customer_refresh(&f.key, form.refresh_token.as_deref().unwrap_or_default()).await.map_err(|_| invalid_grant())?,
                _ => return Err(refused("unsupported_grant_type", 400, "authorization_code or refresh_token")),
            };
            let me = st.kernel.customer_ctx(f.key.tenant_id, session.user, None, "door".into(), None).await?;
            tokens(&st, &f.key, &session, &me.email, &me.full_name)
        }
        .await,
    )
}

#[derive(serde::Deserialize)]
struct CodeAsk {
    email: String,
    name: Option<String>,
}

/// `POST /api/pk/{key}/customer/code {email, name?}` with `Ferrum-Guard` (A11 2.7 "Headless sign-in by code"): a portal
/// person is sent the sign-in code, anyone else nothing; always `{sent: true}` after at least 600 ms.
async fn customer_code(State(app): State<AppContext>, Path(value): Path<String>, headers: HeaderMap, Json(ask): Json<CodeAsk>) -> ApiResult<Response> {
    let started = Instant::now();
    let st = app_state(&app)?;
    let f = front(&st, &value, &Method::POST, &headers).await?;
    let origin = f.origin.clone();
    // Its refusals too carry CORS, so the page can read them (review L10).
    answered(
        origin,
        async {
            let (token, nonce) = headers
                .get("ferrum-guard")
                .and_then(|v| v.to_str().ok())
                .and_then(|v| v.rsplit_once(':'))
                .ok_or_else(|| refused("guard", 422, "solve the page's challenge and send it with Ferrum-Guard"))?;
            let email = crate::extract::named_address(&ask.email);
            let s = ferrum_kernel::guard::Submission { token, nonce, honeypot: None, client_ip: &f.ip, address: Some(&email) };
            st.kernel.guard_check(f.key.tenant_id, "customer.code", &s).await?;
            if !email.is_empty() {
                let slug = st.shell.workspace(f.key.tenant_id).await?.slug.clone();
                // Whatever happened (an unknown address, a member, a limit): the same answer, in the same time. With a name and a
                // portal role open to public sign-up, a new address is sent the sign-up code (a portal person their sign-in code,
                // anyone else nothing: `request_portal_signup`'s own rule); without, a portal person their sign-in code.
                let name = ask.name.as_deref().map(str::trim).filter(|n| !n.is_empty());
                match (name, st.kernel.door_signup_role(f.key.tenant_id).await.ok().flatten()) {
                    (Some(name), Some(role)) => {
                        let req = ferrum_kernel::portal_signup::SignupRequest {
                            tenant: slug,
                            role,
                            name: name.to_string(),
                            email: email.clone(),
                            passes: Default::default(),
                        };
                        let _ = st.kernel.request_portal_signup(&req, &f.net).await;
                    }
                    _ => {
                        let _ = st.kernel.send_sign_in_code_guarded(&slug, &email, true).await;
                    }
                }
            }
            if let Some(left) = Duration::from_millis(600).checked_sub(started.elapsed()) {
                tokio::time::sleep(left).await;
            }
            Ok::<_, ApiError>(Json(json!({"sent": true})).into_response())
        }
        .await,
    )
}

#[derive(serde::Deserialize)]
struct CodeAnswer {
    email: String,
    code: String,
}

/// `POST /api/pk/{key}/customer/token {email, code}`: a portal person's code sign-in, as tokens; every failure one answer.
async fn customer_token_route(State(app): State<AppContext>, Path(value): Path<String>, headers: HeaderMap, Json(a): Json<CodeAnswer>) -> ApiResult<Response> {
    let st = app_state(&app)?;
    let f = front(&st, &value, &Method::POST, &headers).await?;
    let origin = f.origin.clone();
    // Its refusals too carry CORS, so the page can read them (review L10).
    answered(
        origin,
        async {
            st.login_limiter.check(&f.net, &format!("{}|pk-code", f.net)).await?;
            let slug = st.shell.workspace(f.key.tenant_id).await?.slug.clone();
            let signed = st.kernel.sign_in_with_code(&slug, &crate::extract::named_address(&a.email), &a.code).await.map_err(|_| invalid_grant())?;
            let user = match signed {
                // A workspace that requires two-factor is never signed in by a code alone (review M8): only a whole session.
                ferrum_kernel::auth::SignIn::Session(s) => s.user,
                _ => return Err(invalid_grant()),
            };
            let ua = headers.get(header::USER_AGENT).and_then(|v| v.to_str().ok()).unwrap_or_default();
            let session = st.kernel.open_customer_session(&f.key, user, ua, &f.ip).await?;
            let me = st.kernel.customer_ctx(f.key.tenant_id, user, None, "door".into(), None).await?;
            tokens(&st, &f.key, &session, &me.email, &me.full_name)
        }
        .await,
    )
}

/// `GET /api/pk/{key}/customer/me` → `{email, name}`.
async fn customer_me(State(app): State<AppContext>, Path(value): Path<String>, headers: HeaderMap) -> ApiResult<Response> {
    let st = app_state(&app)?;
    let f = front(&st, &value, &Method::GET, &headers).await?;
    let origin = f.origin.clone();
    // Its refusals too carry CORS, so the page can read them (review L10).
    answered(
        origin,
        async {
            let me = customer_of(&st, &headers, &f.key).await?.ok_or_else(|| ApiError(Error::Unauthorized("sign in first".into())))?;
            Ok::<_, ApiError>(Json(json!({"email": me.email, "name": me.full_name})).into_response())
        }
        .await,
    )
}

/// `POST /api/pk/{key}/customer/logout`: this session and its refresh family.
async fn customer_logout(State(app): State<AppContext>, Path(value): Path<String>, headers: HeaderMap) -> ApiResult<Response> {
    let st = app_state(&app)?;
    let f = front(&st, &value, &Method::POST, &headers).await?;
    let origin = f.origin.clone();
    // Its refusals too carry CORS, so the page can read them (review L10).
    answered(
        origin,
        async {
            let me = customer_of(&st, &headers, &f.key).await?.ok_or_else(|| ApiError(Error::Unauthorized("sign in first".into())))?;
            let sid = session_of_token(&st, &headers).ok_or_else(|| ApiError(Error::Unauthorized("sign in first".into())))?;
            st.kernel.logout_customer(me.tenant, me.user, sid).await?;
            Ok::<_, ApiError>(StatusCode::NO_CONTENT.into_response())
        }
        .await,
    )
}

/// `POST /api/pk/{key}/customer/logout_all`: every customer session of the person; their screens stay signed in.
async fn customer_logout_all(State(app): State<AppContext>, Path(value): Path<String>, headers: HeaderMap) -> ApiResult<Response> {
    let st = app_state(&app)?;
    let f = front(&st, &value, &Method::POST, &headers).await?;
    let origin = f.origin.clone();
    // Its refusals too carry CORS, so the page can read them (review L10).
    answered(
        origin,
        async {
            let me = customer_of(&st, &headers, &f.key).await?.ok_or_else(|| ApiError(Error::Unauthorized("sign in first".into())))?;
            st.kernel.logout_customer_everywhere(me.tenant, me.user).await?;
            Ok::<_, ApiError>(StatusCode::NO_CONTENT.into_response())
        }
        .await,
    )
}

/// The body, within the workspace's, the network's and the replica's bytes in flight, at its pace (A11 2.8 "Budgets").
pub async fn read_body(st: &AppState, tenant: Uuid, net: &str, headers: &HeaderMap, body: Body) -> ApiResult<(Vec<u8>, BodyHold)> {
    let told = headers.get(header::CONTENT_LENGTH).and_then(|v| v.to_str().ok()).and_then(|v| v.parse::<usize>().ok());
    if told.is_some_and(|n| n > MAX_BODY) {
        return Err(ApiError(crate::error::too_large("a door's body is at most 64 KiB")));
    }
    // The bytes it holds: what it says it holds, at once; with no length said, what has come so far (review M6), so a
    // body that names no length holds no more than it sent.
    let bytes = told.unwrap_or(0);
    let mut hold = {
        let mut b = st.door.bodies.lock().unwrap_or_else(|e| e.into_inner());
        if b.network.get(net).copied().unwrap_or(0) >= NETWORK_BODIES {
            drop(b);
            st.door.shed("bodies");
            return Err(refused("busy", 429, "too many requests in flight here; try again in a moment"));
        }
        *b.network.entry(net.to_string()).or_default() += 1;
        BodyHold { bodies: st.door.bodies.clone(), tenant, net: net.to_string(), bytes: 0 }
    };
    hold.reserve(st, bytes)?;
    let bytes = told.unwrap_or(MAX_BODY);
    // All of it within 10 s, and once begun at no less than 8 KiB a second (one second's grace), never more than the body
    // said it holds: a slow body is cut and its bytes released at once (the hold drops with the refusal).
    use futures_util::StreamExt;
    let slow = || refused("timeout", 408, "the body came too slowly");
    let mut stream = body.into_data_stream();
    let started = Instant::now();
    let mut out: Vec<u8> = Vec::with_capacity(bytes.min(MAX_BODY));
    loop {
        let left = Duration::from_secs(BODY_SECS).checked_sub(started.elapsed()).ok_or_else(slow)?;
        let due = (MIN_PACE * started.elapsed().as_secs() as usize).saturating_sub(MIN_PACE).min(bytes);
        if out.len() < due {
            st.door.shed("body_pace");
            return Err(slow());
        }
        match tokio::time::timeout(left.min(Duration::from_secs(1)), stream.next()).await {
            Ok(Some(Ok(chunk))) => {
                out.extend_from_slice(&chunk);
                if out.len() > MAX_BODY {
                    return Err(ApiError(crate::error::too_large("a door's body is at most 64 KiB")));
                }
                if told.is_none() {
                    hold.reserve(st, chunk.len())?;
                }
            }
            Ok(Some(Err(_))) => return Err(refused("schema_invalid", 400, "the body could not be read")),
            Ok(None) => return Ok((out, hold)),
            Err(_) => {}
        }
    }
}

/// The turns (A11 2.14.10 step 9): the replica's door (only if free), the workspace's pool (2 s), its two anonymous
/// reads for an uncached anonymous query, one per network.
pub async fn turns(st: &AppState, tenant: Uuid, net: &str, lane: Lane) -> ApiResult<Turns> {
    let busy = || refused("busy", 429, "this workspace's door is busy; try again in a moment");
    // A network's requests one at a time: the next waits briefly for the one before (a carrier's shared address serves
    // its shoppers in turn), and is told busy past that. Taken before the replica's turn, so a queue holds none.
    let Ok(Ok(network)) = tokio::time::timeout(NETWORK_WAIT, st.door.network(tenant, net).acquire_owned()).await else {
        st.door.shed("network");
        return Err(busy());
    };
    let replica = st.door.replica.clone().try_acquire_owned().map_err(|_| {
        st.door.shed("replica");
        ApiError(Error::Unavailable("this server is busy; try again in a moment".into()))
    })?;
    let p = st.door.pools(tenant);
    let Ok(Ok(pool)) = tokio::time::timeout(TURN_WAIT, p.pool.acquire_owned()).await else {
        st.door.shed("workspace");
        return Err(busy());
    };
    let (turn, bound) = match lane {
        Lane::Read => (Some(p.reads), "anonymous_reads"),
        Lane::Post => (Some(p.posts), "visitor_posts"),
        Lane::Customer => (None, ""),
    };
    let lane = match turn {
        Some(s) => match tokio::time::timeout(TURN_WAIT, s.acquire_owned()).await {
            Ok(Ok(t)) => Some(t),
            _ => {
                st.door.shed(bound);
                return Err(busy());
            }
        },
        None => None,
    };
    Ok(Turns { _replica: replica, _network: network, _pool: pool, _lane: lane })
}

/// `GET` input (A11 2.4): `id` and the action's params by name, typed as declared, in their one canonical form: `id`
/// first, then the params in their declared order, none empty or twice, a whole number without leading zeros.
pub(crate) fn get_input(pairs: &[(String, String)], params: &[ferrum_meta::ActionParam]) -> ApiResult<Value> {
    let mut input = json!({"params": {}});
    let mut order: Vec<&str> = Vec::new();
    if let Some((_, id)) = pairs.iter().find(|(k, _)| k == "id") {
        input["id"] = json!(id);
        order.push("id");
    }
    for p in params {
        if let Some((_, v)) = pairs.iter().find(|(k, _)| k == &p.name) {
            input["params"][&p.name] = match p.ptype.as_str() {
                "int" => json!(v.parse::<i64>().ok().filter(|n| n.to_string() == *v).ok_or_else(|| not_canonical(&order, params))?),
                "check" if v == "true" || v == "false" => json!(v == "true"),
                "check" => return Err(not_canonical(&order, params)),
                _ => json!(v),
            };
            order.push(&p.name);
        }
    }
    if let Some((k, _)) = pairs.iter().find(|(k, _)| k != "id" && !params.iter().any(|p| &p.name == k)) {
        return Err(ApiError(Error::Refused {
            code: "schema_invalid",
            status: 400,
            message: format!("/{k}: not a parameter"),
            pointer: Some(format!("/{k}")),
        }));
    }
    let given: Vec<&str> = pairs.iter().map(|(k, _)| k.as_str()).collect();
    if given != order || pairs.iter().any(|(_, v)| v.is_empty()) {
        return Err(not_canonical(&order, params));
    }
    Ok(input)
}

/// `not_canonical`, naming the order a query's parameters take.
fn not_canonical(given: &[&str], params: &[ferrum_meta::ActionParam]) -> ApiError {
    let order: Vec<&str> = std::iter::once("id").chain(params.iter().map(|p| p.name.as_str())).collect();
    let _ = given;
    ApiError(Error::Refused {
        code: "not_canonical",
        status: 400,
        message: format!("ask with these parameters in this order, none empty: {}", order.join(", ")),
        pointer: None,
    })
}

/// `GET|POST /api/pk/{key}/capabilities/{id}/invoke` (A11 2.14.10).
async fn invoke(
    State(app): State<AppContext>,
    Path((value, id)): Path<(String, String)>,
    method: Method,
    Query(query): Query<Vec<(String, String)>>,
    headers: HeaderMap,
    body: Body,
) -> ApiResult<Response> {
    let st = app_state(&app)?;
    let f = front(&st, &value, &method, &headers).await?;
    let (origin, key, net) = (f.origin.clone(), f.key.clone(), f.net.clone());
    let started = Instant::now();
    let mut noted = Noted { recording: key.log_until.is_some_and(|u| chrono::Utc::now() < u), ..Default::default() };
    let answer = invoke_with(&st, f, &id, method.clone(), query, &headers, body, &mut noted).await;
    let (code, message) = match &answer {
        Err(e) => (Some(e.0.code()), Some(e.0.to_string())),
        Ok(_) => (None, None),
    };
    let res = answer.unwrap_or_else(IntoResponse::into_response);
    // Counted for the key and its app; logged when refused (no bodies) or while the key records (API-6, A11 2.14.9).
    st.kernel
        .note_call(ferrum_kernel::api_usage::Call {
            tenant: key.tenant_id,
            key: key.id,
            method: if method == Method::GET { "GET" } else { "POST" },
            operation: &id,
            status: res.status().as_u16(),
            code,
            message: message.as_deref(),
            ms: started.elapsed().as_millis().min(u128::from(u32::MAX)) as u32,
            request_id: headers.get("x-request-id").and_then(|v| v.to_str().ok()).unwrap_or_default(),
            address: Some(&net),
            customer: noted.customer,
            recording: noted.recording,
            input: noted.input.as_ref(),
            output: noted.output.as_ref(),
            deprecated: noted.deprecated,
        })
        .await;
    Ok(with_cors(res, origin.as_deref()))
}

/// What a door call leaves for its count and its log.
#[derive(Default)]
struct Noted {
    recording: bool,
    customer: Option<Uuid>,
    input: Option<Value>,
    output: Option<Value>,
    deprecated: bool,
}

/// A cached answer (A11 2.11): 304 when the caller holds its `ETag`, else its body; public for its `cache` seconds.
fn cached_answer(e: &crate::api_cache::Entry, headers: &HeaderMap, version: &'static str) -> Response {
    let held = headers.get(header::IF_NONE_MATCH).and_then(|v| v.to_str().ok()).is_some_and(|v| v.split(',').any(|t| t.trim() == e.etag || t.trim() == "*"));
    let mut res = match held {
        true => StatusCode::NOT_MODIFIED.into_response(),
        false => ([(header::CONTENT_TYPE, "application/json")], e.body.clone()).into_response(),
    };
    let h = res.headers_mut();
    h.insert("ferrum-version", HeaderValue::from_static(version));
    if let Ok(v) = HeaderValue::from_str(&e.etag) {
        h.insert(header::ETAG, v);
    }
    if let Ok(v) = HeaderValue::from_str(&format!("public, max-age={}, stale-if-error={}", e.max_age, crate::api_cache::STALE_SECS)) {
        h.insert(header::CACHE_CONTROL, v);
    }
    h.insert(header::VARY, HeaderValue::from_static("Origin, Ferrum-Version"));
    res
}

#[allow(clippy::too_many_arguments)]
async fn invoke_with(
    st: &AppState,
    f: Front,
    id: &str,
    method: Method,
    query: Vec<(String, String)>,
    headers: &HeaderMap,
    body: Body,
    noted: &mut Noted,
) -> ApiResult<Response> {
    // A dry run is the server door's, as a person or a key (A11 2.4): not offered here, so never run for real by mistake.
    if query.iter().any(|(k, _)| k == "dry_run") {
        return Err(refused("dry_run", 400, "a dry run is not offered through a publishable key"));
    }
    let customer = customer_of(st, headers, &f.key).await?;
    noted.customer = customer.as_ref().map(|c| c.user);
    let handles: Vec<String> = headers
        .get("ferrum-handle")
        .and_then(|v| v.to_str().ok())
        .map(|v| v.split(',').map(|t| t.trim().to_string()).filter(|t| !t.is_empty()).take(ferrum_kernel::door::MAX_HANDLES).collect())
        .unwrap_or_default();
    let schema = st.kernel.registry.schema(f.key.tenant_id).await?;
    let (_hold, input) = match method {
        Method::POST => {
            let (bytes, hold) = read_body(st, f.key.tenant_id, &f.net, headers, body).await?;
            let v: Value = serde_json::from_slice(&bytes).map_err(|_| refused("schema_invalid", 400, "the body is JSON: {input}"))?;
            (Some(hold), v.get("input").cloned().unwrap_or_else(|| json!({})))
        }
        _ => {
            // A GET only for a query that declares `cache`, with no customer and no handle: personal values stay out of URLs.
            let action = id.rsplit('.').next().unwrap_or_default();
            let def = schema
                .entities
                .values()
                .flat_map(|e| e.def.actions.iter())
                .find(|a| a.name == action && a.contract.as_ref().is_some_and(|c| c.cache.is_some()));
            match (def, &customer, handles.is_empty()) {
                (Some(def), None, true) => (None, get_input(&query, &def.params)?),
                _ => return Err(refused("post", 400, "ask with POST: only a cacheable query of a visitor is a GET")),
            }
        }
    };
    if noted.recording {
        noted.input = Some(input.clone());
    }
    // A visitor's cacheable read (R17): after `admits` and the visitor's rights, the micro-cache answers before any turn.
    let declared = id.rsplit('.').next().and_then(|action| {
        schema.entities.values().flat_map(|e| e.def.actions.iter()).find(|a| a.name == action).and_then(|a| a.contract.as_ref()).and_then(|c| c.cache)
    });
    let cache_key = match crate::api_cache::cacheable(customer.is_some(), !handles.is_empty(), method == Method::GET, declared) {
        true => {
            let rights = st.kernel.door_cacheable(&f.key, id).await?;
            let canonical: Vec<String> = query.iter().map(|(k, v)| format!("{k}={v}")).collect();
            let k = crate::api_cache::key(f.key.tenant_id, schema.version, f.key.id, f.version, id, &rights, &canonical.join("&"));
            if let Some(e) = st.door.cache.fresh(&k) {
                return Ok(cached_answer(&e, headers, f.version));
            }
            Some(k)
        }
        false => None,
    };
    let lane = match (customer.is_some(), method == Method::GET) {
        (true, _) => Lane::Customer,
        (false, true) => Lane::Read,
        (false, false) => Lane::Post,
    };
    let _turns = turns(st, f.key.tenant_id, &f.net, lane).await?;
    // Step 10: the exact (key, network) count, written only now that memory admitted it.
    if st.kernel.db.count_hit(&format!("pk|{}|{}", f.key.id, f.net), Duration::from_secs(60)).await? > i64::from(f.key.per_minute) {
        return Err(ApiError(Error::TooManyRequests("too many calls from here with this key; slow down".into())));
    }
    let guard = headers.get("ferrum-guard").and_then(|v| v.to_str().ok()).and_then(|v| v.rsplit_once(':')).map(|(t, n)| (t.to_string(), n.to_string()));
    let req = DoorRequest {
        tenant: f.key.tenant_id,
        publishable_key: f.key.key.clone(),
        capability: id.to_string(),
        input,
        idempotency_key: headers.get("idempotency-key").and_then(|v| v.to_str().ok()).map(str::to_string),
        handles,
        guard,
        customer,
        client_ip: f.ip.clone(),
    };
    let a = match st.kernel.customer_door(req).await {
        Ok(a) => a,
        // The database erring: a cacheable read is answered from what was cached, up to 300 s past fresh.
        Err(e) if e.status() >= 500 => match cache_key.as_deref().and_then(|k| st.door.cache.stale(k)) {
            Some(stale) => return Ok(cached_answer(&stale, headers, f.version)),
            None => return Err(ApiError(e)),
        },
        Err(e) => return Err(ApiError(e)),
    };
    noted.deprecated = a.deprecated.is_some();
    if noted.recording {
        noted.output = Some(a.receipt.clone());
    }
    if let (Some(k), Some(secs)) = (cache_key, a.cache) {
        let body = serde_json::to_vec(&a.receipt).map_err(|e| ApiError(Error::internal(e)))?;
        let e = st.door.cache.put(k, body.into(), secs);
        return Ok(cached_answer(&e, headers, f.version));
    }
    let mut res = Json(a.receipt).into_response();
    let h = res.headers_mut();
    h.insert("ferrum-version", HeaderValue::from_static(f.version));
    match a.cache {
        Some(secs) => {
            if let Ok(v) = HeaderValue::from_str(&format!("public, max-age={secs}, stale-if-error=300")) {
                h.insert(header::CACHE_CONTROL, v);
            }
            h.append(header::VARY, HeaderValue::from_static("Origin, Ferrum-Version"));
        }
        None => {
            h.insert(header::CACHE_CONTROL, HeaderValue::from_static("private, no-store"));
        }
    }
    if let Some(d) = a.deprecated {
        deprecation_headers(h, d);
    }
    Ok(res)
}

/// `Deprecation: @{epoch of deprecated_since}` (RFC 9745) and `Sunset: {HTTP-date}` (RFC 8594), on both doors (A11 2.10).
pub fn deprecation_headers(h: &mut HeaderMap, (since, sunset): (chrono::NaiveDate, Option<chrono::NaiveDate>)) {
    let at = since.and_hms_opt(0, 0, 0).map(|d| d.and_utc().timestamp()).unwrap_or_default();
    if let Ok(v) = HeaderValue::from_str(&format!("@{at}")) {
        h.insert("deprecation", v);
    }
    if let Some(v) =
        sunset.and_then(|s| s.and_hms_opt(0, 0, 0)).and_then(|d| HeaderValue::from_str(&d.and_utc().format("%a, %d %b %Y %H:%M:%S GMT").to_string()).ok())
    {
        h.insert("sunset", v);
    }
}

/// `GET /api/pk/{key}/capabilities`: what the caller may call, the key's audience view.
async fn list(State(app): State<AppContext>, Path(value): Path<String>, headers: HeaderMap) -> ApiResult<Response> {
    let st = app_state(&app)?;
    let f = front(&st, &value, &Method::GET, &headers).await?;
    let origin = f.origin.clone();
    // Its refusals too carry CORS, so the page can read them (review L10).
    answered(
        origin,
        async {
            let customer = customer_of(&st, &headers, &f.key).await?;
            let ids = st.kernel.door_catalog(&f.key, customer.as_ref().map(|c| c.user)).await?;
            Ok::<_, ApiError>(Json(json!({"capabilities": ids})).into_response())
        }
        .await,
    )
}

/// `GET /api/pk/{key}/capabilities/{id}`: 404 for one not open to the caller.
async fn describe(State(app): State<AppContext>, Path((value, id)): Path<(String, String)>, headers: HeaderMap) -> ApiResult<Response> {
    let st = app_state(&app)?;
    let f = front(&st, &value, &Method::GET, &headers).await?;
    let origin = f.origin.clone();
    // Its refusals too carry CORS, so the page can read them (review L10).
    answered(
        origin,
        async {
            let customer = customer_of(&st, &headers, &f.key).await?;
            let all = st.kernel.door_catalog(&f.key, customer.as_ref().map(|c| c.user)).await?;
            let one = all.into_iter().find(|c| c["id"] == id.as_str()).ok_or_else(|| refused("not_found", 404, format!("there is no operation {id} here")))?;
            Ok::<_, ApiError>(Json(one).into_response())
        }
        .await,
    )
}

/// `GET /api/pk/{key}/guard?scope=`: S4-P5's challenge for a guarded call (or a code sign-in, API-5).
async fn guard(
    State(app): State<AppContext>,
    Path(value): Path<String>,
    Query(query): Query<HashMap<String, String>>,
    headers: HeaderMap,
) -> ApiResult<Response> {
    let st = app_state(&app)?;
    let f = front(&st, &value, &Method::GET, &headers).await?;
    let origin = f.origin.clone();
    // Its refusals too carry CORS, so the page can read them (review L10).
    answered(
        origin,
        async {
            let scope = query.get("scope").cloned().unwrap_or_default();
            let c = st.kernel.guard_challenge(f.key.tenant_id, &scope).await?;
            let mut res = Json(json!({"token": c.token, "bits": c.bits})).into_response();
            res.headers_mut().insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
            Ok::<_, ApiError>(res)
        }
        .await,
    )
}

pub fn routes() -> Routes {
    use axum::routing::{get, post};
    Routes::new()
        .prefix("/api/pk")
        .add("/{key}/capabilities", get(list).options(preflight))
        .add("/{key}/openapi.json", get(document).options(preflight))
        .add("/{key}/capabilities/{id}", get(describe).options(preflight))
        .add("/{key}/capabilities/{id}/invoke", get(invoke).post(invoke).options(preflight))
        .add("/{key}/guard", get(guard).options(preflight))
        .add("/{key}/token", post(token).options(preflight))
        .add("/{key}/customer/code", post(customer_code).options(preflight))
        .add("/{key}/customer/token", post(customer_token_route).options(preflight))
        .add("/{key}/customer/me", get(customer_me).options(preflight))
        .add("/{key}/customer/logout", post(customer_logout).options(preflight))
        .add("/{key}/customer/logout_all", post(customer_logout_all).options(preflight))
}
