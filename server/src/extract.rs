//! Request extractors: authentication (a bearer token — session JWT or API key — or the
//! browser's session cookie) → kernel `Ctx`.

use crate::error::ApiError;
use crate::state::app_state;
use axum::extract::FromRequestParts;
use axum::http::request::Parts;
use axum::http::{HeaderMap, HeaderValue};
use ferrum_kernel::auth::Held;
use ferrum_kernel::zones::{Credential, Entry};
use ferrum_kernel::{Ctx, Error};
use loco_rs::app::AppContext;
use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;
use uuid::Uuid;

/// An authenticated caller. A call from an app's screen (the web app's bridge names the app in
/// `X-Ferrum-App`) is narrowed to what that app may do: see [`screen_ctx`].
pub struct Auth(pub Ctx);

pub fn request_id(headers: &HeaderMap) -> String {
    headers
        .get("x-request-id")
        .and_then(|v| v.to_str().ok())
        .filter(|s| !s.is_empty() && s.len() <= 100 && s.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_'))
        .map(str::to_string)
        .unwrap_or_else(|| Uuid::now_v7().to_string())
}

pub fn bearer(headers: &HeaderMap) -> Option<String> {
    let v = headers.get(axum::http::header::AUTHORIZATION)?.to_str().ok()?;
    let token = v.strip_prefix("Bearer ").or_else(|| v.strip_prefix("bearer "))?.trim();
    (!token.is_empty()).then(|| token.to_string())
}

/// What a token says about who is calling.
struct TokenSession {
    session: ferrum_kernel::auth::Session,
    /// It may only set up two-factor sign-in (the workspace requires it and the person has yet to).
    setup_only: bool,
    /// The browser session a cookie's token names (`sid`, docs/plan/apps-ui.md §12.3).
    sid: Option<Uuid>,
    /// The browser session a bearer token given to a page is bound to (`bsid`): signing that
    /// device out ends the token too.
    bound: Option<Uuid>,
    /// An app token's app (`app`, docs/plan/apps-ui.md §12.3): it works only through [`Auth`],
    /// narrowed to that app.
    app: Option<String>,
    /// A records key's grants (`records:…`): it works only through [`Auth`], on records and their
    /// metadata, narrowed to them.
    records: Option<BTreeMap<String, BTreeSet<String>>>,
    /// What kind of credential it is (zones count refusals by it).
    credential: Credential,
    /// When the browser session behind it last proved who its person is (crates/kernel/src/controls.rs).
    step_up_at: Option<chrono::DateTime<chrono::Utc>>,
    /// The site host a site session works on alone (BD-89).
    host: Option<String>,
    /// The agent an agent's key or OAuth token is (crates/kernel/src/agent.rs): it works only through [`Auth`], on the
    /// routes [`agent_may_call`] lists, as that agent.
    agent: Option<Uuid>,
}

impl TokenSession {
    /// The browser session behind the token, whichever kind it is.
    fn device(&self) -> Option<Uuid> {
        self.sid.or(self.bound)
    }

    /// Whether the credential makes a person at a screen (BD-83), by the token's claims alone, never by
    /// `Sec-Fetch-Site`.
    fn at_screen(&self) -> bool {
        screen_by_claims(self.credential, self.bound.is_some())
    }

    /// The kind of credential the kernel makes the request's context from (A11 2.2, 2.14.1; API-3a): a screen (a site
    /// session's: the customer self), a person's own credential that decides nothing (an app's own UI), or a program.
    fn held(&self) -> Held {
        match (self.at_screen(), self.host.is_some()) {
            (true, true) => Held::SiteScreen,
            (true, false) => Held::Screen,
            _ if self.app.is_some() => Held::Person,
            _ => Held::Program,
        }
    }

    /// [`TokenSession::held`] for a socket: one opened with a browser session's token is the person's, never a screen.
    fn held_on_socket(&self) -> Held {
        match self.held() {
            Held::Screen | Held::SiteScreen => Held::Person,
            other => other,
        }
    }
}

/// A screen: the browser's session cookie (`sid`), or the web app's page token bound to that session (`bsid`, neither
/// `app` nor `client_id`, which make it [`Credential::Token`]). A bare bearer token, an app token, an OAuth token, an
/// API key, SCIM, DAV and a socket are not.
fn screen_by_claims(credential: Credential, bound: bool) -> bool {
    match credential {
        Credential::Cookie => true,
        Credential::Token => bound,
        _ => false,
    }
}

/// Where a credential is used (docs/builder/decisions.md BD-85). A key narrowed to apps or operations works only at the
/// capability door; every other consumer of a credential says it is elsewhere, and so refuses one without a check of
/// its own.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Door {
    /// The gate's catalog and invocations over REST (`/api/capabilities/…`).
    Capabilities,
    /// Anywhere else: records, metadata, administration, apps' endpoints, files, the setup routes, sockets, co-editing,
    /// the assistant and shell pages, `/mcp`.
    Elsewhere,
    /// A site host's own pages and its app's site routes (docs/builder/decisions.md BD-89): a site session alone works
    /// there, and a site session works nowhere else.
    Site,
}

/// A key narrowed to apps or operations, used at `door`: refused anywhere but the capability door.
fn narrowed_key_at(narrowed: bool, door: Door) -> Result<(), ApiError> {
    match narrowed && door != Door::Capabilities {
        true => Err(ApiError(Error::Forbidden(ferrum_kernel::auth::NARROWED_KEY.into()))),
        false => Ok(()),
    }
}

