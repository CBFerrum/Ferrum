//! The shell's addresses (docs/plan/apps-ui.md §6, §10.2): `/` and every app route, the files
//! of interface releases (`/_ui/`) and of the platform (`/_shell/`), sign-in, `/open/{entity}/{id}`,
//! and the launcher's data (`/api/shell`).

use crate::error::{ApiError, ApiResult};
use crate::extract::{Auth, caller_on};
use crate::shell::{self, Place, ShellApp, may_use, status_page};
use crate::state::{AppState, app_state};
use axum::Json;
use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, HeaderValue, Method, StatusCode, Uri, header};
use axum::response::{IntoResponse, Redirect, Response};
use bytes::Bytes;
use ferrum_kernel::{Ctx, Error};
use loco_rs::app::AppContext;
use loco_rs::controller::Routes;
use serde::Deserialize;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use uuid::Uuid;

/// A path segment, percent-encoded.
fn seg(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || b"-._~".contains(&b) {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

fn path_and_query(uri: &Uri) -> String {
    uri.path_and_query().map_or_else(|| uri.path().to_string(), |p| p.as_str().to_string())
}

fn to_login(uri: &Uri) -> Response {
    Redirect::to(&format!("/login?next={}", seg(&path_and_query(uri)))).into_response()
}

fn not_found(path: &str) -> Response {
    if path.starts_with("/api/") {
        return ApiError(Error::NotFound(format!("no such endpoint: {path}"))).into_response();
    }
    (StatusCode::NOT_FOUND, "Not found").into_response()
}

/// A host the cluster does not know (shapes B and C).
fn nowhere() -> Response {
    status_page(StatusCode::NOT_FOUND, "No workspace here", "This address does not lead to a workspace. Check the link, or ask whoever sent it.", &[], None)
}

/// Shapes B and C: members sign in once, at the accounts host. On there with a fresh `state`,
/// which this host keeps in a cookie of that sign-in's own with where to come back to (an address
/// too long for a cookie comes back home); after someone signed out here, the accounts host asks
/// which account rather than going straight back in.
fn to_accounts(st: &AppState, headers: &HeaderMap, accounts: &str, next: &str) -> Response {
    use base64::Engine;
    let b64 = base64::engine::general_purpose::URL_SAFE_NO_PAD;
    let secure = st.shell.secure;
    let state = Uuid::new_v4().simple().to_string();
    let host = shell::request_host(headers).unwrap_or_default();
    let prompt = if shell::cookie(headers, shell::signed_out_cookie_name(secure)).is_some() { "select_account" } else { "none" };
    let mut res = Redirect::to(&format!("{accounts}/authorize?host={}&state={state}&prompt={prompt}", seg(host))).into_response();
    let kept = format!("{state}.{}", b64.encode(if next.len() > 512 { "/" } else { next }));
    if let Some(name) = shell::auth_cookie_for(secure, &state) {
        res.headers_mut().append(header::SET_COOKIE, shell::host_cookie(secure, &name, &kept, std::time::Duration::from_secs(600)));
    }
    res
}

/// `/_auth/callback?code=…&state=…` (shapes B and C): the accounts host sends the browser back with
/// a one-use code for this host, which becomes this host's own session.
async fn auth_callback(st: &AppState, headers: &HeaderMap, q: &[(String, String)]) -> ApiResult<Response> {
    use base64::Engine;
    let secure = st.shell.secure;
    let name = query(q, "state").and_then(|state| shell::auth_cookie_for(secure, state));
    let failed = |message: &str| {
        let mut res = status_page(StatusCode::BAD_REQUEST, "Signing in did not finish", message, &[("Sign in again", "/login")], None);
        if let Some(name) = &name {
            res.headers_mut().append(header::SET_COOKIE, shell::host_cookie(secure, name, "", std::time::Duration::ZERO));
        }
        res
    };
    let Place::Workspace(tenant) = st.shell.place(headers).await? else { return Ok(nowhere()) };
    // No session starts on an address that is going away.
    if st.shell.leaving(headers).await?.is_some() {
        return Ok(failed("This address is going away. Sign in at the workspace's new address."));
    }
    let (Some(code), Some(state)) = (query(q, "code"), query(q, "state")) else { return Ok(failed("The link is incomplete.")) };
    let kept = name.as_deref().and_then(|n| shell::cookie(headers, n)).unwrap_or_default();
    let (kept_state, next) = kept.split_once('.').unwrap_or_default();
    // Only the browser that set off from here comes back: no one else's sign-in lands in it.
    if kept_state.is_empty() || !super::system::same_secret(kept_state, state) {
        return Ok(failed("It took too long, or was started in another browser. Sign in again."));
    }
    let next = base64::engine::general_purpose::URL_SAFE_NO_PAD.decode(next).ok().and_then(|b| String::from_utf8(b).ok()).unwrap_or_else(|| "/".into());
    // Host codes are members' alone: where staff are refused, one is answered as expired and left unused.
    if crate::zone::refuses_staff(st, headers).await {
        return Ok(failed("The link has expired or was used already. Sign in again."));
    }
    let s = match st.kernel.redeem_host_code(code, shell::request_host(headers).unwrap_or_default()).await {
        Ok(s) if s.tenant == tenant => s,
        _ => return Ok(failed("The link has expired or was used already. Sign in again.")),
    };
    // A code made on the accounts host becomes no staff session where the zone admits no staff.
    let Ok(entry) = crate::zone::sign_in(st, headers, s.tenant, s.user).await else {
        return Ok(failed("The link has expired or was used already. Sign in again."));
    };
    let ua = headers.get(header::USER_AGENT).and_then(|v| v.to_str().ok()).unwrap_or_default();
    let ttl = st.shell.session_ttl();
    st.kernel.record_sign_in(s.tenant, s.user, "signed_in", "accounts", &crate::zone::arrival(st, headers).await).await?;
    let sid = st.kernel.open_session_proved(&s, ttl, ua, &crate::extract::client_ip(headers), None, entry.name(), None, &["accounts"]).await?;
    let mut res = Redirect::to(&shell::safe_next(&next)).into_response();
    let h = res.headers_mut();
    h.append(header::SET_COOKIE, shell::set_cookie(secure, &super::auth::device_token(st, &s, ttl.as_secs(), "sid", sid)?, ttl));
    if let Some(name) = &name {
        h.append(header::SET_COOKIE, shell::host_cookie(secure, name, "", std::time::Duration::ZERO));
    }
    h.append(header::SET_COOKIE, shell::host_cookie(secure, shell::signed_out_cookie_name(secure), "", std::time::Duration::ZERO));
    h.insert(header::REFERRER_POLICY, HeaderValue::from_static("no-referrer"));
    h.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    Ok(res)
}

/// `/_auth/sign-in?next=…` on a site host (docs/builder/decisions.md BD-89): on to the workspace's portal host, which
/// hands the sign-in back to this host; the state this browser keeps here makes sure the one that comes back is it.
async fn site_sign_in(st: &AppState, headers: &HeaderMap, tenant: Uuid, q: &[(String, String)]) -> ApiResult<Response> {
    use base64::Engine;
    let Some(portal) = st.kernel.sign_in_host(tenant).await? else { return Ok(nowhere()) };
    let state = Uuid::new_v4().simple().to_string();
    let here = shell::request_host(headers).unwrap_or_default();
    let next = query(q, "next").unwrap_or("/");
    let to = format!("{}/_auth/handoff?host={}&state={state}", moved_origin(st, &portal, headers), seg(here));
    let mut res = Redirect::to(&to).into_response();
    let kept = format!("{state}.{}", base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(if next.len() > 512 { "/" } else { next }));
    if let Some(name) = shell::auth_cookie_for(st.shell.secure, &state) {
        res.headers_mut().append(header::SET_COOKIE, shell::host_cookie(st.shell.secure, &name, &kept, std::time::Duration::from_secs(600)));
    }
    Ok(res)
}

/// `/_auth/handoff?host=…&state=…` on the portal (or workspace) host (BD-89): signed in, the person is sent to `host` with
/// a one-use code for it, when `host` is a live site address of this workspace; anything else mints nothing.
async fn handoff(st: &AppState, headers: &HeaderMap, uri: &Uri, q: &[(String, String)]) -> ApiResult<Response> {
    let refused = || {
        status_page(
            StatusCode::BAD_REQUEST,
            "This address is not one of this workspace's",
            "Nothing was signed in. Go back to the site and try again.",
            &[],
            None,
        )
    };
    let (Some(host), Some(state)) = (query(q, "host"), query(q, "state")) else { return Ok(refused()) };
    if state.is_empty() || state.len() > 64 || !state.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Ok(refused());
    }
    // Only the browser's own session cookie: a key or a program's token beside it is refused, never preferred.
    if headers.contains_key(header::AUTHORIZATION) {
        return Ok(refused());
    }
    st.login_limiter.check_from(headers, "site-sign-in").await?;
    // Not signed in here: the sign-in page, which comes back to this address.
    let (ctx, _, _) = match person(st, headers, uri).await {
        Ok(p) => p,
        Err(r) => return Ok(r),
    };
    // A member of staff holds no site session (BD-89): sent to the workspace's own address instead, nothing minted.
    if !ctx.outside {
        let to = st.kernel.staff_host(ctx.tenant).await?.map(|h| format!("{}/", moved_origin(st, &h, headers))).unwrap_or_else(|| "/".into());
        return Ok(status_page(
            StatusCode::FORBIDDEN,
            "Staff do not sign in on the workspace's sites",
            &format!("Your account is a staff account: use the workspace at {to}"),
            &[("Go to the workspace", &to)],
            None,
        ));
    }
    let Some(host) = ferrum_kernel::shell::normalize_host(host) else { return Ok(refused()) };
    // A code is minted for a portal person alone: a guest is refused here, not only when it is taken.
    if !st.kernel.is_site_host_of(ctx.tenant, &host).await? || st.kernel.user_kind(ctx.tenant, ctx.user).await? != "portal" {
        return Ok(refused());
    }
    let session = ferrum_kernel::auth::Session { tenant: ctx.tenant, user: ctx.user, token_version: st.kernel.token_version(ctx.tenant, ctx.user).await? };
    let code = st.kernel.mint_host_code(&session, None, &host).await?;
    let mut res = Redirect::to(&format!("{}/_auth/callback?code={}&state={state}", moved_origin(st, &host, headers), seg(&code))).into_response();
    res.headers_mut().insert(header::REFERRER_POLICY, HeaderValue::from_static("no-referrer"));
    res.headers_mut().insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    Ok(res)
}

/// `/_auth/callback?code=…&state=…` on a site host (BD-89): the code the portal minted for this host, taken once, by the
/// browser that set off from here, becomes a session that works on this host alone, as its person's customer self.
async fn site_callback(st: &AppState, headers: &HeaderMap, tenant: Uuid, q: &[(String, String)]) -> ApiResult<Response> {
    use base64::Engine;
    let secure = st.shell.secure;
    let name = query(q, "state").and_then(|state| shell::auth_cookie_for(secure, state));
    let failed = |message: &str| {
        let mut res = status_page(StatusCode::BAD_REQUEST, "Signing in did not finish", message, &[("Sign in again", "/_auth/sign-in")], None);
        if let Some(name) = &name {
            res.headers_mut().append(header::SET_COOKIE, shell::host_cookie(secure, name, "", std::time::Duration::ZERO));
        }
        res
    };
    st.login_limiter.check_from(headers, "site-sign-in").await?;
    let (Some(code), Some(state)) = (query(q, "code"), query(q, "state")) else { return Ok(failed("The link is incomplete.")) };
    let kept = name.as_deref().and_then(|n| shell::cookie(headers, n)).unwrap_or_default();
    let (kept_state, next) = kept.split_once('.').unwrap_or_default();
    // Only the browser that set off from here comes back; the code is spent either way.
    if kept_state.is_empty() || !super::system::same_secret(kept_state, state) {
        let _ = st.kernel.redeem_site_code(code, shell::request_host(headers).unwrap_or_default()).await;
        return Ok(failed("It took too long, or was started in another browser. Sign in again."));
    }
    let next = base64::engine::general_purpose::URL_SAFE_NO_PAD.decode(next).ok().and_then(|b| String::from_utf8(b).ok()).unwrap_or_else(|| "/".into());
    let host = shell::request_host(headers).unwrap_or_default();
    let s = match st.kernel.redeem_site_code(code, host).await {
        Ok(s) if s.tenant == tenant => s,
        _ => return Ok(failed("The link has expired or was used already. Sign in again.")),
    };
    let ua = headers.get(header::USER_AGENT).and_then(|v| v.to_str().ok()).unwrap_or_default();
    let ttl = st.shell.session_ttl();
    st.kernel.record_sign_in(s.tenant, s.user, "signed_in", "site", &crate::zone::arrival(st, headers).await).await?;
    let sid = st.kernel.open_site_session(&s, ttl, ua, &crate::extract::client_ip(headers), host).await?;
    let mut res = Redirect::to(&shell::safe_next(&next)).into_response();
    let h = res.headers_mut();
    h.append(header::SET_COOKIE, shell::set_cookie(secure, &super::auth::device_token(st, &s, ttl.as_secs(), "sid", sid)?, ttl));
    if let Some(name) = &name {
        h.append(header::SET_COOKIE, shell::host_cookie(secure, name, "", std::time::Duration::ZERO));
    }
    h.insert(header::REFERRER_POLICY, HeaderValue::from_static("no-referrer"));
    h.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    Ok(res)
}

/// `POST /_auth/sign-out` on a site host (BD-89): ends this browser's site session there and clears its cookie.
async fn site_sign_out(st: &AppState, headers: &HeaderMap) -> ApiResult<Response> {
    let Place::Site(tenant, _) = st.shell.place(headers).await? else { return Ok(StatusCode::NOT_FOUND.into_response()) };
    if !shell::may_change(&Method::POST, headers) {
        return Err(ApiError(Error::Forbidden("this request did not come from this site's own pages".into())));
    }
    if let Some((_, sid)) = crate::extract::site_person(st, headers, tenant).await {
        st.kernel.end_session(tenant, sid).await?;
    }
    let mut res = Redirect::to("/").into_response();
    res.headers_mut().append(header::SET_COOKIE, shell::clear_cookie(st.shell.secure));
    Ok(res)
}

/// Where a moved address leads: the new host as this request reaches the server, so a server on a port of its own
/// (a development server, or an installation not on 443) redirects to that port and not to the default one.
fn moved_origin(st: &AppState, to: &str, headers: &HeaderMap) -> String {
    st.shell.origin_of(to, headers).unwrap_or_else(|| format!("{}://{to}", if st.shell.secure { "https" } else { "http" }))
}

/// Who is asking, for a page: the person of the browser session in the cookie, on a host that
/// serves the shell. `Err` is the response to send instead (sign-in, a redirect, a refusal).
async fn person(st: &AppState, headers: &HeaderMap, uri: &Uri) -> Result<(Ctx, Option<Uuid>, Place), Response> {
    let place = st.shell.place(headers).await.map_err(|e| ApiError(e).into_response())?;
    match &place {
        Place::Moved(Some(to)) => {
            return Err(Redirect::permanent(&format!("{}{}", moved_origin(st, to, headers), path_and_query(uri))).into_response());
        }
        Place::Moved(None) => {
            return Err(status_page(StatusCode::GONE, "This workspace has moved", "This address no longer leads to a workspace.", &[], None));
        }
        Place::Site(..) | Place::Accounts | Place::Hooks => return Err(not_found(uri.path())),
        Place::Nowhere => return Err(nowhere()),
        _ => {}
    }
    if shell::session_cookie(headers, st.shell.secure).is_none() {
        return Err(to_login(uri));
    }
    match caller_on(st, &Method::GET, headers).await {
        Ok((ctx, device)) => Ok((ctx, device, place)),
        Err(ApiError(Error::Unauthorized(_))) => Err(to_login(uri)),
        Err(e) => Err(e.into_response()),
    }
}

/// The bootstrap's facts about the person and the workspace, and the person's kind.
pub(crate) async fn page_bootstrap(
    st: &AppState,
    headers: &HeaderMap,
    ctx: &Ctx,
    device: Option<Uuid>,
    app: Value,
    kind_of_page: &str,
) -> Result<(Value, String), Response> {
    let err = |e: Error| ApiError(e).into_response();
    let ws = st.shell.workspace(ctx.tenant).await.map_err(err)?;
    let kind = st.shell.kind(ctx.tenant, ctx.user).await.map_err(err)?;
    let state = match device {
        Some(d) => st.kernel.check_session(ctx.tenant, ctx.user, d).await.map_err(err)?,
        None => ferrum_kernel::shell::SessionState { actor: None, step_up_at: None, host: None },
    };
    let host = shell::request_host(headers).unwrap_or_default();
    let mut boot = shell::bootstrap(&ws, host, ctx, &kind, &state, app, kind_of_page);
    let language = st.kernel.language_of(ctx.tenant, Some(ctx.user)).await.map_err(err)?;
    let own_zone = st.kernel.time_zone_of(ctx.tenant, ctx.user).await.map_err(err)?;
    boot["locale"] = shell::locale(language.as_deref(), &ctx.schema.timezone, own_zone.as_deref());
    // The workspace's own words in that language, over the interface's catalogs.
    let words = st.kernel.interface_words(ctx.tenant, language.as_deref().unwrap_or("en")).await.map_err(err)?;
    if !words.is_empty() {
        boot["locale"]["words"] = Value::Object(words);
    }
    // Where outside callers reach the workspace's endpoints (`/api/public/{workspace}/…`): the
    // hooks host (`FERRUM_HOOKS_HOST`, or `hooks.{base}`), else where the kernel's callbacks go.
    boot["api"]["hooks"] = json!(st.shell.hooks_origin(headers).or_else(|| st.kernel.settings.callback_base()));
    // Shapes B and C: the accounts host, where the person's other workspaces are.
    boot["api"]["accounts"] = json!(st.shell.accounts_origin(headers));
    // A host that belongs to one workspace (registered, or the server's one): what browsers keep
    // for its origin is that workspace's (§7.2). A shared host (shape A′) serves several in turn.
    boot["host"]["bound"] = json!(matches!(st.shell.place(headers).await, Ok(Place::Workspace(_) | Place::Portal(_))));
    // What this address shows (docs/operations.md, "Addresses of a workspace"), as far as the person may open it there: an
    // app their zone leaves out is never named. `main`: this is the workspace's main address (or its only one); `main_url`
    // leads there from an address that lists some apps only, for the rest.
    let (mut home, mut listed, mut label, mut main) = (None, None, None, true);
    if let Some(shown) = st.kernel.host_shown(host).await.map_err(err)? {
        let apps = st.apps.shell_apps_for(ctx).await.map_err(err)?;
        home = shown.shape.home.filter(|h| shell::home_route(&apps, ctx, &kind, h).is_some());
        listed = shown.shape.apps.map(|l| l.into_iter().filter(|id| apps.iter().any(|a| &a.id == id)).collect::<Vec<_>>());
        (label, main) = (shown.shape.label, shown.primary);
        if listed.is_some() && !main {
            let to = st.kernel.primary_host(ctx.tenant, "shell").await.map_err(err)?;
            boot["host"]["main_url"] = json!(to.and_then(|h| st.shell.origin_of(&h, headers)));
        }
    }
    boot["host"]["home"] = json!(home);
    boot["host"]["apps"] = json!(listed);
    boot["host"]["label"] = json!(label);
    boot["host"]["main"] = json!(main);
    // An address in its leaving period (docs/operations.md, "Changing or removing an address"): where the
    // workspace is now, and the moment this one stops serving, for the bar to say so.
    if let Some((to, until)) = st.shell.leaving(headers).await.map_err(err)? {
        boot["host"]["leaving"] = json!({"to": to, "until": until});
    }
    // The portal wears the workspace's brand: the address's, else the default (docs/builder/decisions.md BD-79).
    if kind_of_page == "portal" {
        boot["brand"] = brand_boot(st, ctx.tenant, &ws.slug, host).await.map_err(err)?;
    }
    // Web Push (§12.5): the key a device subscribes with, and whether this one has. None for
    // callers without a browser session, or a server whose vault is closed.
    boot["offline"] = offline(st, ctx, &kind).await.map_err(err)?;
    boot["push"] = match (device, st.kernel.vapid().await.map_err(err)?) {
        (Some(d), Some(v)) => json!({"key": v.public, "on": st.kernel.push_status(ctx, Some(d)).await.map_err(err)?.here}),
        _ => Value::Null,
    };
    Ok((boot, kind))
}

/// The person's offline lease (`shell::offline_lease`) under the workspace's policy.
async fn offline(st: &AppState, ctx: &Ctx, kind: &str) -> ferrum_kernel::Result<Value> {
    let mut tx = st.kernel.db.tenant_tx(ctx.tenant).await?;
    let (policy, token_version): (Option<Value>, i32) =
        sqlx::query_as("select t.settings->'offline', u.token_version from tenant t join app_user u on u.tenant_id = t.id where t.id = $1 and u.id = $2")
            .bind(ctx.tenant)
            .bind(ctx.user)
            .fetch_one(&mut *tx)
            .await?;
    tx.commit().await?;
    Ok(shell::offline_lease(policy.as_ref(), ctx.tenant, ctx.user, token_version, kind, chrono::Utc::now()))
}

/// `GET /api/shell/offline`: the lease again, for a page that stays open for days (a till).
async fn offline_lease(Auth(ctx): Auth, State(app): State<AppContext>) -> ApiResult<Response> {
    let st = app_state(&app)?;
    let kind = st.shell.kind(ctx.tenant, ctx.user).await?;
    Ok(Json(offline(&st, &ctx, &kind).await?).into_response())
}

/// `GET /`: the shell's Home; someone signed out signs in first.
async fn home(State(app): State<AppContext>, headers: HeaderMap, uri: Uri, Query(q): Query<Vec<(String, String)>>) -> ApiResult<Response> {
    let st = app_state(&app)?;
    // An isolated app's origin of its own (shape D) serves that app alone.
    if let Some(res) = super::origins::serve_app_host(&st, &headers, "").await? {
        return Ok(res);
    }
    let place = st.shell.place(&headers).await?;
    if let Some(res) = walled(&st, &headers, &place, "", false, &q).await? {
        return Ok(res);
    }
    match place {
        Place::Site(tenant, app_id) => return super::sites::private_if_carried(&st, &headers, site_page(&st, tenant, &app_id, &headers, &uri, "", q).await),
        Place::Portal(tenant) => return portal_root(&st, &headers, tenant).await,
        Place::Accounts => return super::accounts::home(&st, &headers).await,
        Place::Hooks | Place::Nowhere => return Ok(nowhere()),
        _ => {}
    }
    if shell::session_cookie(&headers, st.shell.secure).is_some()
        && let Ok((ctx, device)) = caller_on(&st, &Method::GET, &headers).await
    {
        if let Some(to) = address_home(&st, &headers, &ctx, &uri).await? {
            return Ok(found_at(&to));
        }
        return shell_page(&st, &headers, ctx, device, "", None).await;
    }
    Ok(to_login(&uri))
}

/// `/` on a portal address: the shortest public page of the app its `home` names (`/bookings/book/{workspace}/`, BD-87), so
/// the address is a booking site with nothing to remember; without one, the portal.
async fn portal_root(st: &AppState, headers: &HeaderMap, tenant: Uuid) -> ApiResult<Response> {
    let host = shell::request_host(headers).unwrap_or_default();
    if let Some(app) = st.kernel.portal_home(host).await? {
        let apps = st.apps.shell_apps(tenant).await?;
        let page = apps.iter().find(|a| a.id == app).and_then(|a| a.manifest.public_paths().last().map(|p| p.to_string()));
        if let Some(page) = page {
            let slug = st.shell.workspace(tenant).await?.slug.clone();
            return Ok(found_at(&format!("/{page}/{slug}/")));
        }
    }
    Ok(Redirect::to("/portal/").into_response())
}

/// `/` on an address whose `home` is an app (docs/operations.md, "Addresses of a workspace"): that app's page, for someone
/// who may open it there (a member with its roles, in a zone that shows it), the query kept; `None`: Home, as anywhere.
async fn address_home(st: &AppState, headers: &HeaderMap, ctx: &Ctx, uri: &Uri) -> ApiResult<Option<String>> {
    let Some(host) = shell::request_host(headers) else { return Ok(None) };
    let Some(home) = st.kernel.host_shown(host).await?.and_then(|s| s.shape.home) else { return Ok(None) };
    let kind = st.shell.kind(ctx.tenant, ctx.user).await?;
    let apps = st.apps.shell_apps_for(ctx).await?;
    Ok(shell::home_route(&apps, ctx, &kind, &home).map(|r| match uri.query() {
        Some(q) => format!("{r}?{q}"),
        None => r,
    }))
}

/// A `302` to a path of this host, which no cache keeps: where it leads depends on who asks and on settings that change.
fn found_at(to: &str) -> Response {
    let mut res = StatusCode::FOUND.into_response();
    if let Ok(location) = HeaderValue::from_str(to) {
        res.headers_mut().insert(header::LOCATION, location);
    }
    res.headers_mut().insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    res
}

/// The shell's own pages (`/`, `/store/`, `/admin/`, `/account/`, `/data/`), from the shell's
/// interface release; `scope`, the app whose records `/data/{app}/`
/// shows (its name and packages).
async fn shell_page(st: &AppState, headers: &HeaderMap, ctx: Ctx, device: Option<Uuid>, route: &str, scope: Option<Value>) -> ApiResult<Response> {
    let (boot_status, kind) = match page_bootstrap(st, headers, &ctx, device, json!(null), "status").await {
        Ok(b) => b,
        Err(r) => return Ok(r),
    };
    if kind == "portal" {
        return Ok(Redirect::to("/portal/").into_response());
    }
    if kind != "member" {
        return Ok(status_page(
            StatusCode::FORBIDDEN,
            "Nothing here for you",
            "This workspace has shared particular things with you; open them from the links you were sent.",
            &[],
            Some(&boot_status),
        ));
    }
    let Some(release) = st.shell.release_for(ctx.tenant, shell::SHELL_APP, shell::SHELL_VERSION).await? else {
        return Ok(status_page(
            StatusCode::SERVICE_UNAVAILABLE,
            "Home cannot open",
            "This server has no interface for the shell. An operator can add it (settings.ui_dir, which the image sets).",
            &[],
            Some(&boot_status),
        ));
    };
    let entry: ferrum_apps::ui::EntryTemplate =
        serde_json::from_value(release.entry.clone()).map_err(|e| ApiError(Error::internal(format!("the shell's release {}: {e}", release.digest))))?;
    let mut routes = serde_json::Map::new();
    routes.insert(String::new(), json!("/"));
    for r in shell::SHELL_ROUTES {
        routes.insert((*r).to_string(), json!(format!("/{r}/")));
    }
    let title = match route {
        _ if scope.is_some() => scope.as_ref().and_then(|s| s["title"].as_str()).unwrap_or("Records"),
        "store" => "Apps",
        "admin" => "Administration",
        "account" => "Account",
        "data" => "Records",
        _ => "Home",
    };
    let app_json = json!({"id": shell::SHELL_APP, "version": shell::SHELL_VERSION, "release": release.digest, "routes": routes, "entry": route, "title": title, "compact": false, "scope": scope});
    let (boot, _) = match page_bootstrap(st, headers, &ctx, device, app_json, "page").await {
        Ok(b) => b,
        Err(r) => return Ok(r),
    };
    // Apps' icons and screenshots come from the stores this server reads.
    let stores = st.apps.store_origins();
    let mut policy = shell::csp(None, &Value::Null);
    if !stores.is_empty() {
        policy = policy.replacen("img-src 'self' data: blob:", &format!("img-src 'self' data: blob: {}", stores.join(" ")), 1);
    }
    Ok(not_modified(headers, shell::entry_page(&entry, &boot, &policy)))
}

/// `/store/`, `/admin/`, `/account/`, `/data/…`: the shell's pages.
async fn shell_core(st: &AppState, headers: &HeaderMap, uri: &Uri, first: &str, rest: Option<&str>) -> ApiResult<Response> {
    let (ctx, device, _) = match person(st, headers, uri).await {
        Ok(p) => p,
        Err(r) => return Ok(r),
    };
    let Some(rest) = rest else {
        // `/admin?tab=…` keeps what it asked for on its way to `/admin/`.
        let q = uri.query().map(|q| format!("?{q}")).unwrap_or_default();
        return Ok(Redirect::permanent(&format!("/{first}/{q}")).into_response());
    };
    let mut scope = None;
    // `/data/{app}/…`: the records of an app without an interface of its own (beside the
    // records of any entity, `e/` and `r/`, and Customize).
    let (app_id, tail) = rest.split_once('/').unwrap_or((rest, ""));
    // `/data/{menu}/…`: the records of a workspace's own menu, as a records-only app's.
    if first == "data"
        && let Some(m) = shell::menu(&ctx, app_id)
    {
        let q = uri.query().map(|q| format!("?{q}")).unwrap_or_default();
        if rest == app_id {
            return Ok(Redirect::permanent(&format!("/data/{app_id}/{q}")).into_response());
        }
        if !shell::menu_reads(&ctx, m) {
            let boot = match page_bootstrap(st, headers, &ctx, device, json!(null), "status").await {
                Ok((b, _)) => b,
                Err(r) => return Ok(r),
            };
            return Ok(status_page(
                StatusCode::FORBIDDEN,
                "You cannot open this",
                "You do not have access to this app's records.",
                &[("Go to Home", "/")],
                Some(&boot),
            ));
        }
        let scope = Some(shell::menu_scope(m));
        return shell_page(st, headers, ctx, device, first, scope).await;
    }
    if first == "data" && !shell::DATA_PAGES.contains(&app_id) {
        let apps = st.apps.shell_apps_for(&ctx).await?;
        let q = uri.query().map(|q| format!("?{q}")).unwrap_or_default();
        let Some((app, packages)) = shell::records_app(&apps, app_id) else {
            // The app has an interface of its own now: the same page there (an app's records have
            // the same addresses under its route). Gone: records and lists by `/open`.
            let route = apps.iter().find(|a| a.id == app_id).and_then(|a| a.items("shell.app").find_map(|i| i.get("route").and_then(Value::as_str)));
            let to = match route {
                Some(route) => format!("/{route}/{tail}"),
                None => tail.strip_prefix("e/").map_or_else(|| "/data/".to_string(), |e| format!("/open/{e}")),
            };
            return Ok(Redirect::to(&format!("{to}{q}")).into_response());
        };
        if rest == app_id {
            return Ok(Redirect::permanent(&format!("/data/{app_id}/{q}")).into_response());
        }
        if !shell::reads_any(&ctx, &packages) {
            let boot = match page_bootstrap(st, headers, &ctx, device, json!(null), "status").await {
                Ok((b, _)) => b,
                Err(r) => return Ok(r),
            };
            return Ok(status_page(
                StatusCode::FORBIDDEN,
                "You cannot open this",
                "You do not have access to this app's records.",
                &[("Go to Home", "/")],
                Some(&boot),
            ));
        }
        scope = Some(json!({"app": app.id, "title": app.manifest.name, "packages": packages}));
    }
    shell_page(st, headers, ctx, device, first, scope).await
}

/// `GET /{*path}`: everything under the root no other route answers.
async fn page(
    State(app): State<AppContext>,
    headers: HeaderMap,
    uri: Uri,
    Path(path): Path<String>,
    Query(q): Query<Vec<(String, String)>>,
) -> ApiResult<Response> {
    let st = app_state(&app)?;
    // The link host answers `/go/` whatever else it is (accounts, hooks, a workspace's host).
    if st.shell.is_go(&headers, &path) {
        return go(&st, &headers, &uri).await;
    }
    if let Some(res) = super::origins::serve_app_host(&st, &headers, &path).await? {
        return Ok(res);
    }
    let origins = server_origins(&app, &st, &headers);
    let mut parts = path.splitn(2, '/');
    let first = parts.next().unwrap_or_default();
    let rest = parts.next();
    // A brand's stylesheet and files, on every host of its workspace (docs/builder/decisions.md BD-79).
    if first == "_brand" {
        return brand_asset(&st, &headers, rest.unwrap_or_default(), &q).await;
    }
    let place = st.shell.place(&headers).await?;
    if let Some(res) = walled(&st, &headers, &place, first, shell::public_page(&path).is_some(), &q).await? {
        return Ok(res);
    }
    match place {
        // A site host serves the platform's own scripts and sign-in return first (BD-87); the rest is the app's.
        Place::Site(tenant, app_id) if !matches!(first, "_shell" | "_auth") => {
            return super::sites::private_if_carried(&st, &headers, site_page(&st, tenant, &app_id, &headers, &uri, &path, q).await);
        }
        // The portal's host is the customer's whole public side: the portal, signing in, links to records, published
        // lists and every public page of its workspace (BD-87); the rest leads to the portal.
        Place::Portal(_)
            if !matches!(first, "portal" | "login" | "open" | "_ui" | "_shell" | "favicon.ico" | "public" | "_auth") && shell::public_page(&path).is_none() =>
        {
            return Ok(Redirect::to("/portal/").into_response());
        }
        // The accounts host has its own pages; the platform's files and interfaces as anywhere.
        Place::Accounts if !matches!(first, "_ui" | "_shell" | "favicon.ico") => return super::accounts::page(&st, &headers, &uri, first, rest, &q).await,
        Place::Hooks | Place::Nowhere if !matches!(first, "_shell" | "favicon.ico") => return Ok(nowhere()),
        _ => {}
    }
    // Administration where the zone keeps administrators out (crate::zones, level 2): the plain page.
    if first == "admin" && crate::zone::entry(&st, &headers, ferrum_kernel::zones::Credential::Cookie).await.keeps_admins_out() {
        let tenant = if let Place::Workspace(t) = place { Some(t) } else { None };
        return not_opened_here(&st, tenant).await;
    }
    if shell::SHELL_ROUTES.contains(&first) {
        return shell_core(&st, &headers, &uri, first, rest).await;
    }
    match first {
        "_ui" => return ui_file(&st, rest.unwrap_or_default(), &headers).await,
        "_isolated" => return isolated_file(&st, &origins, rest.unwrap_or_default(), &headers).await,
        "_shell" if rest == Some("app-icon.svg") => return Ok(app_icon(&q)),
        "_shell" => return platform_file(rest.unwrap_or_default(), query(&q, "v")),
        "sw.js" if rest.is_none() => return Ok(core_worker()),
        "manifest.webmanifest" if rest.is_none() => return manifest(&st, &headers, &q).await,
        "login" if rest.is_none() => return login(&st, &headers, &uri, &q).await,
        // A site's sign-in, handed from the portal (BD-89).
        "_auth" if matches!(place, Place::Site(..)) => {
            let Place::Site(tenant, _) = &place else { return Ok(not_found(uri.path())) };
            let res = match rest {
                Some("sign-in") => site_sign_in(&st, &headers, *tenant, &q).await,
                Some("callback") => site_callback(&st, &headers, *tenant, &q).await,
                _ => Ok(not_found(uri.path())),
            };
            return super::sites::private_if_carried(&st, &headers, res);
        }
        "_auth" if rest == Some("handoff") => return handoff(&st, &headers, &uri, &q).await,
        "_auth" if rest == Some("callback") => return auth_callback(&st, &headers, &q).await,
        // Browsers ask for it on pages without an icon: the platform's.
        "favicon.ico" if rest.is_none() => return Ok(Redirect::permanent("/_shell/v1/icon.svg").into_response()),
        "open" => return open(&st, &headers, &uri, rest.unwrap_or_default(), &q).await,
        "portal" => return portal(&st, &headers, &uri, rest).await,
        // A workspace's published list (controllers/lists.rs).
        "public" => {
            let bound = match st.shell.place(&headers).await? {
                Place::Workspace(t) | Place::Portal(t) => Some(t),
                _ => None,
            };
            let origin = shell::request_host(&headers).map(|h| format!("{}://{h}", if st.shell.secure { "https" } else { "http" }));
            return Ok(super::lists::page(&st.kernel, &st.public_limiter, &headers, rest.unwrap_or_default(), bound, &q, origin.as_deref()).await);
        }
        // The `/app/…` addresses still given out (controllers/legacy.rs); `/app/` comes here, slash and all.
        "app" => return Ok(super::legacy::answer(&uri)),
        // The assistant's page (controllers/assistant.rs), the side panel's and a phone's.
        "assistant" if rest.is_none_or(str::is_empty) => return super::assistant::page(&st, &headers, &uri).await,
        _ => {}
    }
    if !ferrum_apps::shell::is_route(first) || ferrum_apps::shell::is_reserved_route(first) {
        return Ok(not_found(uri.path()));
    }
    if let Some((app_id, public, rest)) = shell::public_page(&path) {
        return public_page(&st, &headers, &uri, app_id, public, rest).await;
    }
    let (ctx, device, _) = match person(&st, &headers, &uri).await {
        Ok(p) => p,
        // Signed out: a worker of the route removes itself.
        Err(_) if rest == Some("sw.js") => return Ok(worker_response(Bytes::from_static(shell::platform_file("kill-sw.js").expect("compiled in").1), first)),
        Err(r) => return Ok(r),
    };
    let apps = st.apps.shell_apps(ctx.tenant).await?;
    let found = shell::find_route(&apps, first);
    // An app the caller's zone leaves out (crate::zones, level 2): the plain page, naming where the whole workspace opens.
    if found.is_some_and(|(a, ..)| !shell::app_seen(&ctx, a)) && rest != Some("sw.js") {
        return not_opened_here(&st, Some(ctx.tenant)).await;
    }
    if rest == Some("sw.js") {
        return app_worker(&st, &ctx, found, first).await;
    }
    let Some((app, item, alias)) = found else {
        // A short path of the workspace (docs/operations.md, "Addresses of a workspace", short paths): asked only where no app's route is, so an app
        // that comes to claim the segment wins. On every `shell` address, for whoever is signed in there.
        let rest_raw = uri.path().strip_prefix(&format!("/{first}")).unwrap_or_default();
        if let Some(to) = shell::short_path_location(&st.kernel.short_paths(ctx.tenant).await?, first, rest_raw, uri.query()) {
            return Ok(found_at(&to));
        }
        let actions: Vec<(&str, &str)> = if ctx.is_admin { vec![("Open the App Manager", "/store/")] } else { vec![] };
        let (boot, _) = match page_bootstrap(&st, &headers, &ctx, device, json!(null), "status").await {
            Ok(b) => b,
            Err(r) => return Ok(r),
        };
        return Ok(status_page(
            StatusCode::NOT_FOUND,
            "Nothing is installed here",
            &format!("No app of this workspace lives at /{first}/."),
            &actions,
            Some(&boot),
        ));
    };
    let route = item.get("route").and_then(Value::as_str).unwrap_or(first);
    if alias {
        let q = uri.query().map(|q| format!("?{q}")).unwrap_or_default();
        return Ok(Redirect::permanent(&format!("/{route}/{}{q}", rest.unwrap_or_default())).into_response());
    }
    if rest.is_none() {
        let q = uri.query().map(|q| format!("?{q}")).unwrap_or_default();
        return Ok(Redirect::permanent(&format!("/{route}/{q}")).into_response());
    }
    let title = item.get("title").and_then(Value::as_str).unwrap_or(&app.id).to_string();
    let ws = st.shell.workspace(ctx.tenant).await?;
    let (boot_status, kind) = match page_bootstrap(&st, &headers, &ctx, device, json!(null), "status").await {
        Ok(b) => b,
        Err(r) => return Ok(r),
    };
    if ws.status != "active" {
        return Ok(status_page(
            StatusCode::FORBIDDEN,
            "This workspace is suspended",
            "Ask the workspace's owner to get in touch with the provider.",
            &[],
            Some(&boot_status),
        ));
    }
    if !may_use(&ctx, &kind, item) {
        if kind == "portal" {
            return Ok(Redirect::to("/portal/").into_response());
        }
        return Ok(status_page(
            StatusCode::FORBIDDEN,
            &format!("You do not have access to {title}"),
            "Ask an administrator of this workspace to give you access.",
            &[("Go to Home", "/")],
            Some(&boot_status),
        ));
    }
    // Development (`FERRUM_DEV_UI`): the app's pages from its developer's Vite server; an isolated
    // interface stays isolated, framed from there.
    if let Some(origin) = st.shell.dev_ui(ctx.tenant, &app.id) {
        if app.isolated {
            let app_json = json!({"id": app.id, "version": app.version, "release": "dev", "routes": shell::routes_of(app), "entry": route, "title": title, "compact": false, "isolated": true});
            let (boot, _) = match page_bootstrap(&st, &headers, &ctx, device, app_json, "page").await {
                Ok(b) => b,
                Err(r) => return Ok(r),
            };
            let under = format!("/{}{}", rest.unwrap_or_default(), uri.query().map(|q| format!("?{q}")).unwrap_or_default());
            return Ok(shell::isolated_dev_page(&boot, &title, &origin, &under));
        }
        let compact = item.get("compact").and_then(Value::as_bool).unwrap_or(false);
        return dev_page(&st, &headers, &ctx, device, app, route, &title, compact, &origin).await;
    }
    let mut release = st.shell.release_for(ctx.tenant, &app.id, &app.version).await?;
    if release.is_none() && app.bundled && st.apps.ensure_ui_release(ctx.tenant, &app.id, &app.version).await? {
        release = st.shell.release_for(ctx.tenant, &app.id, &app.version).await?;
    }
    let Some(release) = release else {
        return Ok(status_page(
            StatusCode::SERVICE_UNAVAILABLE,
            &format!("{title} cannot open"),
            &format!("This server has no interface for {} {}. An operator can add it (settings.ui_dir).", app.id, app.version),
            &[("Go to Home", "/")],
            Some(&boot_status),
        ));
    };
    // An interface the server does not trust runs in a sandboxed frame under the bar (U8).
    if app.isolated {
        let app_json = json!({
            "id": app.id,
            "version": app.version,
            "release": release.digest,
            "routes": shell::routes_of(app),
            "entry": route,
            "title": title,
            "compact": false,
            "isolated": true,
            "installable": item.get("installable").and_then(Value::as_bool).unwrap_or(false),
        });
        let (boot, _) = match page_bootstrap(&st, &headers, &ctx, device, app_json, "page").await {
            Ok(b) => b,
            Err(r) => return Ok(r),
        };
        // With an apps base (shape D) the app has an origin of its own, framed here.
        let own = st.shell.app_origin_for(&app.id, &ws.slug, shell::request_host(&headers).unwrap_or_default()).await?;
        let under = format!("/{}{}", rest.unwrap_or_default(), uri.query().map(|q| format!("?{q}")).unwrap_or_default());
        let framed = own.as_deref().map(|o| (o, under.as_str()));
        return Ok(not_modified(&headers, shell::isolated_page(&boot, &app.id, &release.digest, &title, &origins, framed)));
    }
    let entry: ferrum_apps::ui::EntryTemplate = match serde_json::from_value(release.entry.clone()) {
        Ok(e) => e,
        Err(e) => return Err(ApiError(Error::internal(format!("interface release {} of {}: {e}", release.digest, app.id)))),
    };
    let app_json = json!({
        "id": app.id,
        "version": app.version,
        "release": release.digest,
        "routes": shell::routes_of(app),
        "entry": route,
        "title": title,
        "compact": item.get("compact").and_then(Value::as_bool).unwrap_or(false),
        "installable": item.get("installable").and_then(Value::as_bool).unwrap_or(false),
    });
    let (boot, _) = match page_bootstrap(&st, &headers, &ctx, device, app_json, "page").await {
        Ok(b) => b,
        Err(r) => return Ok(r),
    };
    let res = shell::entry_page(&entry, &boot, &shell::csp(Some(app.manifest.as_ref()), &Value::Null));
    Ok(not_modified(&headers, res))
}

/// An app's page from its developer's Vite server (`ferrum-app dev --ui`, `FERRUM_DEV_UI` only): the
/// page that server gives, behind the real session, bar and bootstrap, its files and hot-reload
/// socket allowed from that server. Never cached; the release digest is `dev`.
#[allow(clippy::too_many_arguments)]
async fn dev_page(
    st: &AppState,
    headers: &HeaderMap,
    ctx: &Ctx,
    device: Option<Uuid>,
    app: &ShellApp,
    route: &str,
    title: &str,
    compact: bool,
    origin: &str,
) -> ApiResult<Response> {
    let failed = |why: String| status_page(StatusCode::BAD_GATEWAY, &format!("{title}'s development server"), &why, &[("Go to Home", "/")], None);
    let client = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(5))
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .map_err(|e| ApiError(Error::internal(e)))?;
    let html = match client.get(format!("{origin}/")).header(header::ACCEPT, "text/html").send().await {
        Ok(r) if r.status().is_success() => r.text().await.unwrap_or_default(),
        Ok(r) => return Ok(failed(format!("{origin} answered {}.", r.status()))),
        Err(_) => {
            return Ok(failed(format!(
                "{origin} does not answer. Start it in the app's ui/ (npm run dev), or point the app back at its release: ferrum-app dev --ui off --no-upload."
            )));
        }
    };
    let entry = match ferrum_apps::ui::dev_entry(&html, origin) {
        Ok(e) => e,
        Err(e) => return Ok(failed(e.to_string())),
    };
    let app_json =
        json!({"id": app.id, "version": app.version, "release": "dev", "routes": shell::routes_of(app), "entry": route, "title": title, "compact": compact});
    let (boot, _) = match page_bootstrap(st, headers, ctx, device, app_json, "page").await {
        Ok(b) => b,
        Err(r) => return Ok(r),
    };
    let policy = shell::dev_csp(&shell::csp(Some(app.manifest.as_ref()), &Value::Null), origin);
    let mut res = shell::entry_page(&entry, &boot, &policy);
    res.headers_mut().insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    Ok(res)
}

