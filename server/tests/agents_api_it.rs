//! The agents' console over HTTP (gapclose/design/A2-A3-agents.md 2.5, 2.11; AG-2), against a real PostgreSQL
//! (`FERRUM_TEST_DATABASE_URL`, reset first): the whole server, booted as the binary boots it, behind its own router.
//! Administrators see every agent and members their own; an owner changes only what §2.2's table lets them, against the
//! revision they read; a key is shown once; usage and activity are paged and bounded; nothing changes with a key, the
//! owner's own included.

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
use uuid::Uuid;

const PASSWORD: &str = "Correct-Horse-9";
const HOST: &str = "acme.agents.test";

#[test]
fn the_agents_console() {
    let rt = tokio::runtime::Builder::new_multi_thread().enable_all().thread_stack_size(16 << 20).build().unwrap();
    rt.block_on(async { tokio::spawn(scenario()).await.unwrap() });
}

#[derive(Clone, Copy)]
enum Cred<'a> {
    Bearer(&'a str),
    Cookie(&'a str),
}

async fn call(router: &axum::Router, method: Method, path: &str, cred: Cred<'_>, body: Option<Value>) -> (StatusCode, Value) {
    let mut req = Request::builder().method(method).uri(path).header(header::HOST, HOST).header("x-forwarded-for", "10.1.2.3");
    match cred {
        Cred::Bearer(t) => req = req.header(header::AUTHORIZATION, format!("Bearer {t}")),
        Cred::Cookie(t) => {
            req = req
                .header(header::COOKIE, format!("{}={t}", ferrum_server::shell::cookie_name(false)))
                .header("sec-fetch-site", "same-origin")
                .header(header::ORIGIN, format!("http://{HOST}"))
        }
    }
    let req = match body {
        Some(b) => req.header(header::CONTENT_TYPE, "application/json").body(Body::from(b.to_string())),
        None => req.body(Body::empty()),
    }
    .unwrap();
    let res = router.clone().oneshot(req).await.unwrap();
    let status = res.status();
    let bytes = axum::body::to_bytes(res.into_body(), usize::MAX).await.unwrap();
    (status, serde_json::from_slice(&bytes).unwrap_or(Value::Null))
}

/// A browser session of `email`: its cookie.
async fn cookie(router: &axum::Router, email: &str) -> String {
    let req = Request::builder()
        .method(Method::POST)
        .uri("/api/auth/login")
        .header(header::HOST, HOST)
        .header("x-forwarded-for", "10.1.2.3")
        .header("sec-fetch-site", "same-origin")
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(json!({"tenant": "acme", "email": email, "password": PASSWORD}).to_string()))
        .unwrap();
    let res = router.clone().oneshot(req).await.unwrap();
    assert_eq!(res.status(), StatusCode::OK, "{email} signs in");
    res.headers()
        .get_all(header::SET_COOKIE)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .find_map(|c| {
            c.strip_prefix(&format!("{}=", ferrum_server::shell::cookie_name(false))).map(|rest| rest.split(';').next().unwrap_or_default().to_string())
        })
        .expect("a cookie")
}

