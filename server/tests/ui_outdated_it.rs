//! A write from an outdated interface is refused (S13 P1), against a real PostgreSQL (`FERRUM_TEST_DATABASE_URL`, reset
//! first): the whole server behind its own router, a workspace with CRM installed and its administrator's browser
//! session. A cookie-session write whose `X-Ferrum-UI` names an older CRM is 409 `ui_outdated`; reads, bearer calls, the
//! shell's own pages, unparsable headers and an app served from a development server pass.

mod common;

use axum::body::Body;
use axum::http::{Method, Request, StatusCode, header};
use ferrum_kernel::tenant::NewTenant;
use ferrum_server::app::App;
use ferrum_server::state::AppState;
use loco_rs::app::{AppContext, Hooks};
use loco_rs::environment::Environment;
use serde_json::{Value, json};
use tower::ServiceExt;

const PASSWORD: &str = "Correct-Horse-9";
const HOST: &str = "acme.ui.test";

enum Cred<'a> {
    Cookie(&'a str),
    Bearer(&'a str),
}

/// A request with `ui` as its `X-Ferrum-UI`: status and JSON body.
async fn send(r: &axum::Router, method: Method, path: &str, cred: Cred<'_>, ui: Option<&str>) -> (StatusCode, Value) {
    let mut req = Request::builder().method(method.clone()).uri(path).header(header::HOST, HOST).header("x-forwarded-for", "10.1.2.3");
    req = match cred {
        Cred::Cookie(c) => req
            .header(header::COOKIE, format!("{}={c}", ferrum_server::shell::cookie_name(false)))
            .header("sec-fetch-site", "same-origin")
            .header(header::ORIGIN, format!("http://{HOST}")),
        Cred::Bearer(t) => req.header(header::AUTHORIZATION, format!("Bearer {t}")),
    };
    if let Some(ui) = ui {
        req = req.header("x-ferrum-ui", ui);
    }
    let body = if method == Method::GET { Body::empty() } else { Body::from(json!({"title": "From a page"}).to_string()) };
    let res = r.clone().oneshot(req.header(header::CONTENT_TYPE, "application/json").body(body).unwrap()).await.unwrap();
    let status = res.status();
    let bytes = axum::body::to_bytes(res.into_body(), usize::MAX).await.unwrap();
    (status, serde_json::from_slice(&bytes).unwrap_or(Value::Null))
}

struct World {
    r: axum::Router,
    st: AppState,
    tenant: uuid::Uuid,
    cookie: String,
    token: String,
    /// CRM's installed version.
    crm: String,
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
        s["dev_ui"] = json!(true);
    }
    let base = <App as Hooks>::after_context(AppContext::builder(Environment::Test, config).build()).await.expect("boot");
    let st = base.shared_store.get::<AppState>().expect("state");
    let k = st.kernel.clone();
    let ctx = AppContext::builder(Environment::Test, base.config.clone()).build();
    ctx.shared_store.insert(st.clone());
    let router = App::routes(&ctx).to_router::<App>(ctx.clone(), axum::Router::new()).expect("router");
    let r = App::after_routes(router, &ctx).await.expect("layers");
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
    let plan = st.apps.plan(&admin, "crm", None).await.expect("plan crm");
    st.apps.install(&admin, "crm", None, &plan.digest, false).await.expect("install crm");
    let crm = st.apps.shell_apps(tenant).await.unwrap().into_iter().find(|a| a.id == "crm").expect("crm enabled").version;
    let body = json!({"tenant": "acme", "email": "admin@acme.test", "password": PASSWORD}).to_string();
    let login = Request::builder()
        .method(Method::POST)
        .uri("/api/auth/login")
        .header(header::HOST, HOST)
        .header("sec-fetch-site", "same-origin")
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(body))
        .unwrap();
    let res = r.clone().oneshot(login).await.unwrap();
    let name = format!("{}=", ferrum_server::shell::cookie_name(false));
    let cookie = res
        .headers()
        .get_all(header::SET_COOKIE)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .find_map(|c| c.strip_prefix(&name).map(|rest| rest.split(';').next().unwrap_or_default().to_string()))
        .expect("a cookie");
    // An API client's token: the same sign-in, not from the site's own pages.
    let body = json!({"tenant": "acme", "email": "admin@acme.test", "password": PASSWORD}).to_string();
    let login = Request::builder()
        .method(Method::POST)
        .uri("/api/auth/login")
        .header(header::HOST, HOST)
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(body))
        .unwrap();
    let res = r.clone().oneshot(login).await.unwrap();
    let bytes = axum::body::to_bytes(res.into_body(), usize::MAX).await.unwrap();
    let token = serde_json::from_slice::<Value>(&bytes).unwrap()["token"].as_str().expect("a token").to_string();
    World { r, st, tenant, cookie, token, crm }
}

