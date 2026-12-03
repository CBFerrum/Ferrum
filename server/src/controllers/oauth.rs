//! OAuth 2.1 authorization server for MCP and other API clients: discovery (RFC 8414, RFC 9728),
//! dynamic client registration (RFC 7591), authorization code + PKCE S256, rotating refresh
//! tokens and revocation (RFC 7009). The user approves on the consent page the server draws
//! (`/oauth/authorize`, signed in with the browser's session cookie); `POST /api/oauth/authorize`
//! does the same for a page of its own. Access tokens are ordinary Ferrum session JWTs, so `/mcp`
//! and the REST API both accept them.

use crate::error::{ApiError, ApiResult};
use crate::extract::Auth;
use crate::state::{AppState, app_state};
use axum::Json;
use axum::extract::{Form, Path, Query, State};
use axum::http::{HeaderMap, HeaderValue, Method, StatusCode, Uri, header};
use axum::response::{IntoResponse, Redirect, Response};
use ferrum_kernel::Error;
use ferrum_kernel::oauth::{Grant, SCOPE};
use loco_rs::app::AppContext;
use loco_rs::controller::Routes;
use serde::Deserialize;
use serde_json::{Map, json};

const ACCESS_TTL_SECS: u64 = 3600;

/// The origin a request reached the server at: the host it was routed by (`Host`), in the scheme of the server's public
/// address (crate::shell::Shell's, as the OpenID issuer's, oidc.rs). What a caller writes in `X-Forwarded-Host` or
/// `X-Forwarded-Proto` is not read: anyone who reaches the server directly writes there what they like, and a cache in
/// front keeps the answer under `Host`.
pub fn base_url(st: &AppState, headers: &HeaderMap) -> String {
    format!("{}://{}", if st.shell.secure { "https" } else { "http" }, crate::shell::request_host(headers).unwrap_or("localhost"))
}

/// RFC 9728 metadata location advertised in `WWW-Authenticate` by protected endpoints.
pub fn resource_metadata_url(st: &AppState, headers: &HeaderMap) -> String {
    format!("{}/.well-known/oauth-protected-resource", base_url(st, headers))
}

fn no_store(mut resp: Response) -> Response {
    resp.headers_mut().insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    resp.headers_mut().insert(header::PRAGMA, HeaderValue::from_static("no-cache"));
    resp
}

/// RFC 6749 §5.2 error response.
fn oauth_error(status: StatusCode, error: &str, description: &str) -> Response {
    no_store((status, Json(json!({"error": error, "error_description": description}))).into_response())
}

async fn protected_resource(State(app): State<AppContext>, headers: HeaderMap) -> ApiResult<Response> {
    let base = base_url(&app_state(&app)?, &headers);
    Ok(Json(json!({
        "resource": format!("{base}/mcp"),
        "authorization_servers": [base],
        "bearer_methods_supported": ["header"],
        "scopes_supported": [SCOPE],
        "resource_name": "Ferrum",
    }))
    .into_response())
}

async fn authorization_server(State(app): State<AppContext>, headers: HeaderMap) -> ApiResult<Response> {
    let base = base_url(&app_state(&app)?, &headers);
    Ok(Json(json!({
        "issuer": base,
        "authorization_endpoint": format!("{base}/oauth/authorize"),
        "token_endpoint": format!("{base}/oauth/token"),
        "registration_endpoint": format!("{base}/oauth/register"),
        "revocation_endpoint": format!("{base}/oauth/revoke"),
        "response_types_supported": ["code"],
        "grant_types_supported": ["authorization_code", "refresh_token"],
        "code_challenge_methods_supported": ["S256"],
        "token_endpoint_auth_methods_supported": ["none"],
        "revocation_endpoint_auth_methods_supported": ["none"],
        "scopes_supported": [SCOPE],
    }))
    .into_response())
}

#[derive(Deserialize)]
struct RegisterReq {
    redirect_uris: Vec<String>,
    #[serde(default)]
    client_name: Option<String>,
}

async fn register(State(app): State<AppContext>, headers: HeaderMap, Json(req): Json<RegisterReq>) -> Response {
    let st = match app_state(&app) {
        Ok(st) => st,
        Err(e) => return e.into_response(),
    };
    if let Err(e) = st.login_limiter.check_from(&headers, "oauth-register").await {
        return ApiError(e).into_response();
    }
    match st.kernel.oauth_register(req.client_name, req.redirect_uris).await {
        Ok(c) => no_store(
            (
                StatusCode::CREATED,
                Json(json!({
                    "client_id": c.id,
                    "client_id_issued_at": chrono::Utc::now().timestamp(),
                    "client_name": c.name,
                    "redirect_uris": c.redirect_uris,
                    "token_endpoint_auth_method": "none",
                    "grant_types": ["authorization_code", "refresh_token"],
                    "response_types": ["code"],
                    "scope": SCOPE,
                })),
            )
                .into_response(),
        ),
        Err(Error::Invalid(m)) => oauth_error(StatusCode::BAD_REQUEST, "invalid_redirect_uri", &m),
        Err(e) => ApiError(e).into_response(),
    }
}

