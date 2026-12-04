//! The native shell's browser session (S13 P2), against a real PostgreSQL (`FERRUM_TEST_DATABASE_URL`, reset first): the
//! whole server behind its own router. An OAuth access token of the operator's first-party client (`app:mobile`) gets a
//! cookie session on the workspace's host that opens its home, recorded as a `native` sign-in, listed and revocable;
//! API keys, app tokens, agents' tokens, support keys, a leaving host and staff where the zone admits none get nothing;
//! repeats are slowed.

mod common;

use axum::body::Body;
use axum::http::{HeaderMap, Method, Request, StatusCode, header};
use ferrum_kernel::tenant::NewTenant;
use ferrum_server::app::App;
use ferrum_server::state::AppState;
use loco_rs::app::{AppContext, Hooks};
use loco_rs::environment::Environment;
use serde_json::{Map, Value, json};
use std::sync::Arc;
use tower::ServiceExt;
use uuid::Uuid;

const PASSWORD: &str = "Correct-Horse-9";
const HOST: &str = "acme.native.test";
const SESSION: &str = "/api/auth/native/session";

struct World {
    base: AppContext,
    r: axum::Router,
    st: AppState,
    k: Arc<ferrum_kernel::Kernel>,
    tenant: Uuid,
    admin: ferrum_kernel::Ctx,
    /// The administrator's token version, as a token names it.
    tv: i32,
    /// The refresh token of the first-party client's grant to the administrator.
    refresh: String,
    /// The authorization code that grant was redeemed from.
    code: String,
}

/// The whole server's router and layers over `st`, as the server builds them: the layers read the state too.
async fn router(base: &AppContext, st: &AppState) -> axum::Router {
    let ctx = AppContext::builder(Environment::Test, base.config.clone()).build();
    ctx.shared_store.insert(st.clone());
    let r = App::routes(&ctx).to_router::<App>(ctx.clone(), axum::Router::new()).expect("router");
    App::after_routes(r, &ctx).await.expect("layers")
}

async fn world() -> World {
    let url = std::env::var("FERRUM_TEST_DATABASE_URL").unwrap_or_else(|_| "postgres://ferrum:ferrum@localhost:5432/ferrum_test".into());
    {
        let pool = sqlx::PgPool::connect(&url).await.expect("connect");
        common::reset(&pool).await;
    }
    let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
    let mut config = Environment::Test.load_from_folder(&dir.join("config")).expect("config/test.yaml");
    ferrum_server::settings::set_database_url(&mut config, url);
    if let Some(s) = config.settings.as_mut() {
        s["packages_dir"] = json!(dir.join("../packages").to_string_lossy());
    }
    let base = <App as Hooks>::after_context(AppContext::builder(Environment::Test, config).build()).await.expect("boot");
    let st = base.shared_store.get::<AppState>().expect("state");
    let k = st.kernel.clone();
    let r = router(&base, &st).await;
    let tenant = k
        .create_tenant(NewTenant {
            slug: "acme".into(),
            name: "Acme".into(),
            admin_email: "admin@acme.test".into(),
            admin_password: PASSWORD.into(),
            admin_name: None,
            packages: vec![],
            settings: None,
        })
        .await
        .unwrap();
    k.add_operator_host("acme", HOST, "shell", None).await.unwrap();
    let root = k.login("acme", "admin@acme.test", PASSWORD).await.unwrap();
    let admin = k.load_ctx(tenant, root.user, None, "it".into()).await.unwrap();
    // The operator's first-party client, and the person's grant to it, through the kernel's code flow (RFC 7636's pair).
    let mut tx = k.db.system_tx().await.unwrap();
    sqlx::query("insert into oauth_client (id, name, redirect_uris) values ('app:mobile', 'Ferrum', '{ferrum://callback}')").execute(&mut *tx).await.unwrap();
    tx.commit().await.unwrap();
    // Approved at the consent page: a person at a screen.
    let at_screen = ferrum_kernel::Ctx { made: ferrum_kernel::Made::Screen, in_person: true, ..admin.clone() };
    let code = k.oauth_issue_code(&at_screen, "app:mobile", "ferrum://callback", "E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM", "S256").await.expect("a code");
    let grant = k.oauth_redeem_code("app:mobile", &code, "ferrum://callback", "dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk").await.expect("a grant");
    World { base, r, st, k, tenant, admin, tv: root.token_version, refresh: grant.refresh_token, code }
}

/// An access token as the token endpoint mints it for `client_id`, with `extra` claims.
fn token(w: &World, client_id: &str, extra: &[(&str, Value)]) -> String {
    let mut claims = Map::new();
    claims.insert("tenant".into(), json!(w.tenant.to_string()));
    claims.insert("tv".into(), json!(w.tv));
    claims.insert("client_id".into(), json!(client_id));
    claims.insert("scope".into(), json!("openid"));
    for (k, v) in extra {
        claims.insert(k.to_string(), v.clone());
    }
    w.st.sessions.sign(3600, w.admin.user.to_string(), claims).unwrap()
}

