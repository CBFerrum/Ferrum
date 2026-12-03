//! The event feed (gapclose/design/A4-A5-A10-mcp.md A5.8, row P5) against a real PostgreSQL (`FERRUM_TEST_DATABASE_URL`,
//! emptied first): a cursor pages by commit safety, so a late commit is never skipped; a reader sees only events of
//! records it may read now and an app event's declared keys; the platform's own topics never; a cursor works on any
//! replica of its workspace and on no other workspace, nor after a move. Each test has its own workspace on one kernel.

use ferrum_kernel::outbox;
use ferrum_kernel::{Ctx, KernelSettings};
use ferrum_meta::Package;
use ferrum_testkit::{Kit, Workspace, database, obj, refused, run, uid};
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::time::{Duration, Instant};
use tokio::sync::OnceCell;
use uuid::Uuid;

const PACKAGE: &str = r#"package: feedtest
version: 0.1.0
depends: [core]
roles:
  - name: Writer
    permissions:
      - {entity: FeedNote, read: true, write: true, create: true, if_owner: true}
events:
  - name: shipped
    label: Shipped
    entity: FeedNote
    payload: {type: object, properties: {code: {type: string}, pin: {type: string}, carrier: {type: string, x-ferrum-no-record-data: true}}}
"#;

const NOTE: &str = "name: FeedNote\nlabel: Note\nkind: master\nfields:\n  - {name: body, label: Body, type: data}\n  - {name: pin, label: PIN, type: data, perm_group: vault}\n";

fn package() -> Package {
    let files = BTreeMap::from([("package.yaml".to_string(), PACKAGE.to_string()), ("entities/feed_note.yaml".to_string(), NOTE.to_string())]);
    ferrum_meta::catalog::load_package_files(&files).expect("package")
}

static KIT: OnceCell<Kit> = OnceCell::const_new();

async fn workspace(slug: &str) -> (&'static Kit, Workspace) {
    let kit = KIT.get_or_init(|| async { Kit::boot_with(&database("FERRUM_TEST_DATABASE_URL"), &[], vec![package()], KernelSettings::default()).await }).await;
    (kit, kit.workspace(slug, &["feedtest"], Value::Null).await)
}

async fn note(kit: &Kit, ctx: &Ctx, body: &str) -> Uuid {
    uid(&kit.k.insert(ctx, "FeedNote", obj(json!({"body": body}))).await.expect("a note"))
}

/// Package event `feedtest.shipped` about `record` with `payload`, committed.
async fn shipped(kit: &Kit, tenant: Uuid, record: Uuid, payload: Value) {
    let mut tx = kit.k.db.tenant_tx(tenant).await.unwrap();
    outbox::enqueue(&mut tx, tenant, "feedtest.shipped", Some("FeedNote"), Some(record), payload).await.unwrap();
    tx.commit().await.unwrap();
}

fn topics(page: &Value) -> Vec<(String, Option<Uuid>)> {
    page["events"].as_array().unwrap().iter().map(|e| (e["topic"].as_str().unwrap().to_string(), e["record_id"].as_str().map(|r| r.parse().unwrap()))).collect()
}

fn next(page: &Value) -> String {
    page["next_cursor"].as_str().expect("a next cursor").to_string()
}

#[test]
fn a_late_commit_is_not_skipped() {
    run(async {
        let (kit, ws) = workspace("feed-late").await;
        let first = note(kit, &ws.admin, "first").await;
        let cursor = kit.k.feed_head(&ws.admin, &["feedtest.shipped".into(), "FeedNote.created".into()]).await.unwrap();
        // A opens and writes, B commits, then A commits: A's event comes first and neither is skipped.
        let mut a = kit.k.db.tenant_tx(ws.tenant).await.unwrap();
        outbox::enqueue(&mut a, ws.tenant, "feedtest.shipped", Some("FeedNote"), Some(first), json!({"code": "A"})).await.unwrap();
        let second = note(kit, &ws.admin, "second").await;
        let page = kit.k.poll(&ws.admin, &cursor, None, None).await.unwrap();
        assert!(topics(&page).is_empty(), "nothing past a transaction still open is read (guard: snapshot-xmin): {page}");
        a.commit().await.unwrap();
        let page = kit.k.poll(&ws.admin, &next(&page), None, Some(10_000)).await.unwrap();
        assert_eq!(
            topics(&page),
            vec![("feedtest.shipped".to_string(), Some(first)), ("FeedNote.created".to_string(), Some(second))],
            "the late commit is read, before what committed after it began"
        );
        let again = kit.k.poll(&ws.admin, &next(&page), None, None).await.unwrap();
        assert!(topics(&again).is_empty(), "nothing is read twice: {again}");
    });
}

