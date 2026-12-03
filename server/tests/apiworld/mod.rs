//! What the per-app API suites share (gapclose/design/A11-app-apis.md; API-3b onward): the server as the binary boots it,
//! against a real PostgreSQL (`FERRUM_TEST_DATABASE_URL`, reset by each test, which take their turn), with two apps of
//! these tests compiled in: `shop` (entity `Item`, a site that echoes who it was told the caller is) and `other`, built
//! on `shop`. Workspace `acme` has both, on the shell host [`HOST`]; its administrator is signed in at a screen.
#![allow(dead_code)]

use async_trait::async_trait;
use axum::body::Body;
use axum::http::{HeaderMap, Method, Request, StatusCode, header};
use ferrum_kernel::tenant::NewTenant;
use ferrum_kernel::{Ctx, HookRegistry, Kernel, Site, SiteRequest, SiteResponse};
use ferrum_server::app::App;
use ferrum_server::extensions::{self, Extension};
use ferrum_server::state::AppState;
use loco_rs::app::{AppContext, Hooks};
use loco_rs::environment::Environment;
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::sync::Arc;
use tower::ServiceExt;

pub const PASSWORD: &str = "Correct-Horse-9";
pub const HOST: &str = "acme.api.test";

fn manifest(id: &str) -> &'static str {
    match id {
        "shop" => {
            "id: shop\nname: Shop\nversion: 0.1.0\npublisher: ferrum\nsummary: A shop\ncategories: [developer]\nlicense: AGPL-3.0-or-later\nruntime: native\nplatform: \">=0.4, <0.5\"\npackages: [shop]\n"
        }
        _ => {
            "id: other\nname: Other\nversion: 0.1.0\npublisher: ferrum\nsummary: Built on the shop\ncategories: [developer]\nlicense: AGPL-3.0-or-later\nruntime: native\nplatform: \">=0.4, <0.5\"\npackages: [other]\n"
        }
    }
}

/// The shop's entity and the operations the suites call: a staff query, an anonymous query (cacheable), a customer one.
pub const ITEMS: &str = r#"
- name: Item
  label: Item
  kind: master
  title_field: title
  fields:
    - {name: title, label: Title, type: data, required: true}
    - {name: price, label: Price, type: data}
    - {name: secret_note, label: Note, type: data}
  api:
    read: {audience: anyone, fields: [title, price]}
    list: {audience: anyone, fields: [title, price], filters: [title], sort: [title], limit: 50}
  actions:
    - name: peek
      label: Peek
      permission: read
      read_only: true
      contract: {effect: query, completion: "What the item is", returns: {type: object, properties: {title: {type: string}}}}
    - name: quote
      label: Quote
      permission: read
      read_only: true
      params:
        - {name: qty, label: Quantity, type: int, required: true}
      contract: {effect: query, completion: "A price for the quantity", audience: anyone, cache: 60, returns: {type: object, properties: {total: {type: string}}}}
"#;

fn packages_of(name: &str) -> Result<Vec<ferrum_meta::Package>, ferrum_meta::MetaError> {
    let (manifest, entities) = match name {
        "shop" => (
            "package: shop\nversion: 0.1.0\ndepends: [core]\nroles:\n  - name: Shop Visitor\n    visitor: true\n    permissions:\n      - {entity: Item, read: true, actions: [quote]}\n",
            ITEMS,
        ),
        _ => ("package: other\nversion: 0.1.0\ndepends: [shop]\n", "[]"),
    };
    let files: BTreeMap<String, String> =
        [("package.yaml".to_string(), manifest.to_string()), ("entities/e.yaml".to_string(), entities.to_string())].into_iter().collect();
    Ok(vec![ferrum_meta::catalog::load_package_files(&files)?])
}

/// The shop's site: says who it was told the caller is.
struct Echo;

#[async_trait]
impl Site for Echo {
    async fn handle(&self, _: &Kernel, req: SiteRequest) -> ferrum_kernel::Result<SiteResponse> {
        Ok(SiteResponse::json(200, &json!({"site": "shop", "path": req.path, "user": req.user.as_ref().map(|c| c.email.clone())})))
    }
}

/// The two apps, compiled in once for every test of a binary.
pub fn extend() {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| {
        extensions::extend(vec![
            Extension {
                id: "shop",
                packages: || packages_of("shop"),
                register: |h: &mut HookRegistry| {
                    h.add_site("shop", Arc::new(Echo));
                },
                reports: Vec::new,
                maintenance: |_, _| Box::pin(async { Ok(()) }),
                manifest: manifest("shop"),
                ui: &[],
                tasks: |_| {},
                metrics: |_| Box::pin(async { Ok(String::new()) }),
            },
            Extension {
                id: "other",
                packages: || packages_of("other"),
                register: |_| {},
                reports: Vec::new,
                maintenance: |_, _| Box::pin(async { Ok(()) }),
                manifest: manifest("other"),
                ui: &[],
                tasks: |_| {},
                metrics: |_| Box::pin(async { Ok(String::new()) }),
            },
        ])
    });
}

pub fn run<F: std::future::Future<Output = ()> + Send + 'static>(f: impl FnOnce() -> F) {
    extend();
    let rt = tokio::runtime::Builder::new_multi_thread().enable_all().thread_stack_size(16 << 20).build().unwrap();
    rt.block_on(async { tokio::spawn(f()).await.unwrap() });
}

pub struct World {
    pub k: Arc<Kernel>,
    pub st: AppState,
    pub r: axum::Router,
    pub tenant: uuid::Uuid,
    /// The administrator, as a context (no request) and as a browser session's cookie.
    pub admin: Ctx,
    pub cookie: String,
}