async fn post(r: &axum::Router, host: &str, bearer: Option<&str>, ip: &str) -> (StatusCode, HeaderMap, Value) {
    let mut req = Request::builder().method(Method::POST).uri(SESSION).header(header::HOST, host).header("x-forwarded-for", ip);
    if let Some(b) = bearer {
        req = req.header(header::AUTHORIZATION, format!("Bearer {b}"));
    }
    let res = r.clone().oneshot(req.header(header::USER_AGENT, "Ferrum for iOS 1.0").body(Body::empty()).unwrap()).await.unwrap();
    let (status, headers) = (res.status(), res.headers().clone());
    let bytes = axum::body::to_bytes(res.into_body(), usize::MAX).await.unwrap();
    (status, headers, serde_json::from_slice(&bytes).unwrap_or(Value::Null))
}

/// The session cookie a response set.
fn cookie_of(headers: &HeaderMap) -> Option<String> {
    let name = format!("{}=", ferrum_server::shell::cookie_name(false));
    headers
        .get_all(header::SET_COOKIE)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .find_map(|c| c.strip_prefix(&name).map(|rest| rest.split(';').next().unwrap_or_default().to_string()))
}

async fn get(r: &axum::Router, path: &str, cookie: &str) -> (StatusCode, Value) {
    let req = Request::builder()
        .method(Method::GET)
        .uri(path)
        .header(header::HOST, HOST)
        .header(header::COOKIE, format!("{}={cookie}", ferrum_server::shell::cookie_name(false)))
        .header("sec-fetch-site", "same-origin")
        .body(Body::empty())
        .unwrap();
    let res = r.clone().oneshot(req).await.unwrap();
    let status = res.status();
    let bytes = axum::body::to_bytes(res.into_body(), usize::MAX).await.unwrap();
    (status, serde_json::from_slice(&bytes).unwrap_or(Value::Null))
}

fn run<F: std::future::Future<Output = ()> + Send + 'static>(f: impl FnOnce() -> F) {
    let rt = tokio::runtime::Builder::new_multi_thread().enable_all().thread_stack_size(16 << 20).build().unwrap();
    rt.block_on(async { tokio::spawn(f()).await.unwrap() });
}

const IP: &str = "10.1.2.3";

#[test]
#[serial_test::serial]
fn an_oauth_token_gets_a_cookie_session_that_opens_home() {
    run(|| async {
        let w = world().await;
        let (status, headers, body) = post(&w.r, HOST, Some(&token(&w, "app:mobile", &[])), IP).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["home"], json!("/"));
        assert_eq!(headers.get(header::CACHE_CONTROL).and_then(|v| v.to_str().ok()), Some("no-store"));
        let cookie = cookie_of(&headers).expect("the session cookie");
        let (status, me) = get(&w.r, "/api/auth/me", &cookie).await;
        assert_eq!(status, StatusCode::OK, "{me}");
        let (status, _) = get(&w.r, "/", &cookie).await;
        // Signed in: Home answers as the shell does (a test server has no shell interface installed, so its page says
        // it cannot open, 503), never the sign-in's 401.
        assert!(status.is_success() || status.is_redirection() || status == StatusCode::SERVICE_UNAVAILABLE, "home opens: {status}");
    });
}

#[test]
#[serial_test::serial]
fn an_api_key_is_refused() {
    run(|| async {
        let w = world().await;
        let key = w.k.create_api_key(&w.admin, w.admin.user, "a script", None, None).await.unwrap().1;
        let (status, headers, _) = post(&w.r, HOST, Some(&key), IP).await;
        assert_eq!(status, StatusCode::FORBIDDEN);
        assert!(cookie_of(&headers).is_none());
        let (status, ..) = post(&w.r, HOST, None, IP).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "nothing but a bearer token");
        let (status, ..) = post(&w.r, HOST, Some(&token(&w, "claude-desktop", &[("agent", json!(Uuid::now_v7().to_string()))])), IP).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "an agent's token");
        let (status, ..) = post(&w.r, HOST, Some(&token(&w, "app:crm:acme", &[])), IP).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "an app page's client is no first-party client");
    });
}

#[test]
#[serial_test::serial]
fn an_app_token_is_refused() {
    run(|| async {
        let w = world().await;
        let (status, headers, _) = post(&w.r, HOST, Some(&token(&w, "app:mobile", &[("app", json!("crm"))])), IP).await;
        assert_eq!(status, StatusCode::FORBIDDEN);
        assert!(cookie_of(&headers).is_none());
    });
}