/// For the consent page: who is asking, and where the answer goes.
async fn client_info(State(app): State<AppContext>, Path(id): Path<String>) -> ApiResult<Response> {
    let st = app_state(&app)?;
    let c = st.kernel.oauth_client(&id).await?;
    Ok(Json(json!({"client_id": c.id, "client_name": c.name, "redirect_uris": c.redirect_uris})).into_response())
}

#[derive(Deserialize)]
struct AuthorizeReq {
    client_id: String,
    redirect_uri: String,
    code_challenge: String,
    #[serde(default = "s256")]
    code_challenge_method: String,
    #[serde(default)]
    state: Option<String>,
}

fn s256() -> String {
    "S256".into()
}

/// The signed-in user approved the client: returns where to send the browser.
async fn authorize(Auth(ctx): Auth, State(app): State<AppContext>, headers: HeaderMap, Json(req): Json<AuthorizeReq>) -> ApiResult<Response> {
    let st = app_state(&app)?;
    if req.client_id.starts_with("pk_") {
        return Err(ApiError(Error::invalid("invalid_client")));
    }
    let code = st.kernel.oauth_issue_code(&ctx, &req.client_id, &req.redirect_uri, &req.code_challenge, &req.code_challenge_method).await?;
    let url = back_to(&req.redirect_uri, &[("code", &code), ("state", req.state.as_deref().unwrap_or_default()), ("iss", &base_url(&st, &headers))]);
    Ok(no_store(Json(json!({"redirect_to": url})).into_response()))
}

/// The client's redirect URI with `params` added (empty values left out).
pub(crate) fn back_to(redirect_uri: &str, params: &[(&str, &str)]) -> String {
    let mut url = redirect_uri.to_string();
    for (k, v) in params.iter().filter(|(_, v)| !v.is_empty()) {
        url.push(if url.contains('?') { '&' } else { '?' });
        url.push_str(&format!("{k}={}", urlencode(v)));
    }
    url
}

/// An authorization request, as the client sends it to the consent page.
#[derive(Deserialize)]
struct ConsentReq {
    #[serde(default)]
    response_type: String,
    #[serde(default)]
    client_id: String,
    #[serde(default)]
    redirect_uri: String,
    #[serde(default)]
    code_challenge: String,
    #[serde(default = "s256")]
    code_challenge_method: String,
    #[serde(default)]
    state: String,
    /// The person's answer (the page's form): `allow`, else denied.
    #[serde(default)]
    decision: String,
    /// The agent an AI assistant connects as (the page's form only, A2-A3 F2): `new`, or one of the person's own.
    #[serde(default)]
    agent: String,
    /// A new agent's name.
    #[serde(default)]
    name: String,
    /// What it may do: `read`, `all`, or `keep` for an agent of theirs.
    #[serde(default)]
    reach: String,
}

impl ConsentReq {
    fn query(&self) -> String {
        let p = [
            ("response_type", self.response_type.as_str()),
            ("client_id", &self.client_id),
            ("redirect_uri", &self.redirect_uri),
            ("code_challenge", &self.code_challenge),
            ("code_challenge_method", &self.code_challenge_method),
            ("state", &self.state),
        ];
        back_to("/oauth/authorize", &p)
    }
}

/// The client exists and returns only to an address it registered; else what the person is told
/// (and nothing is sent to that address).
async fn checked(st: &crate::state::AppState, r: &ConsentReq) -> ApiResult<Result<ferrum_kernel::oauth::OAuthClient, &'static str>> {
    if r.response_type != "code" {
        return Ok(Err("This sign-in link is not valid (response_type must be code)."));
    }
    if r.client_id.is_empty() || r.redirect_uri.is_empty() || r.code_challenge.is_empty() {
        return Ok(Err("This sign-in link is incomplete (client_id, redirect_uri and code_challenge are required)."));
    }
    if r.code_challenge_method != "S256" {
        return Ok(Err("This app uses an unsupported sign-in method (PKCE S256 is required)."));
    }
    let client = match st.kernel.oauth_client(&r.client_id).await {
        Ok(c) => c,
        Err(Error::NotFound(_)) => return Ok(Err("This app is not registered with Ferrum.")),
        Err(e) => return Err(e.into()),
    };
    if !ferrum_kernel::oauth::redirect_matches(&client.redirect_uris, &r.redirect_uri) {
        return Ok(Err("This app asked to return to an address it did not register. For your safety, nothing was shared."));
    }
    Ok(Ok(client))
}

