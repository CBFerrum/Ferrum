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

/// The shop's entities and the operations the suites call: items (a staff query, an anonymous cacheable query, a query
/// limited to three a minute a network, the `api` read and list blocks), carts a visitor starts with a solved challenge
/// and then reaches only through the handle it is given (add an item, view it), and a customer reaches as their own by
/// the cart's identity field `shopper` (read, list, view), through the portal role every portal person holds.
pub const ITEMS: &str = r#"
- name: ShopItem
  label: Item
  kind: master
  title_field: title
  fields:
    - {name: title, label: Title, type: data, required: true}
    - {name: price, label: Price, type: data}
    - {name: secret_note, label: Note, type: data}
  api:
    read: {audience: anyone, fields: [title, price]}
    list: {audience: anyone, fields: [title, price], filters: [title], sort: ["title asc"], limit: 50}
  actions:
    - name: peek
      label: Peek
      permission: read
      read_only: true
      contract: {effect: query, completion: "What the item is", returns: {type: object, additionalProperties: false, properties: {title: {type: string}}}}
    - name: quote
      label: Quote
      permission: read
      read_only: true
      params:
        - {name: qty, label: Quantity, type: int, required: true}
      contract: {effect: query, completion: "A price for the quantity", audience: anyone, cache: 60, returns: {type: object, additionalProperties: false, properties: {total: {type: string}}}}
    - name: stock
      label: Stock
      permission: read
      read_only: true
      contract: {effect: query, completion: "How many are left", audience: anyone, rate: [{per: address, max: 3, seconds: 60}], returns: {type: object, additionalProperties: false, properties: {left: {type: integer}}}}
    - name: stock_v1
      label: Stock (old)
      permission: read
      read_only: true
      contract: {effect: query, completion: "How many are left", audience: anyone, deprecated: stock replaces it, deprecated_since: 2026-09-01, sunset: 2099-01-01, returns: {type: object, additionalProperties: false, properties: {left: {type: integer}}}}
    - name: stock_v0
      label: Stock (ended)
      permission: read
      read_only: true
      contract: {effect: query, completion: "How many are left", audience: anyone, deprecated: stock replaces it, deprecated_since: 2026-01-01, sunset: 2026-04-01, returns: {type: object, additionalProperties: false, properties: {left: {type: integer}}}}
- name: Cart
  label: Cart
  kind: master
  title_field: note
  search_fields: [note]
  fields:
    - {name: note, label: Note, type: data}
    - {name: qty, label: Qty, type: int}
    - {name: email, label: Email, type: data}
    - {name: shopper, label: Shopper, type: link, to: User, identity: {verified: true, address: email}}
    - {name: lines, label: Lines, type: table, of: CartLine}
  api:
    read: {audience: customer, fields: [note, qty, lines], columns: {lines: [item, qty]}}
    list: {audience: customer, fields: [note, qty], sort: ["note asc"], limit: 50, search: true}
  actions:
    - name: start
      label: Start
      collection: true
      permission: create
      params: [{name: note, label: Note, type: data}]
      contract:
        effect: transactional_action
        returns: {type: object, additionalProperties: false, properties: {cart: {type: string, format: uuid, x-ferrum-link: Cart}}}
        completion: An empty cart exists
        audience: anyone
        guard: {scope: shop.cart}
        handle: {field: cart, days: 30, grants: [add_item, view]}
    - name: add_item
      label: Add Item
      permission: write
      params: [{name: item, label: Item, type: link, to: ShopItem}, {name: qty, label: Qty, type: int}]
      contract:
        effect: transactional_action
        returns: {type: object, additionalProperties: false, properties: {qty: {type: integer}}}
        completion: The item is in the cart
        audience: anyone
        refusals: {invalid: "That cannot go in this cart."}
    - name: view
      label: View
      read_only: true
      permission: read
      contract: {effect: query, completion: What the cart holds, audience: anyone, returns: {type: object, additionalProperties: false, properties: {qty: {type: integer}, note: {type: string}}}}
- name: CartLine
  label: Cart Line
  kind: child
  fields:
    - {name: item, label: Item, type: data}
    - {name: qty, label: Qty, type: int}
    - {name: cost, label: Cost, type: int}
"#;

/// `other`'s entity: a floor entity (internal, so `other` is a floor package) no outside caller reaches whatever is
/// granted.
pub const LEDGER: &str = r#"
- name: Ledger
  label: Ledger line
  kind: master
  internal: true
  fields:
    - {name: amount, label: Amount, type: int}
  actions:
    - {name: tally, label: Tally, permission: read, read_only: true, contract: {effect: query, completion: The sum}}