/// The session a token (session JWT, cookie token or `fk_` API key) carries. The ticket between
/// the two steps of signing in is no session at all; a cookie's token names a browser session
/// that must still be valid.
/// `active`: whether this use is the person's activity, which keeps a browser session from going idle
/// (a request is; a socket's recheck is not). `door`: where it is used ([`Door`]).
async fn session_of(st: &crate::state::AppState, token: &str, address: &str, active: bool, door: Door) -> Result<TokenSession, ApiError> {
    if token.starts_with("fk_") {
        if door == Door::Site {
            return Err(ApiError(Error::Unauthorized(NOT_A_SITE_SESSION.into())));
        }
        let (s, scope, narrowed, agent) = st.kernel.verify_key(token, address).await?;
        narrowed_key_at(narrowed, door)?;
        // Support keys go through like anyone's: the role behind them decides what they reach.
        let records = match scope.as_deref() {
            None | Some("support") => None,
            Some(named) => Some(ferrum_kernel::auth::records_scope(named).ok_or_else(|| {
                ApiError(Error::Unauthorized("this key has a single purpose (calendar and contacts apps, or an identity provider) and works only there".into()))
            })?),
        };
        st.user_limiter.check_local(&net(address), &limited(s.tenant, s.user, agent))?;
        crate::request_metrics::note_workspace(s.tenant);
        return Ok(TokenSession {
            session: s,
            setup_only: false,
            sid: None,
            bound: None,
            app: None,
            records,
            credential: if agent.is_some() { Credential::Agent } else { Credential::ApiKey },
            step_up_at: None,
            host: None,
            agent,
        });
    }
    let data = st.sessions.validate(token).await.ok_or_else(|| ApiError(Error::Unauthorized("session expired or invalid; please sign in again".into())))?;
    let claims = &data.claims;
    if claims.contains_key("mfa") {
        return Err(ApiError(Error::Unauthorized("finish signing in first".into())));
    }
    let user: Uuid = data.pid.parse().map_err(|_| ApiError(Error::Unauthorized("invalid session".into())))?;
    let tenant: Uuid =
        claims.get("tenant").and_then(|v| v.as_str()).and_then(|s| s.parse().ok()).ok_or_else(|| ApiError(Error::Unauthorized("invalid session".into())))?;
    let tv = claims.get("tv").and_then(|v| v.as_i64()).unwrap_or(-1) as i32;
    let setup_only = claims.get("setup_2fa").and_then(|v| v.as_bool()).unwrap_or(false);
    let claim = |name: &str| -> Result<Option<Uuid>, ApiError> {
        match claims.get(name) {
            None => Ok(None),
            Some(v) => Ok(Some(v.as_str().and_then(|s| s.parse::<Uuid>().ok()).ok_or_else(|| ApiError(Error::Unauthorized("invalid session".into())))?)),
        }
    };
    let (sid, bound, agent) = (claim("sid")?, claim("bsid")?, claim("agent")?);
    st.user_limiter.check_local(&net(address), &limited(tenant, user, agent))?;
    let (mut step_up_at, mut host) = (None, None);
    if let Some(device) = sid.or(bound) {
        let state = st.kernel.check_session_as(tenant, user, device, active).await?;
        (step_up_at, host) = (state.step_up_at, state.host);
    }
    // A site session works on its site host alone, and nothing else works there (BD-89).
    if (door == Door::Site) != host.is_some() {
        return Err(ApiError(Error::Unauthorized(NOT_A_SITE_SESSION.into())));
    }
    let app = match claims.get("app") {
        None => None,
        Some(v) => Some(v.as_str().filter(|a| crate::appmgr::valid_id(a)).ok_or_else(|| ApiError(Error::Unauthorized("invalid session".into())))?.to_string()),
    };
    // An agent's token is an OAuth client's, never an app's or a browser's.
    if agent.is_some() && (app.is_some() || sid.is_some() || bound.is_some() || !claims.contains_key("client_id")) {
        return Err(ApiError(Error::Unauthorized("invalid session".into())));
    }
    // A client's token names its agent or its app (AG-3): one naming neither was minted before agents, for its person's
    // whole reach, and opens nothing now.
    if agent.is_none() && app.is_none() && claims.contains_key("client_id") {
        return Err(ApiError(Error::Unauthorized("this token was issued before AI assistants connected as agents: connect again".into())));
    }
    let credential = if agent.is_some() {
        Credential::Agent
    } else if app.is_some() {
        Credential::AppToken
    } else if sid.is_some() {
        Credential::Cookie
    } else {
        Credential::Token
    };
    crate::request_metrics::note_workspace(tenant);
    Ok(TokenSession {
        session: ferrum_kernel::auth::Session { tenant, user, token_version: tv },
        setup_only,
        sid,
        bound,
        app,
        records: None,
        credential,
        step_up_at,
        host,
        agent,
    })
}

/// What the per-replica limiter counts a credential's calls by: its person's, or its agent's.
fn limited(tenant: Uuid, user: Uuid, agent: Option<Uuid>) -> String {
    match agent {
        Some(a) => format!("{tenant}|agent:{a}"),
        None => format!("{tenant}|{user}"),
    }
}

/// Refused unless `t` is a person's credential: an agent's works only through [`Auth`] (A2-A3 F3).
fn no_agent(t: &TokenSession) -> Result<(), ApiError> {
    match t.agent {
        Some(_) => Err(ApiError(Error::Forbidden(AGENTS_ONLY.into()))),
        None => Ok(()),
    }
}

/// What an agent's credential is told anywhere but its routes.
const AGENTS_ONLY: &str = "an agent's credential works only for the records it may read, the catalog and /mcp";

/// The routes an agent's credential calls (A2-A3 F3), by method and the path's decoded segments: anything else is refused
/// before anything of the workspace is read.
pub(crate) fn agent_may_call(method: &axum::http::Method, path: &str) -> bool {
    use axum::http::Method as M;
    let Some(segments) = decoded(path) else { return false };
    let s: Vec<&str> = segments.iter().map(String::as_str).collect();
    let read = *method == M::GET || *method == M::HEAD;
    let post = *method == M::POST;
    // A record or a request is named by its id: an entity's other routes (`_export`, ...) are none of these.
    let id = |x: &str| x.parse::<Uuid>().is_ok();
    match s.as_slice() {
        ["mcp"] => post,
        ["api", "v1", _] | ["api", "v1", _, "_duplicates"] => read,
        ["api", "v1", _, "_calc"] => post,
        ["api", "v1", _, record] | ["api", "v1", _, record, "approval" | "print" | "audit"] if id(record) => read,
        ["api", "meta", ..] | ["api", "search"] | ["api", "app", "studio", "catalog"] | ["api", "app", "studio", "catalog", _] => read,
        ["api", "app", "studio", "catalog", _, "invoke"] => post,
        // The gate's catalog over REST (S14-1), as Studio's above.
        ["api", "capabilities"] | ["api", "capabilities", _] => read,
        ["api", "capabilities", _, "invoke"] => post,
        ["api", "agent-requests", request] if id(request) => read,
        ["api", "agent-requests", request, "cancel"] if id(request) => post,
        _ => false,
    }
}

