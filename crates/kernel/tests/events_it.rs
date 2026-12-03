//! How events travel, against a real PostgreSQL (`FERRUM_TEST_DATABASE_URL`; the database is reset
//! first): one workspace's backlog does not hold up another's, urgent mail goes first, a chain of
//! events can be followed from the request that started it, dead events can be replayed, and a
//! slow webhook endpoint holds no transaction open.

use async_trait::async_trait;
use ferrum_kernel::outbox::{self, Event, PRIORITY_BULK};
use ferrum_kernel::tenant::NewTenant;
use ferrum_kernel::{Db, DbConfig, Error, EventSink, HookRegistry, Kernel, KernelSettings, Result, Trace};
use ferrum_meta::Catalog;
use serde_json::{Value, json};
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use uuid::Uuid;

/// Fails `flaky` events while told to, and answers `chain.start` with `chain.next`.
struct Sink {
    fail: AtomicBool,
    second: AtomicUsize,
}

#[async_trait]
impl EventSink for Sink {
    async fn on_event(&self, k: &Kernel, ev: &Event) -> Result<()> {
        if ev.topic == "flaky" && self.fail.load(Ordering::SeqCst) {
            return Err(Error::Unavailable("the provider is down".into()));
        }
        // While this one runs, the rest of its batch passes to another worker, as it does when a
        // claim runs out.
        if ev.topic == "lease.first" {
            let mut tx = k.db.system_tx().await?;
            sqlx::query("update outbox set available_at = now() + interval '1 hour' where tenant_id = $1 and topic = 'lease.second'")
                .bind(ev.tenant_id)
                .execute(&mut *tx)
                .await?;
            tx.commit().await?;
        }
        if ev.topic == "lease.second" {
            self.second.fetch_add(1, Ordering::SeqCst);
        }
        if ev.topic == "chain.start" {
            let mut tx = k.db.tenant_tx(ev.tenant_id).await?;
            outbox::enqueue(&mut tx, ev.tenant_id, "chain.next", None, None, json!({})).await?;
            tx.commit().await?;
        }
        Ok(())
    }
}

/// Hears every event, and says how often it heard each.
#[derive(Default)]
struct Tally(std::sync::Mutex<Vec<i64>>);

#[async_trait]
impl EventSink for Tally {
    async fn on_event(&self, _: &Kernel, ev: &Event) -> Result<()> {
        self.0.lock().unwrap().push(ev.id);
        Ok(())
    }
}

impl Tally {
    fn times(&self, event: i64) -> usize {
        self.0.lock().unwrap().iter().filter(|e| **e == event).count()
    }
}

/// The newest event of a topic.
async fn last(k: &Kernel, topic: &str) -> i64 {
    let mut tx = k.db.system_tx().await.unwrap();
    sqlx::query_scalar("select max(id) from outbox where topic = $1").bind(topic).fetch_one(&mut *tx).await.unwrap()
}

async fn workspace(k: &Kernel, slug: &str) -> Uuid {
    workspace_with(k, slug, &[]).await
}

async fn workspace_with(k: &Kernel, slug: &str, packages: &[&str]) -> Uuid {
    k.create_tenant(NewTenant {
        slug: slug.into(),
        name: slug.into(),
        admin_email: format!("admin@{slug}.test"),
        admin_password: "Correct-Horse-9".into(),
        admin_name: None,
        packages: packages.iter().map(|p| p.to_string()).collect(),
        settings: None,
    })
    .await
    .expect("workspace")
}

async fn emit(k: &Kernel, tenant: Uuid, topic: &str, n: usize) {
    let mut tx = k.db.tenant_tx(tenant).await.unwrap();
    for _ in 0..n {
        outbox::enqueue(&mut tx, tenant, topic, None, None, json!({})).await.unwrap();
    }
    tx.commit().await.unwrap();
}