/// `/{page}/{workspace}/…`: a page anyone with a link may open (`shell.public`, §7.3), such as a
/// shared file or a meeting's guest page. The workspace comes from the path; a host that serves one
/// workspace serves only its own. No session is needed and none is used: no bar, no person.
async fn public_page(st: &AppState, headers: &HeaderMap, uri: &Uri, app_id: &str, page: &str, rest: &str) -> ApiResult<Response> {
    let gone = || {
        status_page(
            StatusCode::NOT_FOUND,
            "This link does not work",
            "It may have expired or been removed. Ask the person who sent it for a new one.",
            &[],
            None,
        )
    };
    let slug = rest.split('/').next().unwrap_or_default();
    // Counted per network and workspace once found; one that does not exist counts on the network alone (BD-86).
    let tenant = st.shell.workspace_by_slug(slug).await?;
    st.public_limiter.check_from(headers, &tenant.map(|t| t.to_string()).unwrap_or_default()).await?;
    let Some(tenant) = tenant else { return Ok(gone()) };
    match st.shell.place(headers).await? {
        Place::Workspace(t) | Place::Portal(t) if t != tenant => return Ok(gone()),
        Place::Moved(Some(to)) => {
            return Ok(Redirect::permanent(&format!("{}{}", moved_origin(st, &to, headers), path_and_query(uri))).into_response());
        }
        Place::Moved(None) | Place::Site(..) | Place::Accounts | Place::Hooks | Place::Nowhere => return Ok(gone()),
        Place::Workspace(_) | Place::Portal(_) | Place::Any => {}
    }
    let ws = st.shell.workspace(tenant).await?;
    if ws.status != "active" {
        return Ok(status_page(StatusCode::FORBIDDEN, "This workspace is suspended", "Its links work again once it is active.", &[], None));
    }
    let apps = st.apps.shell_apps(tenant).await?;
    // Installed, enabled, and at a version that has this page.
    let Some(app) = apps.iter().find(|a| a.id == app_id && a.manifest.public_paths().contains(&page)) else { return Ok(gone()) };
    let Some(release) = st.shell.release_for(tenant, &app.id, &app.version).await? else {
        return Ok(status_page(
            StatusCode::SERVICE_UNAVAILABLE,
            "This page cannot open",
            "The server has no interface for it yet. Try again in a while.",
            &[],
            None,
        ));
    };
    let entry: ferrum_apps::ui::EntryTemplate = serde_json::from_value(release.entry.clone())
        .map_err(|e| ApiError(Error::internal(format!("interface release {} of {}: {e}", release.digest, app.id))))?;
    let title = app
        .items("shell.public")
        .find(|i| i.get("path").and_then(Value::as_str) == Some(page))
        .and_then(|i| i.get("title").and_then(Value::as_str))
        .unwrap_or(&app.manifest.name);
    let app_json = json!({
        "id": app.id,
        "version": app.version,
        "release": release.digest,
        "routes": shell::routes_of(app),
        "entry": page.split('/').next().unwrap_or(page),
        "title": title,
        "compact": true,
    });
    let timezone = st.kernel.registry.schema(tenant).await?.timezone.clone();
    let mut boot = shell::public_bootstrap(&ws, shell::request_host(headers).unwrap_or_default(), &timezone, app_json, page);
    // The visitor's language among those the workspace offers (BD-87): asked in the address, else kept from before,
    // else the browser's; the address's is kept for the next page unless the page is framed.
    let offered = st.kernel.public_languages(tenant).await?;
    let pairs: Vec<(&str, &str)> = uri.query().unwrap_or_default().split('&').filter_map(|kv| kv.split_once('=')).collect();
    let framed = pairs.iter().any(|(k, v)| *k == "embed" && *v == "1");
    let offered_as = |tag: &str| offered.iter().find(|o| o.eq_ignore_ascii_case(tag)).cloned();
    let asked_here = pairs.iter().find(|(k, _)| *k == "lang").and_then(|(_, v)| offered_as(v).filter(|_| ferrum_kernel::lang::valid_code(&v.to_lowercase())));
    let mut asked: Vec<String> = asked_here.iter().cloned().collect();
    if let Some(kept) = shell::cookie(headers, shell::lang_cookie_name(st.shell.secure)).and_then(|c| offered_as(&c)) {
        asked.push(kept);
    }
    asked.extend(ferrum_kernel::lang::accepted(headers.get(header::ACCEPT_LANGUAGE).and_then(|v| v.to_str().ok()).unwrap_or_default()));
    let language = ferrum_kernel::lang::choose(&offered, &asked);
    boot["locale"] = shell::locale(Some(&language), &timezone, None);
    boot["locale"]["languages"] = json!(offered);
    let words = st.kernel.interface_words(tenant, &language).await?;
    if !words.is_empty() {
        boot["locale"]["words"] = Value::Object(words);
    }
    boot["brand"] = brand_boot(st, tenant, &ws.slug, shell::request_host(headers).unwrap_or_default()).await?;
    // Framed by the workspace's own addresses, and by the sites its Embedding for this page names (BD-80). Opened to
    // be framed (`?embed=1`), the page posts its height to those (runtime.js).
    let tail = rest.split_once('/').map(|(_, t)| t).unwrap_or_default();
    let frames = public_frames(st, tenant, &format!("{page}/{tail}")).await?;
    if uri.query().is_some_and(|q| q.split('&').any(|kv| kv == "embed=1")) {
        boot["embed"] = json!({"origins": frames});
    }
    let csp = framed_by(shell::csp(Some(app.manifest.as_ref()), &Value::Null), &frames);
    let mut res = not_modified(headers, shell::public_entry_page(&entry, &boot, &csp));
    if let Some(tag) = asked_here.filter(|_| !framed) {
        res.headers_mut().append(header::SET_COOKIE, shell::lang_cookie(st.shell.secure, &tag));
    }
    Ok(res)
}