/// A path's segments, each percent-decoded; none for one with an empty segment, a dot segment, a slash or backslash
/// inside a segment, or text that is not UTF-8.
fn decoded(path: &str) -> Option<Vec<String>> {
    let rest = path.strip_prefix('/')?;
    rest.split('/')
        .map(|seg| {
            let bytes = seg.as_bytes();
            let mut out = Vec::with_capacity(bytes.len());
            let mut i = 0;
            while i < bytes.len() {
                if bytes[i] == b'%' {
                    let hex = std::str::from_utf8(bytes.get(i + 1..i + 3)?).ok()?;
                    out.push(u8::from_str_radix(hex, 16).ok()?);
                    i += 3;
                } else {
                    out.push(bytes[i]);
                    i += 1;
                }
            }
            let seg = String::from_utf8(out).ok()?;
            (!seg.is_empty() && seg != "." && seg != ".." && !seg.contains(['/', '\\'])).then_some(seg)
        })
        .collect()
}

/// Why a session is refused at a door that is not its own (BD-89).
const NOT_A_SITE_SESSION: &str = "this sign-in works only where it was made; sign in here";

/// The customer a site host's own request comes from (docs/builder/decisions.md BD-89): the browser's site session, on the
/// host it was opened for and of `tenant`, as its person's customer self. `None` for anyone else (no session, another
/// kind of session, another host or workspace): a site's pages are public, so this is never an error. `.1`: the session.
pub async fn site_person(st: &crate::state::AppState, headers: &HeaderMap, tenant: Uuid) -> Option<(Ctx, Uuid)> {
    let token = crate::shell::session_cookie(headers, st.shell.secure)?;
    let t = session_of(st, &token, &client_ip(headers), true, Door::Site).await.ok()?;
    let here = crate::shell::request_host(headers).and_then(ferrum_kernel::shell::normalize_host)?;
    let sid = t.sid.filter(|_| t.session.tenant == tenant && t.bound.is_none() && t.host.as_deref() == Some(here.as_str()))?;
    let entry = crate::zone::entry(st, headers, t.credential).await;
    let ctx = st.kernel.customer_ctx(tenant, t.session.user, Some(t.session.token_version), request_id(headers), Some(&entry)).await.ok()?;
    Some((ctx, sid))
}

/// Who a request's credential names, from its token alone (signature and expiry; no database, nothing counted): the
/// workspace, the person and the browser session behind it, if any. Only for saying more about an answer the request
/// was already admitted for (a step-up refusal's ways); never to admit anything. Keys and tickets name nobody here.
pub(crate) fn token_person(st: &crate::state::AppState, headers: &HeaderMap) -> Option<(Uuid, Uuid, Option<Uuid>)> {
    let token = bearer(headers).or_else(|| crate::shell::session_cookie(headers, st.shell.secure))?;
    if token.starts_with("fk_") {
        return None;
    }
    let data = st.sessions.validate_held(&token)?;
    let claims = &data.claims;
    if claims.contains_key("mfa") {
        return None;
    }
    let tenant = claims.get("tenant")?.as_str()?.parse().ok()?;
    let device = ["sid", "bsid"].iter().find_map(|k| claims.get(*k)?.as_str()?.parse().ok());
    Some((tenant, data.pid.parse().ok()?, device))
}

/// App tokens work only for their app's calls to the API ([`Auth`]), and records keys only for
/// records; everything else refuses them.
fn no_app_token(t: &TokenSession) -> Result<(), ApiError> {
    if t.records.is_some() {
        return Err(ApiError(Error::Unauthorized(RECORDS_ONLY.into())));
    }
    match t.app {
        Some(_) => Err(ApiError(Error::Unauthorized("an app token works only for its app's calls to the API".into()))),
        None => Ok(()),
    }
}

/// Support access goes through [`Auth`], where the customer sees it request by request. Anywhere else
/// it is refused, and the attempt is on their list as well.
async fn only_through_the_api(st: &crate::state::AppState, ctx: &Ctx, method: &str) -> Result<(), ApiError> {
    if !ctx.email.ends_with(ferrum_kernel::support::SUPPORT_DOMAIN) {
        return Ok(());
    }
    if let Some((grant, _)) = st.kernel.support_level(ctx).await? {
        st.kernel.support_tried(ctx, grant, method, "outside the API", true).await?;
    }
    Err(ApiError(Error::Forbidden("support access works only through the API".into())))
}

/// Resolves a token (session JWT, cookie token or `fk_` API key) to the caller's context. Sockets
/// use it for both kinds, in the zone their upgrade request came in by (`entry`); HTTP requests go
/// through [`Auth`], which also checks where each kind may come from. A socket is not activity of its
/// own: `active` only when the person did something through it (a co-editing change).
pub async fn ctx_from_token(st: &crate::state::AppState, token: &str, request_id: String, entry: &Arc<Entry>, active: bool) -> Result<Ctx, ApiError> {
    let t = session_of(st, token, &entry.address, active, Door::Elsewhere).await?;
    no_app_token(&t)?;
    no_agent(&t)?;
    if t.setup_only {
        return Err(ApiError(Error::Forbidden("set up two-factor sign-in first; this workspace requires it".into())));
    }
    // A key on a socket is a machine's, as anywhere: a workspace's staff networks do not hold it (its own do).
    let keyed;
    let entry = if t.credential == Credential::ApiKey {
        keyed = Arc::new(Entry { credential: Credential::ApiKey, ..(**entry).clone() });
        &keyed
    } else {
        entry
    };
    // A Ferrum account (the directory's) has no live channel, documents or apps.
    if st.kernel.directory().await? == Some(t.session.tenant) {
        return Err(ApiError(Error::Unauthorized("this sign-in works only on the accounts host".into())));
    }
    let ctx = st
        .kernel
        .request_ctx_held(t.session.tenant, t.session.user, Some(t.session.token_version), request_id, entry, t.held_on_socket())
        .await?
        .proved(t.step_up_at);
    only_through_the_api(st, &ctx, "SOCKET").await?;
    Ok(ctx)
}

/// The credential of an HTTP request: a bearer token, or the session cookie of a browser page.
/// A cookie's token works only as the cookie, and a bearer token never as one. Requests that
/// change something on the strength of the cookie must come from the site's own pages, and the
/// cookie must be of the workspace the host serves.
async fn caller(st: &crate::state::AppState, parts: &Parts) -> Result<(Ctx, Option<Uuid>), ApiError> {
    caller_on(st, &parts.method, &parts.headers).await
}