#[test]
fn cursor_works_on_another_replica() {
    run(async {
        let (kit, ws) = workspace("feed-replica").await;
        let cursor = kit.k.feed_head(&ws.admin, &["FeedNote.created".into()]).await.unwrap();
        let id = note(kit, &ws.admin, "here").await;
        let other = kit.replica().await;
        let page = other.poll(&ws.admin, &cursor, None, Some(10_000)).await.expect("another replica reads the cursor");
        assert_eq!(topics(&page), vec![("FeedNote.created".to_string(), Some(id))]);
        let back = kit.k.poll(&ws.admin, &next(&page), None, None).await.expect("and its next cursor reads here");
        assert!(topics(&back).is_empty());
    });
}

#[test]
fn a_record_the_caller_cannot_read_is_dropped() {
    run(async {
        let (kit, ws) = workspace("feed-reader").await;
        let writer = ws.user("writer@feed-reader.test", &["Writer"]).await;
        let cursor = kit.k.feed_head(&writer, &["FeedNote.created".into()]).await.unwrap();
        let theirs = note(kit, &ws.admin, "the administrator's").await;
        let own = note(kit, &writer, "the writer's").await;
        let page = kit.k.poll(&writer, &cursor, None, Some(10_000)).await.unwrap();
        let seen = topics(&page);
        assert!(!seen.iter().any(|(_, r)| *r == Some(theirs)), "a record it may not read is dropped (guard: reader-filter): {page}");
        assert_eq!(seen, vec![("FeedNote.created".to_string(), Some(own))], "its own record is read");
        let admin = kit.k.poll(&ws.admin, &kit.k.feed_head(&ws.admin, &[]).await.unwrap(), None, None).await.unwrap();
        assert!(topics(&admin).is_empty(), "a head is after what is there");
    });
}

#[test]
fn package_event_payload_keeps_declared_keys_only() {
    run(async {
        let (kit, ws) = workspace("feed-payload").await;
        let id = note(kit, &ws.admin, "parcel").await;
        let cursor = kit.k.feed_head(&ws.admin, &[]).await.unwrap();
        shipped(kit, ws.tenant, id, json!({"code": "SHIP-1", "email": "someone@example.test"})).await;
        kit.k.update(&ws.admin, "FeedNote", id, obj(json!({"body": "parcel, sent"})), None).await.unwrap();
        let page = kit.k.poll(&ws.admin, &cursor, None, Some(10_000)).await.unwrap();
        let events = page["events"].as_array().unwrap();
        let ship = events.iter().find(|e| e["topic"] == "feedtest.shipped").expect("the app's event");
        assert_eq!(ship["payload"], json!({"code": "SHIP-1"}), "only the keys its schema declares (guard: declared-keys-only)");
        let updated = events.iter().find(|e| e["topic"] == "FeedNote.updated").expect("the record's event");
        assert!(updated.get("payload").is_none(), "a record event carries none of its values: {updated}");
        assert!(!page.to_string().contains("parcel"), "no record value anywhere: {page}");
    });
}

#[test]
fn internal_topics_are_never_listed() {
    run(async {
        let (kit, ws) = workspace("feed-internal").await;
        let id = note(kit, &ws.admin, "x").await;
        let cursor = kit.k.feed_head(&ws.admin, &[]).await.unwrap();
        let mut tx = kit.k.db.tenant_tx(ws.tenant).await.unwrap();
        outbox::enqueue(&mut tx, ws.tenant, "ferrum.feed.test", Some("FeedNote"), Some(id), json!({})).await.unwrap();
        outbox::enqueue(&mut tx, ws.tenant, "audit.feed.test", Some("FeedNote"), Some(id), json!({})).await.unwrap();
        tx.commit().await.unwrap();
        shipped(kit, ws.tenant, id, json!({"code": "C"})).await;
        let page = kit.k.poll(&ws.admin, &cursor, None, Some(10_000)).await.unwrap();
        let seen: Vec<String> = topics(&page).into_iter().map(|(t, _)| t).collect();
        // The head is conservative (below the oldest open transaction): with the suite's other tests running, the note's
        // own `created` may come after it too. The platform's own topics never do.
        assert!(seen.contains(&"feedtest.shipped".to_string()), "{seen:?}");
        assert!(seen.iter().all(|t| !t.starts_with("ferrum.") && !t.starts_with("audit.")), "the platform's own topics are never read: {seen:?}");
        refused(kit.k.feed_head(&ws.admin, &["ferrum.message.received".into()]).await, "invalid", "is not an event you may follow");
        let listed = kit.k.events(&ws.admin);
        assert!(listed.iter().all(|e| !e["topic"].as_str().unwrap().starts_with("ferrum.") && !e["topic"].as_str().unwrap().starts_with("audit.")));
    });
}