async fn scenario() {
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
    let router = App::after_routes(router, &ctx).await.expect("layers");

    let acme = k
        .create_tenant(NewTenant {
            slug: "acme".into(),
            name: "Acme".into(),
            admin_email: "admin@acme.test".into(),
            admin_password: PASSWORD.into(),
            admin_name: None,
            packages: vec!["contacts".into()],
            // Agents work where a workspace turns them on (AG-9).
            settings: Some(json!({"agents": {"enabled": true}})),
        })
        .await
        .unwrap();
    k.add_operator_host("acme", HOST, "shell", None).await.unwrap();
    let root = k.login("acme", "admin@acme.test", PASSWORD).await.unwrap();
    let admin_ctx = k.load_ctx(acme, root.user, None, "it".into()).await.unwrap();
    let rule = ferrum_meta::PermissionDef { entity: "Contact".into(), read: true, write: true, create: true, ..Default::default() };
    k.set_role_permission(&admin_ctx, "Desk", &rule).await.unwrap();
    let mia = k.create_user(&admin_ctx, "mia@acme.test", "Mia Member", Some(PASSWORD), &["Desk".into()], false).await.unwrap();
    let mia_key = k.create_api_key(&admin_ctx, mia, "her script", None, None).await.unwrap().1;
    let (admin, her) = (cookie(&router, "admin@acme.test").await, cookie(&router, "mia@acme.test").await);
    let (admin, her) = (Cred::Cookie(&admin), Cred::Cookie(&her));
    let at = |id: &Value, rest: &str| format!("/api/agents/{}{rest}", id.as_str().unwrap());

    // admins_list_every_agent_members_their_own
    let (status, mine) = call(&router, Method::POST, "/api/agents", her, Some(json!({"name": "Mia's", "grants": {"entities": {"Contact": ["read"]}}}))).await;
    assert_eq!(status, StatusCode::CREATED, "{mine}");
    let (status, admins) = call(&router, Method::POST, "/api/agents", admin, Some(json!({"name": "Admin's"}))).await;
    assert_eq!(status, StatusCode::CREATED, "{admins}");
    let (status, for_her) = call(&router, Method::POST, "/api/agents", admin, Some(json!({"name": "For Mia", "owner": mia}))).await;
    assert_eq!(status, StatusCode::CREATED, "{for_her}");
    let (_, all) = call(&router, Method::GET, "/api/agents", admin, None).await;
    assert_eq!(all["agents"].as_array().unwrap().len(), 3);
    let (_, hers) = call(&router, Method::GET, "/api/agents", her, None).await;
    let names: Vec<&str> = hers["agents"].as_array().unwrap().iter().filter_map(|a| a["name"].as_str()).collect();
    assert_eq!(names.len(), 2, "{names:?}");
    assert!(!names.contains(&"Admin's"));
    let (status, _) = call(&router, Method::GET, &format!("/api/agents?owner={}", root.user), her, None).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    let (status, _) = call(&router, Method::GET, &at(&admins["id"], ""), her, None).await;
    assert_eq!(status, StatusCode::NOT_FOUND, "another's agent is not there for her");
    let (_, one) = call(&router, Method::GET, &format!("/api/agents?state=active&owner={mia}"), admin, None).await;
    assert_eq!(one["agents"].as_array().unwrap().len(), 2);

    // Nothing changes with a key, her own included (403 at_screen); she still reads her console with it.
    let (status, body) = call(&router, Method::POST, "/api/agents", Cred::Bearer(&mia_key), Some(json!({"name": "Scripted"}))).await;
    assert_eq!((status, body["error"].clone()), (StatusCode::FORBIDDEN, json!("at_screen")), "{body}");
    let (status, body) = call(&router, Method::POST, &at(&mine["id"], "/pause"), Cred::Bearer(&mia_key), None).await;
    assert_eq!((status, body["error"].clone()), (StatusCode::FORBIDDEN, json!("at_screen")), "{body}");
    let (status, _) = call(&router, Method::GET, &at(&mine["id"], ""), Cred::Bearer(&mia_key), None).await;
    assert_eq!(status, StatusCode::OK);

    // an_owner_changes_only_what_the_table_lets_them
    let rev = mine["revision"].as_i64().unwrap();
    for (field, value) in [
        ("data_policy", json!({"groups": ["payroll"]})),
        ("approver_role", json!("Desk")),
        ("limits", json!({"money": {"INR": {"per_call": "10", "per_day": "10"}}})),
        ("classes", json!({"money": "allowed"})),
    ] {
        let (status, body) = call(&router, Method::PATCH, &at(&mine["id"], ""), her, Some(json!({"revision": rev, field: value}))).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{field}: {body}");
    }
    let until = (chrono::Utc::now() + chrono::Duration::days(30)).to_rfc3339();
    let change = json!({"revision": rev, "name": "Mia's helper", "networks": ["10.0.0.0/8"], "expires_at": until, "classes": {"external": "forbidden"},
                        "limits": {"calls_per_minute": 30}});
    let (status, changed) = call(&router, Method::PATCH, &at(&mine["id"], ""), her, Some(change)).await;
    assert_eq!(status, StatusCode::OK, "{changed}");
    assert_eq!((changed["name"].clone(), changed["revision"].clone()), (json!("Mia's helper"), json!(rev + 1)));
    assert_eq!(changed["classes"]["effective"]["external"], "forbidden");
    // An administrator may change all of it.
    let (status, by_admin) =
        call(&router, Method::PATCH, &at(&mine["id"], ""), admin, Some(json!({"revision": rev + 1, "classes": {"money": "allowed"}, "approver_role": "Desk"})))
            .await;
    assert_eq!(status, StatusCode::OK, "{by_admin}");
    assert_eq!(by_admin["classes"]["set_by_administrator"], json!(["money"]));

    // a_stale_revision_is_409
    let (status, body) = call(&router, Method::PATCH, &at(&mine["id"], ""), her, Some(json!({"revision": rev + 1, "name": "Late"}))).await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");

    // a_key_is_shown_once
    let (status, made) = call(&router, Method::POST, &at(&mine["id"], "/keys"), her, Some(json!({"name": "laptop"}))).await;
    assert_eq!(status, StatusCode::CREATED, "{made}");
    let secret = made["key"].as_str().unwrap().to_string();
    assert!(secret.starts_with("fk_"));
    let (_, keys) = call(&router, Method::GET, &at(&mine["id"], "/keys"), her, None).await;
    assert_eq!(keys["keys"].as_array().unwrap().len(), 1);
    assert!(!keys.to_string().contains(&secret[3..]), "never shown again");
    let (_, people) = call(&router, Method::GET, "/api/auth/api_keys", her, None).await;
    assert_eq!(people["keys"].as_array().unwrap().len(), 1, "her own keys only, not her agent's: {people}");
    // It never opens its owner's account (an agent's routes only, from AG-3 on).
    let (status, answer) = call(&router, Method::GET, "/api/auth/me", Cred::Bearer(&secret), None).await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{answer}");
    let key_path = format!("{}/{}", at(&mine["id"], "/keys"), made["id"].as_str().unwrap());
    let (status, _) = call(&router, Method::DELETE, &key_path, her, None).await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    let (status, _) = call(&router, Method::DELETE, &key_path, her, None).await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    // usage_and_activity_are_paged_and_bounded
    for days in ["0", "401"] {
        let (status, _) = call(&router, Method::GET, &at(&mine["id"], &format!("/usage?days={days}")), her, None).await;
        assert!(status.is_client_error(), "days={days}: {status}");
    }
    let (status, usage) = call(&router, Method::GET, &at(&mine["id"], "/usage"), her, None).await;
    assert_eq!((status, usage["days"].clone()), (StatusCode::OK, json!([])));
    let (status, _) = call(&router, Method::GET, &at(&mine["id"], "/activity?limit=201"), her, None).await;
    assert!(status.is_client_error());
    let (_, first) = call(&router, Method::GET, &at(&mine["id"], "/activity?limit=2"), her, None).await;
    assert_eq!(first["items"].as_array().unwrap().len(), 2);
    let next = first["next_before"].as_i64().expect("more are left");
    let (_, rest) = call(&router, Method::GET, &at(&mine["id"], &format!("/activity?limit=50&before={next}")), her, None).await;
    let actions: Vec<&str> = first["items"].as_array().unwrap().iter().chain(rest["items"].as_array().unwrap()).filter_map(|i| i["action"].as_str()).collect();
    assert_eq!(actions, ["revoke_key", "key", "update", "update", "create"], "newest first, each once");
    assert!(rest["next_before"].is_null());

    // Pause, resume and revoke, by her at her screen.
    for (to, state) in [("pause", "paused"), ("resume", "active"), ("revoke", "revoked")] {
        let (status, body) = call(&router, Method::POST, &at(&mine["id"], &format!("/{to}")), her, None).await;
        assert_eq!((status, body["state"].clone()), (StatusCode::OK, json!(state)), "{to}: {body}");
    }
    let (status, _) = call(&router, Method::POST, &at(&mine["id"], "/resume"), her, None).await;
    assert_eq!(status, StatusCode::CONFLICT, "revoked for good");
    let (status, _) = call(&router, Method::POST, &at(&for_her["id"], "/pause"), her, None).await;
    assert_eq!(status, StatusCode::OK, "an agent an administrator made for her is hers to pause");
    let (status, _) = call(&router, Method::POST, &at(&admins["id"], "/pause"), her, None).await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    // Her key changes none of it either: a change, a key made (AG-1-2-fix 9).
    for (m, path, body) in [
        (Method::PATCH, at(&for_her["id"], ""), json!({"revision": 1, "name": "Scripted"})),
        (Method::POST, at(&for_her["id"], "/keys"), json!({"name": "scripted"})),
    ] {
        let (status, answer) = call(&router, m.clone(), &path, Cred::Bearer(&mia_key), Some(body)).await;
        assert_eq!((status, answer["error"].clone()), (StatusCode::FORBIDDEN, json!("at_screen")), "{m} {path}: {answer}");
    }

    requests_approved_work_and_readiness(&router, &k, &admin_ctx, admin, her).await;

    // While the door is shut, as in a build without agents: no part of the console is there, and no agent's key opens
    // anything (AG-1-2-fix 5, 6).
    let (status, live) = call(&router, Method::POST, &at(&for_her["id"], "/keys"), her, Some(json!({"name": "before"}))).await;
    assert_eq!(status, StatusCode::CREATED, "{live}");
    st.kernel.close_agents();
    for (m, path) in [
        (Method::GET, "/api/agents".to_string()),
        (Method::POST, "/api/agents".to_string()),
        (Method::GET, at(&for_her["id"], "")),
        (Method::GET, at(&for_her["id"], "/keys")),
        (Method::POST, at(&for_her["id"], "/keys")),
        (Method::GET, at(&for_her["id"], "/usage")),
    ] {
        let (status, answer) = call(&router, m.clone(), &path, admin, Some(json!({"name": "After"}))).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{m} {path}: {answer}");
    }
    let (status, _) = call(&router, Method::GET, "/api/v1/Contact", Cred::Bearer(live["key"].as_str().unwrap()), None).await;
    assert_eq!(status, StatusCode::FORBIDDEN, "an agent's key opens nothing");
}