/// See [`caller`]; for handlers that read the request themselves. `.1` is the browser session
/// behind the credential (the cookie's, or the one a page's bearer token is bound to).
pub async fn caller_on(st: &crate::state::AppState, method: &axum::http::Method, headers: &HeaderMap) -> Result<(Ctx, Option<Uuid>), ApiError> {
    let (ctx, device, app, records) = caller_with_app(st, method, headers, None, None).await?;
    if app.is_some() {
        return Err(ApiError(Error::Unauthorized("an app token works only for its app's calls to the API".into())));
    }
    if records.is_some() {
        return Err(ApiError(Error::Unauthorized(RECORDS_ONLY.into())));
    }
    only_through_the_api(st, &ctx, method.as_str()).await?;
    Ok((ctx, device))
}

/// What a records key may not reach.
const RECORDS_ONLY: &str = "this key reaches records and their metadata only, through the records API";

/// [`caller_on`], where an app token is welcome: `.2` names its app and `.3` holds a records key's
/// grants (the caller narrows to them).
/// With a `place`, the request also waits for its turn among its workspace's, before anything of the
/// workspace's is read. An agent's credential is taken only with the request's `path`, one [`agent_may_call`] lists;
/// the context is then the agent's (crates/kernel/src/agent.rs).
async fn caller_with_app(
    st: &crate::state::AppState,
    method: &axum::http::Method,
    headers: &HeaderMap,
    place: Option<&crate::state::Place>,
    path: Option<&str>,
) -> Result<(Ctx, Option<Uuid>, Option<String>, Option<BTreeMap<String, BTreeSet<String>>>), ApiError> {
    let rid = request_id(headers);
    let (token, from_cookie) = match bearer(headers) {
        Some(t) => (t, false),
        None => match crate::shell::session_cookie(headers, st.shell.secure) {
            Some(c) => (c, true),
            None => return Err(ApiError(Error::Unauthorized("sign in required".into()))),
        },
    };
    if from_cookie && !crate::shell::may_change(method, headers) {
        return Err(ApiError(Error::Forbidden("this request did not come from this site's own pages".into())));
    }
    // The capability door is the one a narrowed key works at (BD-85): known by the request's path.
    let door = match path.is_some_and(|p| p == "/api/capabilities" || p.starts_with("/api/capabilities/")) {
        true => Door::Capabilities,
        false => Door::Elsewhere,
    };
    let t = session_of(st, &token, &client_ip(headers), true, door).await?;
    let mismatch = if from_cookie { t.sid.is_none() || t.bound.is_some() } else { t.sid.is_some() };
    if mismatch {
        return Err(ApiError(Error::Unauthorized(
            if from_cookie { "invalid session cookie" } else { "this token works only as the browser's session cookie" }.into(),
        )));
    }
    if t.setup_only {
        return Err(ApiError(Error::Forbidden("set up two-factor sign-in first; this workspace requires it".into())));
    }
    if t.agent.is_some() && !path.is_some_and(|p| agent_may_call(method, p)) {
        return Err(ApiError(Error::Forbidden(AGENTS_ONLY.into())));
    }
    if let Some(place) = place {
        st.shares.take(place, t.session.tenant).await?;
    }
    if from_cookie {
        st.shell.check_host(headers, t.session.tenant).await?;
    } else {
        st.shell.check_directory(headers, t.session.tenant).await?;
    }
    let entry = crate::zone::entry(st, headers, t.credential).await;
    let ctx = st.kernel.request_ctx_held(t.session.tenant, t.session.user, Some(t.session.token_version), rid, &entry, t.held()).await?.proved(t.step_up_at);
    let ctx = match t.agent {
        Some(agent) => st.kernel.agent_ctx(&ctx, agent).await?,
        None => ctx,
    };
    // A browser page's write is from the installed release of its app's interface (S13 P1): bearer calls never are.
    if from_cookie && !matches!(*method, axum::http::Method::GET | axum::http::Method::HEAD | axum::http::Method::OPTIONS) {
        ui_current(st, &ctx, headers).await?;
    }
    Ok((ctx, t.device(), t.app, t.records))
}

/// `X-Ferrum-UI: {app}@{version}` as a page sends it: the app (`[a-z][a-z0-9_-]{0,63}`) and its version (at most 64
/// characters); `None` for anything else, which is ignored.
fn ui_header(headers: &HeaderMap) -> Option<(&str, &str)> {
    let (app, version) = headers.get("x-ferrum-ui")?.to_str().ok()?.trim().split_once('@')?;
    let app_ok = app.len() <= 64
        && app.starts_with(|c: char| c.is_ascii_lowercase())
        && app.chars().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_' || c == '-');
    let version_ok = (1..=64).contains(&version.len()) && !version.chars().any(|c| c.is_control() || c.is_whitespace());
    (app_ok && version_ok).then_some((app, version))
}

/// Refuses a write from a page of an older release of an installed app's interface (409 `ui_outdated`, naming the app,
/// the version the page has and the one it needs): the platform's own pages, an app not installed, an app whose pages
/// come from a development server and a `dev` interface pass; reads are never asked.
async fn ui_current(st: &crate::state::AppState, ctx: &Ctx, headers: &HeaderMap) -> Result<(), ApiError> {
    let Some((app, have)) = ui_header(headers) else { return Ok(()) };
    if app == crate::shell::SHELL_APP || have == "dev" {
        return Ok(());
    }
    let Some(installed) = st.apps.shell_apps(ctx.tenant).await?.into_iter().find(|a| a.id == app) else { return Ok(()) };
    // Only an OLDER page is refused: one newer than this replica's (a rolling deploy) or not a version number passes.
    let older = matches!((semver::Version::parse(have), semver::Version::parse(&installed.version)), (Ok(h), Ok(n)) if h < n);
    if st.shell.dev_ui(ctx.tenant, app).is_some() || !older {
        return Ok(());
    }
    Err(ApiError(Error::Refused {
        code: "ui_outdated",
        status: 409,
        message: format!("This page is from an older version of {app}. Reload it."),
        pointer: Some(serde_json::json!({"app": app, "have": have, "need": installed.version}).to_string()),
    }))
}