#[test]
#[serial_test::serial]
fn someone_acting_as_another_is_refused() {
    run(|| async {
        let w = world().await;
        // Support access is a key of scope `support` acting as the person.
        let support = w.k.create_api_key(&w.admin, w.admin.user, "Support 1", None, Some("support")).await.unwrap().1;
        let (status, headers, _) = post(&w.r, HOST, Some(&support), IP).await;
        assert_eq!(status, StatusCode::FORBIDDEN);
        assert!(cookie_of(&headers).is_none());
    });
}

#[test]
#[serial_test::serial]
fn staff_are_refused_where_the_zone_admits_none() {
    run(|| async {
        let w = world().await;
        let zones = ferrum_kernel::zones::Zones::parse(r#"{"public": {"staff": "none"}, "office": {}}"#, "public", "", "").expect("zones");
        let st = AppState { zones: Arc::new(zones), ..w.st.clone() };
        let walled = router(&w.base, &st).await;
        let (status, headers, _) = post(&walled, HOST, Some(&token(&w, "app:mobile", &[])), IP).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED, "answered as a bad token");
        assert!(cookie_of(&headers).is_none());
    });
}

#[test]
#[serial_test::serial]
fn a_leaving_host_opens_no_session() {
    run(|| async {
        let w = world().await;
        w.k.release_host(HOST, Some(7)).await.expect("released with a leaving period");
        let (status, headers, _) = post(&w.r, HOST, Some(&token(&w, "app:mobile", &[])), IP).await;
        assert_eq!(status, StatusCode::FORBIDDEN);
        assert!(cookie_of(&headers).is_none());
    });
}

#[test]
#[serial_test::serial]
fn the_session_is_listed_and_revocable() {
    run(|| async {
        let w = world().await;
        let (_, headers, body) = post(&w.r, HOST, Some(&token(&w, "app:mobile", &[])), IP).await;
        let (cookie, sid) = (cookie_of(&headers).unwrap(), body["session"].as_str().unwrap().to_string());
        let (status, list) = get(&w.r, "/api/auth/sessions", &cookie).await;
        assert_eq!(status, StatusCode::OK);
        assert!(list.to_string().contains(&sid) && list.to_string().contains("Ferrum for iOS"), "listed with its user agent: {list}");
        w.k.end_session(w.tenant, sid.parse().unwrap()).await.unwrap();
        let (status, _) = get(&w.r, "/api/auth/me", &cookie).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED, "revoked");
        let (_, again, _) = post(&w.r, HOST, Some(&token(&w, "app:mobile", &[("n", json!(2))])), IP).await;
        assert_ne!(cookie_of(&again), Some(cookie), "another token, another device session");
    });
}

#[test]
#[serial_test::serial]
fn the_sign_in_is_recorded_as_native() {
    run(|| async {
        let w = world().await;
        let (status, ..) = post(&w.r, HOST, Some(&token(&w, "app:mobile", &[])), IP).await;
        assert_eq!(status, StatusCode::OK);
        let mut tx = w.k.db.system_tx().await.unwrap();
        let how: Vec<Value> = sqlx::query_scalar("select diff from audit_event where tenant_id = $1 and action = 'signed_in' order by id")
            .bind(w.tenant)
            .fetch_all(&mut *tx)
            .await
            .unwrap();
        tx.commit().await.unwrap();
        assert!(how.iter().any(|d| d.to_string().contains("native")), "{how:?}");
    });
}

#[test]
#[serial_test::serial]
fn too_many_calls_are_slowed() {
    run(|| async {
        let w = world().await;
        let bad = "not-a-token";
        let mut last = StatusCode::OK;
        for _ in 0..40 {
            last = post(&w.r, HOST, Some(bad), "10.9.9.9").await.0;
            if last == StatusCode::TOO_MANY_REQUESTS {
                break;
            }
        }
        assert_eq!(last, StatusCode::TOO_MANY_REQUESTS, "the login limiter slows repeats");
    });
}

#[test]
#[serial_test::serial]
fn a_token_opens_one_session() {
    run(|| async {
        let w = world().await;
        let once = token(&w, "app:mobile", &[]);
        assert_eq!(post(&w.r, HOST, Some(&once), IP).await.0, StatusCode::OK);
        let (status, headers, _) = post(&w.r, HOST, Some(&once), IP).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "a_token_opens_one_session");
        assert!(cookie_of(&headers).is_none());
    });
}