async fn pending(k: &Kernel, tenant: Uuid, topic: &str) -> i64 {
    let mut tx = k.db.system_tx().await.unwrap();
    sqlx::query_scalar("select count(*) from outbox where tenant_id = $1 and topic = $2 and processed_at is null")
        .bind(tenant)
        .bind(topic)
        .fetch_one(&mut *tx)
        .await
        .unwrap()
}

async fn drain(k: &Kernel) {
    while k.dispatch_outbox_once().await.unwrap() > 0 {}
}

#[test]
fn events_travel_fairly_and_can_be_followed() {
    let rt = tokio::runtime::Builder::new_multi_thread().enable_all().thread_stack_size(16 << 20).build().unwrap();
    rt.block_on(async { tokio::spawn(scenario()).await.unwrap() });
}

async fn scenario() {
    let url = std::env::var("FERRUM_TEST_DATABASE_URL").unwrap_or_else(|_| "postgres://ferrum:ferrum@localhost:5432/ferrum_test".into());
    let db = Db::connect(DbConfig { url: url.clone(), max_connections: 10, ..Default::default() }).await.expect("connect");
    sqlx::raw_sql("drop schema if exists public cascade; drop schema if exists vault cascade; create schema public;").execute(&db.pool).await.expect("reset");
    // The vault opened as a server opens it: a webhook's signing secret is kept there.
    let opener = ferrum_kernel::vault::Opener {
        database_url: url,
        file: "/nonexistent/root.key".into(),
        kdf: ferrum_kernel::vault::Kdf { m_kib: 64, t: 1, p: 1 },
        ..Default::default()
    };
    ferrum_kernel::vault::open(&db, opener, false).await.expect("the vault");
    let catalog = Catalog::load_dir(&Path::new(env!("CARGO_MANIFEST_DIR")).join("../../packages")).expect("catalog");
    let sink = Arc::new(Sink { fail: AtomicBool::new(false), second: AtomicUsize::new(0) });
    let tally = Arc::new(Tally::default());
    let mut hooks = HookRegistry::default();
    hooks.add_event_sink(tally.clone());
    hooks.add_event_sink(sink.clone());
    // An app's sink, registered as the server registers an app: for the workspaces that have one of its packages.
    let journeys = Arc::new(Tally::default());
    hooks.app("journeys", &["contacts".to_string()], |h| {
        h.add_event_sink(journeys.clone());
    });
    let settings = KernelSettings { webhooks_allow_private: true, ..Default::default() };
    let k = Kernel::boot(db, catalog, hooks, settings, None).await.expect("boot");
    let (loud, quiet) = (workspace(&k, "loud").await, workspace(&k, "quiet").await);
    drain(&k).await;

    // ───────────── a batch that outlives its claim ─────────────
    emit(&k, quiet, "lease.first", 1).await;
    emit(&k, quiet, "lease.second", 1).await;
    k.dispatch_outbox_once().await.unwrap();
    assert_eq!(pending(&k, quiet, "lease.first").await, 0);
    assert_eq!(sink.second.load(Ordering::SeqCst), 0, "what passed to another worker is not handled here too");
    assert_eq!(pending(&k, quiet, "lease.second").await, 1, "and stays theirs to finish");
    let mut tx = k.db.system_tx().await.unwrap();
    sqlx::query("update outbox set available_at = now() where topic = 'lease.second'").execute(&mut *tx).await.unwrap();
    tx.commit().await.unwrap();
    drain(&k).await;
    assert_eq!(sink.second.load(Ordering::SeqCst), 1, "when that claim runs out too, it is handled, once");

    // ───────────── one workspace's backlog does not hold up another's ─────────────
    emit(&k, loud, "backlog", 500).await;
    emit(&k, quiet, "reset", 1).await;
    assert!(k.dispatch_outbox_once().await.unwrap() <= 11, "a workspace gets a share of a batch");
    assert_eq!(pending(&k, quiet, "reset").await, 0, "the quiet workspace's event went in the first batch, behind 500 of the other's");
    assert!(pending(&k, loud, "backlog").await >= 490, "and the backlog waits its turn");

    // ───────────── within a workspace, what someone is waiting for goes first ─────────────
    let mut tx = k.db.tenant_tx(loud).await.unwrap();
    k.queue_mail(&mut tx, loud, "pat@loud.test", "Your sign-in code", "<p>123456</p>").await.unwrap();
    tx.commit().await.unwrap();
    let mailed = |k: Arc<Kernel>| async move {
        let mut tx = k.db.system_tx().await.unwrap();
        let (priority, attempts): (i16, i32) =
            sqlx::query_as("select priority, attempts from outbox where topic = $1").bind(outbox::MAIL_TOPIC).fetch_one(&mut *tx).await.unwrap();
        (priority, attempts)
    };
    assert_eq!(mailed(k.clone()).await.0, outbox::PRIORITY_URGENT);
    k.dispatch_outbox_once().await.unwrap();
    assert_eq!(mailed(k.clone()).await.1, 1, "tried in the next batch, though it is the newest of 490 (no mailer here, so it failed)");
    let mut tx = k.db.system_tx().await.unwrap();
    sqlx::query("delete from outbox where topic = $1").bind(outbox::MAIL_TOPIC).execute(&mut *tx).await.unwrap();
    tx.commit().await.unwrap();
    drain(&k).await;

    // Bulk work's events wait behind ordinary ones, urgent mail keeps its place in it.
    let bulk = Trace { priority: Some(PRIORITY_BULK), ..Default::default() };
    bulk.scope(emit(&k, quiet, "imported", 12)).await;
    emit(&k, quiet, "ordinary", 1).await;
    k.dispatch_outbox_once().await.unwrap();
    assert_eq!(pending(&k, quiet, "ordinary").await, 0, "ahead of twelve older bulk events");
    assert_eq!(pending(&k, quiet, "imported").await, 3);
    drain(&k).await;

    // ───────────── a chain of events can be followed from the request that started it ─────────────
    let request =
        Trace { correlation: "req-42".into(), traceparent: Some("00-0af7651916cd43dd8448eb211c80319c-b7ad6b7169203331-01".into()), ..Default::default() };
    request.scope(emit(&k, quiet, "chain.start", 1)).await;
    drain(&k).await;
    let mut tx = k.db.system_tx().await.unwrap();
    let chain: Vec<(i64, String, Option<String>, Option<i64>, Option<String>)> =
        sqlx::query_as("select id, topic, correlation_id, causation_id, traceparent from outbox where topic like 'chain.%' order by id")
            .fetch_all(&mut *tx)
            .await
            .unwrap();
    tx.commit().await.unwrap();
    assert_eq!(chain.len(), 2);
    assert_eq!(chain[0].2.as_deref(), Some("req-42"), "the request's id");
    assert_eq!(chain[0].3, None, "nothing caused the first one");
    assert_eq!(chain[1].2.as_deref(), Some("req-42"), "and its follower keeps it");
    assert_eq!(chain[1].3, Some(chain[0].0), "naming the event it answers");
    assert_eq!(chain[1].4, chain[0].4, "with the caller's trace context");
    assert!(chain[1].4.is_some());

    // ───────────── a dead event is seen and replayed, by an administrator of its workspace ─────────────
    sink.fail.store(true, Ordering::SeqCst);
    emit(&k, quiet, "flaky", 1).await;
    let mut tx = k.db.system_tx().await.unwrap();
    sqlx::query("update outbox set attempts = 14 where topic = 'flaky'").execute(&mut *tx).await.unwrap();
    tx.commit().await.unwrap();
    k.dispatch_outbox_once().await.unwrap();
    let session = k.login("quiet", "admin@quiet.test", "Correct-Horse-9").await.unwrap();
    let admin = k.load_ctx(quiet, session.user, Some(session.token_version), "it".into()).await.unwrap();
    let dead = k.dead_events(&admin, 10).await.unwrap();
    assert_eq!(dead.len(), 1, "{dead:?}");
    assert_eq!(dead[0]["topic"], json!("flaky"));
    assert!(dead[0]["last_error"].as_str().unwrap().contains("provider is down"));
    assert!(dead[0].get("payload").is_none(), "payloads stay out of the list");
    let id = dead[0]["id"].as_i64().unwrap();

    let other = k.login("loud", "admin@loud.test", "Correct-Horse-9").await.unwrap();
    let other = k.load_ctx(loud, other.user, Some(other.token_version), "it".into()).await.unwrap();
    assert!(k.dead_events(&other, 10).await.unwrap().is_empty(), "another workspace sees none of it");
    assert!(matches!(k.replay_event(&other, id).await, Err(Error::NotFound(_))), "and cannot replay it");
    let clerk = k.create_user(&admin, "clerk@quiet.test", "Clerk", None, &[], false).await.unwrap();
    let clerk = k.load_ctx(quiet, clerk, None, "it".into()).await.unwrap();
    assert!(matches!(k.dead_events(&clerk, 10).await, Err(Error::Forbidden(_))), "administrators only");
    assert!(matches!(k.replay_event(&clerk, id).await, Err(Error::Forbidden(_))));

    sink.fail.store(false, Ordering::SeqCst);
    k.replay_event(&admin, id).await.unwrap();
    assert!(matches!(k.replay_event(&admin, id).await, Err(Error::NotFound(_))), "it is no longer dead");
    drain(&k).await;
    assert_eq!(pending(&k, quiet, "flaky").await, 0, "handled once the provider is back");
    assert!(k.dead_events(&admin, 10).await.unwrap().is_empty());

    // ───────────── a slow webhook endpoint holds no transaction open ─────────────
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let endpoint = format!("http://{}/hook", listener.local_addr().unwrap());
    tokio::spawn(async move {
        while let Ok((mut socket, _)) = listener.accept().await {
            tokio::spawn(async move {
                let mut buf = [0u8; 4096];
                let _ = socket.read(&mut buf).await;
                tokio::time::sleep(Duration::from_millis(1500)).await;
                let _ = socket.write_all(b"HTTP/1.1 200 OK\r\ncontent-length: 0\r\nconnection: close\r\n\r\n").await;
            });
        }
    });
    let mut tx = k.db.tenant_tx(quiet).await.unwrap();
    let hook = Uuid::now_v7();
    k.keep_webhook_secret(&mut tx, quiet, hook, "s3cret").await.unwrap();
    sqlx::query("insert into webhook (tenant_id, id, name, url, topics) values ($1, $2, 'slow', $3, '{hooked}')")
        .bind(quiet)
        .bind(hook)
        .bind(&endpoint)
        .execute(&mut *tx)
        .await
        .unwrap();
    tx.commit().await.unwrap();
    emit(&k, quiet, "hooked", 1).await;
    drain(&k).await;
    let sender = {
        let k = k.clone();
        tokio::spawn(async move { k.deliver_webhooks_once().await })
    };
    tokio::time::sleep(Duration::from_millis(500)).await;
    let mut tx = k.db.system_tx().await.unwrap();
    let delivery: Option<(Uuid, Value)> = sqlx::query_as("select id, to_jsonb(status) from webhook_delivery where topic = 'hooked' for update nowait")
        .fetch_optional(&mut *tx)
        .await
        .expect("the row is not locked while the endpoint answers");
    let (delivery, _) = delivery.expect("claimed, still pending");
    let holding: i64 = sqlx::query_scalar(
        "select count(*) from pg_stat_activity where datname = current_database() and state = 'idle in transaction' and pid <> pg_backend_pid()",
    )
    .fetch_one(&mut *tx)
    .await
    .unwrap();
    assert_eq!(holding, 0, "no transaction is waiting on the endpoint");
    tx.commit().await.unwrap();
    assert_eq!(k.deliver_webhooks_once().await.unwrap(), 0, "the lease keeps it from being sent twice");
    assert_eq!(sender.await.unwrap().unwrap(), 1);
    let mut tx = k.db.system_tx().await.unwrap();
    let status: String = sqlx::query_scalar("select status from webhook_delivery where id = $1").bind(delivery).fetch_one(&mut *tx).await.unwrap();
    assert_eq!(status, "delivered");
    sqlx::query("update webhook_delivery set status = 'dead', last_error = 'HTTP 503' where id = $1").bind(delivery).execute(&mut *tx).await.unwrap();
    tx.commit().await.unwrap();
    // The operator's queue lists it, with why and where to, never what it carried (FEO-017).
    let dead = k.dead_webhook_deliveries(&admin, 10).await.unwrap();
    assert_eq!(dead.len(), 1, "{dead:?}");
    assert_eq!((dead[0]["id"].clone(), dead[0]["last_error"].clone()), (json!(delivery), json!("HTTP 503")));
    assert!(dead[0].get("payload").is_none(), "never its payload");
    assert!(k.dead_webhook_deliveries(&other, 10).await.unwrap().is_empty(), "another workspace sees none of it");
    assert!(matches!(k.dead_webhook_deliveries(&clerk, 10).await, Err(Error::Forbidden(_))), "administrators only");
    k.replay_webhook_delivery(&admin, delivery).await.unwrap();
    assert!(k.dead_webhook_deliveries(&admin, 10).await.unwrap().is_empty(), "replayed, it is no longer dead");
    assert!(matches!(k.replay_webhook_delivery(&admin, delivery).await, Err(Error::NotFound(_))));
    assert!(matches!(k.replay_webhook_delivery(&other, delivery).await, Err(Error::NotFound(_))), "nor across workspaces");

    // What one operation set off, found by the id a person was shown (FEO-079).
    let op = "op-7f3a-quote-me";
    ferrum_kernel::Trace { correlation: op.into(), ..Default::default() }
        .scope(async {
            assert_eq!(ferrum_kernel::Trace::operation().as_deref(), Some(op));
            let mut tx = k.db.tenant_tx(quiet).await.unwrap();
            outbox::enqueue(&mut tx, quiet, "payment.captured", Some("Payment"), None, json!({"card": "never shown"})).await.unwrap();
            ferrum_kernel::jobs::enqueue(&mut tx, quiet, Some(admin.user), ferrum_kernel::jobs::NewJob::new("payment.settle", json!({}))).await.unwrap();
            tx.commit().await.unwrap();
        })
        .await;
    let found = k.operation(&admin, op).await.unwrap();
    assert_eq!(found["events"].as_array().unwrap().iter().map(|e| e["topic"].as_str().unwrap()).collect::<Vec<_>>(), ["payment.captured"], "{found}");
    assert_eq!(found["events"][0]["state"], json!("waiting"));
    assert_eq!(found["jobs"][0]["kind"], json!("payment.settle"), "{found}");
    assert!(!found.to_string().contains("never shown"), "never what it carried");
    assert!(k.operation(&other, op).await.unwrap()["events"].as_array().unwrap().is_empty(), "another workspace finds none of it");
    assert!(matches!(k.operation(&clerk, op).await, Err(Error::Forbidden(_))), "administrators only");
    assert!(matches!(k.operation(&admin, "drop table; --").await, Err(Error::Validation(_))), "an id, not anything");

    // ───────────── each consumer on its own (Annex A, issue 4) ─────────────
    // An automation saved before its app was uninstalled: what it creates is not there, the same on every attempt.
    let mut tx = k.db.tenant_tx(quiet).await.unwrap();
    let ticket = Uuid::now_v7();
    sqlx::query("insert into automation (tenant_id, id, name, entity, event, actions) values ($1, $2, 'open a ticket', 'Company', 'created', $3)")
        .bind(quiet)
        .bind(ticket)
        .bind(json!([{"type": "create_document", "entity": "Ticket", "values": {}}]))
        .execute(&mut *tx)
        .await
        .unwrap();
    outbox::enqueue(&mut tx, quiet, "Company.created", Some("Company"), Some(Uuid::now_v7()), json!({"doc": {"company_name": "Initech"}})).await.unwrap();
    tx.commit().await.unwrap();
    let created = last(&k, "Company.created").await;
    k.dispatch_outbox_once().await.unwrap();
    assert_eq!(tally.times(created), 1, "the sinks hear of it, whatever an automation did");
    let mut tx = k.db.system_tx().await.unwrap();
    let run: (String, Option<String>) = sqlx::query_as("select status, error from automation_run where automation_id = $1")
        .bind(ticket)
        .fetch_one(&mut *tx)
        .await
        .expect("the run is recorded");
    let (processed, attempts): (bool, i32) =
        sqlx::query_as("select processed_at is not null, attempts from outbox where id = $1").bind(created).fetch_one(&mut *tx).await.unwrap();
    tx.commit().await.unwrap();
    assert_eq!(run.0, "failed", "{run:?}");
    assert!(run.1.as_deref().is_some_and(|e| e.contains("Ticket")), "saying why: {run:?}");
    assert!(processed && attempts == 0, "the event is handled, not tried again: processed {processed}, attempts {attempts}");

    // An automation that fails for now (a code another currency has: a conflict is tried again) fails the event for itself
    // alone: the sinks hear of it on the first attempt, and are not called again when it is tried again for the automation.
    let mut tx = k.db.tenant_tx(quiet).await.unwrap();
    sqlx::query("insert into automation (tenant_id, id, name, entity, event, actions) values ($1, $2, 'one more rupee', 'Uom', 'created', $3)")
        .bind(quiet)
        .bind(Uuid::now_v7())
        .bind(json!([{"type": "create_document", "entity": "Currency", "values": {"code": "'INR'", "currency_name": "'Rupee again'"}}]))
        .execute(&mut *tx)
        .await
        .unwrap();
    outbox::enqueue(&mut tx, quiet, "Uom.created", Some("Uom"), Some(Uuid::now_v7()), json!({"doc": {"uom_name": "Crate"}})).await.unwrap();
    tx.commit().await.unwrap();
    let uom = last(&k, "Uom.created").await;
    for _ in 0..2 {
        k.dispatch_outbox_once().await.unwrap();
        assert_eq!(tally.times(uom), 1, "the sinks hear of it while an automation fails, once");
        let mut tx = k.db.system_tx().await.unwrap();
        sqlx::query("update outbox set available_at = now() where id = $1").bind(uom).execute(&mut *tx).await.unwrap();
        tx.commit().await.unwrap();
    }
    assert_eq!(pending(&k, quiet, "Uom.created").await, 1, "tried again for the automation");
    let mut tx = k.db.tenant_tx(quiet).await.unwrap();
    sqlx::query("update automation set is_active = false where name = 'one more rupee'").execute(&mut *tx).await.unwrap();
    tx.commit().await.unwrap();
    drain(&k).await;
    assert_eq!(pending(&k, quiet, "Uom.created").await, 0, "and handled once it is turned off");
    assert_eq!(tally.times(uom), 1);

    // A sink that fails once: a sink that handled the event is not called again when it is tried again.
    sink.fail.store(true, Ordering::SeqCst);
    emit(&k, quiet, "flaky", 1).await;
    let flaky = last(&k, "flaky").await;
    k.dispatch_outbox_once().await.unwrap();
    assert_eq!(pending(&k, quiet, "flaky").await, 1, "it failed");
    sink.fail.store(false, Ordering::SeqCst);
    let mut tx = k.db.system_tx().await.unwrap();
    sqlx::query("update outbox set available_at = now() where id = $1").bind(flaky).execute(&mut *tx).await.unwrap();
    tx.commit().await.unwrap();
    drain(&k).await;
    assert_eq!(pending(&k, quiet, "flaky").await, 0, "and was handled the second time");
    assert_eq!(tally.times(flaky), 1, "the other sink ran once across both attempts");

    // ───────────── a record erased while its event waited ─────────────
    // Erasure took the record out of the event (crate::privacy): no consumer is handed a change to a record it lacks.
    let mut tx = k.db.tenant_tx(quiet).await.unwrap();
    sqlx::query("insert into automation (tenant_id, id, name, entity, event, actions) values ($1, $2, 'on update', 'Company', 'updated', $3)")
        .bind(quiet)
        .bind(Uuid::now_v7())
        .bind(json!([{"type": "create_document", "entity": "Ticket", "values": {}}]))
        .execute(&mut *tx)
        .await
        .unwrap();
    let record = Uuid::now_v7();
    outbox::enqueue(&mut tx, quiet, "Company.updated", Some("Company"), Some(record), json!({"id": record, "event": "updated", "erased": true})).await.unwrap();
    tx.commit().await.unwrap();
    let erased = last(&k, "Company.updated").await;
    drain(&k).await;
    assert_eq!(tally.times(erased), 0, "no sink hears of it");
    let mut tx = k.db.system_tx().await.unwrap();
    let ran: i64 = sqlx::query_scalar("select count(*) from automation_run where outbox_id = $1").bind(erased).fetch_one(&mut *tx).await.unwrap();
    tx.commit().await.unwrap();
    assert_eq!(ran, 0, "no automation runs on it");
    assert_eq!(pending(&k, quiet, "Company.updated").await, 0, "and it is handled, not dead");

    // ───────────── an app's sink hears the workspaces that have the app, and no other ─────────────
    let with = workspace_with(&k, "with-contacts", &["contacts"]).await;
    emit(&k, quiet, "scoped", 1).await;
    let elsewhere = last(&k, "scoped").await;
    emit(&k, with, "scoped", 1).await;
    let there = last(&k, "scoped").await;
    drain(&k).await;
    assert_eq!(journeys.times(elsewhere), 0, "a workspace without the app's packages does not call its sink");
    assert_eq!(journeys.times(there), 1, "one with them does");
    assert_eq!((tally.times(elsewhere), tally.times(there)), (1, 1), "the platform's own sinks hear every workspace");

    // ───────────── a dead event keeps its receipts as long as it can be replayed ─────────────
    sink.fail.store(true, Ordering::SeqCst);
    emit(&k, quiet, "flaky", 1).await;
    let dead = last(&k, "flaky").await;
    let mut tx = k.db.system_tx().await.unwrap();
    sqlx::query("update outbox set attempts = 14 where id = $1").bind(dead).execute(&mut *tx).await.unwrap();
    tx.commit().await.unwrap();
    k.dispatch_outbox_once().await.unwrap();
    assert_eq!(k.dead_events(&admin, 10).await.unwrap()[0]["id"], json!(dead), "dead");
    assert_eq!(tally.times(dead), 1);
    // Replayed a year on, long past the days handled events and their receipts are kept.
    let mut tx = k.db.system_tx().await.unwrap();
    sqlx::query("update event_receipt set received_at = now() - interval '1 year' where event_id = $1").bind(dead).execute(&mut *tx).await.unwrap();
    tx.commit().await.unwrap();
    k.purge_old_events(30).await.unwrap();
    sink.fail.store(false, Ordering::SeqCst);
    k.replay_event(&admin, dead).await.unwrap();
    drain(&k).await;
    assert_eq!(pending(&k, quiet, "flaky").await, 0, "handled once replayed");
    assert_eq!(tally.times(dead), 1, "a sink that handled it before it died is not called again");

    // ── webhook-error-url: a delivery to a hook that hangs up keeps no part of its address in `last_error` (a chat's
    // incoming hook carries its credential in the path) ──
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let endpoint = format!("http://{}/services/T0K3N-PATH-SECRET", listener.local_addr().unwrap());
    tokio::spawn(async move {
        while let Ok((mut socket, _)) = listener.accept().await {
            let mut buf = [0u8; 4096];
            let _ = socket.read(&mut buf).await;
            drop(socket);
        }
    });
    let mut tx = k.db.tenant_tx(quiet).await.unwrap();
    let hook = Uuid::now_v7();
    k.keep_webhook_secret(&mut tx, quiet, hook, "s3cret").await.unwrap();
    sqlx::query("insert into webhook (tenant_id, id, name, url, topics) values ($1, $2, 'hangs up', $3, '{hungup}')")
        .bind(quiet)
        .bind(hook)
        .bind(&endpoint)
        .execute(&mut *tx)
        .await
        .unwrap();
    tx.commit().await.unwrap();
    emit(&k, quiet, "hungup", 1).await;
    drain(&k).await;
    assert!(k.deliver_webhooks_once().await.unwrap() >= 1, "the hook's delivery was tried");
    let mut tx = k.db.system_tx().await.unwrap();
    let error: Option<String> = sqlx::query_scalar("select last_error from webhook_delivery where topic = 'hungup'").fetch_one(&mut *tx).await.unwrap();
    tx.commit().await.unwrap();
    let error = error.expect("the failure is kept");
    assert!(!error.contains("T0K3N") && !error.contains("/services") && !error.contains("127.0.0.1"), "{error}");

    // ── N11: an_event_offered_again_is_taken_by_the_next_dispatch ──
    emit(&k, quiet, "again", 1).await;
    drain(&k).await;
    let again = last(&k, "again").await;
    assert_eq!(tally.times(again), 1);
    // The sent row offered again by resetting `processed_at` alone: a finished event keeps no lease in the future.
    let mut tx = k.db.system_tx().await.unwrap();
    sqlx::query("update outbox set processed_at = null where id = $1").bind(again).execute(&mut *tx).await.unwrap();
    tx.commit().await.unwrap();
    assert!(k.dispatch_outbox_once().await.unwrap() >= 1, "an_event_offered_again_is_taken_by_the_next_dispatch");
    assert_eq!(tally.times(again), 2, "an_event_offered_again_is_taken_by_the_next_dispatch");
    // The supported way, for apps' tests.
    let ws = ferrum_testkit::Workspace {
        k: k.clone(),
        tenant: quiet,
        slug: "quiet".into(),
        admin: ferrum_kernel::Ctx::system(quiet, k.registry.schema(quiet).await.unwrap()),
    };
    ws.offer_again(again).await;
    assert!(k.dispatch_outbox_once().await.unwrap() >= 1, "offer_again: taken by the next dispatch");
    assert_eq!(tally.times(again), 3);

    // ── N11: a_copy_of_a_sent_event_is_delivered_at_once ──
    let mut tx = k.db.system_tx().await.unwrap();
    let copy: i64 = sqlx::query_scalar(
        "insert into outbox (tenant_id, topic, entity, record_id, payload) select tenant_id, topic, entity, record_id, payload from outbox where id = $1 returning id",
    )
    .bind(again)
    .fetch_one(&mut *tx)
    .await
    .unwrap();
    tx.commit().await.unwrap();
    // Due at once: the next rounds take it, though other workspaces' events left from earlier may come first.
    for _ in 0..10 {
        if tally.times(copy) > 0 {
            break;
        }
        k.dispatch_outbox_once().await.unwrap();
    }
    assert_eq!(tally.times(copy), 1, "a_copy_of_a_sent_event_is_delivered_at_once");
}