/// The origins that may frame public page `path` of `tenant` (its address after the workspace, `forms/f/contact`;
/// docs/builder/decisions.md BD-80): each live address of the workspace that serves pages, then the origins of the
/// workspace's Embedding whose page is `path` or its longest start. Never another workspace's.
pub async fn public_frames(st: &AppState, tenant: Uuid, path: &str) -> ferrum_kernel::Result<Vec<String>> {
    let scheme = if st.shell.secure { "https" } else { "http" };
    let mut out: Vec<String> = st.kernel.page_hosts(tenant).await?.into_iter().map(|h| format!("{scheme}://{h}")).collect();
    for o in st.kernel.embedders(tenant, path).await? {
        if !out.contains(&o) {
            out.push(o);
        }
    }
    Ok(out)
}

/// A site page's policy: framed by nobody, and showing in frames only its own origin and the workspace's addresses
/// `own` (its own forms and booking pages, BD-80).
pub fn site_csp(own: &[String]) -> String {
    let own: String = own.iter().map(|o| format!(" {o}")).collect();
    SITE_CSP.replacen("connect-src 'self';", &format!("connect-src 'self'; frame-src 'self'{own};"), 1)
}

/// A page's policy with `origins` added to the sites that may frame it (none: as it was).
pub fn framed_by(csp: String, origins: &[String]) -> String {
    if origins.is_empty() {
        return csp;
    }
    let others = format!("frame-ancestors 'self' {}", origins.join(" "));
    match csp.contains("frame-ancestors 'self'") {
        true => csp.replacen("frame-ancestors 'self'", &others, 1),
        false => csp.replace("frame-ancestors 'none'", &format!("frame-ancestors {}", origins.join(" "))),
    }
}

