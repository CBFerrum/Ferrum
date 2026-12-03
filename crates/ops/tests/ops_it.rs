//! The ledger, fencing, identity and telemetry against a real PostgreSQL
//! (`FERRUM_OPS_TEST_DATABASE_URL`, default `postgres://ferrum:ferrum@localhost:5432/ferrum_ops_test`;
//! the database is reset first), through the endpoints a site runtime and a person use.
//!
//! The scenario is the assessment's: a tote moves. Everything that can go wrong with knowing what
//! happened is tried: repeats, reports out of order, a lost answer, an expired command, a crash that
//! leaves the outcome unknown, a gateway replaced while work was running.

use chrono::{Duration, Utc};
use ed25519_dalek::{Signer, SigningKey};
use ferrum_kernel::tenant::NewTenant;
use ferrum_kernel::{Ctx, Db, DbConfig, Doc, Error, HookRegistry, Kernel, KernelSettings, SiteRequest, SiteResponse};
use ferrum_meta::Catalog;
use ferrum_ops::commands::{self, Issuer, NewCommand};
use ferrum_ops::contract::command::Report;
use ferrum_ops::contract::sign::{Enrolled, HEADER_KEY, HEADER_SIGNATURE, HEADER_TIME, message};
use ferrum_ops::contract::telemetry::{Class, Measurement, Quality};
use ferrum_ops::contract::{Fact, Health, Lifecycle, State, SyncRequest, SyncResponse, VERSION};
use ferrum_ops::{authority, devices, telemetry};
use serde_json::{Map, Value, json};
use std::sync::Arc;
use std::sync::atomic::{AtomicI64, Ordering};
use uuid::Uuid;

fn obj(v: Value) -> Doc {
    v.as_object().cloned().unwrap()
}

fn id_of(doc: &Doc) -> Uuid {
    doc["id"].as_str().unwrap().parse().unwrap()
}

struct T {
    k: Arc<Kernel>,
    tenant: Uuid,
    admin: Ctx,
}

async fn boot() -> Arc<Kernel> {
    let k = start().await;
    sqlx::raw_sql("drop schema if exists public cascade; drop schema if exists vault cascade; create schema public;").execute(&k.db.pool).await.expect("reset");
    start().await
}

/// A server, on the database as it finds it.
async fn start() -> Arc<Kernel> {
    let url = std::env::var("FERRUM_OPS_TEST_DATABASE_URL").unwrap_or_else(|_| "postgres://ferrum:ferrum@localhost:5432/ferrum_ops_test".into());
    let db = Db::connect(DbConfig { url, max_connections: 10, ..Default::default() }).await.expect("connect");
    let mut packages = ferrum_domain::packages().expect("packages");
    packages.extend(ferrum_ops::packages().expect("ops"));
    let catalog = Catalog::from_packages(packages).expect("catalog");
    assert_eq!(catalog.links_out_of_reach("ops"), Vec::<String>::new(), "whoever fills in a link can look up what it points at");
    let mut hooks = HookRegistry::default();
    ferrum_domain::register(&mut hooks);
    let ops: Vec<String> = ferrum_ops::packages().expect("ops packages").iter().map(|p| p.name().to_string()).collect();
    hooks.app("ops", &ops, ferrum_ops::register).own("ops", &ops);
    Kernel::boot(db, catalog, hooks, KernelSettings::default(), None).await.expect("boot")
}

async fn workspace(k: &Arc<Kernel>, slug: &str) -> T {
    let email = format!("admin@{slug}.test");
    let tenant = k
        .create_tenant(NewTenant {
            slug: slug.into(),
            name: slug.into(),
            admin_email: email.clone(),
            admin_password: "Correct-Horse-9".into(),
            admin_name: None,
            packages: vec!["ops".into()],
            settings: None,
        })
        .await
        .expect("tenant");
    let session = k.login(slug, &email, "Correct-Horse-9").await.unwrap();
    let admin = k.load_ctx(tenant, session.user, Some(session.token_version), "it".into()).await.unwrap();
    // The scenarios' administrator dispatches, approves and settles too, which takes the role (A18).
    k.set_user_roles(&admin, session.user, &["Ops Manager".into()]).await.unwrap();
    let admin = k.load_ctx(tenant, session.user, Some(session.token_version), "it".into()).await.unwrap();
    T { k: k.clone(), tenant, admin }
}

fn request(t: &T, user: Option<&Ctx>, method: &str, path: &str, headers: Map<String, Value>, body: Vec<u8>) -> SiteRequest {
    SiteRequest {
        tenant: t.tenant,
        user: user.cloned(),
        method: method.into(),
        path: path.into(),
        query: Map::new(),
        headers,
        body,
        client_ip: "127.0.0.1".into(),
    }
}

async fn api(t: &T, ctx: &Ctx, method: &str, path: &str, body: Value) -> Result<SiteResponse, Error> {
    let site = t.k.hooks.site("ops").unwrap().clone();
    site.handle(&t.k, request(t, Some(ctx), method, path, Map::new(), body.to_string().into_bytes())).await
}

fn json_of(r: SiteResponse) -> Value {
    serde_json::from_slice(&r.body).unwrap()
}

/// A site runtime, as far as the platform can tell: a key, and what it believes.
struct Gateway {
    key: SigningKey,
    enrolled: Enrolled,
    epoch: i64,
    boot: Uuid,
    /// Each request's time; always rising, as a real site's is.
    clock: AtomicI64,
}

impl Gateway {
    fn tick(&self) -> i64 {
        let now = Utc::now().timestamp_millis().max(self.clock.load(Ordering::SeqCst) + 1);
        self.clock.store(now, Ordering::SeqCst);
        now
    }

    fn signed(&self, t: &T, body: &[u8], time_ms: i64, key: &SigningKey) -> SiteRequest {
        let uri = format!("/api/site/{}/ops/sync", t.tenant);
        let signature = key.sign(&message("POST", &uri, time_ms, body));
        let headers = obj(
            json!({HEADER_KEY: self.enrolled.key_id, HEADER_TIME: time_ms.to_string(), HEADER_SIGNATURE: hex::encode(signature.to_bytes()), "x-ferrum-uri": uri}),
        );
        request(t, None, "POST", "/sync", headers, body.to_vec())
    }

    fn sync_request(&self) -> SyncRequest {
        SyncRequest {
            contract: VERSION,
            epoch: self.epoch,
            boot: self.boot,
            in_doubt: vec![],
            reports: vec![],
            measurements: vec![],
            facts: vec![],
            health: Health { version: "test".into(), ..Default::default() },
            held: vec![],
            want: 10,
            config_version: String::new(),
        }
    }

    async fn send(&self, t: &T, req: SyncRequest) -> SiteResponse {
        let body = serde_json::to_vec(&req).unwrap();
        let site = t.k.hooks.site("ops").unwrap().clone();
        site.handle(&t.k, self.signed(t, &body, self.tick(), &self.key)).await.expect("sync")
    }

    async fn sync(&self, t: &T, req: SyncRequest) -> SyncResponse {
        let r = self.send(t, req).await;
        assert_eq!(r.status, 200, "{}", String::from_utf8_lossy(&r.body));
        serde_json::from_slice(&r.body).unwrap()
    }

    fn report(&self, command: Uuid, state: State) -> Report {
        Report { report_id: Uuid::now_v7(), command_id: command, state, at_source: Utc::now(), epoch: self.epoch, detail: Value::Null, evidence: None }
    }
}

async fn gateway(t: &T, code: &str, site: Uuid, seed: u8) -> (Uuid, Gateway) {
    let doc =
        t.k.insert(&t.admin, "Device", obj(json!({"device_name": code, "device_code": code, "kind": "Gateway", "site": site, "lifecycle": "Imported"})))
            .await
            .expect("gateway");
    let id = id_of(&doc);
    devices::set_lifecycle(&t.k, &t.admin, id, Lifecycle::Claimed, "ours").await.expect("claimed");
    (id, enroll(t, id, seed).await)
}

async fn enroll(t: &T, device: Uuid, seed: u8) -> Gateway {
    let code =
        json_of(api(t, &t.admin, "POST", &format!("/devices/{device}/enrollment"), Value::Null).await.expect("code"))["code"].as_str().unwrap().to_string();
    let key = SigningKey::from_bytes(&[seed; 32]);
    let site = t.k.hooks.site("ops").unwrap().clone();
    let body = json!({"code": code, "public_key": hex::encode(key.verifying_key().to_bytes())}).to_string().into_bytes();
    let r = site.handle(&t.k, request(t, None, "POST", "/enroll", Map::new(), body.clone())).await.expect("enroll");
    assert_eq!(r.status, 200, "{}", String::from_utf8_lossy(&r.body));
    let enrolled: Enrolled = serde_json::from_slice(&r.body).unwrap();
    assert!(site.handle(&t.k, request(t, None, "POST", "/enroll", Map::new(), body)).await.is_err(), "a code works once");
    Gateway { key, enrolled, epoch: 1, boot: Uuid::now_v7(), clock: AtomicI64::new(0) }
}

async fn activate(t: &T, device: Uuid) {
    devices::set_lifecycle(&t.k, &t.admin, device, Lifecycle::Commissioned, "checked").await.expect("commissioned");
    devices::set_lifecycle(&t.k, &t.admin, device, Lifecycle::Active, "in service").await.expect("active");
}

/// A robot through its whole lifecycle, allowed `warehouse.move`, and `door.force` with approval.
async fn robot(t: &T, code: &str, site: Uuid) -> Uuid {
    let doc =
        t.k.insert(
            &t.admin,
            "Device",
            obj(json!({"device_name": code, "device_code": code, "kind": "Robot", "site": site,
        "operations": [{"operation": "warehouse.move"}, {"operation": "door.force", "requires_approval": true}]})),
        )
        .await
        .expect("robot");
    let id = id_of(&doc);
    devices::set_lifecycle(&t.k, &t.admin, id, Lifecycle::Claimed, "ours").await.unwrap();
    enroll(t, id, code.as_bytes()[0]).await;
    activate(t, id).await;
    id
}

async fn issue(t: &T, ctx: &Ctx, cmd: NewCommand) -> Result<commands::Issued, Error> {
    let mut tx = t.k.db.tenant_tx(t.tenant).await?;
    let issued = commands::issue(&mut tx, ctx, cmd).await?;
    tx.commit().await?;
    Ok(issued)
}

