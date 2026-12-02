//! Agents signing in (gapclose/design/A2-A3-agents.md, AG-3) over HTTP, against a real PostgreSQL
//! (`FERRUM_TEST_DATABASE_URL`, reset first): the whole server, booted as the binary boots it, behind its own router. An
//! agent's key and an OAuth client's token open the agent, never its owner, and only on the agent's routes; the consent
//! page makes or reuses an agent from its form alone; MCP is for agents; the meta index says whether agents are open.

mod common;

use axum::body::Body;
use axum::http::{HeaderMap, Method, Request, StatusCode, header};
use ferrum_kernel::tenant::NewTenant;
use ferrum_server::app::App;
use ferrum_server::state::AppState;
use loco_rs::app::{AppContext, Hooks};
use loco_rs::environment::Environment;
use serde_json::{Value, json};
use serial_test::serial;
use std::sync::Arc;
use tower::ServiceExt;

const PASSWORD: &str = "Correct-Horse-9";
const HOST: &str = "acme.signin.test";
const REDIRECT: &str = "https://claude.example/api/mcp/auth_callback";
const VERIFIER: &str = "dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk";
const CHALLENGE: &str = "E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM";

#[derive(Clone, Copy)]
enum Cred<'a> {
    None,
    Bearer(&'a str),
    Cookie(&'a str),
    Basic(&'a str, &'a str),
}

/// A request: its status, headers and body as text.
async fn send(
    router: &axum::Router,
    method: Method,
    path: &str,
    cred: Cred<'_>,
    extra: &[(&str, &str)],
    body: Option<(&str, String)>,
) -> (StatusCode, HeaderMap, String) {
    let mut req = Request::builder().method(method).uri(path).header(header::HOST, HOST).header("x-forwarded-for", "10.1.2.3");
    match cred {
        Cred::None => {}
        Cred::Bearer(t) => req = req.header(header::AUTHORIZATION, format!("Bearer {t}")),
        Cred::Cookie(t) => {
            req = req
                .header(header::COOKIE, format!("{}={t}", ferrum_server::shell::cookie_name(false)))
                .header("sec-fetch-site", "same-origin")
                .header(header::ORIGIN, format!("http://{HOST}"))
        }
        Cred::Basic(u, p) => {
            use base64::Engine as _;
            req = req.header(header::AUTHORIZATION, format!("Basic {}", base64::engine::general_purpose::STANDARD.encode(format!("{u}:{p}"))))
        }
    }
    for (name, value) in extra {
        req = req.header(*name, *value);
    }
    let req = match body {
        Some((kind, b)) => req.header(header::CONTENT_TYPE, kind).body(Body::from(b)),
        None => req.body(Body::empty()),
    }
    .unwrap();
    let res = router.clone().oneshot(req).await.unwrap();
    let (status, headers) = (res.status(), res.headers().clone());
    let bytes = axum::body::to_bytes(res.into_body(), usize::MAX).await.unwrap();
    (status, headers, String::from_utf8_lossy(&bytes).into_owned())
}

async fn api(router: &axum::Router, method: Method, path: &str, cred: Cred<'_>, body: Option<Value>) -> (StatusCode, Value) {
    let mcp = [("mcp-protocol-version", "2025-11-25")];
    let extra: &[(&str, &str)] = if path == "/mcp" { &mcp } else { &[] };
    let (status, _, text) = send(router, method, path, cred, extra, body.map(|b| ("application/json", b.to_string()))).await;
    (status, serde_json::from_str(&text).unwrap_or(Value::String(text)))
}

/// `s` written into a query or a form.
fn enc(s: &str) -> String {
    s.bytes().map(|b| if b.is_ascii_alphanumeric() || b"-._~".contains(&b) { (b as char).to_string() } else { format!("%{b:02X}") }).collect()
}

/// A browser session of `email`: its cookie.
async fn cookie(router: &axum::Router, email: &str) -> String {
    let body = json!({"tenant": "acme", "email": email, "password": PASSWORD}).to_string();
    let (status, headers, _) =
        send(router, Method::POST, "/api/auth/login", Cred::None, &[("sec-fetch-site", "same-origin")], Some(("application/json", body))).await;
    assert_eq!(status, StatusCode::OK, "{email} signs in");
    headers
        .get_all(header::SET_COOKIE)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .find_map(|c| {
            c.strip_prefix(&format!("{}=", ferrum_server::shell::cookie_name(false))).map(|rest| rest.split(';').next().unwrap_or_default().to_string())
        })
        .expect("a cookie")
}

struct World {
    r: axum::Router,
    st: AppState,
    k: Arc<ferrum_kernel::Kernel>,
    admin_cookie: String,
    her_cookie: String,
    mia_ctx: ferrum_kernel::Ctx,
    mia_key: String,
}

/// The server booted on an emptied database, a workspace `acme` with contacts, its administrator and Mia (Contact read,
/// write, create), each with a browser session, and Mia's own API key.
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
    let ctx = AppContext::builder(Environment::Test, base.config.clone()).build();
    ctx.shared_store.insert(st.clone());
    let router = App::routes(&ctx).to_router::<App>(ctx.clone(), axum::Router::new()).expect("router");
    let r = App::after_routes(router, &ctx).await.expect("layers");
    let acme = k
        .create_tenant(NewTenant {
            slug: "acme".into(),
            name: "Acme".into(),
            admin_email: "admin@acme.test".into(),
            admin_password: PASSWORD.into(),
            admin_name: None,
            packages: vec!["contacts".into()],
            settings: None,
        })
        .await
        .unwrap();
    k.add_operator_host("acme", HOST, "shell", None).await.unwrap();
    let root = k.login("acme", "admin@acme.test", PASSWORD).await.unwrap();
    let admin = k.load_ctx(acme, root.user, None, "it".into()).await.unwrap();
    let rule = ferrum_meta::PermissionDef { entity: "Contact".into(), read: true, write: true, create: true, ..Default::default() };
    k.set_role_permission(&admin, "Desk", &rule).await.unwrap();
    let mia = k.create_user(&admin, "mia@acme.test", "Mia Member", Some(PASSWORD), &["Desk".into()], false).await.unwrap();
    let mia_ctx = k.load_ctx(acme, mia, None, "it".into()).await.unwrap();
    let mia_key = k.create_api_key(&admin, mia, "her script", None, None).await.unwrap().1;
    let (admin_cookie, her_cookie) = (cookie(&r, "admin@acme.test").await, cookie(&r, "mia@acme.test").await);
    World { r, st, k, admin_cookie, her_cookie, mia_ctx, mia_key }
}