/// The caller and the browser session behind its credential (`None` for tokens of API clients
/// and apps): "this device" on the devices page, signing out, step-up.
pub struct BrowserSession(pub Ctx, pub Option<Uuid>);

impl FromRequestParts<AppContext> for BrowserSession {
    type Rejection = ApiError;

    async fn from_request_parts(parts: &mut Parts, state: &AppContext) -> Result<Self, Self::Rejection> {
        let st = app_state(state)?;
        let (ctx, sid) = caller(&st, parts).await?;
        not_outside_administration(parts.uri.path(), &ctx)?;
        Ok(BrowserSession(ctx, sid))
    }
}

/// Administration (`/api/admin/…`) is staff's, each route's own check deciding which of them: portal people and guests
/// are refused there by the credential that brings them ([`Auth`], [`BrowserSession`]), before the route reads anything.
fn not_outside_administration(path: &str, ctx: &Ctx) -> Result<(), ApiError> {
    if ctx.outside && path.starts_with("/api/admin/") {
        return Err(ApiError(Error::Forbidden("administration is not open to portal people and guests".into())));
    }
    Ok(())
}

/// A socket's credential at the upgrade: a bearer token, or the session cookie when the page
/// asking is on this host (`Origin`). `None`: the client sends `{"auth": token}` first. Either way
/// in the zone of `entry`, the upgrade request's ([`socket_entry`]).
pub async fn socket_credential(st: &crate::state::AppState, headers: &HeaderMap, entry: &Arc<Entry>) -> Result<Option<(String, Ctx)>, ApiError> {
    let rid = request_id(headers);
    if let Some(token) = bearer(headers) {
        let ctx = ctx_from_token(st, &token, rid, entry, false).await?;
        return Ok(Some((token, ctx)));
    }
    match crate::shell::session_cookie(headers, st.shell.secure) {
        Some(token) if crate::shell::origin_is_host(headers) => {
            let t = session_of(st, &token, &entry.address, false, Door::Elsewhere).await?;
            no_app_token(&t)?;
            if t.sid.is_none() || t.bound.is_some() || t.setup_only {
                return Err(ApiError(Error::Unauthorized("invalid session cookie".into())));
            }
            st.shell.check_host(headers, t.session.tenant).await?;
            let ctx = st
                .kernel
                .request_ctx_held(t.session.tenant, t.session.user, Some(t.session.token_version), rid, entry, t.held_on_socket())
                .await?
                .proved(t.step_up_at);
            Ok(Some((token, ctx)))
        }
        _ => Ok(None),
    }
}

/// How a socket's upgrade request came in: its credential, whichever it turns out to be, is checked
/// in this zone, at the upgrade and every time it is checked again.
pub async fn socket_entry(st: &crate::state::AppState, headers: &HeaderMap) -> Arc<Entry> {
    crate::zone::entry(st, headers, Credential::Socket).await
}

impl FromRequestParts<AppContext> for Auth {
    type Rejection = ApiError;

    async fn from_request_parts(parts: &mut Parts, state: &AppContext) -> Result<Self, Self::Rejection> {
        let st = app_state(state)?;
        let place = parts.extensions.get::<crate::state::Place>().cloned();
        let (mut ctx, _, token_app, records) = caller_with_app(&st, &parts.method, &parts.headers, place.as_ref(), Some(parts.uri.path())).await?;
        if ctx.agent.is_some() && parts.headers.contains_key("x-ferrum-app") {
            return Err(ApiError(Error::Forbidden(AGENTS_ONLY.into())));
        }
        not_outside_administration(parts.uri.path(), &ctx)?;
        // Administration where the zone keeps administrators out (crate::zones, level 2): refused as level 1 refuses,
        // naming where the whole workspace opens. Nobody is an administrator there, so nothing else is lost.
        if parts.uri.path().starts_with("/api/admin/") && !ctx.is_admin && ctx.zone.as_ref().is_some_and(|e| e.keeps_admins_out()) {
            return Err(ApiError(st.kernel.zone_refusal(ctx.tenant, &st.zones).await));
        }
        // A records key: its owner's rights narrowed to what it names, on records and metadata only.
        if let Some(grants) = records {
            if !records_may_call(parts.uri.path()) {
                return Err(ApiError(Error::Forbidden(RECORDS_ONLY.into())));
            }
            ctx.perms = Arc::new(ctx.perms.limited_to(&grants, &BTreeSet::new(), &ctx.schema));
            ctx.is_admin = false;
            // A records key is a program with a narrowed credential, never the person in person (S9 R12, R19).
            ctx.in_person = false;
        }
        // Support access is seen by the customer, request by request (crates/kernel/src/support.rs).
        if ctx.email.ends_with(ferrum_kernel::support::SUPPORT_DOMAIN) {
            let (grant, level) = st.kernel.support_level(&ctx).await?.ok_or_else(|| ApiError(Error::Unauthorized("this support access has ended".into())))?;
            let refused = !ferrum_kernel::support::reaches_records(&level) && parts.uri.path() != "/api/support/report";
            st.kernel.support_tried(&ctx, grant, parts.method.as_str(), parts.uri.path(), refused).await?;
            if refused {
                return Err(ApiError(Error::Forbidden(format!("{level} access reaches no records"))));
            }
        }
        match (token_app, parts.headers.get("x-ferrum-app")) {
            (Some(app), Some(header)) if header.as_bytes() != app.as_bytes() => {
                Err(ApiError(Error::Forbidden(format!("this token is {app}'s, not {}'s", header.to_str().unwrap_or("another app")))))
            }
            // An app token: as its app, as screens' calls are.
            (Some(app), _) => {
                let app = HeaderValue::from_str(&app).map_err(|_| ApiError(Error::Unauthorized("invalid session".into())))?;
                Ok(Auth(screen_ctx(&st, ctx, &app, parts.uri.path()).await?))
            }
            (None, Some(app)) => Ok(Auth(screen_ctx(&st, ctx, app, parts.uri.path()).await?)),
            (None, None) => Ok(Auth(ctx)),
        }
    }
}

/// [`Auth`] for a caller that is a program, never a browser page (`/mcp`): `Authorization: Bearer` only, so a page
/// cannot send a request there on the strength of the browser's cookie.
pub struct BearerAuth(pub Ctx);

impl FromRequestParts<AppContext> for BearerAuth {
    type Rejection = ApiError;