/// What a public or portal page of `tenant` served on `host` carries as `brand`: the address's brand, else the
/// workspace's default; `null`: the platform's own look.
async fn brand_boot(st: &AppState, tenant: Uuid, slug: &str, host: &str) -> ferrum_kernel::Result<Value> {
    let host_brand = st.kernel.host_brand(host).await?;
    Ok(st.kernel.public_brand(tenant, None, host_brand).await?.map_or(Value::Null, |b| b.boot(slug)))
}

/// `GET /_brand/{workspace}/{brand}.css` and `/_brand/{workspace}/{brand}/{file}` (`logo`, `logo_dark`, `favicon`,
/// `font_file`): a brand's stylesheet and files, for anyone, on the workspace's own hosts (and hosts of no workspace) only.
/// Not found alike for another workspace's host, an unknown brand or file, and a file whose bytes are not of a type its
/// field takes; a file is served as the type its bytes show, never the one it was uploaded as. Cached for good at the
/// record's version (`?v=`, which changes with the record), briefly otherwise.
async fn brand_asset(st: &AppState, headers: &HeaderMap, rest: &str, q: &[(String, String)]) -> ApiResult<Response> {
    let gone = || (StatusCode::NOT_FOUND, "not found").into_response();
    let (slug, what) = rest.split_once('/').unwrap_or((rest, ""));
    let (brand, part) = match what.split_once('/') {
        Some((brand, part)) => (brand, Some(part)),
        None => (what.strip_suffix(".css").unwrap_or(""), None),
    };
    let (Some(tenant), Ok(brand)) = (st.shell.workspace_by_slug(slug).await?, brand.parse::<Uuid>()) else { return Ok(gone()) };
    if !st.shell.answers_for(headers, tenant).await? || st.shell.workspace(tenant).await?.status != "active" {
        return Ok(gone());
    }
    let Some(b) = st.kernel.brand_by_id(tenant, brand).await? else { return Ok(gone()) };
    let (ctype, body) = match part {
        None => ("text/css; charset=utf-8", b.css(slug).into_bytes()),
        Some(part) => match st.kernel.brand_file(tenant, brand, part).await? {
            Some(found) => found,
            None => return Ok(gone()),
        },
    };
    let mut res = (StatusCode::OK, body).into_response();
    let h = res.headers_mut();
    h.insert(header::CONTENT_TYPE, HeaderValue::from_static(ctype));
    h.insert(header::X_CONTENT_TYPE_OPTIONS, HeaderValue::from_static("nosniff"));
    h.insert("cross-origin-resource-policy", HeaderValue::from_static("same-site"));
    // Minutes, never a year: a file the malware scanner holds back later must leave caches soon (S7 review L2).
    let _ = query(q, "v");
    h.insert(header::CACHE_CONTROL, HeaderValue::from_static("public, max-age=300"));
    Ok(res)
}