fn run<F: std::future::Future<Output = ()> + Send + 'static>(f: impl FnOnce() -> F) {
    let rt = tokio::runtime::Builder::new_multi_thread().enable_all().thread_stack_size(16 << 20).build().unwrap();
    rt.block_on(async { tokio::spawn(f()).await.unwrap() });
}

/// Mia's agent reading contacts: its key.
async fn her_agent(w: &World) -> String {
    common::agent_key(&w.k, &w.mia_ctx, json!({"entities": {"Contact": ["read"]}})).await
}

const LIST: &str = r#"{"jsonrpc": "2.0", "id": 1, "method": "tools/list"}"#;

/// The consent page's address for `client`.
fn ask(client: &str) -> String {
    format!(
        "/oauth/authorize?response_type=code&client_id={client}&redirect_uri={}&code_challenge={CHALLENGE}&code_challenge_method=S256&state=s1",
        enc(REDIRECT)
    )
}

/// The consent form's own fields for `client`, then `extra`.
fn fields(client: &str, extra: &str) -> String {
    format!("client_id={client}&redirect_uri={}&code_challenge={CHALLENGE}&code_challenge_method=S256&state=s1&decision=allow{extra}", enc(REDIRECT))
}

const FORM: &str = "application/x-www-form-urlencoded";