"#;

/// The shop's code: a started cart is made by the shop (the visitor makes nothing themselves); `add_item` adds and
/// answers what its contract declares and more, which the door prunes; a quantity of 13 is refused naming the cart's
/// note (which the door's fixed words replace); `view` answers a value of the wrong shape for `note` when asked.
struct Carts;

#[async_trait]
impl ferrum_kernel::DocHook for Carts {
    async fn collection(&self, hc: &mut ferrum_kernel::HookCtx<'_>, name: &str, params: &Value) -> ferrum_kernel::Result<Option<Value>> {
        if name != "start" {
            return Ok(None);
        }
        // The system acting for the caller (`elevated`, as apps do): a customer's cart names them in `shopper`.
        let sys = acting_for(hc.ctx);
        let note = params["note"].as_str().unwrap_or_default();
        let made = hc.kernel.insert_tx(&sys, hc.tx, "Cart", json!({"note": note, "qty": 0}).as_object().cloned().unwrap()).await?;
        Ok(Some(json!({"cart": made["id"], "secret": "kept"})))
    }

    async fn action(&self, hc: &mut ferrum_kernel::HookCtx<'_>, name: &str, doc: &ferrum_kernel::Doc, params: &Value) -> ferrum_kernel::Result<Option<Value>> {
        Ok(match name {
            "add_item" if params["qty"] == 13 => {
                return Err(ferrum_kernel::Error::invalid(format!("not in the cart noted {}", doc["note"].as_str().unwrap_or_default())));
            }
            "add_item" if params["qty"] == 14 => {
                return Err(ferrum_kernel::Error::field("qty", format!("the cart noted {} is full", doc["note"].as_str().unwrap_or_default())));
            }
            "add_item" if params["qty"] == 16 => {
                return Err(ferrum_kernel::Error::field("secret_note", "not with this note"));
            }
            "add_item" if params["qty"] == 15 => {
                return Err(ferrum_kernel::Error::Conflict(format!("the cart noted {} changed", doc["note"].as_str().unwrap_or_default())));
            }
            "add_item" => {
                let sys = Ctx::system(hc.ctx.tenant, hc.ctx.schema.clone());
                let id = doc["id"].as_str().unwrap_or_default().parse().unwrap_or_default();
                let qty = params["qty"].as_i64().unwrap_or(1);
                hc.kernel.update_tx(&sys, hc.tx, "Cart", id, json!({"qty": qty}).as_object().cloned().unwrap(), None).await?;
                Some(json!({"qty": qty, "cost": 42, "note": doc["note"]}))
            }
            "view" => Some(json!({"qty": doc["qty"], "note": if doc["note"] == "shape" { json!(7) } else { doc["note"].clone() }})),
            _ => None,
        })
    }
}

/// The system acting for `ctx`'s person (as `ferrum_domain::util::elevated` makes it): every right, the person kept.
fn acting_for(ctx: &Ctx) -> Ctx {
    let mut c = ctx.clone();
    c.is_system = true;
    c.made = ferrum_kernel::Made::System;
    c.is_admin = true;
    c.perms = Arc::new(ferrum_kernel::PermSet { admin: true, limit: ctx.perms.limit.clone(), ..Default::default() });
    c
}

/// The shop's items: `stock` answers how many are left; `quote` a price, or 503 while [`QUOTE_DOWN`] holds (the database
/// erring, as the micro-cache sees it).
struct Items;

/// While set, `shop.shop_item.quote` answers 503 (api_cache_it).
pub static QUOTE_DOWN: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

#[async_trait]
impl ferrum_kernel::DocHook for Items {
    async fn action(&self, _: &mut ferrum_kernel::HookCtx<'_>, name: &str, _: &ferrum_kernel::Doc, _: &Value) -> ferrum_kernel::Result<Option<Value>> {
        if name == "quote" && QUOTE_DOWN.load(std::sync::atomic::Ordering::SeqCst) {
            return Err(ferrum_kernel::Error::Unavailable("the database is not answering".into()));
        }
        Ok(match name {
            "stock" | "stock_v1" | "stock_v0" => Some(json!({"left": 7})),
            "quote" => Some(json!({"total": "19.00"})),
            _ => None,
        })
    }
}