    async fn from_request_parts(parts: &mut Parts, state: &AppContext) -> Result<Self, Self::Rejection> {
        if bearer(&parts.headers).is_none() {
            return Err(ApiError(Error::Unauthorized("sign in with Authorization: Bearer; the browser's cookie is not taken here".into())));
        }
        Auth::from_request_parts(parts, state).await.map(|Auth(ctx)| BearerAuth(ctx))
    }
}

/// A call made from an app's screen (docs/plugins.md, "Pages an app brings"): only to records, metadata
/// and the app's own endpoints; with the user's rights narrowed to what the app declared; never
/// as an administrator.
async fn screen_ctx(st: &crate::state::AppState, mut ctx: Ctx, app: &HeaderValue, path: &str) -> Result<Ctx, ApiError> {
    let app = app.to_str().map_err(|_| ApiError(Error::invalid("bad X-Ferrum-App header")))?;
    // The app.rs middleware refuses other paths before any handler runs; this keeps the rule
    // where the narrowing is, for routers built without it (tests).
    if !screen_may_call(app, path) {
        return Err(ApiError(Error::Forbidden(format!("screens of {app} may not call {path}"))));
    }
    let Some((entities, own_entities)) = st.apps.screen_scope(ctx.tenant, app).await? else {
        return Err(ApiError(Error::Forbidden(format!("{app} has no screens in this workspace"))));
    };
    ctx.perms = Arc::new(ctx.perms.limited_to(&entities, &own_entities, &ctx.schema));
    ctx.is_admin = false;
    // An app's screen acts within its declaration, not with the person's whole rights (S9 R12, R19).
    ctx.in_person = false;
    Ok(ctx)
}

/// The caller of a setup route (`GET /api/auth/2fa`, `POST /2fa/begin`, `/2fa/enable`): a person at a screen (the
/// browser's cookie, or the page token bound to it), or the session that may only set up two-factor sign-in (then `.1`
/// holds it), which counts as a person at a screen for that setup and nowhere else. A key, a bare or OAuth token and an
/// app's token never change how a person signs in (docs/builder/decisions.md BD-85), and are refused.
pub struct SetupAuth(pub Ctx, pub Option<ferrum_kernel::auth::Session>);

/// `GET /api/auth/me`, which changes nothing: [`SetupAuth`]'s callers, and every credential [`caller_on`] takes, keys
/// among them (an API client reads the workspace's time zone and day there).
pub struct MeAuth(pub Ctx, pub Option<ferrum_kernel::auth::Session>);

impl FromRequestParts<AppContext> for SetupAuth {
    type Rejection = ApiError;

    async fn from_request_parts(parts: &mut Parts, state: &AppContext) -> Result<Self, Self::Rejection> {
        setup_caller(parts, state, false).await.map(|(ctx, setup)| SetupAuth(ctx, setup))
    }
}

impl FromRequestParts<AppContext> for MeAuth {
    type Rejection = ApiError;

    async fn from_request_parts(parts: &mut Parts, state: &AppContext) -> Result<Self, Self::Rejection> {
        setup_caller(parts, state, true).await.map(|(ctx, setup)| MeAuth(ctx, setup))
    }
}

/// [`SetupAuth`]; with `programs`, [`MeAuth`].
async fn setup_caller(parts: &Parts, state: &AppContext, programs: bool) -> Result<(Ctx, Option<ferrum_kernel::auth::Session>), ApiError> {
    let st = app_state(state)?;
    let rid = request_id(&parts.headers);
    let Some(token) = bearer(&parts.headers) else {
        // The session that may only set up a second factor is the sign-in page's cookie (API-K2): a person at a screen for
        // that setup and nowhere else; any other cookie is a full browser session.
        if let Some(cookie) = crate::shell::setup_cookie(&parts.headers, st.shell.secure) {
            if !crate::shell::may_change(&parts.method, &parts.headers) {
                return Err(ApiError(Error::Forbidden("this request did not come from this site's own pages".into())));
            }
            let t = session_of(&st, &cookie, &client_ip(&parts.headers), true, Door::Elsewhere).await?;
            no_app_token(&t)?;
            if !t.setup_only || t.sid.is_none() || t.bound.is_some() {
                return Err(ApiError(Error::Unauthorized("invalid session cookie".into())));
            }
            st.shell.check_host(&parts.headers, t.session.tenant).await?;
            let entry = crate::zone::entry(&st, &parts.headers, t.credential).await;
            let ctx =
                st.kernel.request_ctx_as(t.session.tenant, t.session.user, Some(t.session.token_version), rid, &entry, !programs).await?.proved(t.step_up_at);
            return Ok((ctx, Some(t.session)));
        }
        let (ctx, _) = caller(&st, parts).await?;
        return Ok((ctx, None));
    };
    let t = session_of(&st, &token, &client_ip(&parts.headers), true, Door::Elsewhere).await?;
    no_app_token(&t)?;
    no_agent(&t)?;
    if t.sid.is_some() {
        return Err(ApiError(Error::Unauthorized("this token works only as the browser's session cookie".into())));
    }
    if t.setup_only {
        return Err(ApiError(Error::Unauthorized("the session that sets up a second factor is the sign-in page's cookie, never a bearer".into())));
    }
    let screen = t.at_screen();
    if !screen && !programs {
        return Err(ApiError(Error::Forbidden("set up two-factor sign-in from a page of this site: a key or a token cannot".into())));
    }
    let entry = crate::zone::entry(&st, &parts.headers, t.credential).await;
    let ctx = st.kernel.request_ctx_as(t.session.tenant, t.session.user, Some(t.session.token_version), rid, &entry, screen).await?.proved(t.step_up_at);
    only_through_the_api(&st, &ctx, parts.method.as_str()).await?;
    Ok((ctx, None))
}

/// Where a records key may send requests: records and their metadata.
pub(crate) fn records_may_call(path: &str) -> bool {
    path.starts_with("/api/v1/") || path.starts_with("/api/meta/")
}

/// Where an app's screens may send requests: records, metadata and the app's own endpoints.
pub(crate) fn screen_may_call(app: &str, path: &str) -> bool {
    path.starts_with("/api/v1/")
        || path.starts_with("/api/meta/")
        || path.strip_prefix("/api/ext/").and_then(|r| r.strip_prefix(app)).is_some_and(|r| r.starts_with('/'))
}