/// `/portal/…`: the workspace's portal (docs/plan/apps-ui.md §9.1). Its home lists the pages the
/// apps give this person (`shell.portal`); each is its app's interface at `/portal/{id}/`, with
/// the portal's header instead of the bar. Portal people live here; members may look too.
async fn portal(st: &AppState, headers: &HeaderMap, uri: &Uri, rest: Option<&str>) -> ApiResult<Response> {
    let query = uri.query().map(|q| format!("?{q}")).unwrap_or_default();
    let Some(rest) = rest else { return Ok(Redirect::permanent(&format!("/portal/{query}")).into_response()) };
    let (ctx, device, _) = match person(st, headers, uri).await {
        Ok(p) => p,
        Err(r) => return Ok(r),
    };
    let ws = st.shell.workspace(ctx.tenant).await?;
    let kind = st.shell.kind(ctx.tenant, ctx.user).await?;
    // Status pages here have no bar: portal people never see it.
    if ws.status != "active" {
        return Ok(status_page(StatusCode::FORBIDDEN, "This portal is closed for now", "Try again later.", &[], None));
    }
    if !matches!(kind.as_str(), "portal" | "member") {
        return Ok(status_page(
            StatusCode::FORBIDDEN,
            "Nothing here for you",
            "This workspace has shared particular things with you; open them from the links you were sent.",
            &[],
            None,
        ));
    }
    let apps = st.apps.shell_apps_for(&ctx).await?;
    // Studio's generic records page shows what portal roles reach (docs/builder/decisions.md BD-02), an
    // entry per portal menu and one for the rest (docs/builder/portal.md): nothing to show, no entry.
    let reached = st.kernel.portal_menus(&ctx).await?;
    let pages = shell::portal_entries(&ctx, shell::portal_pages(&apps), &reached);
    let (id, tail) = match rest.split_once('/') {
        Some((id, tail)) => (id, Some(tail)),
        None => (rest, None),
    };
    if id.is_empty() {
        // One page: straight to it.
        if let Some(to) = shell::portal_straight_to(&kind, &pages) {
            return Ok(Redirect::to(&to).into_response());
        }
        let (mut boot, _) = match page_bootstrap(st, headers, &ctx, device, json!(null), "portal").await {
            Ok(b) => b,
            Err(r) => return Ok(r),
        };
        boot["portal"] = shell::portal_json(&pages);
        return Ok(not_modified(headers, shell::portal_home(&boot, &pages)));
    }
    let Some(page) = pages.iter().find(|p| p.id == id) else {
        return Ok(status_page(StatusCode::NOT_FOUND, "This page is not here", "It may have been removed.", &[("Go to the portal", "/portal/")], None));
    };
    if tail.is_none() {
        return Ok(Redirect::permanent(&format!("/portal/{id}/{query}")).into_response());
    }
    let app = page.app;
    let mut release = st.shell.release_for(ctx.tenant, &app.id, &app.version).await?;
    if release.is_none() && app.bundled && st.apps.ensure_ui_release(ctx.tenant, &app.id, &app.version).await? {
        release = st.shell.release_for(ctx.tenant, &app.id, &app.version).await?;
    }
    let Some(release) = release else {
        return Ok(status_page(
            StatusCode::SERVICE_UNAVAILABLE,
            &format!("{} cannot open", page.title),
            "Try again in a while.",
            &[("Go to the portal", "/portal/")],
            None,
        ));
    };
    let entry: ferrum_apps::ui::EntryTemplate = serde_json::from_value(release.entry.clone())
        .map_err(|e| ApiError(Error::internal(format!("interface release {} of {}: {e}", release.digest, app.id))))?;
    let route = format!("portal/{}", page.id);
    let app_json = json!({
        "id": app.id,
        "version": app.version,
        "release": release.digest,
        "routes": {route.clone(): format!("/{route}/")},
        "entry": route,
        "title": page.title,
        "compact": false,
    });
    let (mut boot, _) = match page_bootstrap(st, headers, &ctx, device, app_json, "portal").await {
        Ok(b) => b,
        Err(r) => return Ok(r),
    };
    boot["portal"] = shell::portal_json(&pages);
    Ok(not_modified(headers, shell::portal_entry_page(&entry, &boot, &shell::csp(Some(app.manifest.as_ref()), &Value::Null))))
}

/// A `site:{app}` host (docs/plan/apps-ui.md §7.3): everything under its root is the app's public
/// pages, rendered on the server by its package's site handler at `/_site/{path}`. No shell, no
/// session; the handler learns where its public API is and the site's own origin from the
/// platform (`x-ferrum-site-api`, `x-ferrum-site-origin`), never from the caller.
/// The policy of an app's site page unless the app says otherwise: unframeable.
const SITE_CSP: &str = "default-src 'self'; img-src 'self' data: https:; style-src 'self'; script-src 'self'; connect-src 'self'; frame-ancestors 'none'; base-uri 'none'; object-src 'none'; form-action 'self'";

async fn site_page(st: &AppState, tenant: Uuid, app_id: &str, headers: &HeaderMap, uri: &Uri, path: &str, q: Vec<(String, String)>) -> ApiResult<Response> {
    let unavailable = |status: StatusCode, title: &str, message: &str| status_page(status, title, message, &[], None);
    let ws = st.shell.workspace(tenant).await?;
    st.public_limiter.check_from(headers, &tenant.to_string()).await?;
    if ws.status != "active" {
        return Ok(unavailable(StatusCode::SERVICE_UNAVAILABLE, "This site is closed for now", "Try again later."));
    }
    let apps = st.apps.shell_apps(tenant).await?;
    let schema = st.kernel.registry.schema(tenant).await?;
    // The app's package with a site handler: the one named like the app first.
    let site = apps.iter().find(|a| a.id == app_id).and_then(|a| {
        let mut packages: Vec<&String> = a.manifest.packages.iter().filter(|p| schema.packages.contains(*p)).collect();
        packages.sort_by_key(|p| p.as_str() != app_id);
        packages.into_iter().find_map(|p| st.kernel.hooks.site(p).map(|s| (p.clone(), s.clone())))
    });
    let Some((package, site)) = site else {
        return Ok(unavailable(StatusCode::NOT_FOUND, "Nothing is here", "This address has no site yet."));
    };
    // A customer signed in on this host (BD-89), as their customer self.
    let user = super::sites::site_user(st, headers, &Method::GET, tenant, None).await?;
    let mut req = super::sites::request(tenant, user, Method::GET, uri, format!("_site/{path}"), q.into_iter().collect(), headers, Bytes::new())?;
    let scheme = if st.shell.secure { "https" } else { "http" };
    let host = shell::request_host(headers).unwrap_or_default();
    req.headers.insert("x-ferrum-site-api".into(), json!(format!("/api/site/{}/{package}", ws.slug)));
    req.headers.insert("x-ferrum-site-origin".into(), json!(format!("{scheme}://{host}")));
    // The address's brand and the visitor's languages (BD-79, BD-87), for the app to choose among its own.
    if let Some(brand) = st.kernel.host_brand(host).await? {
        req.headers.insert("x-ferrum-brand".into(), json!(brand.to_string()));
    }
    let asked = ferrum_kernel::lang::accepted(headers.get(header::ACCEPT_LANGUAGE).and_then(|v| v.to_str().ok()).unwrap_or_default());
    let offered = st.kernel.public_languages(tenant).await?;
    req.headers.insert("x-ferrum-language".into(), json!(ferrum_kernel::lang::choose(&offered, &asked)));
    req.headers.insert("x-ferrum-languages".into(), json!(asked.join(",")));
    let mut res = match super::sites::handle(&st.kernel, site, req).await {
        Ok(r) => super::sites::respond(st, tenant, &package, r, super::sites::range(headers)).await?,
        Err(ApiError(Error::NotFound(_))) => return Ok(unavailable(StatusCode::NOT_FOUND, "Page not found", "There is nothing at this address.")),
        Err(e) => {
            tracing::warn!(app = app_id, path, "a site's page failed: {}", e.0);
            return Ok(unavailable(StatusCode::INTERNAL_SERVER_ERROR, "Something went wrong", "Try again in a moment."));
        }
    };
    // What every public page gets unless the app says otherwise: framed by nobody (BD-80), showing the workspace's own
    // pages in frames.
    let own: Vec<String> = st.kernel.page_hosts(tenant).await?.into_iter().map(|h| format!("{scheme}://{h}")).collect();
    let h = res.headers_mut();
    if !h.contains_key("content-security-policy")
        && let Ok(v) = HeaderValue::from_str(&site_csp(&own))
    {
        h.insert("content-security-policy", v);
    }
    for (name, value) in [("x-content-type-options", "nosniff"), ("referrer-policy", "strict-origin-when-cross-origin")] {
        if !h.contains_key(name) {
            h.insert(name, HeaderValue::from_static(value));
        }
    }
    Ok(res)
}