fn packages_of(name: &str) -> Result<Vec<ferrum_meta::Package>, ferrum_meta::MetaError> {
    let (manifest, entities) = match name {
        "shop" => (
            "package: shop\nversion: 0.1.0\ndepends: [core]\nroles:\n  - name: Shop Visitor\n    visitor: true\n    permissions:\n      - {entity: ShopItem, read: true, actions: [quote, stock, stock_v1, stock_v0]}\n      - {entity: Cart, actions: [start]}\n  - name: Shop Customers\n    portal: true\n    portal_default: true\n    permissions:\n      - {entity: Cart, read: true, if_owner: true, actions: [view]}\npersonal_data:\n  - {entity: Cart, match: email, erase: [email]}\n",
            ITEMS,
        ),
        _ => ("package: other\nversion: 0.1.0\ndepends: [shop]\n", LEDGER),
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
                    h.register("Cart", Arc::new(Carts));
                    h.register("ShopItem", Arc::new(Items));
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

/// The server as the binary boots it, on database `url` (as it is: nothing reset): its state and its router.
async fn boot(url: &str) -> (AppState, axum::Router) {
    let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
    let mut config = Environment::Test.load_from_folder(&dir.join("config")).expect("config/test.yaml");
    ferrum_server::settings::set_database_url(&mut config, url.to_string());
    if let Some(s) = config.settings.as_mut() {
        s["packages_dir"] = json!(dir.join("../packages").to_string_lossy());
        // A replica's door turns are a quarter of its connections, one workspace's at most half of those: enough of
        // both for the suites to hold some and still be served.
        s["db_max_connections"] = json!(40);
    }
    let mut ctx = AppContext::builder(Environment::Test, config).build();
    // Loco's own start makes the mailer from `mailer:` (test.yaml: the stub); the builder does not.
    ctx.mailer = ferrum_server::settings::mailer(&ctx.config).expect("mailer");
    let base = <App as Hooks>::after_context(ctx).await.expect("boot");
    let st = base.shared_store.get::<AppState>().expect("state");
    let router = App::routes(&base).to_router::<App>(base.clone(), axum::Router::new()).expect("router");
    let r = App::after_routes(router, &base).await.expect("layers");
    (st.clone(), r)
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
        let (st, r) = boot(&url).await;
        let k = st.kernel.clone();
        let tenant = k
            .create_tenant(NewTenant {
                slug: "acme".into(),
                name: "Acme".into(),
                admin_email: "admin@acme.test".into(),
                admin_password: PASSWORD.into(),
                admin_name: None,
                packages: vec![],
                // Agents on (off until a workspace turns them on, AG-9): the suites ask what an agent may do here.
                settings: Some(serde_json::json!({"agents": {"enabled": true}})),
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

    /// A second replica of the server on the same database (its own memory: key cache, counters, turns).
    pub async fn replica(&self) -> (AppState, axum::Router) {
        let url = std::env::var("FERRUM_TEST_DATABASE_URL").unwrap_or_else(|_| "postgres://ferrum:ferrum@localhost:5432/ferrum_test".into());
        boot(&url).await
    }

    /// `method path` on router `r` (this replica or another) with exactly `headers` (an address among them, else none) and
    /// a JSON body.
    pub async fn send(&self, r: &axum::Router, method: Method, path: &str, headers: &[(&str, &str)], body: Option<Value>) -> (StatusCode, Value) {
        let mut req = Request::builder().method(method).uri(path).header(header::HOST, HOST);
        for (k, v) in headers {
            req = req.header(*k, *v);
        }
        let req = match body {
            Some(b) => req.header(header::CONTENT_TYPE, "application/json").body(Body::from(b.to_string())),
            None => req.body(Body::empty()),
        }
        .unwrap();
        let res = r.clone().oneshot(req).await.unwrap();
        let status = res.status();
        let bytes = axum::body::to_bytes(res.into_body(), usize::MAX).await.unwrap();
        (status, serde_json::from_slice(&bytes).unwrap_or(Value::Null))
    }

    /// `POST …/capabilities/{id}/invoke {input}` through key `pk` on router `r` (another replica), from address `from`.
    pub async fn invoke_via(&self, r: &axum::Router, pk: &str, id: &str, input: Value, from: &str) -> StatusCode {
        self.send(r, Method::POST, &format!("/api/pk/{pk}/capabilities/{id}/invoke"), &[("x-forwarded-for", from)], Some(json!({"input": input}))).await.0
    }

    /// `method path` on [`HOST`] from `203.0.113.5`, with `cred`, `extra` headers and a JSON body.
    pub async fn call(&self, method: Method, path: &str, cred: Cred<'_>, extra: &[(&str, &str)], body: Option<Value>) -> (StatusCode, HeaderMap, Value) {
        self.call_on(HOST, method, path, cred, extra, body).await
    }

    /// [`World::call`] on host `host`.
    pub async fn call_on(
        &self,
        host: &str,
        method: Method,
        path: &str,
        cred: Cred<'_>,
        extra: &[(&str, &str)],
        body: Option<Value>,
    ) -> (StatusCode, HeaderMap, Value) {
        let mut req = Request::builder().method(method).uri(path).header(header::HOST, host).header("x-forwarded-for", "203.0.113.5");
        match cred {
            Cred::None => {}
            Cred::Bearer(t) => req = req.header(header::AUTHORIZATION, format!("Bearer {t}")),
            Cred::Cookie(c) => {
                req = req
                    .header(header::COOKIE, format!("{}={c}", ferrum_server::shell::cookie_name(false)))
                    .header("sec-fetch-site", "same-origin")
                    .header(header::ORIGIN, format!("http://{host}"))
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

    /// The shop opened to customer apps, and a publishable key for `https://shop.example`: its value.
    pub async fn storefront(&self) -> String {
        self.level("shop", "public").await;
        let (status, made) = self
            .confirmed(
                Method::POST,
                "/api/admin/publishable-keys",
                json!({"name": format!("Store {}", uuid::Uuid::now_v7().simple()), "origins": ["https://shop.example"]}),
            )
            .await;
        assert_eq!(status, StatusCode::CREATED, "{made}");
        made["key"].as_str().unwrap().to_string()
    }

    /// A call through the customer door of key `pk` from a server (no browser headers), with `extra` headers.
    pub async fn door(&self, method: Method, pk: &str, rest: &str, extra: &[(&str, &str)], body: Option<Value>) -> (StatusCode, HeaderMap, Value) {
        self.call(method, &format!("/api/pk/{pk}{rest}"), Cred::None, extra, body).await
    }

    /// `POST …/capabilities/{id}/invoke {input}` through key `pk` with `extra` headers.
    pub async fn invoke(&self, pk: &str, id: &str, input: Value, extra: &[(&str, &str)]) -> (StatusCode, Value) {
        let (status, _, body) = self.door(Method::POST, pk, &format!("/capabilities/{id}/invoke"), extra, Some(json!({"input": input}))).await;
        (status, body)
    }

    /// The guard's challenge for `scope`, solved and old enough to answer (`Ferrum-Guard: {token}:{nonce}`).
    pub async fn solved(&self, scope: &str) -> String {
        let c = self.k.guard_challenge(self.tenant, scope).await.expect("a challenge");
        let nonce = (0u64..).map(|n| n.to_string()).find(|n| ferrum_kernel::guard::work_done(&c.token, n, c.bits.into())).unwrap();
        tokio::time::sleep(std::time::Duration::from_secs(ferrum_kernel::guard::MIN_SECS as u64 + 1)).await;
        format!("{}:{nonce}", c.token)
    }

    /// A visitor's cart through key `pk`: `(cart id, its handle)`.
    pub async fn cart(&self, pk: &str, note: &str) -> (String, String) {
        let guard = self.solved("shop.cart").await;
        let key = format!("start-{}", uuid::Uuid::now_v7().simple());
        let (status, r) = self.invoke(pk, "shop.cart.start", json!({"params": {"note": note}}), &[("ferrum-guard", &guard), ("idempotency-key", &key)]).await;
        assert_eq!(status, StatusCode::OK, "a cart: {r}");
        (r["result"]["cart"].as_str().unwrap().to_string(), r["handle"]["token"].as_str().unwrap().to_string())
    }

    /// A customer session of `user` through key `pk`, opened as the door opens one: `(access token, refresh token)`.
    pub async fn customer(&self, pk: &str, user: uuid::Uuid) -> (String, String) {
        let key = self.k.publishable_key(pk).await.unwrap().expect("the key");
        let s = self.k.open_customer_session(&key, user, "test", "203.0.113.5").await.expect("a session");
        let access = ferrum_server::controllers::client_api::customer_token(&self.st, &key, &s).expect("a token");
        (access, s.refresh_token)
    }

    /// A portal person `email` of acme: their id.
    pub async fn portal_person(&self, email: &str) -> uuid::Uuid {
        let id = self.k.create_user(&self.admin, email, email, Some(PASSWORD), &[], false).await.unwrap();
        self.k.set_user_kind(&self.admin, id, "portal").await.unwrap();
        id
    }

    /// Sets `app` at `level` through API access (confirmed when a raise).
    pub async fn level(&self, app: &str, level: &str) {
        let (status, body) = self.confirmed(Method::PUT, &format!("/api/admin/api/apps/{app}"), json!({"level": level})).await;
        assert_eq!(status, StatusCode::OK, "{app} {level}: {body}");
    }
}