/// Whether a person may use an isolated app of their workspace on its origin of its own
/// (`app:{app}:{workspace}` clients, docs/plan/apps-ui.md shape D): the workspace is theirs, the
/// app is installed there with its interface isolated, and they may use it. `Err`: what they are
/// told. Asked at consent and again whenever tokens are issued, so uninstalling the app or losing
/// access to it ends its sign-ins.
async fn app_usable(st: &crate::state::AppState, ctx: &ferrum_kernel::Ctx, app_id: &str, slug: &str) -> ApiResult<Result<String, &'static str>> {
    if st.settings.apps_base.trim().is_empty() {
        return Ok(Err("This server gives apps no addresses of their own."));
    }
    if st.shell.workspace(ctx.tenant).await?.slug != slug {
        return Ok(Err("This app belongs to another workspace. Sign in to that one to use it."));
    }
    let apps = st.apps.shell_apps_for(ctx).await?;
    let Some(app) = apps.iter().find(|a| a.id == app_id && a.isolated) else { return Ok(Err("This app is not installed in this workspace.")) };
    let kind = st.shell.kind(ctx.tenant, ctx.user).await?;
    if !app.items("shell.app").any(|i| crate::shell::may_use(ctx, &kind, i)) {
        return Ok(Err("You do not have access to this app."));
    }
    Ok(Ok(app.manifest.name.clone()))
}

/// An isolated app's client, made (or brought up to date) when first used: for an app the person
/// may use, returning only to that app's origin of its own. Other clients pass untouched.
async fn app_client(st: &crate::state::AppState, ctx: &ferrum_kernel::Ctx, headers: &HeaderMap, client_id: &str) -> ApiResult<Result<(), &'static str>> {
    let Some(rest) = client_id.strip_prefix("app:") else { return Ok(Ok(())) };
    let Some((app_id, slug)) = rest.split_once(':') else {
        // The operator's first-party client (a native shell, S13-P2): one the operator registered, never made here.
        return Ok(match ferrum_kernel::oauth::first_party(client_id) && st.kernel.oauth_client(client_id).await.is_ok() {
            true => Ok(()),
            false => Err("This app is not registered with Ferrum."),
        });
    };
    let name = match app_usable(st, ctx, app_id, slug).await? {
        Ok(name) => name,
        Err(problem) => return Ok(Err(problem)),
    };
    let host = crate::shell::request_host(headers).unwrap_or_default();
    let Some(origin) = st.shell.app_origin_for(app_id, slug, host).await? else {
        return Ok(Err("This app has no address of its own here: open it in the workspace."));
    };
    st.kernel.oauth_ensure_client(client_id, &name, &[format!("{origin}/_ferrum/callback")]).await?;
    Ok(Ok(()))
}