/// A 304 when the browser already has this page.
fn not_modified(headers: &HeaderMap, res: Response) -> Response {
    let same = match (headers.get(header::IF_NONE_MATCH), res.headers().get(header::ETAG)) {
        (Some(a), Some(b)) => a.as_bytes() == b.as_bytes(),
        _ => false,
    };
    if !same {
        return res;
    }
    let mut out = StatusCode::NOT_MODIFIED.into_response();
    for name in [header::ETAG, header::CACHE_CONTROL, header::VARY] {
        if let Some(v) = res.headers().get(&name) {
            out.headers_mut().insert(name, v.clone());
        }
    }
    out
}

fn worker_response(bytes: Bytes, route: &str) -> Response {
    let mut res = shell::file_response(bytes, "text/javascript; charset=utf-8", false);
    let h = res.headers_mut();
    h.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-cache"));
    if let Ok(v) = HeaderValue::from_str(&format!("/{route}/")) {
        h.insert("service-worker-allowed", v);
    }
    res
}

/// `/{route}/sw.js`: the app's own worker (offline apps), or one that removes itself where no
/// app the person may use lives any more (§12.5).
async fn app_worker(st: &AppState, ctx: &Ctx, found: Option<(&ShellApp, &Value, bool)>, route: &str) -> ApiResult<Response> {
    let kill = || worker_response(Bytes::from_static(shell::platform_file("kill-sw.js").expect("compiled in").1), route);
    let Some((app, item, _)) = found else { return Ok(kill()) };
    let kind = st.shell.kind(ctx.tenant, ctx.user).await?;
    if !may_use(ctx, &kind, item) {
        return Ok(kill());
    }
    let Some(release) = st.shell.release_for(ctx.tenant, &app.id, &app.version).await? else { return Ok(kill()) };
    match st.shell.file(&app.id, &release.digest, "sw.js").await? {
        Some((bytes, _)) => Ok(worker_response(bytes, route)),
        None => Ok(kill()),
    }
}

/// `/_ui/{app}/{digest}/{path}`: a file of an interface release. Public (releases hold no data)
/// and immutable (the digest names the contents).
async fn ui_file(st: &AppState, rest: &str, headers: &HeaderMap) -> ApiResult<Response> {
    let mut it = rest.splitn(3, '/');
    let (Some(app), Some(digest), Some(path)) = (it.next(), it.next(), it.next()) else { return Ok(not_found("/_ui/")) };
    let digest_ok = digest.len() == 64 && digest.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b));
    if !crate::appmgr::valid_id(app) || !digest_ok || path.is_empty() || path.split('/').any(|s| s.is_empty() || s == "..") {
        return Ok(not_found("/_ui/"));
    }
    if headers.get(header::IF_NONE_MATCH).and_then(|v| v.to_str().ok()) == Some(&format!("\"{digest}\"")) {
        let mut r = StatusCode::NOT_MODIFIED.into_response();
        r.headers_mut().insert(header::CACHE_CONTROL, HeaderValue::from_static("public, max-age=31536000, immutable"));
        return Ok(r);
    }
    match st.shell.file(app, digest, path).await? {
        Some((bytes, ctype)) => {
            let mut res = shell::file_response(bytes, &ctype, true);
            if let Ok(v) = HeaderValue::from_str(&format!("\"{digest}\"")) {
                res.headers_mut().insert(header::ETAG, v);
            }
            Ok(res)
        }
        None => Ok(not_found("/_ui/")),
    }
}

/// The origins a browser may reach this server at: the public address the operator configured,
/// and the one this request names.
fn server_origins(app: &AppContext, st: &AppState, headers: &HeaderMap) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for o in [super::plugins::plain_origin(&app.config.server.host), super::plugins::plain_origin(&super::oauth::base_url(st, headers))].into_iter().flatten() {
        if !out.contains(&o) {
            out.push(o);
        }
    }
    out
}

/// `/_isolated/{app}/{digest}/{path}`: the files of an interface that runs isolated
/// (docs/plan/apps-ui.md U8), its page (`index.html`) included, for the sandboxed frame of the
/// app's pages. Every answer is sandboxed by its Content-Security-Policy, so it stays an opaque
/// origin however it is opened, and the page answers only inside a frame of this server's.
async fn isolated_file(st: &AppState, origins: &[String], rest: &str, headers: &HeaderMap) -> ApiResult<Response> {
    let mut it = rest.splitn(3, '/');
    let (Some(app), Some(digest), path) = (it.next(), it.next(), it.next().unwrap_or("index.html")) else { return Ok(not_found("/_isolated/")) };
    let path = if path.is_empty() { "index.html" } else { path };
    let digest_ok = digest.len() == 64 && digest.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b));
    if !crate::appmgr::valid_id(app) || !digest_ok || path.split('/').any(|s| s.is_empty() || s == "..") {
        return Ok(not_found("/_isolated/"));
    }
    let Some(release) = st.shell.release(app, digest).await? else { return Ok(not_found("/_isolated/")) };
    let csp = shell::isolated_csp(origins, app, digest);
    let (body, ctype, cache) = if path == "index.html" {
        if headers.get("sec-fetch-dest").is_some_and(|d| d != "iframe") {
            return Ok((StatusCode::FORBIDDEN, "An app's interface opens inside its page").into_response());
        }
        let entry: ferrum_apps::ui::EntryTemplate =
            serde_json::from_value(release.entry.clone()).map_err(|e| ApiError(Error::internal(format!("interface release {digest} of {app}: {e}"))))?;
        // Its files from here, where an opaque origin may load them (the template names /_ui/).
        let page = entry.render("", "").replace(&format!("/_ui/{app}/{digest}/"), &format!("/_isolated/{app}/{digest}/"));
        (Bytes::from(page), "text/html; charset=utf-8".to_string(), "no-cache")
    } else {
        match st.shell.file(app, digest, path).await? {
            Some((bytes, ctype)) => (bytes, ctype, "public, max-age=31536000, immutable"),
            None => return Ok(not_found("/_isolated/")),
        }
    };
    let mut res = body.into_response();
    let h = res.headers_mut();
    for (name, value) in [
        (header::CACHE_CONTROL, cache),
        (header::X_CONTENT_TYPE_OPTIONS, "nosniff"),
        (header::X_FRAME_OPTIONS, "sameorigin"),
        (header::REFERRER_POLICY, "no-referrer"),
        // Module scripts, fonts and WebAssembly are fetched with CORS from the frame's opaque
        // origin, and stylesheets and images without: both cross-origin to it.
        (header::ACCESS_CONTROL_ALLOW_ORIGIN, "*"),
        (axum::http::HeaderName::from_static("cross-origin-resource-policy"), "cross-origin"),
    ] {
        h.insert(name, HeaderValue::from_static(value));
    }
    h.insert(header::CONTENT_TYPE, HeaderValue::from_str(&ctype).unwrap_or_else(|_| HeaderValue::from_static("application/octet-stream")));
    h.insert(header::CONTENT_SECURITY_POLICY, HeaderValue::from_str(&csp).map_err(|e| ApiError(Error::internal(e.to_string())))?);
    Ok(res)
}

/// `/_shell/v1/{file}` (the newest of shell API v1) and `/_shell/theme/{hash}.css`. A file named with its current
/// digest (`?v=`, shell::shell_file_url) is kept for a year; the plain address, or an older digest, for five minutes.
fn platform_file(rest: &str, digest: Option<&str>) -> ApiResult<Response> {
    if let Some(name) = rest.strip_prefix("v1/")
        && let Some((ctype, bytes)) = shell::platform_file(name)
    {
        let current = digest.is_some() && digest == shell::file_digest(name);
        let mut res = shell::file_response(Bytes::from_static(bytes), ctype, current);
        // Loaded by the sites that frame a public page (BD-80): the one platform file another origin may load.
        if name == "embed.js" {
            res.headers_mut().insert("cross-origin-resource-policy", HeaderValue::from_static("cross-origin"));
        }
        return Ok(res);
    }
    if let Some(hash) = rest.strip_prefix("theme/").and_then(|f| f.strip_suffix(".css")) {
        let current = hash == shell::theme_hash();
        let mut res = shell::file_response(Bytes::from_static(shell::theme_css().as_bytes()), "text/css; charset=utf-8", current);
        if !current {
            res.headers_mut().insert(header::CACHE_CONTROL, HeaderValue::from_static("no-cache"));
        }
        return Ok(res);
    }
    Ok(not_found("/_shell/"))
}

/// `/sw.js`: the core worker (§12.5), the same for everyone.
fn core_worker() -> Response {
    let mut res = shell::file_response(Bytes::from_static(shell::platform_file("core-sw.js").expect("compiled in").1), "text/javascript; charset=utf-8", false);
    res.headers_mut().insert(header::CACHE_CONTROL, HeaderValue::from_static("no-cache"));
    res
}

/// `/manifest.webmanifest` (§12.5): the workspace as an app to install, or with `?app={route}`
/// one of its apps that asks to be installable on its own and the person may use. Browsers ask
/// with the cookie (`crossorigin="use-credentials"`); without one, the workspace is the host's.
async fn manifest(st: &AppState, headers: &HeaderMap, q: &[(String, String)]) -> ApiResult<Response> {
    let caller = match shell::session_cookie(headers, st.shell.secure) {
        Some(_) => caller_on(st, &Method::GET, headers).await.ok().map(|(ctx, _)| ctx),
        None => None,
    };
    let tenant = match &caller {
        Some(ctx) => Some(ctx.tenant),
        None => match st.shell.place(headers).await? {
            Place::Workspace(t) => Some(t),
            _ => None,
        },
    };
    let workspace = match tenant {
        Some(t) => st.shell.workspace(t).await?.name.clone(),
        None => "Ferrum".to_string(),
    };
    let body = match (query(q, "app"), &caller) {
        (None, _) => shell::suite_manifest(&workspace),
        (Some(route), Some(ctx)) => {
            let apps = st.apps.shell_apps_for(ctx).await?;
            let kind = st.shell.kind(ctx.tenant, ctx.user).await?;
            match shell::find_route(&apps, route) {
                Some((_, item, _)) if item.get("installable").and_then(Value::as_bool) == Some(true) && may_use(ctx, &kind, item) => {
                    let route = item.get("route").and_then(Value::as_str).unwrap_or(route);
                    shell::app_manifest(route, item, &workspace)
                }
                _ => return Ok(not_found("/manifest.webmanifest")),
            }
        }
        (Some(_), None) => return Ok(not_found("/manifest.webmanifest")),
    };
    let mut res = Json(body).into_response();
    let h = res.headers_mut();
    h.insert(header::CONTENT_TYPE, HeaderValue::from_static("application/manifest+json"));
    h.insert(header::CACHE_CONTROL, HeaderValue::from_static("private, no-cache"));
    h.insert(header::VARY, HeaderValue::from_static("Cookie"));
    Ok(res)
}

/// `/_shell/app-icon.svg?icon=&color=&letter=&mask=`: an app's launcher tile as an image, for its
/// install manifest. Public: it holds nothing but what the query says.
fn app_icon(q: &[(String, String)]) -> Response {
    let svg = shell::app_icon_svg(
        query(q, "icon").unwrap_or_default(),
        query(q, "color").unwrap_or_default(),
        query(q, "letter").unwrap_or_default(),
        query(q, "mask") == Some("1"),
    );
    let mut res = shell::file_response(Bytes::from(svg), "image/svg+xml", false);
    res.headers_mut().insert(header::CACHE_CONTROL, HeaderValue::from_static("public, max-age=86400"));
    res
}

fn query<'a>(q: &'a [(String, String)], key: &str) -> Option<&'a str> {
    q.iter().find(|(k, _)| k == key).map(|(_, v)| v.as_str())
}