fn run<F: std::future::Future<Output = ()> + Send + 'static>(f: impl FnOnce() -> F) {
    let rt = tokio::runtime::Builder::new_multi_thread().enable_all().thread_stack_size(16 << 20).build().unwrap();
    rt.block_on(async { tokio::spawn(f()).await.unwrap() });
}

const WRITE: &str = "/api/v1/Lead";

#[test]
#[serial_test::serial]
fn a_write_from_an_older_interface_is_refused_ui_outdated() {
    run(|| async {
        let w = world().await;
        let (status, body) = send(&w.r, Method::POST, WRITE, Cred::Cookie(&w.cookie), Some("crm@0.0.1")).await;
        assert_eq!(status, StatusCode::CONFLICT, "{body}");
        assert_eq!((body["code"].as_str(), body["app"].as_str(), body["have"].as_str()), (Some("ui_outdated"), Some("crm"), Some("0.0.1")));
        assert_eq!(body["need"], json!(w.crm), "the installed release");
        let current = format!("crm@{}", w.crm);
        let (status, body) = send(&w.r, Method::POST, WRITE, Cred::Cookie(&w.cookie), Some(&current)).await;
        assert_ne!(status, StatusCode::CONFLICT, "the installed release writes: {body}");
        // A page newer than this replica's release (a rolling deploy) is not refused (review L10).
        let (status, body) = send(&w.r, Method::POST, WRITE, Cred::Cookie(&w.cookie), Some("crm@999.0.0")).await;
        assert_ne!(status, StatusCode::CONFLICT, "a_newer_page_is_not_refused: {body}");
    });
}

#[test]
#[serial_test::serial]
fn a_read_from_an_older_interface_passes() {
    run(|| async {
        let w = world().await;
        let (status, body) = send(&w.r, Method::GET, WRITE, Cred::Cookie(&w.cookie), Some("crm@0.0.1")).await;
        assert_ne!(body["code"], json!("ui_outdated"), "{status} {body}");
        assert_ne!(status, StatusCode::CONFLICT);
    });
}

#[test]
#[serial_test::serial]
fn the_shells_own_pages_are_never_refused() {
    run(|| async {
        let w = world().await;
        let (status, body) = send(&w.r, Method::POST, WRITE, Cred::Cookie(&w.cookie), Some("shell@0.0.1")).await;
        assert_ne!(status, StatusCode::CONFLICT, "{body}");
    });
}

#[test]
#[serial_test::serial]
fn a_bearer_call_with_the_header_is_not_checked() {
    run(|| async {
        let w = world().await;
        let (status, body) = send(&w.r, Method::POST, WRITE, Cred::Bearer(&w.token), Some("crm@0.0.1")).await;
        assert_ne!(status, StatusCode::CONFLICT, "{body}");
    });
}

#[test]
#[serial_test::serial]
fn an_unparsable_header_is_ignored() {
    run(|| async {
        let w = world().await;
        for ui in ["crm-0.0.1", "@0.0.1", "crm@", "CRM@0.0.1", "crm@0.0.1 extra", &format!("crm@{}", "9".repeat(65))] {
            let (status, body) = send(&w.r, Method::POST, WRITE, Cred::Cookie(&w.cookie), Some(ui)).await;
            assert_ne!(status, StatusCode::CONFLICT, "{ui}: {body}");
        }
    });
}

#[test]
#[serial_test::serial]
fn a_dev_ui_app_is_not_refused() {
    run(|| async {
        let w = world().await;
        w.st.shell.set_dev_ui(w.tenant, "crm", Some("http://localhost:5173".into()));
        let (status, body) = send(&w.r, Method::POST, WRITE, Cred::Cookie(&w.cookie), Some("crm@0.0.1")).await;
        assert_ne!(status, StatusCode::CONFLICT, "pages from a development server: {body}");
        let (status, _) = send(&w.r, Method::POST, WRITE, Cred::Cookie(&w.cookie), Some("crm@dev")).await;
        assert_ne!(status, StatusCode::CONFLICT, "a dev interface");
    });
}