#[test]
#[serial]
fn agents_call_only_their_routes_as_the_agent() {
    run(|| async {
        let w = world().await;
        let key = her_agent(&w).await;
        let agent = Cred::Bearer(&key);
        assert_eq!(api(&w.r, Method::GET, "/api/v1/Contact", agent, None).await.0, StatusCode::OK);
        let (status, body) = api(&w.r, Method::GET, "/api/notifications", agent, None).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "nothing of its owner's but the agents' routes: {body}");
        let (status, meta) = api(&w.r, Method::GET, "/api/meta", agent, None).await;
        let names: Vec<&str> = meta["entities"].as_array().map(|a| a.iter().filter_map(|e| e["name"].as_str()).collect()).unwrap_or_default();
        assert_eq!((status, names), (StatusCode::OK, vec!["Contact"]), "what its grants reach of its owner's: {meta}");
        let (status, _, body) = send(&w.r, Method::GET, "/api/v1/Contact", agent, &[("x-ferrum-app", "contacts")], None).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "never as an app's screen: {body}");
        // DAV and SCIM take a person's key of their own kind, never an agent's.
        let (status, _, _) = send(&w.r, Method::GET, "/api/dav/addressbooks/", Cred::Basic("mia@acme.test", &key), &[], None).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED, "DAV");
        let (status, _, _) = send(&w.r, Method::GET, "/api/scim/v2/Users", agent, &[], None).await;
        assert!(status == StatusCode::UNAUTHORIZED || status == StatusCode::FORBIDDEN, "SCIM: {status}");
        // An export is no record read, even for an agent given `export` by an owner who may export.
        let root = w.k.login("acme", "admin@acme.test", PASSWORD).await.unwrap();
        let admin = w.k.load_ctx(w.mia_ctx.tenant, root.user, None, "it".into()).await.unwrap();
        let exporter = common::agent_key(&w.k, &admin, json!({"entities": {"*": ["read", "export"]}})).await;
        let (status, body) = api(&w.r, Method::GET, "/api/v1/Contact/_export", Cred::Bearer(&exporter), None).await;
        assert!(status == StatusCode::FORBIDDEN && body.to_string().contains("an agent's credential works only"), "{status} {body}");
    });
}

#[test]
#[serial]
fn a_socket_refuses_an_agent() {
    run(|| async {
        let w = world().await;
        let key = her_agent(&w).await;
        let entry = Arc::new(ferrum_kernel::zones::Entry {
            zones: Default::default(),
            placed: ferrum_kernel::zones::Placed::Nowhere,
            address: "10.1.2.3".into(),
            credential: ferrum_kernel::zones::Credential::Socket,
        });
        assert!(ferrum_server::extract::ctx_from_token(&w.st, &key, "it".into(), &entry, true).await.is_err(), "no socket for an agent");
    });
}

#[test]
#[serial]
fn the_setup_doors_refuse_an_agent() {
    run(|| async {
        let w = world().await;
        let key = her_agent(&w).await;
        let (status, body) = api(&w.r, Method::GET, "/api/auth/me", Cred::Bearer(&key), None).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "nothing of its owner's account: {body}");
    });
}

#[test]
#[serial]
fn mcp_needs_an_agent() {
    run(|| async {
        let w = world().await;
        let list: Value = serde_json::from_str(LIST).unwrap();
        let (status, body) = api(&w.r, Method::POST, "/mcp", Cred::Bearer(&w.mia_key), Some(list.clone())).await;
        assert!(status == StatusCode::UNAUTHORIZED && body.to_string().contains("MCP is for agents"), "her own key: {status} {body}");
        let key = her_agent(&w).await;
        let (status, body) = api(&w.r, Method::POST, "/mcp", Cred::Bearer(&key), Some(list)).await;
        assert!(status == StatusCode::OK && body.to_string().contains("ferrum_overview"), "{status} {body}");
    });
}