fn move_tote(target: Uuid) -> NewCommand {
    NewCommand {
        target,
        operation: "warehouse.move".into(),
        schema_version: 1,
        payload: json!({"tote": "T-481", "to": "PACK-1"}),
        expires_in_secs: 600,
        ..Default::default()
    }
}

async fn state(t: &T, id: Uuid) -> String {
    json_of(api(t, &t.admin, "GET", &format!("/commands/{id}"), Value::Null).await.unwrap())["state"].as_str().unwrap().to_string()
}

async fn events(t: &T, topic: &str) -> i64 {
    let mut tx = t.k.db.system_tx().await.unwrap();
    let n = sqlx::query_scalar("select count(*) from outbox where tenant_id = $1 and topic = $2").bind(t.tenant).bind(topic).fetch_one(&mut *tx).await.unwrap();
    tx.commit().await.unwrap();
    n
}

#[test]
fn the_ledger_says_only_what_was_established() {
    let rt = tokio::runtime::Builder::new_multi_thread().enable_all().thread_stack_size(16 << 20).build().unwrap();
    rt.block_on(async { tokio::spawn(scenario()).await.unwrap() });
}

async fn scenario() {
    let k = boot().await;
    a_charger_is_where_its_connection_is(&k).await;
    envelopes_and_exclusive_work(&k).await;
    the_ledger_asks_who_is_asking(&k).await;
    let t = workspace(&k, "north").await;
    let site = id_of(&k.insert(&t.admin, "Site", obj(json!({"site_name": "North DC", "site_code": "north"}))).await.expect("site"));
    let (gw_id, gw) = gateway(&t, "GW-1", site, 7).await;
    activate(&t, gw_id).await;
    let bot = robot(&t, "AMR-1", site).await;

    // ───── what a device was not commissioned for cannot be sent, whoever asks ─────
    let no = issue(&t, &t.admin, NewCommand { operation: "arm.swing".into(), ..move_tote(bot) }).await;
    assert!(matches!(no, Err(Error::Invalid(ref m)) if m.contains("not commissioned")), "{no:?}");
    let idle = id_of(&k.insert(&t.admin, "Device", obj(json!({"device_name": "Spare", "device_code": "AMR-2", "kind": "Robot", "site": site}))).await.unwrap());
    assert!(matches!(issue(&t, &t.admin, move_tote(idle)).await, Err(Error::Invalid(ref m)) if m.contains("takes no work")));
    let forever = issue(&t, &t.admin, NewCommand { expires_in_secs: 30 * 24 * 3600, ..move_tote(bot) }).await;
    assert!(matches!(forever, Err(Error::Validation(_))), "a deadline is required, and bounded");

    // ───── a command exists only if the transaction that wanted it commits ─────
    let mut tx = k.db.tenant_tx(t.tenant).await.unwrap();
    let ghost = commands::issue(&mut tx, &t.admin, move_tote(bot)).await.unwrap();
    tx.rollback().await.unwrap();
    assert!(matches!(api(&t, &t.admin, "GET", &format!("/commands/{}", ghost.id), Value::Null).await, Err(Error::NotFound(_))));
    assert_eq!(gw.sync(&t, gw.sync_request()).await.commands.len(), 0, "and nothing reaches the site");

    // ───── the same intent twice is one command ─────
    let first = issue(&t, &t.admin, NewCommand { dedupe_key: Some("wave-1/line-1".into()), ..move_tote(bot) }).await.unwrap();
    let again = issue(&t, &t.admin, NewCommand { dedupe_key: Some("wave-1/line-1".into()), ..move_tote(bot) }).await.unwrap();
    assert_eq!((first.id, first.state, first.repeated), (again.id, State::Queued, false));
    assert!(again.repeated);
    // AT-OPS-004: the same key for different work is a mistake, and repeating it must not look like success.
    let changed = issue(&t, &t.admin, NewCommand { dedupe_key: Some("wave-1/line-1".into()), payload: json!({"tote": "T-999"}), ..move_tote(bot) }).await;
    assert!(matches!(&changed, Err(Error::Conflict(m)) if m.contains("different work")), "{changed:?}");
    let c = first.id;

    // And at the same moment: one wins, the other is told it repeated, and different work is still a conflict.
    let at_once = |payload: Value| {
        let (k, admin, tenant) = (t.k.clone(), t.admin.clone(), t.tenant);
        async move {
            let mut tx = k.db.tenant_tx(tenant).await.unwrap();
            let issued = commands::issue(&mut tx, &admin, NewCommand { dedupe_key: Some("wave-1/line-2".into()), payload, ..move_tote(bot) }).await;
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
            tx.commit().await.unwrap();
            issued
        }
    };
    let same = move_tote(bot).payload;
    let (one, two) = tokio::join!(at_once(same.clone()), at_once(same.clone()));
    let (one, two) = (one.unwrap(), two.unwrap());
    assert_eq!((one.id == two.id, one.repeated != two.repeated), (true, true), "two at once are one");
    let (three, four) = tokio::join!(at_once(same), at_once(json!({"tote": "T-998"})));
    assert!(three.is_ok_and(|c| c.id == one.id && c.repeated), "the first is still the first");
    assert!(matches!(&four, Err(Error::Conflict(m)) if m.contains("different work")), "{four:?}");
    api(&t, &t.admin, "POST", &format!("/commands/{}/cancel", one.id), json!({"reason": "that was the point"})).await.expect("cancelled");

    // AT-OPS-001: whichever server is asked, what was accepted is there, by the same key or by its id.
    let elsewhere = start().await;
    let mut tx = elsewhere.db.tenant_tx(t.tenant).await.unwrap();
    let through_another = commands::issue(&mut tx, &t.admin, NewCommand { dedupe_key: Some("wave-1/line-1".into()), ..move_tote(bot) }).await.unwrap();
    tx.commit().await.unwrap();
    assert_eq!((through_another.id, through_another.repeated), (c, true));
    assert_eq!(commands::describe(&elsewhere, &t.admin, c).await.unwrap()["id"], json!(c));

    // ───── a lost answer: the site never heard, so it is sent again until the journal has it ─────
    let lost = gw.sync(&t, gw.sync_request()).await;
    assert_eq!(lost.commands.len(), 1);
    assert!(lost.commands[0].intact(), "the payload is what was authorized");
    assert!(lost.commands[0].startable(Utc::now(), 1).is_ok());
    let resent = gw.sync(&t, gw.sync_request()).await;
    assert_eq!(resent.commands.iter().map(|c| c.id).collect::<Vec<_>>(), vec![c], "not forgotten");
    let mut held = gw.sync_request();
    held.held = vec![c];
    assert_eq!(gw.sync(&t, held).await.commands.len(), 0, "once the journal has it, it stops");

    // ───── reports out of order, and repeated: the ending does not depend on it ─────
    let completed = Report { evidence: Some(json!({"scanned": "T-481", "at": "PACK-1"})), ..gw.report(c, State::Completed) };
    let started = gw.report(c, State::Executing);
    let accepted = gw.report(c, State::Accepted);
    let mut out_of_order = gw.sync_request();
    out_of_order.reports = vec![completed.clone()];
    let r = gw.sync(&t, out_of_order).await;
    assert_eq!(r.reports_done, vec![completed.report_id]);
    assert_eq!(state(&t, c).await, "Completed", "a completion that arrives first is still a completion");
    let mut late = gw.sync_request();
    late.reports = vec![accepted, started, completed.clone()];
    gw.sync(&t, late).await;
    assert_eq!(state(&t, c).await, "Completed", "what arrived late changes nothing");
    let seen = json_of(api(&t, &t.admin, "GET", &format!("/commands/{c}"), Value::Null).await.unwrap());
    assert_eq!(seen["history"].as_array().unwrap().iter().filter(|e| e["state"] == "Completed").count(), 1, "repeating a report does not repeat it");
    assert_eq!(seen["history"].as_array().unwrap().iter().filter(|e| e["state"] == "Executing").count(), 1, "and late ones are kept");
    assert_eq!(events(&t, "ops.command.completed").await, 1, "subscribers hear of it once");

    // A second, different ending: the first stands, and someone is asked to look.
    let mut second = gw.sync_request();
    second.reports = vec![gw.report(c, State::Failed)];
    gw.sync(&t, second).await;
    let conflicted = json_of(api(&t, &t.admin, "GET", &format!("/commands/{c}"), Value::Null).await.unwrap());
    assert_eq!((conflicted["state"].as_str(), conflicted["conflict"].as_bool()), (Some("Completed"), Some(true)));
    assert_eq!(json_of(api(&t, &t.admin, "GET", "/overview", Value::Null).await.unwrap())["sites"][0]["needs_person"], json!(1));
    api(
        &t,
        &t.admin,
        "POST",
        &format!("/commands/{c}/reconcile"),
        json!({"to": "Completed", "evidence": "The tote is at PACK-1; the robot's fault came after"}),
    )
    .await
    .unwrap();
    assert_eq!(json_of(api(&t, &t.admin, "GET", "/overview", Value::Null).await.unwrap())["sites"][0]["needs_person"], json!(0));

    // ───── nobody knows: only evidence settles it, and nothing retries it ─────
    let u = issue(&t, &t.admin, NewCommand { payload: json!({"tote": "T-500"}), ..move_tote(bot) }).await.unwrap().id;
    assert_eq!(gw.sync(&t, gw.sync_request()).await.commands.len(), 1);
    let mut r1 = gw.sync_request();
    r1.held = vec![u];
    r1.reports = vec![gw.report(u, State::Accepted), Report { detail: json!({"why": "no answer for 300 s"}), ..gw.report(u, State::OutcomeUnknown) }];
    gw.sync(&t, r1).await;
    assert_eq!(state(&t, u).await, "OutcomeUnknown");
    assert_eq!(gw.sync(&t, gw.sync_request()).await.commands.len(), 0, "never sent again");
    let mut bare = gw.sync_request();
    bare.reports = vec![gw.report(u, State::Completed)];
    gw.sync(&t, bare).await;
    assert_eq!(state(&t, u).await, "OutcomeUnknown", "a report without evidence does not settle it");

    let dispatcher = person(&t, "dana@north.test", &["Ops Dispatcher"]).await;
    let recovery = person(&t, "rae@north.test", &["Ops Recovery"]).await;
    let viewer = person(&t, "vic@north.test", &["Ops Viewer"]).await;
    assert!(
        matches!(api(&t, &dispatcher, "POST", &format!("/commands/{u}/reconcile"), json!({"to": "Failed", "evidence": "x"})).await, Err(Error::Forbidden(_))),
        "recovery is its own privilege"
    );
    assert!(
        matches!(api(&t, &recovery, "POST", &format!("/commands/{u}/reconcile"), json!({"to": "Failed", "evidence": " "})).await, Err(Error::Validation(_))),
        "say what you found"
    );
    assert!(
        matches!(
            api(
                &t,
                &recovery,
                "POST",
                "/commands",
                serde_json::to_value(json!({"target": bot, "operation": "warehouse.move", "expires_in_secs": 60})).unwrap()
            )
            .await,
            Err(Error::Forbidden(_))
        ),
        "and it does not include dispatching"
    );
    assert!(matches!(
        api(&t, &viewer, "POST", "/commands", json!({"target": bot, "operation": "warehouse.move", "expires_in_secs": 60})).await,
        Err(Error::Forbidden(_))
    ));
    api(&t, &recovery, "POST", &format!("/commands/{u}/reconcile"), json!({"to": "Failed", "evidence": "Tote still in its bin, robot stopped in aisle 4"}))
        .await
        .expect("settled");
    assert_eq!(state(&t, u).await, "Failed");
    let mut asking = gw.sync_request();
    asking.in_doubt = vec![u];
    assert_eq!(gw.sync(&t, asking).await.settled, vec![(u, State::Failed)], "the site that could not tell hears what a person found");
    assert!(
        api(&t, &recovery, "POST", &format!("/commands/{u}/reconcile"), json!({"to": "Completed", "evidence": "changed my mind"})).await.is_err(),
        "settled is settled"
    );

    // ───── a second person, and software proposes ─────
    let force = NewCommand { operation: "door.force".into(), payload: json!({"door": 3}), ..move_tote(bot) };
    let p = json_of(
        api(
            &t,
            &dispatcher,
            "POST",
            "/commands",
            serde_json::to_value(json!({"target": bot, "operation": "door.force", "payload": {"door": 3}, "expires_in_secs": 600})).unwrap(),
        )
        .await
        .expect("proposed"),
    );
    let proposed: Uuid = p["id"].as_str().unwrap().parse().unwrap();
    assert_eq!(p["state"], json!("Proposed"));
    assert_eq!(gw.sync(&t, gw.sync_request()).await.commands.len(), 0, "not until it is approved");
    let manager = person(&t, "mo@north.test", &["Ops Manager"]).await;
    assert!(matches!(api(&t, &dispatcher, "POST", &format!("/commands/{proposed}/approve"), Value::Null).await, Err(Error::Forbidden(_))));
    let self_approved = {
        let own = issue(&t, &manager, force.clone()).await.unwrap().id;
        api(&t, &manager, "POST", &format!("/commands/{own}/approve"), Value::Null).await
    };
    assert!(matches!(self_approved, Err(Error::Forbidden(_))), "nobody approves their own");
    api(&t, &manager, "POST", &format!("/commands/{proposed}/approve"), Value::Null).await.expect("approved");
    assert_eq!(state(&t, proposed).await, "Queued");

    let by_ai = issue(&t, &manager, NewCommand { issuer: Issuer::Ai, ..move_tote(bot) }).await.unwrap();
    assert_eq!(by_ai.state, State::Proposed, "an AI proposes, even for what a person could send at once");
    let envelope = k
        .insert(&manager, "AutomationEnvelope", obj(json!({"envelope_name": "Moves", "site": site, "operation": "warehouse.move", "max_per_hour": 2, "limits": [{"parameter": "to"}], "valid_until": (Utc::now() + Duration::hours(1)).to_rfc3339()})))
        .await
        .expect("envelope");
    k.update(&t.admin, "AutomationEnvelope", id_of(&envelope), obj(json!({"enabled": true})), None).await.expect("switched on by someone else");
    for _ in 0..2 {
        assert_eq!(issue(&t, &manager, NewCommand { issuer: Issuer::Automation, ..move_tote(bot) }).await.unwrap().state, State::Queued, "inside its limits");
    }
    assert_eq!(
        issue(&t, &manager, NewCommand { issuer: Issuer::Automation, ..move_tote(bot) }).await.unwrap().state,
        State::Proposed,
        "past them, a person decides"
    );
    k.update(&manager, "AutomationEnvelope", id_of(&envelope), obj(json!({"max_per_hour": 100, "enabled": false})), None).await.expect("switched off");
    assert_eq!(
        issue(&t, &manager, NewCommand { issuer: Issuer::Ai, ..move_tote(bot) }).await.unwrap().state,
        State::Proposed,
        "switching it off takes effect at once"
    );

    // An agent has one way in, and it proposes, whatever it asks for.
    let tools = ferrum_ops::mcp::OpsTools;
    use ferrum_mcp::ToolProvider;
    let names: Vec<String> = tools.tools(&dispatcher).iter().map(|t| t["name"].as_str().unwrap().to_string()).collect();
    assert_eq!(names, ["ops_overview", "ops_command", "ops_propose"], "looking and proposing, and no tool for anything else");
    gw.sync(&t, gw.sync_request()).await;
    let read = tools.call(&k, &dispatcher, "ops_overview", &json!({})).await.unwrap().unwrap()["server_time"].clone();
    let proposed_by_ai = tools
        .call(
            &k,
            &dispatcher,
            "ops_propose",
            &json!({"target": bot, "operation": "warehouse.move", "reason": "Aisle 4 is congested", "issuer": "person", "evidence_at": read, "idempotency_key": "ops-propose-1"}),
        )
        .await
        .unwrap()
        .unwrap();
    assert_eq!(proposed_by_ai["result"]["state"], json!("Proposed"), "it cannot call itself a person");
    assert!(
        tools
            .call(
                &k,
                &viewer,
                "ops_propose",
                &json!({"target": bot, "operation": "warehouse.move", "reason": "x", "evidence_at": read, "idempotency_key": "ops-propose-2"})
            )
            .await
            .unwrap()
            .is_err(),
        "and it has no more rights than its person"
    );
    assert!(
        tools
            .call(
                &k,
                &dispatcher,
                "ops_propose",
                &json!({"target": bot, "operation": "arm.swing", "reason": "x", "evidence_at": read, "idempotency_key": "ops-propose-3"})
            )
            .await
            .unwrap()
            .is_err(),
        "nor can it invent what a device can do"
    );

    // AT-AI-006: what a model makes up, or relies on after it stopped being true, goes no further.
    let refused = |r: Option<ferrum_kernel::Result<Value>>| r.unwrap().err().map(|e| e.to_string()).unwrap_or_default();
    let invented = tools
        .call(
            &k,
            &dispatcher,
            "ops_propose",
            &json!({"target": Uuid::now_v7(), "operation": "warehouse.move", "reason": "x", "evidence_at": read, "idempotency_key": "ops-propose-4"}),
        )
        .await;
    assert!(matches!(invented, Some(Err(Error::NotFound(_)))), "a device that does not exist: {invented:?}");
    let no_evidence = tools
        .call(&k, &dispatcher, "ops_propose", &json!({"target": bot, "operation": "warehouse.move", "reason": "x", "idempotency_key": "ops-propose-5"}))
        .await;
    assert!(matches!(&no_evidence, Some(Err(Error::Validation(v))) if v[0].field == "evidence_at"), "{no_evidence:?}");
    let old = (chrono::Utc::now() - chrono::Duration::minutes(6)).to_rfc3339();
    let stale = refused(
        tools
            .call(
                &k,
                &dispatcher,
                "ops_propose",
                &json!({"target": bot, "operation": "warehouse.move", "reason": "x", "evidence_at": old, "idempotency_key": "ops-propose-6"}),
            )
            .await,
    );
    assert!(stale.contains("Read it again"), "{stale}");
    let mut tx = k.db.system_tx().await.unwrap();
    sqlx::query("update op_gateway set last_seen_at = now() - interval '10 minutes' where tenant_id = $1").bind(t.tenant).execute(&mut *tx).await.unwrap();
    tx.commit().await.unwrap();
    let read = tools.call(&k, &dispatcher, "ops_overview", &json!({})).await.unwrap().unwrap()["server_time"].clone();
    let silent = refused(
        tools
            .call(
                &k,
                &dispatcher,
                "ops_propose",
                &json!({"target": bot, "operation": "warehouse.move", "reason": "x", "evidence_at": read, "idempotency_key": "ops-propose-7"}),
            )
            .await,
    );
    assert!(silent.contains("unknown"), "a site gone quiet is a site nobody can speak for: {silent}");
    gw.sync(&t, gw.sync_request()).await;
    ops_propose_needs_the_grant_and_the_class(&t, &dispatcher, bot).await;
    ops_decisions_are_a_persons(&t, &dispatcher).await;
    gw.sync(&t, gw.sync_request()).await;

    // ───── cancelling: what never left stops, the rest is a request ─────
    let unsent = issue(&t, &t.admin, NewCommand { payload: json!({"tote": "T-9"}), expires_in_secs: 1, ..move_tote(idle_free(&t, site).await) }).await;
    assert!(unsent.is_err(), "that device is not active");
    let drained = gw.sync(&t, gw.sync_request()).await;
    let mut confirm = gw.sync_request();
    confirm.held = drained.commands.iter().map(|c| c.id).collect();
    gw.sync(&t, confirm).await;
    let never = issue(&t, &t.admin, move_tote(bot)).await.unwrap().id;
    let r = json_of(api(&t, &t.admin, "POST", &format!("/commands/{never}/cancel"), json!({"reason": "wave cancelled"})).await.unwrap());
    assert_eq!(r["state"], json!("Aborted"));
    let onsite = issue(&t, &t.admin, move_tote(bot)).await.unwrap().id;
    assert_eq!(gw.sync(&t, gw.sync_request()).await.commands.len(), 1);
    let mut h = gw.sync_request();
    h.held = vec![onsite];
    h.reports = vec![gw.report(onsite, State::Executing)];
    gw.sync(&t, h).await;
    let r = json_of(api(&t, &t.admin, "POST", &format!("/commands/{onsite}/cancel"), json!({"reason": "wave cancelled"})).await.unwrap());
    assert_eq!(r["state"], json!("Executing"), "requested is not cancelled");
    assert_eq!(gw.sync(&t, gw.sync_request()).await.cancel, vec![onsite]);
    let mut stop = gw.sync_request();
    stop.reports = vec![gw.report(onsite, State::Aborted)];
    gw.sync(&t, stop).await;
    assert_eq!(state(&t, onsite).await, "Aborted");
    assert!(gw.sync(&t, gw.sync_request()).await.cancel.is_empty());

    // ───── deadlines ─────
    let late = issue(&t, &t.admin, NewCommand { expires_in_secs: 1, ..move_tote(bot) }).await.unwrap().id;
    tokio::time::sleep(std::time::Duration::from_millis(1200)).await;
    assert!(commands::expire_unsent(&k, t.tenant).await.unwrap() >= 1);
    assert_eq!(state(&t, late).await, "Expired");
    assert_eq!(gw.sync(&t, gw.sync_request()).await.commands.len(), 0, "a stale intent never reaches the floor");

    // ───── a gateway dies with work running: a person moves authority and fences it ─────
    let running = issue(&t, &t.admin, move_tote(bot)).await.unwrap().id;
    let queued_on_site = issue(&t, &t.admin, move_tote(bot)).await.unwrap().id;
    let only_sent = issue(&t, &t.admin, move_tote(bot)).await.unwrap().id;
    let got = gw.sync(&t, gw.sync_request()).await;
    assert_eq!(got.commands.len(), 3);
    let mut h = gw.sync_request();
    h.held = vec![running, queued_on_site];
    h.reports = vec![gw.report(running, State::Executing)];
    gw.sync(&t, h).await;
    let waiting = issue(&t, &t.admin, move_tote(bot)).await.unwrap().id;

    let (gw2_id, mut gw2) = gateway(&t, "GW-2", site, 8).await;
    assert!(matches!(api(&t, &viewer, "POST", "/authority/transfer", json!({"domain": "north", "to": gw2_id, "reason": "x"})).await, Err(Error::Forbidden(_))));
    let unheld = {
        let mut r = gw2.sync_request();
        r.epoch = 0;
        r
    };
    assert!(gw2.sync(&t, unheld).await.fenced, "a second gateway holds nothing until it is given it");
    assert!(authority::transfer(&k, &t.admin, "north", gw2_id, " ").await.is_err(), "the reason is required");
    let epoch = authority::transfer(&k, &t.admin, "north", gw2_id, "GW-1 lost power").await.expect("transferred");
    assert_eq!(epoch, 2);
    assert_eq!(state(&t, running).await, "OutcomeUnknown", "the new holder cannot know how it went");
    assert_eq!(state(&t, queued_on_site).await, "OutcomeUnknown", "the old one may have started it");
    assert_eq!(state(&t, only_sent).await, "OutcomeUnknown", "it can start something and die before saying it has it");
    assert_eq!(state(&t, waiting).await, "Queued", "what never left is the new holder's");

    // The old gateway comes back, and believes it still holds the domain.
    let mut stale = gw.sync_request();
    let done = gw.report(running, State::Completed);
    stale.reports = vec![Report { evidence: Some(json!({"it": "says so"})), ..done.clone() }];
    let answer = gw.sync(&t, stale).await;
    assert!(answer.fenced, "it is told at once");
    assert!(answer.lease.is_none() && answer.commands.is_empty(), "and gets nothing");
    assert_eq!(answer.reports_refused.len(), 1);
    assert_eq!(state(&t, running).await, "OutcomeUnknown", "what it says joins the history and changes nothing");
    let trail = json_of(api(&t, &t.admin, "GET", &format!("/commands/{running}"), Value::Null).await.unwrap());
    assert!(trail["history"].as_array().unwrap().iter().any(|e| e["step"] == "refuse"));

    gw2.epoch = epoch;
    let taken = gw2.sync(&t, gw2.sync_request()).await;
    assert!(!taken.fenced);
    assert!(taken.commands.is_empty(), "a gateway that is not Active gets no work");
    activate(&t, gw2_id).await;
    let taken = gw2.sync(&t, gw2.sync_request()).await;
    assert_eq!(taken.commands.iter().map(|c| c.id).collect::<Vec<_>>(), vec![waiting]);
    assert_eq!(taken.commands[0].epoch, 2, "reissued under the new authority");
    assert!(taken.lease.as_ref().is_some_and(|l| l.epoch == 2 && l.valid_until > Utc::now() + Duration::hours(71)), "with the site's offline limit");
    let names: Vec<String> = taken.devices.as_ref().unwrap().iter().map(|d| d.code.clone()).collect();
    assert!(names.contains(&"AMR-1".to_string()), "{names:?}");
    let mut same = gw2.sync_request();
    same.config_version = taken.config_version.clone();
    assert!(gw2.sync(&t, same).await.devices.is_none(), "unchanged, not sent again");

    // ───── identity ─────
    let body = serde_json::to_vec(&gw2.sync_request()).unwrap();
    let site_ep = k.hooks.site("ops").unwrap().clone();
    let time = gw2.tick();
    let good = gw2.signed(&t, &body, time, &gw2.key);
    assert_eq!(site_ep.handle(&k, good.clone()).await.unwrap().status, 200);
    assert_eq!(site_ep.handle(&k, good).await.unwrap().status, 401, "a request cannot be replayed");
    let forged = gw2.signed(&t, &body, gw2.tick(), &SigningKey::from_bytes(&[99; 32]));
    assert_eq!(site_ep.handle(&k, forged).await.unwrap().status, 401, "only its key signs for it");
    let mut altered = gw2.signed(&t, &body, gw2.tick(), &gw2.key);
    altered.body = b"{}".to_vec();
    assert_eq!(site_ep.handle(&k, altered).await.unwrap().status, 401, "nothing signed can change");
    let old_time = Utc::now().timestamp_millis() - 3_600_000;
    let skewed = site_ep.handle(&k, gw2.signed(&t, &body, old_time, &gw2.key)).await.unwrap();
    assert_eq!(skewed.status, 401);
    assert!(json_of(skewed)["server_time"].is_string(), "a site with a wrong clock learns the right one");
    let unsigned = site_ep.handle(&k, request(&t, None, "POST", "/sync", Map::new(), body.clone())).await.unwrap();
    assert_eq!(unsigned.status, 401);

    // ───── another workspace is another world ─────
    let other = workspace(&k, "south").await;
    let elsewhere = other.k.hooks.site("ops").unwrap().clone();
    let mut foreign = gw2.signed(&t, &body, gw2.tick(), &gw2.key);
    foreign.tenant = other.tenant;
    assert_eq!(elsewhere.handle(&k, foreign).await.unwrap().status, 401, "a key is its workspace's");
    assert!(matches!(api(&other, &other.admin, "GET", &format!("/commands/{waiting}"), Value::Null).await, Err(Error::NotFound(_))));
    assert_eq!(json_of(api(&other, &other.admin, "GET", "/commands", Value::Null).await.unwrap())["commands"], json!([]));
    assert!(devices::target(&mut other.k.db.tenant_tx(other.tenant).await.unwrap(), other.tenant, bot).await.is_err());

    // ───── a members-only site is closed to everyone else, whatever their roles ─────
    k.update(&t.admin, "Site", site, obj(json!({"restricted": true, "members": [{"user_email": "mo@north.test"}]})), None).await.expect("restricted");
    assert_eq!(json_of(api(&t, &viewer, "GET", "/overview", Value::Null).await.unwrap())["sites"], json!([]));
    assert!(matches!(api(&t, &viewer, "GET", &format!("/commands/{waiting}"), Value::Null).await, Err(Error::NotFound(_))));
    assert_eq!(json_of(api(&t, &manager, "GET", "/overview", Value::Null).await.unwrap())["sites"].as_array().unwrap().len(), 1);
    k.update(&t.admin, "Site", site, obj(json!({"restricted": false})), None).await.unwrap();

    // ───── telemetry ─────
    let now = Utc::now();
    let boot_id = Uuid::now_v7();
    let m = |seq: i64, value: f64, quality: Quality| Measurement {
        device_id: bot,
        metric: "battery.pct".into(),
        value,
        unit: Some("%".into()),
        source_time: now - Duration::seconds(60 - seq),
        boot: boot_id,
        seq,
        quality,
        class: Class::Sample,
    };
    let mut batch = gw2.sync_request();
    batch.measurements = vec![m(1, 90.0, Quality::Good), m(2, 80.0, Quality::Good), m(3, 700.0, Quality::Bad)];
    assert_eq!(gw2.sync(&t, batch.clone()).await.measurements_stored, 3);
    assert_eq!(gw2.sync(&t, batch).await.measurements_stored, 0, "a batch sent twice lands once");
    assert!(api(&t, &t.admin, "GET", "/series", Value::Null).await.is_err(), "device and metric are required");
    let from = (now - Duration::hours(1)).to_rfc3339();
    let mut q = request(&t, Some(&t.admin), "GET", "/series", Map::new(), vec![]);
    q.query = obj(json!({"device": bot, "metric": "battery.pct", "from": from}));
    let rows = json_of(k.hooks.site("ops").unwrap().handle(&k, q).await.unwrap())["series"].clone();
    let rows = rows.as_array().unwrap();
    assert_eq!(rows.iter().map(|r| r["samples"].as_i64().unwrap()).sum::<i64>(), 2, "only good values count, and only once");
    assert_eq!(rows.iter().map(|r| r["bad"].as_i64().unwrap()).sum::<i64>(), 1, "bad ones are counted as bad");
    let latest = json_of(api(&t, &t.admin, "GET", &format!("/devices/{bot}/latest"), Value::Null).await.unwrap());
    assert_eq!(latest["metrics"][0]["value"].as_f64(), Some(80.0), "the newest good value, not the bad one that came after");

    // A device of another site is not this site's to speak for; a wrong clock is kept and marked.
    let other_site = id_of(&k.insert(&t.admin, "Site", obj(json!({"site_name": "South", "site_code": "south"}))).await.unwrap());
    let theirs =
        id_of(&k.insert(&t.admin, "Device", obj(json!({"device_name": "Far", "device_code": "FAR-1", "kind": "Sensor", "site": other_site}))).await.unwrap());
    let mut spoof = gw2.sync_request();
    spoof.measurements = vec![
        Measurement { device_id: theirs, ..m(10, 1.0, Quality::Good) },
        Measurement { source_time: now + Duration::days(4000), ..m(11, 2.0, Quality::Good) },
    ];
    assert_eq!(gw2.sync(&t, spoof).await.measurements_stored, 1);
    let mut tx = k.db.tenant_tx(t.tenant).await.unwrap();
    let (quality, stored_for): (i16, Uuid) = sqlx::query_as("select quality, device_id from op_measurement where seq = 11").fetch_one(&mut *tx).await.unwrap();
    tx.commit().await.unwrap();
    assert_eq!((quality, stored_for), (Quality::Bad.code(), bot));
    assert_eq!(telemetry::quality_name(quality), "bad");
    // A day's partition is a table of its own, which op_measurement's policy does not reach: another workspace naming
    // it reads nothing of this one's.
    let mut tx = k.db.system_tx().await.unwrap();
    let days: Vec<String> =
        sqlx::query_scalar("select c.relname::text from pg_inherits i join pg_class c on c.oid = i.inhrelid where i.inhparent = 'op_measurement'::regclass")
            .fetch_all(&mut *tx)
            .await
            .unwrap();
    tx.commit().await.unwrap();
    assert!(!days.is_empty());
    let mut tx = k.db.tenant_tx(other.tenant).await.unwrap();
    for day in &days {
        let seen: i64 = sqlx::query_scalar(sqlx::AssertSqlSafe(format!("select count(*) from {day}"))).fetch_one(&mut *tx).await.unwrap();
        assert_eq!(seen, 0, "another workspace naming {day}");
    }
    tx.commit().await.unwrap();

    // A workspace's allowance is the operator's. Past it measurements stay at the gateway, and the
    // rest of an exchange goes on as it did.
    let set_quotas = |quotas: Value| {
        let k = k.clone();
        let tenant = t.tenant;
        async move {
            let mut tx = k.db.system_tenant_tx(tenant).await.unwrap();
            sqlx::query("update tenant set quotas = $2 where id = $1").bind(tenant).bind(quotas).execute(&mut *tx).await.unwrap();
            tx.commit().await.unwrap();
        }
    };
    let metered = {
        let k = k.clone();
        let tenant = t.tenant;
        async move || -> i64 {
            let mut tx = k.db.tenant_tx(tenant).await.unwrap();
            let n = sqlx::query_scalar("select quantity from usage_day where tenant_id = $1 and meter = 'measurements'")
                .bind(tenant)
                .fetch_optional(&mut *tx)
                .await
                .unwrap();
            tx.commit().await.unwrap();
            n.unwrap_or(0)
        }
    };
    assert_eq!(metered().await, 4, "what was stored, and not what was sent twice");
    set_quotas(json!({"measurements_per_day": 4})).await;
    let mut over = gw2.sync_request();
    over.measurements = vec![m(20, 70.0, Quality::Good)];
    let answer = gw2.sync(&t, over.clone()).await;
    assert_eq!((answer.measurements_stored, answer.measurements_held), (0, true), "kept for later, and not lost");
    assert!(answer.lease.is_some(), "a lease never runs out with an allowance");
    set_quotas(json!({"measurements_per_day": 10})).await;
    let answer = gw2.sync(&t, over).await;
    assert_eq!((answer.measurements_stored, answer.measurements_held), (1, false), "there is room again");
    set_quotas(json!({"devices": 0})).await;
    let refused = k.insert(&t.admin, "Device", obj(json!({"device_name": "One More", "device_code": "ONE-MORE", "kind": "Sensor", "site": site}))).await;
    assert!(matches!(refused, Err(Error::Conflict(_))), "{refused:?}");
    set_quotas(json!({})).await;

    // Retention drops a day, and nothing today.
    assert_eq!(telemetry::purge(&k, Utc::now()).await.unwrap(), 0);
    let future = Utc::now() + Duration::days(telemetry::retention_days() + 3);
    assert!(telemetry::purge(&k, future).await.unwrap() >= 1);

    // ───── a business fact recorded at the site is applied once ─────
    let fact =
        Fact { fact_id: Uuid::now_v7(), kind: "wms.task.completed".into(), at_source: Utc::now(), actor: Some("pia".into()), body: json!({"task": "T1"}) };
    let state_fact = Fact {
        fact_id: Uuid::now_v7(),
        kind: "equipment.state".into(),
        at_source: Utc::now(),
        actor: None,
        body: json!({"device": bot, "state": "Stopped", "reason": "jam"}),
    };
    let mut f = gw2.sync_request();
    f.facts = vec![fact.clone(), state_fact.clone()];
    assert_eq!(gw2.sync(&t, f.clone()).await.facts_done.len(), 2);
    assert_eq!(gw2.sync(&t, f).await.facts_done.len(), 2, "acknowledged again, so the site can forget it");
    assert_eq!(events(&t, "ops.fact.wms.task.completed").await, 1, "and applied once");
    let mut tx = k.db.tenant_tx(t.tenant).await.unwrap();
    let n: i64 = sqlx::query_scalar("select count(*) from op_equipment_event where device_id = $1").bind(bot).fetch_one(&mut *tx).await.unwrap();
    tx.commit().await.unwrap();
    assert_eq!(n, 1);
    let mut wrong = gw2.sync_request();
    wrong.facts = vec![Fact { kind: "not a kind!".into(), ..fact }];
    let site_ep = k.hooks.site("ops").unwrap().clone();
    let body = serde_json::to_vec(&wrong).unwrap();
    assert!(site_ep.handle(&k, gw2.signed(&t, &body, gw2.tick(), &gw2.key)).await.is_err());

    // ───── a site on another contract exchanges nothing ─────
    let mut newer = gw2.sync_request();
    newer.contract = VERSION + 1;
    let body = serde_json::to_vec(&newer).unwrap();
    assert!(matches!(site_ep.handle(&k, gw2.signed(&t, &body, gw2.tick(), &gw2.key)).await, Err(Error::Conflict(_))));

    // ───── quarantine: it may still report, it gets no work, and what it held is held by nobody ─────
    devices::set_lifecycle(&k, &t.admin, gw2_id, Lifecycle::Quarantined, "tamper switch").await.expect("quarantined");
    let q = gw2.sync(&t, gw2.sync_request()).await;
    assert!(q.fenced && q.commands.is_empty());
    assert!(matches!(issue(&t, &t.admin, NewCommand { operation: "warehouse.move".into(), ..move_tote(gw2_id) }).await, Err(Error::Invalid(_))));
    let holders = json_of(api(&t, &t.admin, "GET", "/authority", Value::Null).await.unwrap());
    assert_eq!(holders["domains"][0]["holder"], Value::Null);
    assert_eq!(holders["domains"][0]["epoch"], json!(3));
    assert!(
        matches!(devices::set_lifecycle(&k, &t.admin, gw2_id, Lifecycle::Active, "looks fine").await, Err(Error::Invalid(_))),
        "it comes back only with a new key"
    );
    devices::set_lifecycle(&k, &t.admin, gw_id, Lifecycle::Retired, "scrapped").await.expect("retired");

    // Equipment behind a gateway has no key of its own: naming the gateway provisions it.
    let behind = id_of(
        &t.k.insert(
            &t.admin,
            "Device",
            obj(json!({"device_name": "Press", "device_code": "PRESS-9", "kind": "Machine", "site": site, "operations": [{"operation": "machine.start_job"}]})),
        )
        .await
        .unwrap(),
    );
    devices::set_lifecycle(&k, &t.admin, behind, Lifecycle::Claimed, "ours").await.unwrap();
    let alone = devices::set_lifecycle(&k, &t.admin, behind, Lifecycle::Provisioned, "says so").await;
    assert!(matches!(alone, Err(Error::Invalid(ref m)) if m.contains("enrolling a key")), "nothing is provisioned by saying so: {alone:?}");
    t.k.update(&t.admin, "Device", behind, obj(json!({"gateway": gw2_id})), None).await.expect("reached through it");
    devices::set_lifecycle(&k, &t.admin, behind, Lifecycle::Provisioned, "reached through the gateway").await.expect("provisioned");
    let dead = gw.send(&t, gw.sync_request()).await;
    assert_eq!(dead.status, 401, "a retired device's keys are gone");
}