/// `/go/{workspace}/{s|p}/…` on the link host (`FERRUM_LINK_HOST`): no session; on to the
/// workspace's current host for that audience ([`shell::Shell::go_target`]), `302`; else 404.
/// Rate-limited per client address like other public addresses.
async fn go(st: &AppState, headers: &HeaderMap, uri: &Uri) -> ApiResult<Response> {
    st.public_limiter.check_from(headers, "go").await?;
    let rest = uri.path().strip_prefix("/go/").unwrap_or_default();
    let Some(to) = st.shell.go_target(rest, uri.query()).await? else { return Ok(not_found(uri.path())) };
    let Ok(location) = HeaderValue::from_str(&to) else { return Ok(not_found(uri.path())) };
    let mut res = StatusCode::FOUND.into_response();
    let h = res.headers_mut();
    h.insert(header::LOCATION, location);
    h.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    h.insert(header::REFERRER_POLICY, HeaderValue::from_static("no-referrer"));
    Ok(res)
}

/// Where the zone admits no staff (docs/operations.md, "Zones"), a staff page (the shell, an app's
/// page, administration, `/login` for staff, the accounts host) is a plain page that says this part
/// of the workspace is opened at its staff address, and offers the portal's sign-in when there is a
/// portal. What outside people and the internet use is served as anywhere: the portal and its
/// sign-in, public pages and sites, published lists, `/open/` links, `/_auth/callback` (refused for
/// staff on its own), and the interface's files. `public`: the path is an app's public page.
async fn walled(st: &AppState, headers: &HeaderMap, place: &Place, first: &str, public: bool, q: &[(String, String)]) -> ApiResult<Option<Response>> {
    let tenant = match place {
        Place::Workspace(t) => Some(*t),
        Place::Any | Place::Accounts => None,
        _ => return Ok(None),
    };
    let outside = matches!(first, "_ui" | "_isolated" | "_shell" | "sw.js" | "manifest.webmanifest" | "favicon.ico")
        || (!matches!(place, Place::Accounts) && (matches!(first, "portal" | "public" | "open" | "app" | "_auth") || public))
        || (first == "login" && query(q, "next").is_some_and(|n| n.starts_with("/portal/")));
    if outside || !crate::zone::refuses_staff(st, headers).await {
        return Ok(None);
    }
    // Someone signed in whom the zone admits (a portal person, a guest) gets the page as anywhere.
    if shell::session_cookie(headers, st.shell.secure).is_some() && caller_on(st, &Method::GET, headers).await.is_ok() {
        return Ok(None);
    }
    Ok(Some(not_opened_here(st, tenant).await?))
}

/// The plain page of something a zone keeps from staff: this part of the workspace is opened at its staff address
/// (named when the workspace has one), with the portal's sign-in when there is a portal.
async fn not_opened_here(st: &AppState, tenant: Option<Uuid>) -> ApiResult<Response> {
    let address = match tenant {
        Some(t) => st.kernel.staff_address(t, &st.zones.admitting_staff()).await.unwrap_or_else(|e| {
            tracing::warn!("the staff address of a workspace: {e}");
            None
        }),
        None => None,
    };
    let scheme = if st.shell.secure { "https" } else { "http" };
    let staff_url = address.as_ref().map(|h| format!("{scheme}://{h}/"));
    let message = match &address {
        Some(h) => format!("This part of the workspace is opened at its staff address, {h}."),
        None => "This part of the workspace is opened at its staff address, not here.".to_string(),
    };
    let mut actions: Vec<(&str, &str)> = vec![];
    if let Some(url) = &staff_url {
        actions.push(("Go to the staff address", url));
    }
    let portal = match tenant {
        Some(t) => match st.kernel.primary_host(t, "portal").await? {
            Some(h) => Some(format!("{scheme}://{h}/portal/")),
            None => (!shell::portal_pages(&st.apps.shell_apps(t).await?).is_empty()).then(|| "/login?next=/portal/".to_string()),
        },
        None => None,
    };
    if let Some(p) = &portal {
        actions.push(("Sign in to the portal", p));
    }
    let mut res = status_page(StatusCode::FORBIDDEN, "Not opened here", &message, &actions, None);
    res.headers_mut().insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    Ok(res)
}

/// `/login?next=…`: the sign-in page; someone already signed in goes on.
async fn login(st: &AppState, headers: &HeaderMap, uri: &Uri, q: &[(String, String)]) -> ApiResult<Response> {
    let next = shell::safe_next(query(q, "next").unwrap_or("/"));
    let place = st.shell.place(headers).await?;
    if let Place::Moved(Some(to)) = &place {
        return Ok(Redirect::permanent(&format!("{}{}", moved_origin(st, to, headers), path_and_query(uri))).into_response());
    }
    if matches!(place, Place::Hooks | Place::Nowhere | Place::Site(..) | Place::Moved(None)) {
        return Ok(nowhere());
    }
    if shell::session_cookie(headers, st.shell.secure).is_some() && caller_on(st, &Method::GET, headers).await.is_ok() {
        return Ok(Redirect::to(&next).into_response());
    }
    // An address in its leaving period offers no sign-in: on to the new one, as once it has moved.
    if let Some((to, _)) = st.shell.leaving(headers).await? {
        return Ok(match to {
            Some(to) => Redirect::to(&format!("{to}{}", path_and_query(uri))).into_response(),
            None => nowhere(),
        });
    }
    // Shapes B and C: members sign in at the accounts host; portal people here, with a code.
    if let (Place::Workspace(_), Some(accounts)) = (&place, st.shell.accounts_origin(headers))
        && !next.starts_with("/portal/")
    {
        return Ok(to_accounts(st, headers, &accounts, &next));
    }
    // On the portal's host, or on the way to the portal, an emailed code comes first.
    let codes = matches!(place, Place::Portal(_)) || next.starts_with("/portal/");
    let fixed = match place {
        Place::Workspace(t) | Place::Portal(t) => Some(st.shell.workspace(t).await?),
        _ => None,
    };
    let mut res = shell::login_page(fixed.as_deref(), &next, codes);
    // A stale cookie (signed out elsewhere, another workspace) goes.
    if shell::session_cookie(headers, st.shell.secure).is_some() {
        res.headers_mut().append(header::SET_COOKIE, shell::clear_cookie(st.shell.secure));
    }
    Ok(res)
}

/// `/open/{entity}/{id}`: the screen of an app that shows this record and that the person may
/// use (§11.2): the app the link came from (`?via=`), then the highest priority, then install
/// order; else today's records page when the person may read the entity.
async fn open(st: &AppState, headers: &HeaderMap, uri: &Uri, rest: &str, q: &[(String, String)]) -> ApiResult<Response> {
    // `/open/{entity}/{id}`: a record; `/open/{entity}`: the list of them.
    let (entity, id) = rest.split_once('/').unwrap_or((rest, ""));
    if !ferrum_meta::is_entity_name(entity) || id.contains('/') || id.len() > 200 {
        return Ok(not_found(uri.path()));
    }
    let id = (!id.is_empty()).then(|| percent_decode(id));
    let (ctx, device, _) = match person(st, headers, uri).await {
        Ok(p) => p,
        Err(r) => return Ok(r),
    };
    // A workspace's settings are one record (per company when company-scoped, so not those): the
    // link opens it once it exists, not a list of one.
    let id = match id {
        None if ctx.schema.entity(entity).is_some_and(|e| e.def.kind == ferrum_meta::EntityKind::Settings && !e.def.company_scoped) => {
            let q = ferrum_kernel::query::ListQuery { limit: Some(1), ..Default::default() };
            let page = st.kernel.list(&ctx, entity, &q).await.ok();
            page.and_then(|p| p.rows.into_iter().next()).and_then(|d| d.get("id").and_then(Value::as_str).map(str::to_string))
        }
        id => id,
    };
    let kind = st.shell.kind(ctx.tenant, ctx.user).await?;
    let apps = st.apps.shell_apps_for(&ctx).await?;
    // A portal person opens records in the portal, on the page that shows them.
    if kind == "portal" {
        let reached = st.kernel.portal_menus(&ctx).await?;
        let id = id.as_deref().map(seg);
        if let Some(to) = shell::portal_open_for(&kind, &shell::portal_pages(&apps), &reached, entity, id.as_deref()) {
            return Ok(Redirect::to(&to).into_response());
        }
    }
    let via = query(q, "via");
    let package = ctx.schema.entity(entity).map(|e| e.package.clone());
    let mut best: Option<(i64, usize, String)> = None;
    for (order, app) in apps.iter().enumerate() {
        let usable = app.items("shell.app").any(|item| may_use(&ctx, &kind, item));
        if !usable {
            continue;
        }
        // An entry for this entity, or for every entity of its package (a records interface).
        let shows = |i: &&Value| {
            i.get("entity").and_then(Value::as_str) == Some(entity) || (package.is_some() && i.get("package").and_then(Value::as_str) == package.as_deref())
        };
        for item in app.items("shell.open").filter(shows) {
            let Some(path) = item.get(if id.is_some() { "path" } else { "list" }).and_then(Value::as_str) else { continue };
            let exact = item.get("entity").is_some();
            let rank = if via == Some(app.id.as_str()) { i64::MAX } else { item.get("priority").and_then(Value::as_i64).unwrap_or(0) * 2 + i64::from(exact) };
            let better = best.as_ref().is_none_or(|b| rank > b.0 || (rank == b.0 && order < b.1));
            if better {
                best = Some((rank, order, format!("/{}", path.replace("{entity}", &seg(entity)).replace("{id}", &id.as_deref().map(seg).unwrap_or_default()))));
            }
        }
    }
    // The rest of the query (a list's view, a record's tab) goes along.
    let tail: Vec<&str> = uri.query().unwrap_or_default().split('&').filter(|p| !p.is_empty() && *p != "via" && !p.starts_with("via=")).collect();
    let tail = if tail.is_empty() { String::new() } else { format!("?{}", tail.join("&")) };
    if let Some((_, _, to)) = best {
        return Ok(Redirect::to(&format!("{to}{tail}")).into_response());
    }
    // No app shows it and the workspace has no such entity.
    if package.is_none() {
        return Ok(not_found(uri.path()));
    }
    if ctx.perms.access(entity, ferrum_kernel::Action::Read) != ferrum_kernel::Access::None {
        // In the records of the app it belongs to, when that app has no interface of its own.
        let records = if let Some((a, _)) =
            apps.iter().find_map(|a| shell::records_app(&apps, &a.id).filter(|(_, p)| package.as_ref().is_some_and(|pk| p.contains(pk))))
        {
            format!("/data/{}/e", a.id)
        } else if let Some(m) = shell::menu_of(&ctx, entity) {
            // Shown by a workspace's own menu: in its records.
            format!("/data/{}/e", m.name)
        } else {
            "/data/e".to_string()
        };
        let id = id.as_deref().map(|id| format!("/{}", seg(id))).unwrap_or_default();
        return Ok(Redirect::to(&format!("{records}/{}{id}{tail}", seg(entity))).into_response());
    }
    let boot = match page_bootstrap(st, headers, &ctx, device, json!(null), "status").await {
        Ok((b, _)) => b,
        Err(r) => return Ok(r),
    };
    Ok(status_page(
        StatusCode::FORBIDDEN,
        "You cannot open this",
        "You do not have access to this item, or no app here shows it.",
        &[("Go to Home", "/")],
        Some(&boot),
    ))
}