#[test]
fn cursor_of_another_workspace_is_refused() {
    run(async {
        let (kit, ws) = workspace("feed-own").await;
        let (_, other) = workspace("feed-other").await;
        let cursor = kit.k.feed_head(&ws.admin, &[]).await.unwrap();
        refused(kit.k.poll(&other.admin, &cursor, None, None).await, "cursor expired", "of another workspace");
        refused(kit.k.poll(&ws.admin, &format!("{cursor}x"), None, None).await, "invalid", "not a cursor");
        // Forged: its body rewritten (one second older) under the signature it was given (guard:
        // cursor-signed). A cursor whose signature does not hold is not this feed's: `invalid`, as the code answers.
        use base64::Engine as _;
        let b64 = base64::engine::general_purpose::URL_SAFE_NO_PAD;
        let (body, signature) = cursor.split_once('.').expect("body.signature");
        let mut c: Value = serde_json::from_slice(&b64.decode(body).unwrap()).unwrap();
        c["at"] = json!(c["at"].as_i64().unwrap() - 1);
        let forged = format!("{}.{signature}", b64.encode(serde_json::to_vec(&c).unwrap()));
        refused(kit.k.poll(&ws.admin, &forged, None, None).await, "invalid", "not a cursor");
        kit.k.poll(&ws.admin, &cursor, None, None).await.expect("its own workspace reads it");
    });
}

#[test]
fn moved_workspace_cursor_expires() {
    run(async {
        let (kit, ws) = workspace("feed-moved").await;
        let cursor = kit.k.feed_head(&ws.admin, &[]).await.unwrap();
        // The workspace arrived from another installation (crate::workspace_move): what a cursor named is gone.
        let mut tx = kit.k.db.system_tx().await.unwrap();
        sqlx::query("insert into workspace_move (workspace, move_id, side, state, peer) values ($1, $2, 'target', 'arrived', 'elsewhere/ferrum')")
            .bind(ws.tenant)
            .bind(Uuid::now_v7())
            .execute(&mut *tx)
            .await
            .unwrap();
        tx.commit().await.unwrap();
        refused(kit.k.poll(&ws.admin, &cursor, None, None).await, "cursor expired", "moved or was restored");
        let fresh = kit.k.feed_head(&ws.admin, &[]).await.unwrap();
        kit.k.poll(&ws.admin, &fresh, None, None).await.expect("subscribing again reads");
    });
}

#[test]
fn wait_returns_early_when_an_event_arrives() {
    run(async {
        let (kit, ws) = workspace("feed-wait").await;
        let cursor = kit.k.feed_head(&ws.admin, &["FeedNote.created".into()]).await.unwrap();
        let started = Instant::now();
        let (page, id) = tokio::join!(kit.k.poll(&ws.admin, &cursor, None, Some(10_000)), async {
            tokio::time::sleep(Duration::from_millis(500)).await;
            note(kit, &ws.admin, "arrives").await
        });
        let page = page.unwrap();
        assert_eq!(topics(&page), vec![("FeedNote.created".to_string(), Some(id))], "the event that arrived");
        assert!(started.elapsed() < Duration::from_secs(8), "answered when it arrived, not at the end of the wait: {:?}", started.elapsed());
        let quiet = Instant::now();
        let empty = kit.k.poll(&ws.admin, &next(&page), None, Some(1_000)).await.unwrap();
        assert!(topics(&empty).is_empty() && quiet.elapsed() >= Duration::from_millis(900), "nothing: it waits out its wait");
    });
}