/// What software may do on its own, and what one physical thing may have alive at once, in a
/// workspace of their own so that nothing here is counted by what the ledger's scenario expects.
/// AT-OPS-002 and 003: two gateways behind a load balancer and one charger going between them.
async fn a_charger_is_where_its_connection_is(k: &Arc<Kernel>) {
    let t = workspace(k, "charging").await;
    let site = id_of(&k.insert(&t.admin, "Site", obj(json!({"site_name": "Depot", "site_code": "depot"}))).await.unwrap());
    let (g3_id, mut g3) = gateway(&t, "GW-3", site, 33).await;
    activate(&t, g3_id).await;
    let (g4_id, mut g4) = gateway(&t, "GW-4", site, 44).await;
    activate(&t, g4_id).await;
    let cp = robot(&t, "CP-1", site).await;
    let fact = |kind: &str, device: Uuid, at: chrono::DateTime<Utc>| Fact {
        fact_id: Uuid::now_v7(),
        kind: kind.into(),
        at_source: at,
        actor: None,
        body: json!({"device": device}),
    };
    let with = |g: &Gateway, facts: Vec<Fact>, reports: Vec<Report>| SyncRequest { facts, reports, ..g.sync_request() };

    // Unpooled, the second gateway holds nothing, as ever.
    assert!(g4.sync(&t, with(&g4, vec![], vec![])).await.fenced);
    let viewer = person(&t, "vi@depot.test", &["Ops Viewer"]).await;
    assert!(matches!(api(&t, &viewer, "POST", "/authority/pool", json!({"domain": "depot", "reason": "chargers"})).await, Err(Error::Forbidden(_))));
    assert!(authority::pool(k, &t.admin, "depot", " ").await.is_err(), "the reason is required");
    let epoch = authority::pool(k, &t.admin, "depot", "chargers call whichever gateway they are sent to").await.expect("pooled");
    assert_eq!(authority::pool(k, &t.admin, "depot", "again").await.unwrap(), epoch);
    (g3.epoch, g4.epoch) = (epoch, epoch);
    assert!(!g3.sync(&t, with(&g3, vec![], vec![])).await.fenced && !g4.sync(&t, with(&g4, vec![], vec![])).await.fenced, "both work under one epoch");

    // Nothing is connected, so nobody is given anything.
    let first = issue(&t, &t.admin, move_tote(cp)).await.unwrap();
    assert!(g3.sync(&t, with(&g3, vec![], vec![])).await.commands.is_empty());
    assert!(g4.sync(&t, with(&g4, vec![], vec![])).await.commands.is_empty());

    // Only the gateway holding the connection gets it, whoever asks first.
    let t0 = Utc::now();
    let opened = with(&g3, vec![fact("connection.opened", cp, t0)], vec![]);
    let got = g3.sync(&t, opened.clone()).await;
    assert_eq!(got.commands.iter().map(|c| c.id).collect::<Vec<_>>(), [first.id]);
    assert!(g4.sync(&t, with(&g4, vec![], vec![])).await.commands.is_empty(), "a gateway that has no socket gets nothing to send");

    // A gateway that was not given it cannot say how it went.
    let mut held = with(&g3, vec![], vec![]);
    held.held = vec![first.id];
    g3.sync(&t, held).await;
    let false_ack = g4.report(first.id, State::Completed);
    let answer = g4.sync(&t, with(&g4, vec![], vec![false_ack.clone()])).await;
    assert!(answer.reports_refused.iter().any(|(id, why)| *id == false_ack.report_id && why.contains("another gateway")), "{answer:?}");
    assert_eq!(state(&t, first.id).await, "Queued");
    let g3_accepts = g3.report(first.id, State::Accepted);
    g3.sync(&t, with(&g3, vec![], vec![g3_accepts])).await;
    assert_eq!(state(&t, first.id).await, "Accepted");

    // Sent and never heard of again: a gateway can act on a command and die before it can say so.
    let unconfirmed = issue(&t, &t.admin, NewCommand { payload: json!({"tote": "T-3", "to": "PACK-3"}), ..move_tote(cp) }).await.unwrap();
    assert!(g3.sync(&t, with(&g3, vec![], vec![])).await.commands.iter().any(|c| c.id == unconfirmed.id));

    // It calls the other gateway. What the first had started may have happened.
    let moved = t0 + Duration::seconds(10);
    g4.sync(&t, with(&g4, vec![fact("connection.opened", cp, moved)], vec![])).await;
    assert_eq!(state(&t, first.id).await, "OutcomeUnknown");
    assert_eq!(state(&t, unconfirmed.id).await, "OutcomeUnknown", "giving this to the next gateway could start it twice");
    let second = issue(&t, &t.admin, NewCommand { payload: json!({"tote": "T-2", "to": "PACK-2"}), ..move_tote(cp) }).await.unwrap();

    // The old gateway noticing its socket died says nothing about the new connection.
    g3.sync(&t, with(&g3, vec![fact("connection.closed", cp, moved + Duration::seconds(5))], vec![])).await;
    assert!(g3.sync(&t, with(&g3, vec![], vec![])).await.commands.is_empty(), "the old connection is given no new work");
    let got = g4.sync(&t, with(&g4, vec![], vec![])).await;
    assert_eq!(got.commands.iter().map(|c| c.id).collect::<Vec<_>>(), [second.id], "the mapping stayed");

    // Nor does an old journal replayed late take it back.
    g3.sync(&t, with(&g3, vec![fact("connection.opened", cp, t0 + Duration::seconds(5))], vec![])).await;
    let shown = json_of(api(&t, &t.admin, "GET", "/connections", Value::Null).await.unwrap());
    let row = &shown["connections"][0];
    assert_eq!((&row["gateway_code"], &row["generation"], &row["closed_at"]), (&json!("GW-4"), &json!(2), &Value::Null), "{shown}");

    // Its command's report joins the history and changes nothing: a person says what happened.
    let late = g3.report(first.id, State::Completed);
    g3.sync(&t, with(&g3, vec![], vec![late])).await;
    assert_eq!(state(&t, first.id).await, "OutcomeUnknown");

    // AT-OPS-013: the workspace has used today's allowance, in the middle of a session. Readings wait.
    // A stop, and everything said about how work went, do not.
    let mut tx = k.db.system_tenant_tx(t.tenant).await.unwrap();
    sqlx::query("update tenant set quotas = $2 where id = $1").bind(t.tenant).bind(json!({"measurements_per_day": 0})).execute(&mut *tx).await.unwrap();
    tx.commit().await.unwrap();
    let stop = issue(&t, &t.admin, NewCommand { payload: json!({"tote": "stop", "to": "here"}), ..move_tote(cp) }).await.unwrap();
    let accepted = g4.report(second.id, State::Accepted);
    let mut busy = with(&g4, vec![fact("edge.transaction", cp, Utc::now())], vec![accepted.clone()]);
    busy.measurements = vec![Measurement {
        device_id: cp,
        metric: "energy".into(),
        value: 1.0,
        unit: None,
        source_time: Utc::now(),
        boot: g4.boot,
        seq: 1,
        quality: Quality::Good,
        class: Class::Sample,
    }];
    let answer = g4.sync(&t, busy).await;
    assert_eq!((answer.measurements_stored, answer.measurements_held), (0, true), "readings wait at the gateway");
    assert!(answer.lease.is_some() && answer.reports_done.contains(&accepted.report_id) && answer.facts_done.len() == 1, "{answer:?}");
    assert!(answer.commands.iter().any(|c| c.id == stop.id), "and a stop is delivered: {answer:?}");
    let mut tx = k.db.system_tenant_tx(t.tenant).await.unwrap();
    sqlx::query("update tenant set quotas = '{}' where id = $1").bind(t.tenant).execute(&mut *tx).await.unwrap();
    tx.commit().await.unwrap();

    // AT-OPS-014: a client that went away reads what it missed from wherever it comes back, and one
    // holding a position this history never reached is told to start again.
    let seen = commands::describe(k, &t.admin, second.id).await.unwrap();
    let cursor = seen["cursor"].as_i64().unwrap();
    assert_eq!(commands::describe_from(k, &t.admin, second.id, Some(cursor)).await.unwrap()["history"], json!([]));
    let done = g4.report(second.id, State::Completed);
    g4.sync(&t, with(&g4, vec![], vec![done])).await;
    let back = commands::describe_from(k, &t.admin, second.id, Some(cursor)).await.unwrap();
    assert_eq!((&back["state"], back["history"].as_array().unwrap().len()), (&json!("Completed"), 1), "{back}");
    assert_eq!(back["resync_required"], Value::Null);
    let lost = commands::describe_from(k, &t.admin, second.id, Some(cursor + 1_000_000)).await.unwrap();
    assert_eq!((&lost["resync_required"], &lost["state"]), (&json!(true), &json!("Completed")), "and is given the state to start from");

    // A gateway that stops being trusted loses what is connected to it, and the device can start again.
    devices::set_lifecycle(k, &t.admin, g4_id, Lifecycle::Quarantined, "lost").await.expect("quarantined");
    let shown = json_of(api(&t, &t.admin, "GET", "/connections", Value::Null).await.unwrap());
    assert!(shown["connections"][0]["closed_at"].is_string(), "{shown}");
}