pub(crate) fn percent_decode(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'%'
            && i + 2 < b.len()
            && let Some(v) = std::str::from_utf8(&b[i + 1..i + 3]).ok().and_then(|h| u8::from_str_radix(h, 16).ok())
        {
            out.push(v);
            i += 3;
            continue;
        }
        out.push(b[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

#[derive(Deserialize)]
struct AppTokenReq {
    app: String,
}

/// `POST /api/shell/app-token {app}`: a token of a few minutes for the API as `app`, for the page
/// of an app whose interface runs isolated, whose bridge hands it to the app
/// (docs/plan/apps-ui.md §12.3). The person's rights narrowed to what the app declared, bound to
/// this browser session, refused on administration and sign-in; only from the site's own pages.
async fn app_token(
    crate::extract::BrowserSession(ctx, device): crate::extract::BrowserSession,
    State(app): State<AppContext>,
    Json(req): Json<AppTokenReq>,
) -> ApiResult<Response> {
    let st = app_state(&app)?;
    let Some(device) = device else { return Err(ApiError(Error::Forbidden("app tokens are for pages of this site, signed in with the cookie".into()))) };
    let kind = st.shell.kind(ctx.tenant, ctx.user).await?;
    let apps = st.apps.shell_apps_for(&ctx).await?;
    let Some(a) = apps.iter().find(|a| a.id == req.app && a.isolated) else {
        return Err(ApiError(Error::NotFound(format!("no interface of {} runs isolated here", req.app))));
    };
    if !a.items("shell.app").any(|i| may_use(&ctx, &kind, i)) {
        return Err(ApiError(Error::Forbidden(format!("you do not have access to {}", a.id))));
    }
    let session = ferrum_kernel::auth::Session { tenant: ctx.tenant, user: ctx.user, token_version: st.kernel.token_version(ctx.tenant, ctx.user).await? };
    let token = super::auth::app_token(&st, &session, device, &a.id)?;
    Ok(Json(json!({"token": token, "token_type": "Bearer", "expires_in": super::auth::APP_TOKEN_SECS, "app": a.id})).into_response())
}

/// `GET /api/shell`: what the bar shows the caller: the apps they may use (the launcher), the
/// Create menu, the intents others' apps handle, side panels.
async fn shell_info(Auth(ctx): Auth, State(app): State<AppContext>, headers: HeaderMap) -> ApiResult<Response> {
    let st = app_state(&app)?;
    let kind = st.shell.kind(ctx.tenant, ctx.user).await?;
    let ws = st.shell.workspace(ctx.tenant).await?;
    let apps = st.apps.shell_apps_for(&ctx).await?;
    let (family_of, families) = shell::families(&apps);
    let (mut launcher, mut create, mut intents, mut panels) = (Vec::new(), Vec::new(), Vec::new(), Vec::new());
    // The apps' providers for the bar's search, Home's My work and record cards (§11.6, §11.8).
    let (mut search, mut work, mut cards) = (Vec::new(), Vec::new(), Vec::new());
    for a in &apps {
        let usable: Vec<&Value> = a.items("shell.app").filter(|i| may_use(&ctx, &kind, i)).collect();
        if usable.is_empty() {
            continue;
        }
        for item in &usable {
            let url = match (item.get("route").and_then(Value::as_str), item.get("entity").and_then(Value::as_str)) {
                (Some(r), _) => format!("/{r}/"),
                (None, Some(e)) => format!("/open/{}", seg(e)),
                _ => continue,
            };
            launcher.push(json!({
                "id": item.get("id"), "app": a.id, "title": item.get("title"), "description": item.get("description"),
                "icon": item.get("icon"), "color": item.get("color"), "compact": item.get("compact").and_then(Value::as_bool).unwrap_or(false), "url": url,
                "family": family_of.get(&a.id),
            }));
        }
        for item in a.items("shell.create").filter(|i| shell::create_offered(&ctx, i)) {
            create.push(json!({"app": a.id, "label": item.get("label"), "entity": item.get("entity"), "url": format!("/{}", item.get("path").and_then(Value::as_str).unwrap_or_default())}));
        }
        for item in a.items("shell.intent") {
            intents.push(json!({"app": a.id, "action": item.get("action"), "type": item.get("type"), "title": item.get("title"), "url": format!("/{}", item.get("path").and_then(Value::as_str).unwrap_or_default())}));
        }
        for item in a.items("shell.search") {
            search.push(json!({"app": a.id, "id": item.get("id"), "title": item.get("title"), "endpoint": item.get("endpoint")}));
        }
        for item in a.items("shell.work") {
            work.push(json!({"app": a.id, "id": item.get("id"), "title": item.get("title"), "endpoint": item.get("endpoint")}));
        }
        for item in a.items("shell.card") {
            cards.push(json!({"app": a.id, "id": item.get("id"), "entity": item.get("entity"), "endpoint": item.get("endpoint")}));
        }
        for item in a.items("shell.sidepanel") {
            panels.push(json!({
                "id": item.get("id"), "app": a.id, "title": item.get("title"), "icon": item.get("icon"),
                "contextual": item.get("contextual").and_then(Value::as_bool).unwrap_or(false),
                "url": format!("/{}", item.get("path").and_then(Value::as_str).unwrap_or_default()),
            }));
        }
    }
    // The platform's own panel, first: the assistant, for those who may use it (assistant.rs).
    let assistant = st.assistant.available(&st.kernel, &ctx, &kind).await;
    if assistant {
        panels.insert(
            0,
            json!({"id": "assistant", "app": shell::SHELL_APP, "title": "Assistant", "icon": "sparkles", "contextual": false, "url": "/assistant/"}),
        );
    }
    // Apps without an interface of their own: their records in the shell.
    if kind == "member" {
        launcher.extend(shell::records_entries(&apps, &ctx));
        // The workspace's own menus: whoever reads one of their entities.
        let (tiles, rows) = shell::menu_entries(&ctx);
        launcher.extend(tiles);
        create.extend(rows);
    }
    let body = json!({
        "v": 1,
        "shell": shell::SHELL_VERSION,
        "workspace": {"id": ws.id, "slug": ws.slug, "name": ws.name},
        "person": {"id": ctx.user, "name": if ctx.full_name.is_empty() { &ctx.email } else { &ctx.full_name }, "email": ctx.email, "kind": kind, "admin": ctx.is_admin},
        "apps": launcher,
        "create": create,
        "intents": intents,
        "sidepanels": panels,
        "families": families,
        "assistant": assistant,
        "search": search,
        "work": work,
        "cards": cards,
    });
    let text = body.to_string();
    let etag = format!("\"{}\"", hex::encode(&Sha256::digest(text.as_bytes())[..12]));
    if headers.get(header::IF_NONE_MATCH).and_then(|v| v.to_str().ok()) == Some(etag.as_str()) {
        let mut r = StatusCode::NOT_MODIFIED.into_response();
        r.headers_mut().insert(header::ETAG, HeaderValue::from_str(&etag).expect("hex"));
        return Ok(r);
    }
    let mut res = (StatusCode::OK, [(header::CONTENT_TYPE, "application/json")], text).into_response();
    res.headers_mut().insert(header::ETAG, HeaderValue::from_str(&etag).expect("hex"));
    res.headers_mut().insert(header::CACHE_CONTROL, HeaderValue::from_static("private, no-cache"));
    Ok(res)
}

#[derive(Deserialize)]
struct VersionQuery {
    app: String,
}

/// `GET /api/shell/version?app=`: the interface release the caller's workspace runs for an app,
/// so an open tab can tell it is outdated (§12.12).
/// `GET /api/shell/words`: the words each of the workspace's apps gives its interface's t() (its
/// release's words.json, which the kit's build writes), for its administrators to put in their
/// language (Admin, Interface words). Apps whose release has none are left out.
async fn app_words(Auth(ctx): Auth, State(app): State<AppContext>) -> ApiResult<Response> {
    if !ctx.is_admin {
        return Err(ApiError(Error::Forbidden("administrator access required".into())));
    }
    let st = app_state(&app)?;
    let mut out = Vec::new();
    for a in st.apps.shell_apps_for(&ctx).await? {
        // An app whose interface cannot be read (its bundle gone from storage, say) is left out,
        // rather than the list.
        match words_of(&st, ctx.tenant, &a).await {
            Ok(words) if !words.is_empty() => out.push(json!({"app": a.id, "title": a.manifest.name, "words": words})),
            Ok(_) => {}
            Err(e) => tracing::warn!(app = %a.id, "its interface's words could not be read: {}", e.0),
        }
    }
    Ok(Json(json!({"apps": out})).into_response())
}

/// The words in `a`'s interface release (its words.json), none without one.
async fn words_of(st: &AppState, tenant: Uuid, a: &ShellApp) -> ApiResult<Vec<String>> {
    let mut release = st.shell.release_for(tenant, &a.id, &a.version).await?;
    if release.is_none() && a.bundled && st.apps.ensure_ui_release(tenant, &a.id, &a.version).await? {
        release = st.shell.release_for(tenant, &a.id, &a.version).await?;
    }
    let Some(release) = release else { return Ok(Vec::new()) };
    let Some((bytes, _)) = st.shell.file(&a.id, &release.digest, "words.json").await? else { return Ok(Vec::new()) };
    Ok(serde_json::from_slice(&bytes).unwrap_or_default())
}

async fn version(Auth(ctx): Auth, State(app): State<AppContext>, Query(q): Query<VersionQuery>) -> ApiResult<Response> {
    let st = app_state(&app)?;
    // The shell is no installed app, and its pages are the ones left open the longest.
    if q.app == shell::SHELL_APP {
        let release = st.shell.release_for(ctx.tenant, shell::SHELL_APP, shell::SHELL_VERSION).await?;
        return Ok(Json(json!({"app": q.app, "version": shell::SHELL_VERSION, "release": release.map(|r| r.digest.clone())})).into_response());
    }
    let apps = st.apps.shell_apps_for(&ctx).await?;
    let Some(a) = apps.iter().find(|a| a.id == q.app) else { return Err(ApiError(Error::NotFound(format!("app {}", q.app)))) };
    // An app served by its developer's Vite server is never outdated: it reloads itself.
    if st.shell.dev_ui(ctx.tenant, &a.id).is_some() {
        return Ok(Json(json!({"app": a.id, "version": a.version, "release": "dev"})).into_response());
    }
    let release = st.shell.release_for(ctx.tenant, &a.id, &a.version).await?;
    Ok(Json(json!({"app": a.id, "version": a.version, "release": release.map(|r| r.digest.clone())})).into_response())
}

/// A POST to a page: only a published record page's count (controllers/lists.rs, BD-42); anything else is not there.
async fn page_post(State(app): State<AppContext>, headers: HeaderMap, Path(path): Path<String>, body: Bytes) -> ApiResult<Response> {
    let st = app_state(&app)?;
    if path == "_auth/sign-out" {
        return super::sites::private_if_carried(&st, &headers, site_sign_out(&st, &headers).await);
    }
    let Some(("public", rest)) = path.split_once('/') else { return Ok(StatusCode::NOT_FOUND.into_response()) };
    // A host serving one workspace counts only that workspace's pages, as it shows only those.
    let slug = rest.split('/').next().unwrap_or_default().to_lowercase();
    let allowed = match st.shell.place(&headers).await? {
        Place::Workspace(t) => st.kernel.tenant_by_slug(&slug).await.ok().is_some_and(|(found, _)| found == t),
        Place::Any => true,
        _ => false,
    };
    if !allowed {
        return Ok(StatusCode::NOT_FOUND.into_response());
    }
    Ok(super::lists::count(&st.kernel, &st.public_limiter, &headers, rest, &body, st.shell.secure).await)
}

pub fn routes() -> Routes {
    use axum::routing::get;
    Routes::new()
        .add("/", get(home))
        .add("/{*path}", get(page).post(page_post))
        .add("/api/shell", get(shell_info))
        .add("/api/shell/version", get(version))
        .add("/api/shell/words", get(app_words))
        .add("/api/shell/offline", get(offline_lease))
        .add("/api/shell/app-token", axum::routing::post(app_token))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_public_page_is_framed_only_by_the_sites_set_for_it() {
        // Nothing set: as it was, the workspace's own pages (a shell page) or nobody (a site page).
        let shell_csp = "default-src 'self'; frame-ancestors 'self'; base-uri 'none'".to_string();
        assert_eq!(framed_by(shell_csp.clone(), &[]), shell_csp);
        assert_eq!(framed_by(SITE_CSP.into(), &[]), SITE_CSP);
        // Set for this page: those sites besides.
        let shop = ["https://shop.example".to_string()];
        assert_eq!(framed_by(shell_csp, &shop), "default-src 'self'; frame-ancestors 'self' https://shop.example; base-uri 'none'");
        let site = framed_by(SITE_CSP.into(), &shop);
        assert!(site.contains("frame-ancestors https://shop.example;") && !site.contains("'none'; base"), "{site}");
    }

    #[test]
    fn only_embed_js_may_be_loaded_by_another_origin() {
        let corp = |name: &str| platform_file(&format!("v1/{name}"), None).unwrap().headers()["cross-origin-resource-policy"].to_str().unwrap().to_string();
        assert_eq!(corp("embed.js"), "cross-origin");
        for name in ["runtime.js", "portal.js", "login.js", "pages.css"] {
            assert_eq!(corp(name), "same-origin", "{name}");
        }
    }

    #[test]
    fn the_bars_files_by_their_digest_are_kept_long_and_the_plain_address_still_answers() {
        let cache = |r: Response| r.headers()[header::CACHE_CONTROL].to_str().unwrap().to_string();
        for name in ["runtime.js", "portal.js", "login.js", "pages.css"] {
            let digest = shell::file_digest(name).expect("digested");
            assert_eq!(shell::shell_file_url(name), format!("/_shell/v1/{name}?v={digest}"));
            assert_eq!(cache(platform_file(&format!("v1/{name}"), Some(digest)).unwrap()), "public, max-age=31536000, immutable", "{name}");
            // Pages from before name the plain address; a page from another build an older digest.
            assert_eq!(cache(platform_file(&format!("v1/{name}"), None).unwrap()), "public, max-age=300, stale-while-revalidate=86400", "{name}");
            assert_eq!(cache(platform_file(&format!("v1/{name}"), Some("0123")).unwrap()), "public, max-age=300, stale-while-revalidate=86400");
        }
        assert_eq!(shell::shell_file_url("icon.svg"), "/_shell/v1/icon.svg", "only those four");
        let head = shell::shell_head(&serde_json::json!({"host": {"kind": "page"}}));
        assert!(head.contains(&format!(r#"src="/_shell/v1/runtime.js?v={}""#, shell::file_digest("runtime.js").unwrap())), "{head}");
    }
}