#[test]
#[serial_test::serial]
fn revoking_the_grant_ends_its_sessions() {
    run(|| async {
        let w = world().await;
        let (_, headers, _) = post(&w.r, HOST, Some(&token(&w, "app:mobile", &[])), IP).await;
        let cookie = cookie_of(&headers).unwrap();
        w.k.oauth_revoke(&w.refresh).await.unwrap();
        let (status, _) = get(&w.r, "/api/auth/me", &cookie).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED, "revoking_the_grant_ends_its_sessions");
        let (status, ..) = post(&w.r, HOST, Some(&token(&w, "app:mobile", &[("n", json!(2))])), IP).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED, "a revoked grant's token opens nothing");
    });
}

#[test]
#[serial_test::serial]
fn the_first_party_client_outlives_the_idle_purge() {
    run(|| async {
        let w = world().await;
        let mut tx = w.k.db.system_tx().await.unwrap();
        sqlx::query("update oauth_client set created_at = now() - interval '400 days', last_used_at = null where id = 'app:mobile'")
            .execute(&mut *tx)
            .await
            .unwrap();
        tx.commit().await.unwrap();
        w.k.oauth_purge().await.unwrap();
        assert!(w.k.oauth_client("app:mobile").await.is_ok(), "the_first_party_client_outlives_the_idle_purge");
    });
}

#[test]
#[serial_test::serial]
fn a_token_of_another_workspace_an_old_version_or_a_setup_token_opens_nothing() {
    run(|| async {
        let w = world().await;
        // Review M6: the host is the token's workspace's.
        let other =
            w.k.create_tenant(NewTenant {
                slug: "other".into(),
                name: "Other".into(),
                admin_email: "admin@other.test".into(),
                admin_password: PASSWORD.into(),
                admin_name: None,
                packages: vec![],
                settings: None,
            })
            .await
            .unwrap();
        // Its administrator holds a grant of the client there: only the host stands between that token and this host.
        let them = w.k.login("other", "admin@other.test", PASSWORD).await.unwrap();
        let their = w.k.load_ctx(other, them.user, None, "it".into()).await.unwrap();
        let their = ferrum_kernel::Ctx { made: ferrum_kernel::Made::Screen, in_person: true, ..their };
        let code = w.k.oauth_issue_code(&their, "app:mobile", "ferrum://callback", "E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM", "S256").await.unwrap();
        w.k.oauth_redeem_code("app:mobile", &code, "ferrum://callback", "dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk").await.unwrap();
        let mut claims = Map::new();
        for (k, v) in [("tenant", json!(other.to_string())), ("tv", json!(them.token_version)), ("client_id", json!("app:mobile")), ("scope", json!("openid"))]
        {
            claims.insert(k.into(), v);
        }
        let theirs = w.st.sessions.sign(3600, them.user.to_string(), claims).unwrap();
        let (status, headers, _) = post(&w.r, HOST, Some(&theirs), IP).await;
        assert!(status.is_client_error(), "another_workspaces_token_on_this_host: {status}");
        assert!(cookie_of(&headers).is_none(), "another_workspaces_token_on_this_host");
        // A token minted before a password change or a sign-out everywhere.
        let (status, headers, _) = post(&w.r, HOST, Some(&token(&w, "app:mobile", &[("tv", json!(w.tv - 1))])), IP).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED, "an_old_token_version_opens_nothing");
        assert!(cookie_of(&headers).is_none());
        // A token that only sets up two-step sign-in.
        let (status, headers, _) = post(&w.r, HOST, Some(&token(&w, "app:mobile", &[("setup_2fa", json!(true))])), IP).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "a_setup_token_opens_nothing");
        assert!(cookie_of(&headers).is_none());
    });
}

#[test]
#[serial_test::serial]
fn a_replayed_code_ends_the_native_sessions() {
    run(|| async {
        let w = world().await;
        let (_, headers, _) = post(&w.r, HOST, Some(&token(&w, "app:mobile", &[])), IP).await;
        let cookie = cookie_of(&headers).unwrap();
        // The code used again: it leaked, so the grant and what it opened end.
        assert!(w.k.oauth_redeem_code("app:mobile", &w.code, "ferrum://callback", "dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk").await.is_err());
        let (status, _) = get(&w.r, "/api/auth/me", &cookie).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED, "a_replayed_code_ends_the_native_sessions");
    });
}

#[test]
#[serial_test::serial]
fn a_reused_refresh_token_ends_the_native_sessions() {
    run(|| async {
        let w = world().await;
        let (_, headers, _) = post(&w.r, HOST, Some(&token(&w, "app:mobile", &[])), IP).await;
        let cookie = cookie_of(&headers).unwrap();
        w.k.oauth_refresh("app:mobile", &w.refresh).await.expect("rotated");
        assert!(w.k.oauth_refresh("app:mobile", &w.refresh).await.is_err(), "the old one again: a leak");
        let (status, _) = get(&w.r, "/api/auth/me", &cookie).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED, "a_reused_refresh_token_ends_the_native_sessions");
    });
}