async fn envelopes_and_exclusive_work(k: &Arc<Kernel>) {
    let t = workspace(k, "bounded").await;
    let site = id_of(&k.insert(&t.admin, "Site", obj(json!({"site_name": "Bounded", "site_code": "bounded"}))).await.unwrap());
    let (gw_id, gw) = gateway(&t, "GW-9", site, 9).await;
    activate(&t, gw_id).await;
    let bot = robot(&t, "BOT-1", site).await;
    let manager = person(&t, "mo@north.test", &["Ops Manager"]).await;
    let second = person(&t, "ann@north.test", &["Ops Manager"]).await;
    let force = NewCommand { operation: "door.force".into(), payload: json!({"door": 3}), ..move_tote(bot) };
    let envelope = k
        .insert(&manager, "AutomationEnvelope", obj(json!({"envelope_name": "Moves", "site": site, "operation": "warehouse.move", "max_per_hour": 2, "valid_until": (Utc::now() + Duration::hours(1)).to_rfc3339()})))
        .await
        .expect("envelope");

    let outside = async |id: Uuid| -> String {
        let seen = json_of(api(&t, &t.admin, "GET", &format!("/commands/{id}"), Value::Null).await.unwrap());
        seen["history"].as_array().unwrap().iter().find_map(|e| e["detail"]["outside"].as_str()).unwrap_or_default().to_string()
    };
    // Whoever turns it on, or changes it while it is on, approves it: here never the one who wrote it.
    let envelope_set = async |v: Value| k.update(&second, "AutomationEnvelope", id_of(&envelope), obj(v), None).await.expect("changed");

    // ───── A6: one person cannot make one, and nobody one that limits nothing ─────
    let switch_on = async |by: &Ctx| k.update(by, "AutomationEnvelope", id_of(&envelope), obj(json!({"enabled": true})), None).await;
    let limitless = switch_on(&second).await;
    assert!(matches!(&limitless, Err(Error::Validation(v)) if v[0].field == "limits"), "an envelope with no limit approves every payload: {limitless:?}");
    k.update(&manager, "AutomationEnvelope", id_of(&envelope), obj(json!({"limits": [{"parameter": "to"}]})), None).await.expect("a limit, while it is off");
    let own = switch_on(&manager).await;
    assert!(matches!(&own, Err(Error::Forbidden(_))), "nobody approves what they wrote: {own:?}");

    // ───── an envelope is more than a rate: where, what, when and how much ─────
    envelope_set(json!({"enabled": true, "max_per_hour": 1000})).await;
    assert_eq!(k.get(&t.admin, "AutomationEnvelope", id_of(&envelope), false).await.unwrap()["approved_by"], json!("ann@north.test"), "whoever turned it on");
    let ai = issue(&t, &manager, NewCommand { issuer: Issuer::Ai, ..move_tote(bot) }).await.unwrap();
    assert_eq!(ai.state, State::Proposed, "an envelope for rules says nothing about agents");
    assert!(outside(ai.id).await.contains("does not cover agents"));
    envelope_set(json!({"agents": true})).await;
    assert_eq!(issue(&t, &manager, NewCommand { issuer: Issuer::Ai, ..move_tote(bot) }).await.unwrap().state, State::Queued, "until a person says so");

    let other_bot = robot(&t, "BOT-OTHER", site).await;
    envelope_set(json!({"devices": [{"device": bot}]})).await;
    let elsewhere = issue(&t, &manager, NewCommand { issuer: Issuer::Automation, ..move_tote(other_bot) }).await.unwrap();
    assert_eq!(elsewhere.state, State::Proposed);
    assert!(outside(elsewhere.id).await.contains("not one of its devices"), "only the devices it names");
    assert_eq!(issue(&t, &manager, NewCommand { issuer: Issuer::Automation, ..move_tote(bot) }).await.unwrap().state, State::Queued);

    envelope_set(json!({"limits": [{"parameter": "to", "allowed": "PACK-1, PACK-2"}, {"parameter": "qty", "max_value": 30}]})).await;
    let payload = |to: &str, qty: i64| NewCommand { issuer: Issuer::Automation, payload: json!({"to": to, "qty": qty}), ..move_tote(bot) };
    assert_eq!(issue(&t, &manager, payload("PACK-2", 30)).await.unwrap().state, State::Queued, "inside every limit");
    let wrong_place = issue(&t, &manager, payload("DOCK-9", 1)).await.unwrap();
    assert!(outside(wrong_place.id).await.contains("not one of those approved"), "a destination nobody approved");
    let too_many = issue(&t, &manager, payload("PACK-1", 31)).await.unwrap();
    assert_eq!(too_many.state, State::Proposed, "a quantity past its limit");
    let unsaid = issue(&t, &manager, NewCommand { issuer: Issuer::Automation, ..move_tote(bot) }).await.unwrap();
    assert!(outside(unsaid.id).await.contains("does not say qty"), "what it does not say cannot be judged");
    envelope_set(json!({"limits": [{"parameter": "to"}]})).await;

    envelope_set(json!({"equipment_state": "Idle"})).await;
    let unheard = issue(&t, &manager, NewCommand { issuer: Issuer::Automation, ..move_tote(bot) }).await.unwrap();
    assert!(outside(unheard.id).await.contains("not known to be Idle"), "silence is not a state");
    let mut tx = k.db.tenant_tx(t.tenant).await.unwrap();
    sqlx::query("insert into op_equipment_event (tenant_id, device_id, at, state, fact_id) values ($1, $2, now(), 'Idle', $3)")
        .bind(t.tenant)
        .bind(bot)
        .bind(Uuid::now_v7())
        .execute(&mut *tx)
        .await
        .unwrap();
    tx.commit().await.unwrap();
    assert_eq!(issue(&t, &manager, NewCommand { issuer: Issuer::Automation, ..move_tote(bot) }).await.unwrap().state, State::Queued);
    envelope_set(json!({"equipment_state": ""})).await;

    envelope_set(json!({"evidence_metric": "aisle.clear", "evidence_max_age_secs": 120})).await;
    let blind = issue(&t, &manager, NewCommand { issuer: Issuer::Automation, ..move_tote(bot) }).await.unwrap();
    assert!(outside(blind.id).await.contains("nothing recent"), "no reading, no evidence");
    let reading = |at: chrono::DateTime<Utc>, seq: i64| Measurement {
        device_id: bot,
        metric: "aisle.clear".into(),
        value: 80.0,
        unit: None,
        source_time: at,
        boot: Uuid::now_v7(),
        seq,
        quality: Quality::Good,
        class: Class::Sample,
    };
    let mut old = gw.sync_request();
    old.measurements = vec![reading(Utc::now() - Duration::hours(1), 1)];
    gw.sync(&t, old).await;
    let stale = issue(&t, &manager, NewCommand { issuer: Issuer::Automation, ..move_tote(bot) }).await.unwrap();
    assert_eq!(stale.state, State::Proposed, "an hour old is not recent");
    let mut new = gw.sync_request();
    new.measurements = vec![reading(Utc::now(), 2)];
    gw.sync(&t, new).await;
    assert_eq!(issue(&t, &manager, NewCommand { issuer: Issuer::Automation, ..move_tote(bot) }).await.unwrap().state, State::Queued, "a fresh one is");
    envelope_set(json!({"evidence_metric": ""})).await;

    let mut tx = k.db.tenant_tx(t.tenant).await.unwrap();
    let unfinished: i64 = sqlx::query_scalar("select count(*) from op_command where approval_ref = $1 and state = 'Queued'")
        .bind(format!("envelope:{}", id_of(&envelope)))
        .fetch_one(&mut *tx)
        .await
        .unwrap();
    tx.commit().await.unwrap();
    envelope_set(json!({"max_in_progress": unfinished})).await;
    let busy = issue(&t, &manager, NewCommand { issuer: Issuer::Automation, ..move_tote(bot) }).await.unwrap();
    assert!(outside(busy.id).await.contains("have not finished"), "a budget of work in hand, not only of starts");
    envelope_set(json!({"max_in_progress": null})).await;

    k.insert(&manager, "AutomationEnvelope", obj(json!({"envelope_name": "Doors", "site": site, "operation": "door.force", "agents": true, "max_per_hour": 100, "valid_until": (Utc::now() + Duration::hours(1)).to_rfc3339()})))
        .await
        .expect("doors");
    let door = issue(&t, &manager, NewCommand { issuer: Issuer::Ai, ..force.clone() }).await.unwrap();
    assert_eq!(door.state, State::Proposed, "what needs a second person each time is not decided in advance");
    assert!(outside(door.id).await.contains("second person"));

    // ───── an operation that belongs to an app's own gates ─────
    let press = id_of(
        &k.insert(
            &t.admin,
            "Device",
            obj(json!({"device_name": "Press", "device_code": "PRESS-9", "kind": "Machine", "site": site, "operations": [{"operation": "machine.start_job", "engine_only": true}]})),
        )
        .await
        .unwrap(),
    );
    devices::set_lifecycle(k, &t.admin, press, Lifecycle::Claimed, "ours").await.unwrap();
    enroll(&t, press, b'P').await;
    activate(&t, press).await;
    let start = NewCommand { operation: "machine.start_job".into(), payload: json!({"job": 412}), ..move_tote(press) };
    for issuer in [Issuer::Person, Issuer::Automation, Issuer::Ai] {
        let asked = issue(&t, &manager, NewCommand { issuer, ..start.clone() }).await;
        assert!(asked.is_err_and(|e| e.to_string().contains("goes through the app")), "only through the app that owns it");
    }
    assert_eq!(issue(&t, &manager, NewCommand { issuer: Issuer::Engine, ..start.clone() }).await.unwrap().state, State::Queued);

    // ───── one physical thing, one live command ─────
    let held = |n: &str| NewCommand { issuer: Issuer::Engine, dedupe_key: Some(format!("attempt:{n}")), ..move_tote(other_bot) };
    let exclusive = async |cmd: NewCommand, key: &str| {
        let mut tx = t.k.db.tenant_tx(t.tenant).await.unwrap();
        let issued = commands::issue_exclusive(&mut tx, &manager, cmd, key).await.unwrap();
        tx.commit().await.unwrap();
        issued
    };
    let first = exclusive(held("0"), "wms-task:1").await;
    let second = exclusive(held("1"), "wms-task:1").await;
    assert_eq!((second.id, second.repeated), (first.id, true), "another attempt while the first is alive is the first");
    devices::set_lifecycle(k, &t.admin, other_bot, Lifecycle::Maintenance, "a wheel").await.unwrap();
    assert_eq!(exclusive(held("0"), "wms-task:1").await.id, first.id, "a repeat gets its first answer, whatever has happened to the device since");
    devices::set_lifecycle(k, &t.admin, other_bot, Lifecycle::Active, "mended").await.unwrap();
    let (a, b) = {
        let (one, two) = (t.k.clone(), t.k.clone());
        let (ctx1, ctx2) = (manager.clone(), manager.clone());
        let tenant = t.tenant;
        let race = |k: Arc<Kernel>, ctx: Ctx, n: &'static str, target: Uuid| async move {
            let mut tx = k.db.tenant_tx(tenant).await.unwrap();
            let cmd = NewCommand { issuer: Issuer::Engine, dedupe_key: Some(format!("race:{n}")), ..move_tote(target) };
            let issued = commands::issue_exclusive(&mut tx, &ctx, cmd, "wms-task:2").await.unwrap();
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
            tx.commit().await.unwrap();
            issued
        };
        tokio::join!(race(one, ctx1, "a", other_bot), race(two, ctx2, "b", other_bot))
    };
    assert_eq!(a.id, b.id, "two at once write one");
    assert!(a.repeated != b.repeated, "and one of them is told it repeated");
    let cancelled = api(&t, &manager, "POST", &format!("/commands/{}/cancel", first.id), json!({"reason": "not needed"})).await;
    cancelled.expect("stopped before it left");
    let again = exclusive(held("1"), "wms-task:1").await;
    assert!(!again.repeated && again.id != first.id, "once it has ended, the next attempt is its own");
}