/// `If-Match: "v3"` / `If-Match: 3` → expected document version.
pub fn if_match(headers: &HeaderMap) -> Result<Option<i64>, ApiError> {
    let Some(v) = headers.get(axum::http::header::IF_MATCH) else { return Ok(None) };
    let s = v.to_str().map_err(|_| ApiError(Error::invalid("bad If-Match header")))?.trim().trim_matches('"');
    let n = s.trim_start_matches("W/").trim_matches('"').trim_start_matches('v');
    n.parse::<i64>().map(Some).map_err(|_| ApiError(Error::invalid("If-Match must carry the document version, e.g. \"v3\"")))
}

/// The network a client address counts in (docs/builder/decisions.md BD-86): an IPv4 address's /24, an IPv6 address's
/// /64 (an IPv4 address written as IPv6 as IPv4), and `local` for a request with no address. Every limiter counts by it,
/// never by the address itself: one machine holds a whole /64.
pub fn net(addr: &str) -> String {
    match addr.parse::<std::net::IpAddr>().map(|ip| ip.to_canonical()) {
        Ok(std::net::IpAddr::V4(ip)) => {
            let [a, b, c, _] = ip.octets();
            format!("{a}.{b}.{c}.0/24")
        }
        Ok(std::net::IpAddr::V6(ip)) => {
            let s = ip.segments();
            format!("{:x}:{:x}:{:x}:{:x}::/64", s[0], s[1], s[2], s[3])
        }
        Err(_) => "local".into(),
    }
}

/// The network of the request's client ([`net`] of [`client_ip`]).
pub fn client_net(headers: &HeaderMap) -> String {
    net(&client_ip(headers))
}

/// What a limiter counts a workspace named in a request by (BD-86): its id once found, else nothing, so that a name made
/// up for each request makes no key of its own and counts on the caller's network alone.
pub async fn named_workspace(kernel: &ferrum_kernel::Kernel, slug: &str) -> String {
    let slug = slug.trim().to_ascii_lowercase();
    if slug.is_empty() || slug.len() > 63 || !slug.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-') {
        return String::new();
    }
    kernel.tenant_by_slug(&slug).await.map(|(id, _)| id.to_string()).unwrap_or_default()
}

/// What a limiter counts an address a caller sends by (BD-86): the address lower-cased once it has an address's form
/// and length, else nothing, so that what is not an address makes no key of its own.
pub fn named_address(email: &str) -> String {
    ferrum_kernel::value::email_address(email).unwrap_or_default()
}

/// How many proxies in front of the server append to `X-Forwarded-For`: none (browsers reach it directly) is 0; the
/// gateway alone is 1; a CDN or a load balancer before it makes 2 (`settings.proxy_hops`, at start and when it changes).
pub static PROXY_HOPS: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(1);

/// The client's address: as the outermost trusted proxy saw it, or with none in front the connection's own
/// ([`peer_address`]); `"local"` for a request that has none (behind proxies, one that came through none of them).
pub fn client_ip(headers: &HeaderMap) -> String {
    client_ip_behind(headers, PROXY_HOPS.load(std::sync::atomic::Ordering::Relaxed))
}

/// With no proxy in front (`proxy_hops` 0), an `X-Forwarded-For` is whatever the client wrote: the connection's own
/// address takes its place, so that [`client_ip`], and every limit, zone and network that goes by it, has the peer.
/// Outside every layer that reads the address (app.rs).
pub async fn peer_address(mut req: axum::extract::Request, next: axum::middleware::Next) -> axum::response::Response {
    if PROXY_HOPS.load(std::sync::atomic::Ordering::Relaxed) == 0 {
        let peer = req.extensions().get::<axum::extract::ConnectInfo<std::net::SocketAddr>>().map(|c| c.0.ip().to_canonical());
        let headers = req.headers_mut();
        headers.remove("x-forwarded-for");
        if let Some(ip) = peer.and_then(|ip| HeaderValue::from_str(&ip.to_string()).ok()) {
            headers.insert("x-forwarded-for", ip);
        }
    }
    next.run(req).await
}