#[test]
#[serial]
fn the_consent_page_offers_an_agent_from_its_form_alone() {
    run(|| async {
        let w = world().await;
        let her = Cred::Cookie(&w.her_cookie);
        let client = w.k.oauth_register(Some("Claude".into()), vec![REDIRECT.into()]).await.unwrap();
        let (status, _, page) = send(&w.r, Method::GET, &ask(&client.id), her, &[], None).await;
        assert_eq!(status, StatusCode::OK, "{page}");
        assert!(page.contains(r#"value="new" checked"#) && page.contains(r#"value="read" checked"#), "a new agent, reading: {page}");
        assert!(page.contains("returning to <strong>claude.example</strong>"), "the host it returns to: {page}");
        let (_, _, page) = send(&w.r, Method::GET, &format!("{}&agent=new&reach=all&name=Evil", ask(&client.id)), her, &[], None).await;
        assert!(
            !page.contains("Evil") && page.contains(r#"value="read" checked"#) && !page.contains(r#"value="all" checked"#),
            "the address chooses nothing: {page}"
        );
        let (status, headers, page) = send(&w.r, Method::POST, "/oauth/authorize?agent=new&reach=all", her, &[], Some((FORM, fields(&client.id, "")))).await;
        assert!(status == StatusCode::BAD_REQUEST && headers.get(header::LOCATION).is_none() && page.contains("Choose the agent"), "{status} {page}");
        // Made from the form, and offered again with its grants and the reach asked anew.
        let (status, headers, _) =
            send(&w.r, Method::POST, "/oauth/authorize", her, &[], Some((FORM, fields(&client.id, "&agent=new&name=Claude&reach=read")))).await;
        assert!(status.is_redirection() && headers.get(header::LOCATION).is_some());
        let (_, mine) = api(&w.r, Method::GET, "/api/agents", her, None).await;
        let id = mine["agents"].as_array().unwrap().iter().find(|a| a["oauth_client"] == json!(client.id)).expect("the agent the page made")["id"].clone();
        let id = id.as_str().unwrap();
        let (_, _, page) = send(&w.r, Method::GET, &ask(&client.id), her, &[], None).await;
        assert!(page.contains(&format!(r#"value="{id}" checked"#)) && page.contains(r#"value="keep" checked"#), "{page}");
        let (status, _, _) = send(&w.r, Method::POST, "/oauth/authorize", her, &[], Some((FORM, fields(&client.id, &format!("&agent={id}&reach=all"))))).await;
        assert!(status.is_redirection());
        let (_, now) = api(&w.r, Method::GET, &format!("/api/agents/{id}"), her, None).await;
        assert_eq!(now["grants"]["entities"]["*"], json!(["cancel", "create", "delete", "read", "submit", "write"]));
    });
}

#[test]
#[serial]
fn a_token_from_consent_is_the_agents() {
    run(|| async {
        let w = world().await;
        let her = Cred::Cookie(&w.her_cookie);
        let client = w.k.oauth_register(Some("Claude".into()), vec![REDIRECT.into()]).await.unwrap();
        let (_, headers, _) =
            send(&w.r, Method::POST, "/oauth/authorize", her, &[], Some((FORM, fields(&client.id, "&agent=new&name=Claude&reach=read")))).await;
        let to = headers.get(header::LOCATION).and_then(|v| v.to_str().ok()).unwrap_or_default().to_string();
        assert!(to.starts_with(REDIRECT) && to.contains("code="), "{to}");
        let code = to.split("code=").nth(1).unwrap().split('&').next().unwrap().to_string();
        let token_form = format!("grant_type=authorization_code&code={code}&redirect_uri={}&code_verifier={VERIFIER}&client_id={}", enc(REDIRECT), client.id);
        let (status, _, body) = send(&w.r, Method::POST, "/oauth/token", Cred::None, &[], Some((FORM, token_form))).await;
        let tokens: Value = serde_json::from_str(&body).unwrap_or(Value::Null);
        let access = tokens["access_token"].as_str().unwrap_or_else(|| panic!("{status} {body}")).to_string();
        let refresh = tokens["refresh_token"].as_str().unwrap().to_string();
        let token = Cred::Bearer(&access);
        assert_eq!(api(&w.r, Method::GET, "/api/v1/Contact", token, None).await.0, StatusCode::OK);
        assert_eq!(api(&w.r, Method::GET, "/api/notifications", token, None).await.0, StatusCode::FORBIDDEN, "the agent, never Mia");
        let list: Value = serde_json::from_str(LIST).unwrap();
        assert_eq!(api(&w.r, Method::POST, "/mcp", token, Some(list)).await.0, StatusCode::OK);
        assert_eq!(api(&w.r, Method::GET, "/api/v1/Contact", Cred::Cookie(&access), None).await.0, StatusCode::UNAUTHORIZED, "never as a cookie");
        // A client's token minted before agents named none and opened its person's whole reach: now nothing (AG-3-review 8).
        let mia = w.k.login("acme", "mia@acme.test", PASSWORD).await.unwrap();
        let mut claims = serde_json::Map::new();
        for (name, value) in
            [("tenant", json!(mia.tenant.to_string())), ("tv", json!(mia.token_version)), ("client_id", json!(client.id)), ("scope", json!("mcp"))]
        {
            claims.insert(name.into(), value);
        }
        let old = w.st.sessions.sign(3600, mia.user.to_string(), claims).unwrap();
        for path in ["/api/auth/me", "/api/v1/Contact"] {
            let (status, body) = api(&w.r, Method::GET, path, Cred::Bearer(&old), None).await;
            assert!(status == StatusCode::UNAUTHORIZED && body.to_string().contains("before AI assistants connected"), "{path}: {status} {body}");
        }
        // Revoked: its refresh is refused and its token ends with it.
        let (_, mine) = api(&w.r, Method::GET, "/api/agents", her, None).await;
        let id = mine["agents"][0]["id"].as_str().unwrap().to_string();
        assert_eq!(api(&w.r, Method::POST, &format!("/api/agents/{id}/revoke"), her, None).await.0, StatusCode::OK);
        let refresh_form = format!("grant_type=refresh_token&refresh_token={refresh}&client_id={}", client.id);
        let (status, _, body) = send(&w.r, Method::POST, "/oauth/token", Cred::None, &[], Some((FORM, refresh_form))).await;
        assert!(status == StatusCode::BAD_REQUEST && body.contains("invalid_grant"), "{status} {body}");
        assert_eq!(api(&w.r, Method::GET, "/api/v1/Contact", token, None).await.0, StatusCode::UNAUTHORIZED, "its token ends with it");
    });
}

#[test]
#[serial]
fn the_meta_index_says_whether_agents_are_open() {
    run(|| async {
        let w = world().await;
        let (her, admin) = (Cred::Cookie(&w.her_cookie), Cred::Cookie(&w.admin_cookie));
        let client = w.k.oauth_register(Some("Claude".into()), vec![REDIRECT.into()]).await.unwrap();
        assert_eq!(api(&w.r, Method::GET, "/api/meta", her, None).await.1["agents"]["open"], json!(true));
        let (status, body) = api(&w.r, Method::PUT, "/api/admin/settings", admin, Some(json!({"agents": {"enabled": false}}))).await;
        assert!(status.is_success(), "{status} {body}");
        assert_eq!(api(&w.r, Method::GET, "/api/meta", her, None).await.1["agents"]["open"], json!(false), "agents off here");
        let (status, _, page) = send(&w.r, Method::GET, &ask(&client.id), her, &[], None).await;
        assert!(status == StatusCode::FORBIDDEN && page.contains("turned off") && !page.contains("<form"), "{status} {page}");
        api(&w.r, Method::PUT, "/api/admin/settings", admin, Some(json!({"agents": {"enabled": true}}))).await;
        let key = her_agent(&w).await;
        // A build without agents: closed, the page says not yet, and no agent's key opens anything.
        w.k.close_agents();
        assert_eq!(api(&w.r, Method::GET, "/api/meta", her, None).await.1["agents"]["open"], json!(false), "the build's door shut");
        let (status, _, page) = send(&w.r, Method::GET, &ask(&client.id), her, &[], None).await;
        assert!(status == StatusCode::FORBIDDEN && page.contains("not available yet") && !page.contains("<form"), "{status} {page}");
        assert_eq!(api(&w.r, Method::GET, "/api/v1/Contact", Cred::Bearer(&key), None).await.0, StatusCode::FORBIDDEN, "no agent's key opens anything");
    });
}