/// A1: whoever asks in person, or an agent in their name, needs the dispatch role and a site that admits
/// them, in the ledger itself: another app writing commands (Edge's bulk command does, for up to 500
/// devices) cannot skip either. An app's engine answers for its own gates.
async fn the_ledger_asks_who_is_asking(k: &Arc<Kernel>) {
    let t = workspace(k, "guarded").await;
    let site = id_of(&k.insert(&t.admin, "Site", obj(json!({"site_name": "Cleanroom", "site_code": "clean"}))).await.unwrap());
    let (gw_id, _gw) = gateway(&t, "GW-C", site, 21).await;
    activate(&t, gw_id).await;
    let fan = robot(&t, "FAN-1", site).await;
    let members = json!([{"user_email": "member@guarded.test"}, {"user_email": "setup@guarded.test"}]);
    k.update(&t.admin, "Site", site, obj(json!({"restricted": true, "members": members})), None).await.expect("members only");
    let outsider = person(&t, "contractor@guarded.test", &["Ops Dispatcher"]).await;
    let setup = person(&t, "setup@guarded.test", &["Device Administrator", "Ops Viewer"]).await;
    let member = person(&t, "member@guarded.test", &["Ops Dispatcher"]).await;
    let written = async || -> i64 {
        let mut tx = k.db.tenant_tx(t.tenant).await.unwrap();
        let n = sqlx::query_scalar("select count(*) from op_command where target_id = $1").bind(fan).fetch_one(&mut *tx).await.unwrap();
        tx.commit().await.unwrap();
        n
    };
    // As another app calls it: straight to the write function, with the caller's own context.
    for issuer in [Issuer::Person, Issuer::Ai] {
        let asked = issue(&t, &outsider, NewCommand { issuer, ..move_tote(fan) }).await;
        assert!(matches!(asked, Err(Error::NotFound(_))), "a members-only site is closed to whoever it does not list, as {issuer:?}: {asked:?}");
        let asked = issue(&t, &setup, NewCommand { issuer, ..move_tote(fan) }).await;
        assert!(matches!(asked, Err(Error::Forbidden(_))), "configuring a device is not dispatching to it, as {issuer:?}: {asked:?}");
    }
    assert_eq!(written().await, 0, "and nothing was written");
    assert_eq!(issue(&t, &member, move_tote(fan)).await.unwrap().state, State::Queued, "a dispatcher the site lists");
    // An engine releasing its own work (a warehouse task a person released there) is not asked again.
    let mut tx = k.db.tenant_tx(t.tenant).await.unwrap();
    let engine = commands::issue_exclusive(&mut tx, &outsider, NewCommand { issuer: Issuer::Engine, ..move_tote(fan) }, "wms-task:7").await.unwrap();
    tx.commit().await.unwrap();
    assert_eq!(engine.state, State::Queued);
    assert_eq!(written().await, 2);

    // A18: an administrator reads and configures here without a role, and dispatches, approves and settles
    // only with one, which they can give themselves.
    let it = k.create_user(&t.admin, "it@guarded.test", "IT", Some("Correct-Horse-9"), &[], true).await.unwrap();
    let it_admin = k.load_ctx(t.tenant, it, None, "it".into()).await.unwrap();
    let asked = issue(&t, &it_admin, move_tote(fan)).await;
    assert!(matches!(asked, Err(Error::Forbidden(_))), "an administrator without the role does not dispatch: {asked:?}");
    let door = issue(&t, &member, NewCommand { operation: "door.force".into(), payload: json!({"door": 1}), ..move_tote(fan) }).await.unwrap();
    assert_eq!(door.state, State::Proposed);
    assert!(matches!(api(&t, &it_admin, "POST", &format!("/commands/{}/approve", door.id), Value::Null).await, Err(Error::Forbidden(_))), "nor approves");
    assert!(api(&t, &it_admin, "GET", "/overview", Value::Null).await.is_ok(), "reading is theirs");
    let pin = api(&t, &it_admin, "POST", "/operators/pin", json!({"site": site, "email": "member@guarded.test", "pin": "204060"})).await;
    assert!(pin.is_ok_and(|r| r.status == 204), "and configuring");
    k.set_user_roles(&t.admin, it, &["Ops Dispatcher".into()]).await.unwrap();
    let it_admin = k.load_ctx(t.tenant, it, None, "it".into()).await.unwrap();
    assert_eq!(issue(&t, &it_admin, move_tote(fan)).await.unwrap().state, State::Queued, "given the role, they dispatch");
}