/// The entry `hops` from the right of `X-Forwarded-For`: what a client puts there itself lies to
/// its left and is never taken; behind fewer proxies than that, the leftmost entry.
fn client_ip_behind(headers: &HeaderMap, hops: usize) -> String {
    let entries: Vec<&str> =
        headers.get_all("x-forwarded-for").iter().filter_map(|v| v.to_str().ok()).flat_map(|v| v.split(',')).map(str::trim).filter(|e| !e.is_empty()).collect();
    entries.get(entries.len().saturating_sub(hops.max(1))).map_or_else(|| "local".into(), |e| e.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_client_is_where_the_trusted_proxies_say() {
        let headers = |values: &[&str]| {
            let mut h = HeaderMap::new();
            for v in values {
                h.append("x-forwarded-for", v.parse().unwrap());
            }
            h
        };
        assert_eq!(client_ip_behind(&headers(&[]), 1), "local");
        assert_eq!(client_ip_behind(&headers(&["203.0.113.7"]), 1), "203.0.113.7");
        // The client wrote 198.51.100.1 itself; the gateway appended what it saw.
        assert_eq!(client_ip_behind(&headers(&["198.51.100.1, 203.0.113.7"]), 1), "203.0.113.7");
        // Behind a CDN: the client, then the CDN's edge as the gateway saw it.
        let cdn = headers(&["198.51.100.1, 203.0.113.7", "192.0.2.10"]);
        assert_eq!((client_ip_behind(&cdn, 1), client_ip_behind(&cdn, 2)), ("192.0.2.10".into(), "203.0.113.7".into()));
        assert_eq!(client_ip_behind(&headers(&["203.0.113.7"]), 2), "203.0.113.7", "fewer proxies than configured");
        assert_eq!(client_ip_behind(&headers(&[" , "]), 1), "local");
    }

    #[test]
    fn a_client_counts_in_its_network() {
        assert_eq!(net("203.0.113.7"), "203.0.113.0/24");
        assert_eq!(net("203.0.113.250"), net("203.0.113.7"), "one /24");
        assert_eq!(net("2001:db8:5:6::1"), "2001:db8:5:6::/64");
        assert_eq!(net("2001:db8:5:6:ffff:ffff:ffff:ffff"), net("2001:db8:5:6::1"), "one /64");
        assert_eq!(net("::ffff:203.0.113.7"), "203.0.113.0/24", "an IPv4 address written as IPv6");
        assert_eq!((net("local"), net("not an address")), ("local".to_string(), "local".to_string()));
    }

    #[test]
    fn screens_are_decided_by_claims() {
        // The cookie (`sid`) and the page token bound to it (`bsid`, neither `app` nor `client_id`) are screens.
        assert!(screen_by_claims(Credential::Cookie, false));
        assert!(screen_by_claims(Credential::Token, true));
        // A bare bearer token from an API sign-in, an app token, an OAuth app token, an API key, SCIM, DAV, a socket.
        assert!(!screen_by_claims(Credential::Token, false));
        for c in [Credential::AppToken, Credential::OAuth, Credential::ApiKey, Credential::Scim, Credential::Dav, Credential::Socket] {
            assert!(!screen_by_claims(c, true), "{c:?}");
        }
    }

    #[test]
    fn a_narrowed_key_passes_only_the_capability_door() {
        assert!(narrowed_key_at(true, Door::Capabilities).is_ok());
        assert!(matches!(narrowed_key_at(true, Door::Elsewhere), Err(ApiError(Error::Forbidden(_)))));
        assert!(narrowed_key_at(false, Door::Elsewhere).is_ok() && narrowed_key_at(false, Door::Capabilities).is_ok(), "a whole key, as before");
    }

    #[test]
    fn agents_call_only_their_routes() {
        use axum::http::Method as M;
        let id = "0195f5d0-0000-7000-8000-000000000000";
        for (m, p) in [
            (M::POST, "/mcp".to_string()),
            (M::GET, "/api/v1/Customer".into()),
            (M::HEAD, format!("/api/v1/Customer/{id}")),
            (M::GET, format!("/api/v1/Customer/{id}/audit")),
            (M::GET, "/api/v1/Customer/_duplicates".into()),
            (M::POST, "/api/v1/Customer/_calc".into()),
            (M::GET, "/api/meta".into()),
            (M::GET, "/api/meta/Customer".into()),
            (M::GET, "/api/search".into()),
            (M::GET, "/api/app/studio/catalog/selling.quote.submit".into()),
            (M::POST, "/api/app/studio/catalog/selling.quote.submit/invoke".into()),
            (M::GET, "/api/capabilities".into()),
            (M::GET, "/api/capabilities/selling.quote.submit".into()),
            (M::POST, "/api/capabilities/selling.quote.submit/invoke".into()),
            (M::GET, format!("/api/agent-requests/{id}")),
            (M::POST, format!("/api/agent-requests/{id}/cancel")),
        ] {
            assert!(agent_may_call(&m, &p), "{m} {p}");
        }
        for (m, p) in [
            (M::GET, "/mcp".to_string()),
            (M::POST, "/api/v1/Customer".into()),
            (M::PUT, format!("/api/v1/Customer/{id}")),
            (M::DELETE, format!("/api/v1/Customer/{id}")),
            (M::POST, format!("/api/v1/Customer/{id}/submit")),
            (M::GET, "/api/auth/me".into()),
            (M::POST, "/api/auth/api_keys".into()),
            (M::POST, "/api/agents".into()),
            (M::GET, "/api/admin/users".into()),
            (M::POST, "/api/oauth/authorize".into()),
            (M::GET, "/api/v1/Customer/x/y/z".into()),
            // Decoded before it is matched: an encoded dot segment, slash or backslash is no route of theirs.
            (M::GET, "/api/v1/%2e%2e/admin".into()),
            (M::GET, "/api/meta/..%2fadmin".into()),
            (M::GET, "/api/v1/Customer%2Fsecret".into()),
            (M::GET, "/api//v1/Customer".into()),
            (M::GET, "/api/meta/%5c".into()),
            (M::GET, "/api/meta/%zz".into()),
            (M::GET, "/api/agent-requests/x/decide".into()),
            (M::POST, format!("/api/agent-requests/{id}/decide")),
            // Only an id names a record or a request: an entity's other routes are no agent's.
            (M::GET, "/api/v1/Customer/_export".into()),
            (M::HEAD, "/api/v1/Customer/_export".into()),
            (M::GET, "/api/v1/Customer/x/audit".into()),
            (M::GET, "/api/agent-requests/x".into()),
            (M::POST, "/api/agent-requests/x/cancel".into()),
            // A person's webhooks are their own standing configuration (S14-1): no agent makes, reads or replays one.
            (M::GET, "/api/webhooks".into()),
            (M::POST, "/api/webhooks".into()),
            (M::GET, "/api/webhooks/topics".into()),
            (M::GET, "/api/webhooks/sample".into()),
            (M::DELETE, format!("/api/webhooks/{id}")),
            (M::GET, format!("/api/webhooks/{id}/deliveries")),
            (M::POST, format!("/api/webhooks/{id}/deliveries/{id}/replay")),
            (M::POST, "/api/capabilities".into()),
            (M::GET, "/api/capabilities/x/invoke".into()),
            // Files held back by the malware scanner are an administrator's at a screen (S7-P1).
            (M::GET, "/api/admin/files/quarantined".into()),
            (M::POST, format!("/api/admin/files/{id}/release")),
        ] {
            assert!(!agent_may_call(&m, &p), "{m} {p}");
        }
        assert!(agent_may_call(&M::GET, "/api/v1/Sales%20Invoice"), "an encoded space is a segment's own");
    }

    #[test]
    fn records_keys_call_records_and_metadata() {
        assert!(records_may_call("/api/v1/Customer") && records_may_call("/api/meta/Customer"));
        for path in ["/api/admin/users", "/api/auth/api_keys", "/api/ext/board/cards", "/api/reports/receivables", "/api/v1", "/api/apps"] {
            assert!(!records_may_call(path), "{path}");
        }
    }

    #[test]
    fn screens_call_records_metadata_and_their_own_endpoints() {
        for path in ["/api/v1/Customer", "/api/meta/Customer", "/api/meta/contributions/board.card", "/api/ext/board/cards"] {
            assert!(screen_may_call("board", path), "{path}");
        }
        for path in ["/api/admin/users", "/api/auth/me", "/api/apps", "/api/ext/other/x", "/api/ext/boardx/x", "/api/ext/board", "/api/v1"] {
            assert!(!screen_may_call("board", path), "{path}");
        }
    }
}