/// Whether the newest `XSecret.created` event was handled, and what it last said, once the dispatcher took it.
async fn secret_event(k: &ferrum_kernel::Kernel, tenant: Uuid) -> (bool, String) {
    let mut last = (false, String::new());
    for _ in 0..40 {
        k.dispatch_outbox_once().await.unwrap();
        let mut tx = k.db.system_tx().await.unwrap();
        let row: (bool, Option<String>) = sqlx::query_as(
            "select processed_at is not null, last_error from outbox where tenant_id = $1 and topic = 'XSecret.created' order by id desc limit 1",
        )
        .bind(tenant)
        .fetch_one(&mut *tx)
        .await
        .unwrap();
        tx.commit().await.unwrap();
        last = (row.0, row.1.unwrap_or_default());
        if last.0 || !last.1.is_empty() {
            return last;
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    last
}

/// AG-10 (A2-A3 2.5, 2.11): an agent's request read masked by its reader's fields, decided only at a screen, listed in
/// its approvers' work; approved work whose approver left taken over by an administrator; a revoked agent's approved
/// work ended, saying why; what each app has not declared for agents.
async fn requests_approved_work_and_readiness(
    router: &axum::Router,
    k: &ferrum_kernel::Kernel,
    admin_ctx: &ferrum_kernel::Ctx,
    admin: Cred<'_>,
    her: Cred<'_>,
) {
    let acme = admin_ctx.tenant;
    let screen = common::at_screen(k, admin_ctx).await;
    // The meta index says whether members make their own agents (AG-11 hides "make an agent" where they may not).
    let (_, meta) = call(router, Method::GET, "/api/meta/", her, None).await;
    assert_eq!((meta["agents"]["open"].clone(), meta["agents"]["members_may_create"].clone()), (json!(true), json!(true)), "{}", meta["agents"]);
    k.update_tenant_settings(&screen, json!({"agents": {"enabled": true, "members_may_create": false}}).as_object().unwrap()).await.unwrap();
    let (_, meta) = call(router, Method::GET, "/api/meta/", her, None).await;
    assert_eq!(meta["agents"]["members_may_create"], json!(false), "where members may not (guard: meta-members-may-create): {}", meta["agents"]);
    k.update_tenant_settings(&screen, json!({"agents": {"enabled": true}}).as_object().unwrap()).await.unwrap();
    // A workspace's own entity (so unclassified: an agent's change of it waits for a person), with a field in a group.
    let define = json!({"entity": "XSecret", "op": {"op": "define_entity", "entity": {"name": "XSecret", "label": "Secret", "kind": "master",
        "fields": [{"name": "note", "type": "data"}, {"name": "code", "type": "data", "perm_group": "secret"}]}}});
    k.batch_customizations(&screen, vec![serde_json::from_value(define).unwrap()], false).await.map_err(|(_, e)| e).expect("XSecret");
    let keeper = ferrum_meta::PermissionDef {
        entity: "XSecret".into(),
        read: true,
        write: true,
        create: true,
        read_groups: vec!["secret".into()],
        write_groups: vec!["secret".into()],
        ..Default::default()
    };
    k.set_role_permission(&screen, "Keeper", &keeper).await.unwrap();
    k.set_role_permission(&screen, "Checker", &ferrum_meta::PermissionDef { entity: "XSecret".into(), read: true, ..Default::default() }).await.unwrap();
    let olu = k.create_user(admin_ctx, "olu@acme.test", "Olu Owner", Some(PASSWORD), &["Keeper".into()], false).await.unwrap();
    let ann = k.create_user(admin_ctx, "ann@acme.test", "Ann Checker", Some(PASSWORD), &["Checker".into()], false).await.unwrap();
    let ann_key = k.create_api_key(admin_ctx, ann, "her script", None, None).await.unwrap().1;
    let olu_key = k.create_api_key(admin_ctx, olu, "his script", None, None).await.unwrap().1;
    let (olu_c, ann_c) = (cookie(router, "olu@acme.test").await, cookie(router, "ann@acme.test").await);
    let (olu_c, ann_c) = (Cred::Cookie(&olu_c), Cred::Cookie(&ann_c));
    // His agent, its requests decided by checkers (an administrator's choice); what it makes is heard outside.
    let grants = json!({"entities": {"*": ["read", "write", "create"]}});
    let made = k.create_agent(&screen, &json!({"name": "Olu's", "owner": olu, "approver_role": "Checker", "grants": grants})).await.unwrap();
    let agent: Uuid = made["id"].as_str().unwrap().parse().unwrap();
    let agent_key = k.create_agent_key(&screen, agent, "it", None).await.unwrap().1;
    let mut tx = k.db.tenant_tx(acme).await.unwrap();
    sqlx::query("insert into webhook (tenant_id, id, name, url, topics) values ($1, $2, 'it', 'https://hooks.invalid/it', array['XSecret.created'])")
        .bind(acme)
        .bind(Uuid::now_v7())
        .execute(&mut *tx)
        .await
        .unwrap();
    tx.commit().await.unwrap();
    let olu_ctx = k.load_ctx(acme, olu, None, "it".into()).await.unwrap();
    let actx = k.agent_ctx(&olu_ctx, agent).await.expect("the agent's context");
    let trace = ferrum_kernel::Trace { agent: std::sync::Arc::new(std::sync::OnceLock::from(agent)), ..Default::default() };
    let input = json!({"values": {"note": "door", "code": "S-42"}});
    let asked =
        trace.scope(k.invoke(&actx, ferrum_kernel::capability::Invocation::new("tenant.x_secret.create", input).key("ag10-ask-1"))).await.expect("asked");
    let id = asked.request.as_ref().and_then(|r| r["id"].as_str()).map(str::to_string).unwrap_or_else(|| panic!("a request waits: {asked:?}"));
    let path = |rest: &str| format!("/api/agent-requests/{id}{rest}");

    // the_request_view_is_masked_by_the_readers_fields
    let (status, for_ann) = call(router, Method::GET, &path(""), ann_c, None).await;
    assert_eq!(status, StatusCode::OK, "{for_ann}");
    assert_eq!(
        (for_ann["input"]["values"]["note"].clone(), for_ann["input"]["values"].get("code").cloned()),
        (json!("door"), None),
        "her fields hide the code (guard: masked-by-reader): {for_ann}"
    );
    let (_, for_olu) = call(router, Method::GET, &path(""), olu_c, None).await;
    assert_eq!(for_olu["input"]["values"]["code"], json!("S-42"), "his show it: {for_olu}");
    assert_eq!(
        (for_ann["capability"]["id"].clone(), for_ann["owner"]["name"].clone(), for_ann["approvers"][0]["name"].clone(), for_ann["approver_gone"].clone()),
        (json!("tenant.x_secret.create"), json!("Olu Owner"), json!("Ann Checker"), json!(false)),
        "the shape of 2.11: {for_ann}"
    );
    let (status, _) = call(router, Method::GET, &path(""), her, None).await;
    assert_eq!(status, StatusCode::NOT_FOUND, "not hers to read");

    // an_agent_reads_only_its_own_request
    let (status, own) = call(router, Method::GET, &path(""), Cred::Bearer(&agent_key), None).await;
    assert_eq!((status, own["id"].clone()), (StatusCode::OK, json!(id)), "its own: {own}");
    let other = common::agent_key(k, &olu_ctx, json!({"entities": {"*": ["read"]}})).await;
    let (status, body) = call(router, Method::GET, &path(""), Cred::Bearer(&other), None).await;
    assert_eq!(status, StatusCode::NOT_FOUND, "another agent's is not there (guard: agent-own-only): {body}");

    // work_lists_agent_requests_to_decide
    let (_, work) = call(router, Method::GET, "/api/work", ann_c, None).await;
    let waiting: Vec<Value> =
        work["groups"].as_array().unwrap().iter().filter(|g| g["id"] == "approvals").flat_map(|g| g["items"].as_array().cloned().unwrap_or_default()).collect();
    assert!(waiting.iter().any(|i| i["kind"] == "agent_request" && i["url"] == json!(format!("/agent-requests/{id}"))), "in her approvals: {work}");
    let (_, his) = call(router, Method::GET, "/api/work", olu_c, None).await;
    assert!(!his.to_string().contains(&id), "its owner does not decide it: {his}");
    let (_, approvals) = call(router, Method::GET, "/api/approvals", ann_c, None).await;
    assert_eq!(approvals["agent_requests"][0]["id"], json!(id), "{approvals}");
    let (_, listed) = call(router, Method::GET, "/api/agent-requests?for=decide&status=pending", ann_c, None).await;
    assert_eq!(listed["requests"].as_array().map(|r| r.len()), Some(1), "{listed}");
    let (_, owned) = call(router, Method::GET, "/api/agent-requests?for=owned", olu_c, None).await;
    assert_eq!(owned["requests"][0]["id"], json!(id), "{owned}");
    let (status, _) = call(router, Method::GET, "/api/agent-requests?for=all", ann_c, None).await;
    assert_eq!(status, StatusCode::FORBIDDEN, "every request is an administrator's to list");

    // decide_over_http_needs_a_browser_session: a key, the owner's own included, is refused; a stale digest is 409.
    let shown = for_ann["digest"].as_str().unwrap().to_string();
    for key in [&ann_key, &olu_key] {
        let (status, body) = call(router, Method::POST, &path("/decide"), Cred::Bearer(key), Some(json!({"approve": true, "shown": shown}))).await;
        assert_eq!((status, body["error"].clone()), (StatusCode::FORBIDDEN, json!("at_screen")), "(guard: decide-at-screen) {body}");
    }
    let (status, body) = call(router, Method::POST, &path("/decide"), ann_c, Some(json!({"approve": true, "shown": "sha256:other"}))).await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    let (status, done) = call(router, Method::POST, &path("/decide"), ann_c, Some(json!({"approve": true, "shown": shown}))).await;
    assert_eq!((status, done["status"].clone(), done["decided_by"]["id"].clone()), (StatusCode::OK, json!("done"), json!(ann)), "{done}");

    // take_over_makes_the_administrator_the_approver_and_releases_the_work
    let (status, _) = call(router, Method::POST, &path("/take-over"), admin, Some(json!({"comment": "Ann is here"}))).await;
    assert_eq!(status, StatusCode::CONFLICT, "while its approver is active (guard: take-over-inactive-approver)");
    k.set_user_active(&screen, ann, false).await.expect("Ann leaves");
    let (_, gone) = call(router, Method::GET, &path(""), admin, None).await;
    assert_eq!(gone["approver_gone"], json!(true), "{gone}");
    let (status, _) = call(router, Method::POST, &path("/take-over"), olu_c, Some(json!({"comment": "mine"}))).await;
    assert_eq!(status, StatusCode::FORBIDDEN, "an administrator's");
    let (status, taken) = call(router, Method::POST, &path("/take-over"), admin, Some(json!({"comment": "Ann left"}))).await;
    assert_eq!((status, taken["decided_by"]["id"].clone(), taken["approver_gone"].clone()), (StatusCode::OK, json!(admin_ctx.user), json!(false)), "{taken}");

    // end_approved_work_ends_it_and_says_why: only once the agent is revoked; its queued event ends saying why.
    let end = format!("/api/agents/{agent}/end-approved-work");
    let (status, _) = call(router, Method::POST, &end, olu_c, Some(json!({"reason": "too early"}))).await;
    assert_eq!(status, StatusCode::CONFLICT, "revoke it first");
    let (status, _) = call(router, Method::POST, &format!("/api/agents/{agent}/revoke"), olu_c, None).await;
    assert_eq!(status, StatusCode::OK);
    let (status, ended) = call(router, Method::POST, &end, olu_c, Some(json!({"reason": "the door code leaked"}))).await;
    assert_eq!((status, ended["requests"].clone()), (StatusCode::OK, json!([id])), "{ended}");
    let (handled, said) = secret_event(k, acme).await;
    assert!(handled && said.contains("the door code leaked"), "its approved work ended, saying why (guard: work-ended-ends): {handled} {said}");
    let (_, again) = call(router, Method::POST, &end, olu_c, Some(json!({"reason": "again"}))).await;
    assert_eq!(again["requests"], json!([]), "a second call ends nothing more");
    let (_, after) = call(router, Method::GET, &path(""), admin, None).await;
    assert_eq!(after["work_ended"]["why"], json!("the door code leaked"), "{after}");

    // readiness_lists_what_each_app_has_not_declared_and_what_follows
    let (status, ready) = call(router, Method::GET, "/api/agents/readiness", admin, None).await;
    assert_eq!(status, StatusCode::OK, "{ready}");
    let rows = ready.as_array().expect("one row per app");
    let contacts = rows.iter().find(|r| r["app"] == "contacts").unwrap_or_else(|| panic!("contacts: {ready}"));
    for part in ["entities", "actions", "sinks", "job_kinds", "tables"] {
        assert!(contacts["undeclared"][part].is_array(), "{part}: {contacts}");
    }
    for r in rows {
        let missing = r["undeclared"].as_object().unwrap().values().any(|v| v.as_array().is_some_and(|a| !a.is_empty()));
        assert_eq!(r["follows"].as_str().unwrap_or_default().contains("need a person"), missing, "what follows says what is missing: {r}");
    }
    let (status, _) = call(router, Method::GET, "/api/agents/readiness", her, None).await;
    assert_eq!(status, StatusCode::FORBIDDEN, "an administrator's");
}