/// A device that exists and is not active.
/// `ctx`'s person at a screen, as the server makes one for the browser's session (what managing agents asks for).
async fn at_screen(t: &T, ctx: &Ctx) -> Ctx {
    use ferrum_kernel::zones::{Credential, Entry, Placed, Zones};
    let entry = Arc::new(Entry { zones: Arc::new(Zones::default()), placed: Placed::Nowhere, address: "10.1.2.3".into(), credential: Credential::Cookie });
    t.k.request_ctx_as(ctx.tenant, ctx.user, None, ctx.request_id.clone(), &entry, true).await.expect("at a screen")
}

/// AG-9: an agent proposes through `ops.device.propose_command` and the gate, as its grants and its classes say: a grant
/// without Device, or operations not naming it, refuse it; a class that needs a person keeps a request and issues
/// nothing; allowed, it proposes (never more than a proposal) with its receipt.
async fn ops_propose_needs_the_grant_and_the_class(t: &T, dispatcher: &Ctx, bot: Uuid) {
    use ferrum_mcp::ToolProvider;
    let k = &t.k;
    let admin = at_screen(t, &t.admin).await;
    k.update_tenant_settings(&admin, &obj(json!({"agents": {"enabled": true}}))).await.expect("agents on here");
    let admin = &admin;
    let agent = |fields: Value| async move {
        let mut all = json!({"name": format!("Proposer {}", &Uuid::now_v7().simple().to_string()[20..]), "owner": dispatcher.user});
        for (key, v) in fields.as_object().cloned().unwrap_or_default() {
            all[key] = v;
        }
        let made = k.create_agent(admin, &all).await.expect("an agent");
        let id: Uuid = made["id"].as_str().unwrap().parse().unwrap();
        (id, k.agent_ctx(dispatcher, id).await.expect("its context"))
    };
    let propose = |id: Uuid, actx: Ctx, key: &'static str| async move {
        let read = ferrum_ops::mcp::OpsTools.call(k, dispatcher, "ops_overview", &json!({})).await.unwrap().unwrap()["server_time"].clone();
        let args = json!({"target": bot, "operation": "warehouse.move", "reason": "Aisle 4 is congested", "evidence_at": read, "idempotency_key": key});
        let trace = ferrum_kernel::Trace { agent: Arc::new(std::sync::OnceLock::from(id)), ..Default::default() };
        trace.scope(async { ferrum_ops::mcp::OpsTools.call(k, &actx, "ops_propose", &args).await.expect("ops_propose is its tool") }).await
    };
    // No grant reaching Device: refused, nothing proposed.
    let (id, actx) = agent(json!({"grants": {"entities": {"Site": ["read"]}}})).await;
    assert!(propose(id, actx, "agent-propose-1").await.is_err(), "an agent whose grants do not reach Device proposes nothing");
    // Operations named, but not this one: refused.
    let (id, actx) = agent(json!({"grants": {"entities": {"*": ["read"]}, "operations": ["ops.site.*"]}})).await;
    assert!(propose(id, actx, "agent-propose-2").await.is_err(), "an agent whose operations do not name propose_command proposes nothing");
    // Its class needing a person: a request waits, and no command is issued.
    let (id, actx) = agent(json!({"classes": {"transactional": "needs_person"}})).await;
    let asked = propose(id, actx, "agent-propose-3").await.expect("asked");
    assert_eq!((asked["request"]["status"].clone(), asked["result"].clone()), (json!("pending"), Value::Null), "a person decides first: {asked}");
    // An envelope in force sends it to the device at once: external, which a workspace's default asks a person for (L11).
    let (id, actx) = agent(json!({})).await;
    let asked = propose(id, actx, "agent-propose-5").await.expect("asked");
    assert!(asked["request"]["reason"].as_str().is_some_and(|r| r.contains("external")), "external needs a person by default: {asked}");
    // Granted and allowed: a proposal, never more, with the gate's receipt.
    let (id, actx) = agent(json!({"classes": {"external": "allowed"}})).await;
    let done = propose(id, actx, "agent-propose-4").await.expect("proposed");
    assert_eq!(
        (done["capability"].clone(), done["result"]["state"].clone(), done["request"].clone()),
        (json!("ops.device.propose_command"), json!("Proposed"), Value::Null),
        "an agent's proposal waits for a person or an envelope: {done}"
    );
}