/// Review M8: a package event's declared key that names a field the reader may not read is left out.
#[test]
fn package_event_payload_keys_pass_field_rights() {
    run(async {
        let (kit, ws) = workspace("feed-fields").await;
        let writer = ws.user("writer@feed-fields.test", &["Writer"]).await;
        let id = note(kit, &writer, "parcel").await;
        let (theirs, admins) = (kit.k.feed_head(&writer, &[]).await.unwrap(), kit.k.feed_head(&ws.admin, &[]).await.unwrap());
        shipped(kit, ws.tenant, id, json!({"code": "SHIP-2", "pin": "4411"})).await;
        let of = |page: Value| page["events"].as_array().unwrap().iter().find(|e| e["topic"] == "feedtest.shipped").expect("the event")["payload"].clone();
        let seen = of(kit.k.poll(&writer, &theirs, None, Some(10_000)).await.unwrap());
        assert_eq!(seen, json!({"code": "SHIP-2"}), "the PIN's group is not hers (guard: payload-field-rights)");
        assert_eq!(of(kit.k.poll(&ws.admin, &admins, None, Some(10_000)).await.unwrap())["pin"], json!("4411"), "an administrator's");
    });
}

/// Review N1: an agent's poll is never cut by its records per call or its rows a minute: deciding which events it may
/// read returns no rows to it, so every event comes, and none is dropped with the cursor moved past it.
#[test]
fn an_agents_poll_loses_no_events_to_its_limits() {
    run(async {
        let (kit, ws) = workspace("feed-agent-limits").await;
        let admin = ferrum_testkit::at_screen(&kit.k, &ws.admin).await;
        let fields = json!({"name": "Reader", "owner": ws.admin.user, "grants": {"entities": {"*": ["read"]}},
                            "limits": {"records_per_call": 2, "rows_per_minute": 3}});
        let agent = uid(&kit.k.create_agent(&admin, &fields).await.expect("an agent"));
        let actx = kit.k.agent_ctx(&ws.admin, agent).await.expect("its context");
        let cursor = kit.k.feed_head(&actx, &["FeedNote.created".to_string()]).await.unwrap();
        let mut made = Vec::new();
        for n in 0..5 {
            made.push(note(kit, &ws.admin, &format!("note {n}")).await);
        }
        let mut seen: Vec<Uuid> = Vec::new();
        let mut cursor = cursor;
        for _ in 0..20 {
            let page = kit.k.poll(&actx, &cursor, Some(50), Some(500)).await.expect("a page");
            seen.extend(page["events"].as_array().unwrap().iter().filter_map(|e| e["record_id"].as_str()?.parse::<Uuid>().ok()));
            cursor = page["next_cursor"].as_str().unwrap().to_string();
            if seen.len() >= made.len() {
                break;
            }
        }
        assert_eq!(seen, made, "every note's event, past 2 records a call and 3 rows a minute (guard: feed-reads-uncapped)");
    });
}

/// Re-read M8: for an agent, a declared key that is no field of the event's entity comes only when its declaration says
/// it carries no record data.
#[test]
fn an_agent_gets_only_keys_that_carry_no_record_data_or_are_fields_it_reads() {
    run(async {
        let (kit, ws) = workspace("feed-agent-keys").await;
        let admin = ferrum_testkit::at_screen(&kit.k, &ws.admin).await;
        let fields = json!({"name": "Keys", "owner": ws.admin.user, "grants": {"entities": {"*": ["read"]}}});
        let agent = uid(&kit.k.create_agent(&admin, &fields).await.expect("an agent"));
        let actx = kit.k.agent_ctx(&ws.admin, agent).await.expect("its context");
        let id = note(kit, &ws.admin, "parcel").await;
        let cursor = kit.k.feed_head(&actx, &["feedtest.shipped".to_string()]).await.unwrap();
        shipped(kit, ws.tenant, id, json!({"code": "SHIP-3", "carrier": "Post"})).await;
        let page = kit.k.poll(&actx, &cursor, None, Some(10_000)).await.unwrap();
        let payload = page["events"].as_array().unwrap().iter().find(|e| e["topic"] == "feedtest.shipped").expect("the event")["payload"].clone();
        assert_eq!(payload, json!({"carrier": "Post"}), "code is no field and not marked (guard: agent-payload-marked)");
    });
}