/// The request's own fields, carried by the consent form: never an agent, a name or a reach the address asked for.
fn hidden_fields(req: &ConsentReq) -> String {
    [
        ("client_id", &req.client_id),
        ("redirect_uri", &req.redirect_uri),
        ("code_challenge", &req.code_challenge),
        ("code_challenge_method", &req.code_challenge_method),
        ("state", &req.state),
    ]
    .iter()
    .map(|(k, v)| format!(r#"<input type="hidden" name="{k}" value="{}">"#, crate::shell::esc(v)))
    .collect()
}

/// The agent the consent form chose (F2): from its fields alone.
fn chosen(req: &ConsentReq) -> Result<ferrum_kernel::agent::Choice, &'static str> {
    use ferrum_kernel::agent::{Choice, Reach};
    match req.agent.as_str() {
        "new" => Ok(Choice::New { name: req.name.clone(), reach: Reach::parse(&req.reach).ok_or("Choose what it may do.")? }),
        "" => Err("Choose the agent it connects as."),
        id => Ok(Choice::Existing {
            id: id.parse().map_err(|_| "Choose the agent it connects as.")?,
            reach: match req.reach.as_str() {
                "keep" => None,
                r => Some(Reach::parse(r).ok_or("Choose what it may do.")?),
            },
        }),
    }
}

/// The consent page's body for an AI assistant (A2-A3 F2), and its status: nothing to choose while agents are closed
/// or off, or when the person may not make one and has none for this client; else their agents bound to it and a new
/// one, each with what it may do. The host shown is the address it returns to, never the name the client gave itself.
#[allow(clippy::too_many_arguments)]
fn agent_consent(
    lang: &str,
    offer: &ferrum_kernel::agent::Offer,
    client: &ferrum_kernel::oauth::OAuthClient,
    person: &str,
    workspace: &str,
    host: &str,
    hidden: &str,
    problem: Option<&str>,
) -> (StatusCode, String) {
    use ferrum_kernel::agent::Offer;
    let esc = crate::shell::esc;
    let tr = |s: &str| esc(&crate::shell_words::tr(lang, s));
    let said = |s: &str| (StatusCode::FORBIDDEN, format!(r#"<p class="ferrum-error" role="alert">{}</p>"#, tr(s)));
    let (agents, may_make) = match offer {
        Offer::Closed => return said("Connecting AI assistants is not available yet."),
        Offer::Off => return said("Agents are turned off in this workspace."),
        Offer::Open { agents, may_make } => (agents, *may_make),
    };
    if agents.is_empty() && !may_make {
        return said("Your workspace's administrators connect agents.");
    }
    let strong = |v: &str| format!("<strong>{}</strong>", esc(v));
    let intro = crate::shell_words::tr_with(
        lang,
        "An AI assistant returning to {host} asks to act for {person} in the {workspace} workspace, as an agent you choose.",
        &[("host", &strong(host)), ("person", &strong(person)), ("workspace", &strong(workspace))],
        true,
    );
    let mut choices = String::new();
    for (i, (id, name, grants, redirect)) in agents.iter().enumerate() {
        let reach: Vec<String> = grants["entities"]
            .as_object()
            .map(|m| {
                m.iter()
                    .map(|(e, v)| {
                        format!("{e}: {}", v.as_array().map(|a| a.iter().filter_map(|x| x.as_str()).collect::<Vec<_>>().join(", ")).unwrap_or_default())
                    })
                    .collect()
            })
            .unwrap_or_default();
        let back = redirect.as_deref().unwrap_or_default();
        choices.push_str(&format!(
            r#"<label><input type="radio" name="agent" value="{id}"{}> {} <span class="ferrum-hint">{}</span></label>"#,
            if i == 0 { " checked" } else { "" },
            esc(name),
            esc(&format!("{} · {back}", reach.join("; ")))
        ));
    }
    if may_make {
        choices.push_str(&format!(
            r#"<label><input type="radio" name="agent" value="new"{}> {} <input name="name" value="{}" maxlength="100" aria-label="{}"></label>"#,
            if agents.is_empty() { " checked" } else { "" },
            tr("A new agent named"),
            esc(&client.name),
            tr("Name")
        ));
    }
    let mut reaches = String::new();
    if !agents.is_empty() {
        reaches.push_str(&format!(r#"<label><input type="radio" name="reach" value="keep" checked> {}</label>"#, tr("What it may do now")));
    }
    for (value, words) in [("read", "Read what you can read"), ("all", "Read and change what you can change")] {
        let checked = if agents.is_empty() && value == "read" { " checked" } else { "" };
        reaches.push_str(&format!(r#"<label><input type="radio" name="reach" value="{value}"{checked}> {}</label>"#, tr(words)));
    }
    let problem = problem.map(|p| format!(r#"<p class="ferrum-error" role="alert">{}</p>"#, esc(p))).unwrap_or_default();
    let body = format!(
        r#"{problem}<p>{intro}</p><form method="post" action="/oauth/authorize" class="ferrum-consent">{hidden}<fieldset><legend>{}</legend>{choices}</fieldset><fieldset><legend>{}</legend>{reaches}</fieldset><p class="ferrum-hint">{}</p><p class="ferrum-hint">{}</p><button class="ferrum-button ferrum-button-quiet" type="submit" name="decision" value="deny">{}</button><button class="ferrum-button" type="submit" name="decision" value="allow">{}</button></form>"#,
        tr("Connect it as"),
        tr("It may"),
        tr("It never does more than you can and is never an administrator. Pause or revoke it from your account at any time."),
        crate::shell_words::tr_with(lang, "It will return to {host}.", &[("host", &esc(host))], true),
        tr("Deny"),
        tr("Allow"),
    );
    (if problem.is_empty() { StatusCode::OK } else { StatusCode::BAD_REQUEST }, body)
}

/// The consent page: the theme and the sign-in page's look, no scripts, never in a frame.
fn consent_page(status: StatusCode, body: &str, lang: &str) -> Response {
    use crate::shell::{page_response, theme_hash};
    let html = format!(
        r#"<!doctype html>{}<head><meta charset="utf-8"><meta name="viewport" content="width=device-width, initial-scale=1"><title>{} · Ferrum</title><link rel="icon" href="/_shell/v1/icon.svg" type="image/svg+xml"><link rel="stylesheet" href="/_shell/theme/{}.css"><link rel="stylesheet" href="{pages_css}"></head><body><main class="ferrum-login" id="main"><img class="ferrum-mark" src="/_shell/v1/icon.svg" alt="" width="40" height="40"><h1>Allow access to Ferrum?</h1>{body}</main></body></html>"#,
        crate::shell::html_open(lang),
        crate::shell::esc(&crate::shell_words::tr(lang, "Allow access")),
        theme_hash(),
        pages_css = crate::shell::shell_file_url("pages.css"),
    );
    // No form-action: after the answer the browser goes on to the client's own address.
    let csp = "default-src 'none'; style-src 'self'; img-src 'self' data:; frame-ancestors 'none'; base-uri 'none'; object-src 'none'";
    no_store(page_response(status, html, csp))
}

pub(crate) fn refused(problem: &str) -> Response {
    let lang = crate::shell_words::page_language(None);
    consent_page(
        StatusCode::BAD_REQUEST,
        &format!(r#"<p class="ferrum-error" role="alert">{}</p>"#, crate::shell::esc(&crate::shell_words::tr(&lang, problem))),
        &lang,
    )
}

/// The person signed in with the browser's session cookie; `None` sends them to sign in first.
async fn signed_in(st: &crate::state::AppState, method: &Method, headers: &HeaderMap) -> ApiResult<Option<ferrum_kernel::Ctx>> {
    if crate::shell::session_cookie(headers, st.shell.secure).is_none() {
        return Ok(None);
    }
    match crate::extract::caller_on(st, method, headers).await {
        Ok((ctx, _)) => Ok(Some(ctx)),
        Err(ApiError(Error::Unauthorized(_))) => Ok(None),
        Err(e) => Err(e),
    }
}

/// `GET /oauth/authorize`: the authorization endpoint, a consent page for the signed-in person
/// (anyone else signs in first and comes back).
async fn consent(State(app): State<AppContext>, headers: HeaderMap, uri: Uri, Query(req): Query<ConsentReq>) -> ApiResult<Response> {
    let st = app_state(&app)?;
    // A program beside Ferrum that an installed app declared (oidc.rs): no consent page, and its own checks. Turned off
    // (`openid`), it is a client this endpoint does not know.
    if super::oidc::on(&st) && req.client_id.starts_with(ferrum_kernel::oidc::CLIENT_PREFIX) {
        return super::oidc::authorize(&st, &headers, &uri, &req.client_id).await;
    }
    // A publishable key signs its customers in on its own route (A11 2.7, R12): it is no client here.
    if req.client_id.starts_with("pk_") {
        return Ok(refused("invalid_client"));
    }
    let Some(ctx) = signed_in(&st, &Method::GET, &headers).await? else {
        let here = uri.path_and_query().map_or("/oauth/authorize", |p| p.as_str());
        return Ok(Redirect::to(&format!("/login?next={}", urlencode(here))).into_response());
    };
    if let Err(problem) = app_client(&st, &ctx, &headers, &req.client_id).await? {
        return Ok(refused(problem));
    }
    let client = match checked(&st, &req).await? {
        Ok(c) => c,
        Err(problem) => return Ok(refused(problem)),
    };
    let esc = crate::shell::esc;
    let workspace = st.shell.workspace(ctx.tenant).await?;
    let host = req.redirect_uri.split_once("://").map_or(req.redirect_uri.as_str(), |(_, rest)| rest.split(['/', '?']).next().unwrap_or(rest));
    let hidden = hidden_fields(&req);
    // An installed app's own page asks for no more than the workspace allowed it.
    // The person's language: the page's words in it.
    let lang = st.kernel.language_of(ctx.tenant, Some(ctx.user)).await?.unwrap_or_else(|| "en".to_string());
    let tr = |s: &str| esc(&crate::shell_words::tr(&lang, s));
    let reach: String = if req.client_id.starts_with("app:") {
        [
            "It can do what this workspace allowed when it installed the app, within your permissions.",
            "Everything it does is recorded in the audit trail under your name.",
            "It stays signed in while you use it; signing out everywhere ends it.",
        ]
    } else {
        [
            "It can read and change everything you can, with your permissions.",
            "Everything it does is recorded in the audit trail under your name.",
            "Access lasts until you revoke it or sign out everywhere.",
        ]
    }
    .iter()
    .map(|s| format!("<li>{}</li>", tr(s)))
    .collect();
    let strong = |v: &str| format!("<strong>{}</strong>", esc(v));
    // An AI assistant connects as an agent the person chooses here, never as them (A2-A3 F2).
    if !req.client_id.starts_with("app:") {
        let offer = st.kernel.consent_offer(&ctx, &client.id).await?;
        let (status, body) = agent_consent(&lang, &offer, &client, &ctx.email, &workspace.name, host, &hidden, None);
        return Ok(consent_page(status, &body, &lang));
    }
    let body = format!(
        r#"<p>{}</p><ul>{reach}</ul><p class="ferrum-hint">{}</p><form method="post" action="/oauth/authorize" class="ferrum-consent">{hidden}<button class="ferrum-button ferrum-button-quiet" type="submit" name="decision" value="deny">{}</button><button class="ferrum-button" type="submit" name="decision" value="allow">{}</button></form>"#,
        crate::shell_words::tr_with(
            &lang,
            "{app} wants to use Ferrum as {person} in the {workspace} workspace.",
            &[("app", &strong(&client.name)), ("person", &strong(&ctx.email)), ("workspace", &strong(&workspace.name))],
            true
        ),
        crate::shell_words::tr_with(&lang, "It will return to {host}.", &[("host", &esc(host))], true),
        tr("Deny"),
        tr("Allow"),
    );
    Ok(consent_page(StatusCode::OK, &body, &lang))
}

/// The consent page's answer: back to the client with a one-time code, or with `access_denied`.
async fn consent_answer(State(app): State<AppContext>, headers: HeaderMap, Form(mut req): Form<ConsentReq>) -> ApiResult<Response> {
    let st = app_state(&app)?;
    req.response_type = "code".into();
    if req.client_id.starts_with("pk_") {
        return Ok(refused("invalid_client"));
    }
    let Some(ctx) = signed_in(&st, &Method::POST, &headers).await? else {
        return Ok(Redirect::to(&format!("/login?next={}", urlencode(&req.query()))).into_response());
    };
    if let Err(problem) = app_client(&st, &ctx, &headers, &req.client_id).await? {
        return Ok(refused(problem));
    }
    let client = match checked(&st, &req).await? {
        Ok(c) => c,
        Err(problem) => return Ok(refused(problem)),
    };
    let to = if req.decision == "allow" && !client.id.starts_with("app:") {
        let issued = match chosen(&req) {
            Ok(choice) => st.kernel.oauth_issue_code_for(&ctx, &client.id, &req.redirect_uri, &req.code_challenge, &req.code_challenge_method, &choice).await,
            Err(problem) => Err(Error::Invalid(problem.into())),
        };
        match issued {
            Ok(code) => back_to(&req.redirect_uri, &[("code", &code), ("state", &req.state), ("iss", &base_url(&st, &headers))]),
            // What could not be done is said, and the page drawn again: nothing goes back to the client.
            Err(e @ (Error::Forbidden(_) | Error::Invalid(_) | Error::Validation(_) | Error::Conflict(_) | Error::Refused { .. } | Error::NotFound(_))) => {
                let lang = st.kernel.language_of(ctx.tenant, Some(ctx.user)).await?.unwrap_or_else(|| "en".to_string());
                let workspace = st.shell.workspace(ctx.tenant).await?;
                let host = req.redirect_uri.split_once("://").map_or(req.redirect_uri.as_str(), |(_, rest)| rest.split(['/', '?']).next().unwrap_or(rest));
                let hidden = hidden_fields(&req);
                let offer = st.kernel.consent_offer(&ctx, &client.id).await?;
                let (status, body) = agent_consent(&lang, &offer, &client, &ctx.email, &workspace.name, host, &hidden, Some(&e.to_string()));
                return Ok(consent_page(status, &body, &lang));
            }
            Err(e) => return Err(e.into()),
        }
    } else if req.decision == "allow" {
        let code = st.kernel.oauth_issue_code(&ctx, &client.id, &req.redirect_uri, &req.code_challenge, &req.code_challenge_method).await?;
        back_to(&req.redirect_uri, &[("code", &code), ("state", &req.state), ("iss", &base_url(&st, &headers))])
    } else {
        back_to(&req.redirect_uri, &[("error", "access_denied"), ("state", &req.state)])
    };
    Ok(no_store(Redirect::to(&to).into_response()))
}

pub(crate) fn urlencode(s: &str) -> String {
    s.bytes()
        .map(|b| match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' => (b as char).to_string(),
            _ => format!("%{b:02X}"),
        })
        .collect()
}

#[derive(Deserialize)]
pub(crate) struct TokenReq {
    pub(crate) grant_type: String,
    #[serde(default)]
    pub(crate) code: Option<String>,
    #[serde(default)]
    pub(crate) redirect_uri: Option<String>,
    #[serde(default)]
    pub(crate) code_verifier: Option<String>,
    #[serde(default)]
    refresh_token: Option<String>,
    #[serde(default)]
    pub(crate) client_id: Option<String>,
    /// A companion's secret, when it sends it in the form (oidc.rs); API clients have none.
    #[serde(default)]
    pub(crate) client_secret: Option<String>,
}

async fn token(State(app): State<AppContext>, headers: HeaderMap, Form(req): Form<TokenReq>) -> Response {
    let st = match app_state(&app) {
        Ok(st) => st,
        Err(e) => return e.into_response(),
    };
    // A program beside Ferrum (oidc.rs) authenticates and is answered its own way; every other client as before.
    if let Some(answer) = super::oidc::token(&st, &headers, &req).await {
        return answer;
    }
    if st.login_limiter.check_from(&headers, "oauth-token").await.is_err() {
        return oauth_error(StatusCode::TOO_MANY_REQUESTS, "slow_down", "too many token requests; try again shortly");
    }
    let Some(client_id) = req.client_id.as_deref().filter(|c| !c.is_empty()) else {
        return oauth_error(StatusCode::UNAUTHORIZED, "invalid_client", "client_id is required");
    };
    // A publishable key's code and refresh token are its door's (A11 2.7, R12).
    if client_id.starts_with("pk_") {
        return oauth_error(StatusCode::UNAUTHORIZED, "invalid_client", "this client signs in at its own door");
    }
    // Where staff are refused, a staff person's code or token is an unknown one, and is left unused.
    let from = crate::zone::arrival(&st, &headers).await;
    let grant = match req.grant_type.as_str() {
        "authorization_code" => {
            let (Some(code), Some(redirect), Some(verifier)) = (req.code.as_deref(), req.redirect_uri.as_deref(), req.code_verifier.as_deref()) else {
                return oauth_error(StatusCode::BAD_REQUEST, "invalid_request", "code, redirect_uri and code_verifier are required");
            };
            st.kernel.oauth_redeem_code_at(client_id, code, redirect, verifier, from).await
        }
        "refresh_token" => {
            let Some(refresh) = req.refresh_token.as_deref() else {
                return oauth_error(StatusCode::BAD_REQUEST, "invalid_request", "refresh_token is required");
            };
            st.kernel.oauth_refresh_at(client_id, refresh, from).await
        }
        other => return oauth_error(StatusCode::BAD_REQUEST, "unsupported_grant_type", &format!("grant_type {other} is not supported")),
    };
    let invalid = || oauth_error(StatusCode::BAD_REQUEST, "invalid_grant", "the code or refresh token is invalid, expired or already used");
    let g = match grant {
        Ok(g) => g,
        Err(Error::Invalid(_)) | Err(Error::NotFound(_)) => return invalid(),
        Err(e) => return ApiError(e).into_response(),
    };
    // Staff get no token where the zone admits no staff: answered as a bad code is (crate::zone).
    let Ok(entry) = crate::zone::sign_in(&st, &headers, g.tenant, g.user).await else { return invalid() };
    // An app's own page (shape D) gets app tokens: narrowed to the app, a few minutes long.
    let (minted, ttl) = match client_id.strip_prefix("app:").and_then(|r| r.split_once(':')) {
        Some((app, _)) => (app_access_token(&st.sessions, &g, client_id, app), super::auth::APP_TOKEN_SECS),
        None => (access_token(&st.sessions, &g, client_id), ACCESS_TTL_SECS),
    };
    let mut answer = match minted {
        Ok(access) => json!({
            "access_token": access,
            "token_type": "Bearer",
            "expires_in": ttl,
            "refresh_token": g.refresh_token,
            "scope": g.scope,
        }),
        Err(e) => return ApiError(e).into_response(),
    };
    // An app's page: only while the person may still use the app, and it greets them (it can
    // read nothing else about them).
    if let Some((app, slug)) = client_id.strip_prefix("app:").and_then(|r| r.split_once(':')) {
        let entry = std::sync::Arc::new(ferrum_kernel::zones::Entry { credential: ferrum_kernel::zones::Credential::OAuth, ..(*entry).clone() });
        let ctx = match st.kernel.request_ctx(g.tenant, g.user, Some(g.token_version), String::new(), &entry).await {
            Ok(ctx) => ctx,
            Err(e) => return ApiError(e).into_response(),
        };
        match app_usable(&st, &ctx, app, slug).await {
            Ok(Ok(_)) => answer["user"] = json!({"email": ctx.email, "name": ctx.full_name}),
            Ok(Err(problem)) => return oauth_error(StatusCode::BAD_REQUEST, "invalid_grant", problem),
            Err(e) => return e.into_response(),
        }
    }
    no_store(Json(answer).into_response())
}

/// An app token for an app's own page (shape D): its claims say which app, so the server narrows
/// every call to it (extract.rs), and it lasts minutes; the refresh token renews it.
fn app_access_token(sessions: &crate::sessions::Sessions, g: &Grant, client_id: &str, app: &str) -> Result<String, Error> {
    let mut claims = Map::new();
    claims.insert("tenant".into(), json!(g.tenant.to_string()));
    claims.insert("tv".into(), json!(g.token_version));
    claims.insert("client_id".into(), json!(client_id));
    claims.insert("app".into(), json!(app));
    sessions.sign(super::auth::APP_TOKEN_SECS, g.user.to_string(), claims)
}

fn access_token(sessions: &crate::sessions::Sessions, g: &Grant, client_id: &str) -> Result<String, Error> {
    let mut claims = Map::new();
    claims.insert("tenant".into(), json!(g.tenant.to_string()));
    claims.insert("tv".into(), json!(g.token_version));
    claims.insert("client_id".into(), json!(client_id));
    claims.insert("scope".into(), json!(g.scope));
    // The agent it is: every request it makes is that agent's (extract.rs), never its owner's.
    if let Some(agent) = g.agent {
        claims.insert("agent".into(), json!(agent.to_string()));
    }
    sessions.sign(ACCESS_TTL_SECS, g.user.to_string(), claims)
}

#[derive(Deserialize)]
struct RevokeReq {
    token: String,
}

async fn revoke(State(app): State<AppContext>, Form(req): Form<RevokeReq>) -> Response {
    match app_state(&app) {
        Ok(st) => match st.kernel.oauth_revoke(&req.token).await {
            Ok(()) => no_store(StatusCode::OK.into_response()),
            Err(e) => ApiError(e).into_response(),
        },
        Err(e) => e.into_response(),
    }
}

#[derive(Deserialize)]
struct CustomerAuthorize {
    #[serde(default)]
    response_type: String,
    #[serde(default)]
    redirect_uri: String,
    #[serde(default)]
    code_challenge: String,
    #[serde(default = "s256")]
    code_challenge_method: String,
    #[serde(default)]
    state: String,
}

/// `GET|POST /oauth/pk/{key}/authorize` (A11 2.7 "Hosted sign-in", R16): a customer-facing app's hosted sign-in, on the
/// key's workspace's portal host only. Anything wrong before the address is known good is a page, and nothing is sent
/// anywhere. Signed out: a page with the portal's sign-in. A portal person's session: the code at once. A member's
/// session: one click first (`POST`, from the page itself), so a member's browser never hands a code over unasked.
async fn customer_authorize(
    State(app): State<AppContext>,
    Path(value): Path<String>,
    method: Method,
    headers: HeaderMap,
    uri: Uri,
    Query(req): Query<CustomerAuthorize>,
) -> ApiResult<Response> {
    let st = app_state(&app)?;
    let Some(key) = st.kernel.publishable_key(&value).await? else { return Ok(refused("This sign-in link is not known here.")) };
    // The key's workspace's portal host, and no other: never a shell host, where staff sessions live.
    match st.shell.place(&headers).await {
        Ok(crate::shell::Place::Portal(t)) if t == key.tenant_id => {}
        _ => return Ok(refused("Sign in from the shop's own sign-in page.")),
    }
    if req.response_type != "code" || !key.redirect_uris.iter().any(|r| r == &req.redirect_uri) {
        return Ok(refused("This sign-in link is not set up for this app."));
    }
    let Some(ctx) = signed_in(&st, &method, &headers).await? else {
        let here = uri.path_and_query().map_or("/", |p| p.as_str());
        let lang = crate::shell_words::page_language(None);
        let first = key.origins.first().cloned().unwrap_or_default();
        let body = format!(
            r#"<p>{}</p><p><a href="/login?next={}">{}</a></p>"#,
            crate::shell::esc(&format!("Sign in to continue to {} ({first})", key.name)),
            urlencode(here),
            crate::shell::esc(&crate::shell_words::tr(&lang, "Sign in"))
        );
        return Ok(consent_page(StatusCode::OK, &body, &lang));
    };
    // A member: one click, a POST from this page.
    if !ctx.outside && (method != Method::POST || !crate::shell::may_change(&method, &headers)) {
        let lang = crate::shell_words::page_language(None);
        let body = format!(
            r#"<form method="post"><p>{}</p><button type="submit">{}</button></form>"#,
            crate::shell::esc(&format!("Continue to {} as a customer ({})", key.name, ctx.email)),
            crate::shell::esc(&crate::shell_words::tr(&lang, "Continue"))
        );
        return Ok(consent_page(StatusCode::OK, &body, &lang));
    }
    let code = match st.kernel.issue_customer_code(&ctx, &key, &req.redirect_uri, &req.code_challenge, &req.code_challenge_method).await {
        Ok(c) => c,
        Err(_) => return Ok(refused("This sign-in link is not set up for this app.")),
    };
    let iss = crate::shell::request_host(&headers).map(|h| format!("https://{h}")).unwrap_or_default();
    let sep = if req.redirect_uri.contains('?') { '&' } else { '?' };
    let to = format!("{}{sep}code={}&state={}&iss={}", req.redirect_uri, urlencode(&code), urlencode(&req.state), urlencode(&iss));
    Ok(no_store((StatusCode::SEE_OTHER, [(axum::http::header::LOCATION, to)]).into_response()))
}

pub fn routes() -> Routes {
    use axum::routing::{get, post};
    Routes::new()
        .add("/.well-known/oauth-protected-resource", get(protected_resource))
        .add("/.well-known/oauth-protected-resource/mcp", get(protected_resource))
        .add("/.well-known/oauth-authorization-server", get(authorization_server))
        .add("/oauth/authorize", get(consent).post(consent_answer))
        .add("/oauth/pk/{key}/authorize", get(customer_authorize).post(customer_authorize))
        .add("/oauth/register", post(register))
        .add("/oauth/token", post(token))
        .add("/oauth/revoke", post(revoke))
        .add("/api/oauth/clients/{id}", get(client_info))
        .add("/api/oauth/authorize", post(authorize))
}

#[cfg(test)]
mod tests {
    use super::{agent_consent, back_to};
    use axum::http::StatusCode;
    use ferrum_kernel::agent::Offer;

    #[test]
    fn consent_says_not_yet_while_the_build_is_closed() {
        let client = ferrum_kernel::oauth::OAuthClient { id: "fc_x".into(), name: "Claude".into(), redirect_uris: vec!["https://claude.ai/cb".into()] };
        let page = |offer: &Offer| agent_consent("en", offer, &client, "asha@acme.test", "Acme", "claude.ai", "<input type=\"hidden\">", None);
        let (status, body) = page(&Offer::Closed);
        assert_eq!(status, StatusCode::FORBIDDEN);
        assert!(body.contains("not available yet") && !body.contains("<form"), "{body}");
        let (status, body) = page(&Offer::Off);
        assert!(status == StatusCode::FORBIDDEN && body.contains("turned off") && !body.contains("<form"), "{body}");
        let (status, body) = page(&Offer::Open { agents: vec![], may_make: false });
        assert!(status == StatusCode::FORBIDDEN && body.contains("administrators connect agents") && !body.contains("<form"), "{body}");
        let (status, body) = page(&Offer::Open { agents: vec![], may_make: true });
        assert!(status == StatusCode::OK && body.contains(r#"value="new" checked"#) && body.contains(r#"value="read" checked"#), "{body}");
        assert!(body.contains("returning to <strong>claude.ai</strong>"), "the host it returns to, not the name it gave itself: {body}");
    }

    #[test]
    fn answers_go_back_with_their_parameters() {
        assert_eq!(
            back_to("http://127.0.0.1:3118/cb", &[("code", "a b"), ("state", ""), ("iss", "https://x.test")]),
            "http://127.0.0.1:3118/cb?code=a%20b&iss=https%3A%2F%2Fx.test"
        );
        assert_eq!(back_to("myapp://cb?x=1", &[("error", "access_denied"), ("state", "s/1")]), "myapp://cb?x=1&error=access_denied&state=s%2F1");
    }
}