/// Review M4, M10: approving or refusing a device command is a person's at a screen: inside an agent's call, as a key,
/// the assistant, an automation, the system or a job run as the workspace, each is refused by name before anything is
/// read (guards: ops-approve-person, ops-refuse-person).
async fn ops_decisions_are_a_persons(t: &T, dispatcher: &Ctx) {
    use ferrum_kernel::ctx::Made;
    let screen = at_screen(t, dispatcher).await;
    let raised = Ctx::system_for(&screen);
    let agent = Some(Uuid::now_v7());
    let contexts = [
        ("an agent", screen.clone(), agent),
        ("a key", Ctx { made: Made::Key, ..screen.clone() }, None),
        ("the assistant", Ctx { made: Made::Assistant, ..screen.clone() }, None),
        ("an automation", Ctx { made: Made::Automation, ..screen.clone() }, None),
        ("the system", raised.clone(), None),
        ("a job run as the workspace", Ctx { made: Made::Job, ..raised }, None),
    ];
    let at_screen_only = |r: Result<(), Error>, who: &str, what: &str| {
        assert!(matches!(&r, Err(Error::Refused { code: "at_screen", .. })), "{what} as {who} is refused at_screen: {r:?}");
    };
    for (who, ctx, agent) in contexts {
        let trace = ferrum_kernel::Trace { agent: Arc::new(agent.map(std::sync::OnceLock::from).unwrap_or_default()), ..Default::default() };
        let mut tx = t.k.db.tenant_tx(t.tenant).await.unwrap();
        let approved = trace.clone().scope(commands::approve(&mut tx, &ctx, Uuid::now_v7())).await.map(|_| ());
        at_screen_only(approved, who, "approving a device command");
        let refused = trace.scope(commands::refuse(&mut tx, &ctx, Uuid::now_v7(), "no")).await;
        at_screen_only(refused, who, "refusing a device command");
        tx.rollback().await.unwrap();
    }
}

async fn idle_free(t: &T, site: Uuid) -> Uuid {
    id_of(
        &t.k.insert(&t.admin, "Device", obj(json!({"device_name": "Idle", "device_code": format!("IDLE-{}", Uuid::now_v7()), "kind": "Robot", "site": site})))
            .await
            .unwrap(),
    )
}

async fn person(t: &T, email: &str, roles: &[&str]) -> Ctx {
    let id =
        t.k.create_user(&t.admin, email, "Someone", Some("Correct-Horse-9"), &roles.iter().map(|r| r.to_string()).collect::<Vec<_>>(), false)
            .await
            .expect("user");
    t.k.load_ctx(t.tenant, id, None, "it".into()).await.unwrap()
}