/// A request's credential.
#[derive(Clone, Copy)]
pub enum Cred<'a> {
    None,
    Bearer(&'a str),
    Cookie(&'a str),
}

impl World {
    pub async fn new() -> World {
        let url = std::env::var("FERRUM_TEST_DATABASE_URL").unwrap_or_else(|_| "postgres://ferrum:ferrum@localhost:5432/ferrum_test".into());
        {
            let pool = sqlx::PgPool::connect(&url).await.expect("connect");
            super::common::reset(&pool).await;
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
        let router = App::routes(&base).to_router::<App>(base.clone(), axum::Router::new()).expect("router");
        let r = App::after_routes(router, &base).await.expect("layers");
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
        let s = k.login("acme", "admin@acme.test", PASSWORD).await.unwrap();
        let admin = k.load_ctx(tenant, s.user, None, "it".into()).await.unwrap();
        for app in ["shop", "other"] {
            let plan = st.apps.plan(&admin, app, None).await.unwrap_or_else(|e| panic!("plan {app}: {e}"));
            st.apps.install(&admin, app, None, &plan.digest, false).await.unwrap_or_else(|e| panic!("install {app}: {e:?}"));
        }
        k.add_operator_host("acme", HOST, "shell", None).await.unwrap();
        let admin = k.load_ctx(tenant, s.user, None, "it".into()).await.unwrap();
        let mut w = World { k, st: st.clone(), r, tenant, admin, cookie: String::new() };
        w.cookie = w.sign_in("admin@acme.test").await;
        w
    }

    /// `method path` on [`HOST`] from `203.0.113.5`, with `cred`, `extra` headers and a JSON body.
    pub async fn call(&self, method: Method, path: &str, cred: Cred<'_>, extra: &[(&str, &str)], body: Option<Value>) -> (StatusCode, HeaderMap, Value) {
        let mut req = Request::builder().method(method).uri(path).header(header::HOST, HOST).header("x-forwarded-for", "203.0.113.5");
        match cred {
            Cred::None => {}
            Cred::Bearer(t) => req = req.header(header::AUTHORIZATION, format!("Bearer {t}")),
            Cred::Cookie(c) => {
                req = req
                    .header(header::COOKIE, format!("{}={c}", ferrum_server::shell::cookie_name(false)))
                    .header("sec-fetch-site", "same-origin")
                    .header(header::ORIGIN, format!("http://{HOST}"))
            }
        }
        for (k, v) in extra {
            req = req.header(*k, *v);
        }
        let req = match body {
            Some(b) => req.header(header::CONTENT_TYPE, "application/json").body(Body::from(b.to_string())),
            None => req.body(Body::empty()),
        }
        .unwrap();
        let res = self.r.clone().oneshot(req).await.unwrap();
        let (status, headers) = (res.status(), res.headers().clone());
        let bytes = axum::body::to_bytes(res.into_body(), usize::MAX).await.unwrap();
        (status, headers, serde_json::from_slice(&bytes).unwrap_or(Value::Null))
    }

    /// A browser session of `email` (password [`PASSWORD`]): its cookie.
    pub async fn sign_in(&self, email: &str) -> String {
        let (status, headers, body) = self
            .call(
                Method::POST,
                "/api/auth/login",
                Cred::None,
                &[("sec-fetch-site", "same-origin")],
                Some(json!({"tenant": "acme", "email": email, "password": PASSWORD})),
            )
            .await;
        assert_eq!(status, StatusCode::OK, "{email} signs in: {body}");
        headers
            .get_all(header::SET_COOKIE)
            .iter()
            .filter_map(|v| v.to_str().ok())
            .find_map(|c| {
                c.strip_prefix(&format!("{}=", ferrum_server::shell::cookie_name(false))).map(|rest| rest.split(';').next().unwrap_or_default().to_string())
            })
            .expect("a cookie")
    }

    /// The person of `cookie` proves who they are again (their password), now.
    pub async fn step_up(&self, cookie: &str) {
        let (status, _, body) = self.call(Method::POST, "/api/auth/step-up", Cred::Cookie(cookie), &[], Some(json!({"password": PASSWORD}))).await;
        assert!(status.is_success(), "step-up: {status} {body}");
    }

    /// `method path body` as the administrator at a screen, confirmed as API access does it: refused with the change
    /// named, a step-up, then sent again.
    pub async fn confirmed(&self, method: Method, path: &str, body: Value) -> (StatusCode, Value) {
        let (status, _, first) = self.call(method.clone(), path, Cred::Cookie(&self.cookie), &[], Some(body.clone())).await;
        if status != StatusCode::FORBIDDEN || first["error"] != "step_up" {
            return (status, first);
        }
        self.step_up(&self.cookie).await;
        let (status, _, body) = self.call(method, path, Cred::Cookie(&self.cookie), &[], Some(body)).await;
        (status, body)
    }

    /// The administrator's key (whole, or narrowed by `narrowing`), made at their screen.
    pub async fn key(&self, narrowing: Value) -> String {
        let mut body = json!({"name": format!("key {}", uuid::Uuid::now_v7().simple())});
        if let (Some(b), Some(n)) = (body.as_object_mut(), narrowing.as_object()) {
            b.extend(n.clone());
        }
        let (status, _, made) = self.call(Method::POST, "/api/auth/api_keys", Cred::Cookie(&self.cookie), &[], Some(body)).await;
        assert_eq!(status, StatusCode::CREATED, "{made}");
        made["key"].as_str().unwrap().to_string()
    }

    /// Sets `app` at `level` through API access (confirmed when a raise).
    pub async fn level(&self, app: &str, level: &str) {
        let (status, body) = self.confirmed(Method::PUT, &format!("/api/admin/api/apps/{app}"), json!({"level": level})).await;
        assert_eq!(status, StatusCode::OK, "{app} {level}: {body}");
    }
}
