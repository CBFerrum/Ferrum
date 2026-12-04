//! A record as it was at a moment (gapclose/design/S9-sharing.md §2.7, R17, R20; slice S9-3), against a real PostgreSQL.
//! History is complete from the moment it is turned on; "as of" reads the record's values then, engine writes included,
//! and applies today's rights of the reader: seen now, reached then by their rules or line (never a share), masked now.

mod s9w;

use chrono::Utc;
use ferrum_kernel::share::{ShareInput, until_moment};
use ferrum_kernel::{Ctx, Error};
use s9w::{go, obj, world};
use serde_json::{Value, json};
use uuid::Uuid;

async fn on(w: &s9w::W) {
    w.k.turn_on_history(w.tenant).await.unwrap();
}

/// A moment strictly between two writes.
async fn tick() -> chrono::DateTime<Utc> {
    tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    let t = Utc::now();
    tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    t
}

#[test]
fn history_is_complete_from_when_it_was_turned_on() {
    go(|| async {
        let w = world().await;
        let (_, own) = w.person("own@s9.test", &["Plain"]).await;
        let before = w.deal(&own, "before", json!({})).await;
        on(&w).await;
        let mut tx = w.k.db.system_tenant_tx(w.tenant).await.unwrap();
        let (from, done): (chrono::DateTime<Utc>, bool) =
            sqlx::query_as("select complete_from, baseline_done from entity_history where entity = 'S9Deal'").fetch_one(&mut *tx).await.unwrap();
        let baselines: i64 =
            sqlx::query_scalar("select count(*) from audit_event where record_id = $1 and action = 'baseline'").bind(before).fetch_one(&mut *tx).await.unwrap();
        tx.commit().await.unwrap();
        assert!(done && baselines == 1, "one baseline per record that existed");
        assert!(from <= Utc::now());
        on(&w).await;
        let mut tx = w.k.db.system_tenant_tx(w.tenant).await.unwrap();
        let again: i64 =
            sqlx::query_scalar("select count(*) from audit_event where record_id = $1 and action = 'baseline'").bind(before).fetch_one(&mut *tx).await.unwrap();
        tx.commit().await.unwrap();
        assert_eq!(again, 1, "turning on again writes nothing");
    });
}

#[test]
fn as_of_before_then_is_refused() {
    go(|| async {
        let w = world().await;
        let (_, own) = w.person("own@s9.test", &["Plain"]).await;
        let d = w.deal(&own, "d", json!({})).await;
        let early = Utc::now() - chrono::Duration::days(1);
        on(&w).await;
        let e = w.k.get_as_of(&own, "S9Deal", d, early).await.unwrap_err();
        assert!(matches!(&e, Error::Validation(v) if v[0].message.contains("starts at")), "{e:?}");
    });
}

#[test]
fn a_record_as_of_a_moment_has_the_values_it_had_then() {
    go(|| async {
        let w = world().await;
        on(&w).await;
        let (_, own) = w.person("own@s9.test", &["Plain"]).await;
        let d = w.deal(&own, "first", json!({"amount": 1})).await;
        let t1 = tick().await;
        w.k.update(&own, "S9Deal", d, obj(json!({"title": "second", "amount": 2})), None).await.unwrap();
        let t2 = tick().await;
        w.k.update(&own, "S9Deal", d, obj(json!({"amount": 3})), None).await.unwrap();
        let a = w.k.get_as_of(&own, "S9Deal", d, t1).await.unwrap();
        assert_eq!((a["title"].clone(), a["amount"].clone()), (json!("first"), json!(1)), "{a:?}");
        let b = w.k.get_as_of(&own, "S9Deal", d, t2).await.unwrap();
        assert_eq!((b["title"].clone(), b["amount"].clone()), (json!("second"), json!(2)));
        assert_eq!(b["_lines"], json!(false));
    });
}

#[test]
fn as_of_follows_engine_writes_on_history_entities() {
    go(|| async {
        let w = world().await;
        on(&w).await;
        let (_, own) = w.person("own@s9.test", &["Plain"]).await;
        let d = w.deal(&own, "d", json!({"amount": 1})).await;
        let mut tx = w.k.db.system_tenant_tx(w.tenant).await.unwrap();
        w.k.set_values_tx(&w.admin, &mut tx, "S9Deal", d, obj(json!({"amount": 5}))).await.unwrap();
        tx.commit().await.unwrap();
        let t = tick().await;
        let mut tx = w.k.db.system_tenant_tx(w.tenant).await.unwrap();
        w.k.set_values_tx(&w.admin, &mut tx, "S9Deal", d, obj(json!({"amount": 9}))).await.unwrap();
        tx.commit().await.unwrap();
        assert_eq!(w.k.get_as_of(&own, "S9Deal", d, t).await.unwrap()["amount"], json!(5), "the engine's write is on the trail");
    });
}

#[test]
fn a_versioned_engine_write_is_on_the_trail() {
    go(|| async {
        let w = world().await;
        on(&w).await;
        let (_, own) = w.person("own@s9.test", &["Plain"]).await;
        let d = w.deal(&own, "d", json!({"amount": 1})).await;
        let system = Ctx::system(w.tenant, w.admin.schema.clone());
        let before = tick().await;
        let mut tx = w.k.db.system_tenant_tx(w.tenant).await.unwrap();
        w.k.set_values_versioned_tx(&system, &mut tx, "S9Deal", d, obj(json!({"amount": 7}))).await.unwrap();
        tx.commit().await.unwrap();
        let after = tick().await;
        assert_eq!(w.k.get_as_of(&own, "S9Deal", d, before).await.unwrap()["amount"], json!(1), "a_versioned_engine_write_is_on_the_trail: before");
        assert_eq!(w.k.get_as_of(&own, "S9Deal", d, after).await.unwrap()["amount"], json!(7), "a_versioned_engine_write_is_on_the_trail: after");
    });
}

#[test]
fn as_of_answers_not_found_for_a_record_the_person_cannot_read_now() {
    go(|| async {
        let w = world().await;
        on(&w).await;
        let (_, own) = w.person("own@s9.test", &["Plain"]).await;
        let (_, other) = w.person("other@s9.test", &["Plain"]).await;
        let d = w.deal(&own, "d", json!({"assigned_to": "other@s9.test"})).await;
        let t = tick().await;
        w.k.update(&own, "S9Deal", d, obj(json!({"assigned_to": null})), None).await.unwrap();
        assert!(matches!(w.k.get_as_of(&other, "S9Deal", d, t).await, Err(Error::NotFound(_))), "today's rights first");
    });
}

#[test]
fn as_of_refuses_a_version_from_when_the_record_was_someone_else_s() {
    go(|| async {
        let w = world().await;
        on(&w).await;
        let (_, admin_made) = (Uuid::nil(), w.admin.clone());
        let (_, me) = w.person("me@s9.test", &["Plain"]).await;
        let d = w.deal(&admin_made, "d", json!({"assigned_to": "someone@s9.test"})).await;
        let t = tick().await;
        w.k.update(&w.admin, "S9Deal", d, obj(json!({"assigned_to": "me@s9.test"})), None).await.unwrap();
        assert!(w.sees(&me, d).await, "mine now");
        assert!(matches!(w.k.get_as_of(&me, "S9Deal", d, t).await, Err(Error::NotFound(_))), "not mine then");
    });
}

#[test]
fn a_share_holder_reads_no_past_values() {
    go(|| async {
        let w = world().await;
        on(&w).await;
        let (_, own) = w.person("own@s9.test", &["Plain"]).await;
        let (rep_id, rep) = w.person("rep@s9.test", &["Plain"]).await;
        let d = w.deal(&own, "d", json!({})).await;
        let t = tick().await;
        let s = ShareInput { entity: "S9Deal".into(), id: d, user: Some(rep_id), team: None, access: "read".into(), until: None };
        let mut tx = w.k.db.tenant_tx(w.tenant).await.unwrap();
        w.k.share_tx(&own, &mut tx, &s).await.unwrap();
        tx.commit().await.unwrap();
        assert!(w.sees(&rep, d).await);
        assert!(matches!(w.k.get_as_of(&rep, "S9Deal", d, t).await, Err(Error::NotFound(_))));
    });
}

#[test]
fn as_of_masks_fields_and_their_moments() {
    go(|| async {
        let w = world().await;
        on(&w).await;
        let (_, plain) = w.person("plain@s9.test", &["Plain"]).await;
        let d = w.deal(&plain, "d", json!({"margin": "M1"})).await;
        let t = tick().await;
        w.k.update(&w.admin, "S9Deal", d, obj(json!({"margin": "M2", "amount": 4})), None).await.unwrap();
        let a = w.k.get_as_of(&plain, "S9Deal", d, t).await.unwrap();
        assert!(a.get("margin").is_none_or(Value::is_null), "masked as now: {a:?}");
        assert!(a["_changed"].get("margin").is_none() && a["_changed"].get("amount").is_some(), "{a:?}");
    });
}

#[test]
fn as_of_is_refused_to_outside_people_and_entities_without_history() {
    go(|| async {
        let w = world().await;
        on(&w).await;
        let (_, own) = w.person("own@s9.test", &["Plain"]).await;
        let d = w.deal(&own, "d", json!({})).await;
        let outside = Ctx { outside: true, ..own.clone() };
        assert!(matches!(w.k.get_as_of(&outside, "S9Deal", d, Utc::now()).await, Err(Error::Forbidden(_))));
        let team = w.k.insert(&w.admin, "S9Team", obj(json!({"name": "T"}))).await.unwrap();
        let e = w.k.get_as_of(&w.admin, "S9Team", s9w::id_of(&team), Utc::now()).await.unwrap_err();
        assert!(matches!(&e, Error::Forbidden(m) if m.contains("history is not kept")), "403, as the packet says: {e:?}");
    });
}

#[test]
fn a_record_made_after_the_date_did_not_exist_then() {
    go(|| async {
        let w = world().await;
        on(&w).await;
        let t = tick().await;
        let (_, own) = w.person("own@s9.test", &["Plain"]).await;
        let d = w.deal(&own, "d", json!({})).await;
        let e = w.k.get_as_of(&own, "S9Deal", d, t).await.unwrap_err();
        assert!(matches!(&e, Error::Validation(v) if v[0].message.contains("was made on")), "{e:?}");
    });
}

#[test]
fn as_of_refuses_moments_a_restore_undid() {
    go(|| async {
        let w = world().await;
        on(&w).await;
        let (_, own) = w.person("own@s9.test", &["Plain"]).await;
        let d = w.deal(&own, "d", json!({})).await;
        let to = tick().await;
        let inside = tick().await;
        let mut tx = w.k.db.system_tenant_tx(w.tenant).await.unwrap();
        ferrum_kernel::audit::record_admin(&mut tx, &w.admin, "Tenant", w.tenant, "platform.tenant_restored", None, json!({"restored_to": to})).await.unwrap();
        tx.commit().await.unwrap();
        let e = w.k.get_as_of(&own, "S9Deal", d, inside).await.unwrap_err();
        assert!(matches!(&e, Error::Validation(v) if v[0].message.contains("was restored on")), "{e:?}");
    });
}

#[test]
fn as_of_many_returns_only_records_the_caller_reads() {
    go(|| async {
        let w = world().await;
        on(&w).await;
        let (_, own) = w.person("own@s9.test", &["Plain"]).await;
        let (_, other) = w.person("other@s9.test", &["Plain"]).await;
        let mine = w.deal(&own, "mine", json!({})).await;
        let theirs = w.deal(&other, "theirs", json!({})).await;
        let t = tick().await;
        let docs = w.k.as_of_many(&own, "S9Deal", &[mine, theirs], t).await.unwrap();
        assert_eq!(docs.len(), 1);
        assert_eq!(docs[0]["id"], json!(mine.to_string()));
        let many = vec![mine; 2_001];
        assert!(w.k.as_of_many(&own, "S9Deal", &many, t).await.is_err());
    });
}

#[test]
fn a_date_means_the_end_of_that_day_in_the_workspace_zone() {
    go(|| async {
        let w = world().await;
        let mut ctx = w.admin.clone();
        let mut schema = (*ctx.schema).clone();
        schema.timezone = "Asia/Kolkata".into();
        ctx.schema = std::sync::Arc::new(schema);
        let m = until_moment(&ctx, "2026-03-01").unwrap();
        assert_eq!(m.to_rfc3339(), "2026-03-01T18:29:59+00:00");
        assert_eq!(ferrum_kernel::history::moment(&ctx, "2026-03-01T10:00:00Z").unwrap().to_rfc3339(), "2026-03-01T10:00:00+00:00");
    });
}

#[test]
fn as_of_hides_a_field_hidden_today_though_the_old_version_s_rule_showed_it() {
    go(|| async {
        let w = world().await;
        on(&w).await;
        // Open deals show `amount`; own deals hide it. Open then, closed now: only the hiding rule reaches it today.
        let (_, split) = w.person("split@s9.test", &["Open", "Hider"]).await;
        let d = w.deal(&w.admin, "d", json!({"assigned_to": "split@s9.test", "territory": "open", "amount": 1})).await;
        let t = tick().await;
        w.k.update(&w.admin, "S9Deal", d, obj(json!({"territory": "closed", "amount": 2})), None).await.unwrap();
        let now = w.k.view(&split, "S9Deal", d, false).await.unwrap();
        assert!(now.get("amount").is_none_or(Value::is_null), "hidden today: {now:?}");
        let a = w.k.get_as_of(&split, "S9Deal", d, t).await.unwrap();
        assert!(a.get("amount").is_none_or(Value::is_null), "masked as now, not by the rule that reached it then: {a:?}");
        assert!(a["_changed"].get("amount").is_none(), "{a:?}");
        assert_eq!(a["territory"], json!("open"));
    });
}

#[test]
fn as_of_follows_backfills_and_merge_moves() {
    go(|| async {
        let w = world().await;
        on(&w).await;
        let (_, own) = w.person("own@s9.test", &["Plain"]).await;
        let d = w.deal(&own, "d", json!({"amount": 1, "region": "bf"})).await;
        let keep = w.deal(&w.admin, "keep", json!({})).await;
        let dup = w.deal(&w.admin, "dup", json!({})).await;
        let p = s9w::id_of(&w.k.insert(&w.admin, "S9Person", obj(json!({"full_name": "P", "deal": dup}))).await.unwrap());
        let t = tick().await;
        // A backfill changes the deal; a merge moves the person's link from the duplicate to the deal that stays.
        w.k.maintenance().await.unwrap();
        w.k.run_jobs_once(4).await.unwrap();
        w.k.merge_records(&w.admin, "S9Deal", keep, dup, "same deal").await.unwrap();
        assert_eq!(w.k.view(&own, "S9Deal", d, false).await.unwrap()["amount"], json!(101), "the backfill ran");
        let a = w.k.get_as_of(&own, "S9Deal", d, t).await.unwrap();
        assert_eq!(a["amount"], json!(1), "a backfill's change is on the trail: {a:?}");
        let b = w.k.get_as_of(&w.admin, "S9Person", p, t).await.unwrap();
        assert_eq!(b["deal"], json!(dup.to_string()), "a merge's link move is on the trail: {b:?}");
    });
}

#[test]
fn as_of_follows_a_declared_merge_link_move() {
    go(|| async {
        let w = world().await;
        on(&w).await;
        let keep = w.deal(&w.admin, "keep", json!({})).await;
        let dup = w.deal(&w.admin, "dup", json!({})).await;
        let p = s9w::id_of(&w.k.insert(&w.admin, "S9Person", obj(json!({"full_name": "P"}))).await.unwrap());
        let mut tx = w.k.db.system_tenant_tx(w.tenant).await.unwrap();
        // `held_deal` is typed a link to S9Person so that only the declared link moves it: its foreign key would refuse a
        // deal's id, as a package's own column has none.
        sqlx::query("alter table e_s9_person drop constraint if exists fk_e_s9_person_held_deal").execute(&mut *tx).await.unwrap();
        sqlx::query("update e_s9_person set held_deal = $1 where id = $2").bind(dup).bind(p).execute(&mut *tx).await.unwrap();
        tx.commit().await.unwrap();
        let t = tick().await;
        w.k.merge_records(&w.admin, "S9Deal", keep, dup, "same deal").await.unwrap();
        assert_eq!(w.k.view(&w.admin, "S9Person", p, false).await.unwrap()["held_deal"], json!(keep.to_string()), "the declared link moved");
        let b = w.k.get_as_of(&w.admin, "S9Person", p, t).await.unwrap();
        assert_eq!(b["held_deal"], json!(dup.to_string()), "the move is on the trail: {b:?}");
    });
}

#[test]
fn as_of_leaves_out_a_published_list_s_counters() {
    go(|| async {
        let w = world().await;
        on(&w).await;
        let (_, own) = w.person("own@s9.test", &["Plain"]).await;
        let d = w.deal(&own, "d", json!({"amount": 1})).await;
        let t = tick().await;
        w.k.update(&own, "S9Deal", d, obj(json!({"amount": 2})), None).await.unwrap();
        // A published list counting views into `amount`: a counter moves without a version, so its past is not kept.
        let mut counting = own.clone();
        let mut schema = (*counting.schema).clone();
        schema.published_lists.push(ferrum_meta::PublishedList {
            entity: "S9Deal".into(),
            list: serde_json::from_value(json!({"name": "deals", "label": "Deals", "fields": ["title"], "count_views": "amount"})).unwrap(),
        });
        counting.schema = std::sync::Arc::new(schema);
        let a = w.k.get_as_of(&counting, "S9Deal", d, t).await.unwrap();
        assert!(a.get("amount").is_none() && a["_changed"].get("amount").is_none(), "a counter is not history: {a:?}");
        assert_eq!(a["title"], json!("d"));
        assert_eq!(w.k.get_as_of(&own, "S9Deal", d, t).await.unwrap()["amount"], json!(1), "an ordinary field is");
    });
}

#[test]
fn as_of_follows_the_targets_an_engine_write_moves() {
    go(|| async {
        let w = world().await;
        on(&w).await;
        let c = s9w::id_of(&w.k.insert(&w.admin, "S9Case", obj(json!({"subject": "c", "status": "Open"}))).await.unwrap());
        let open = w.k.get(&w.admin, "S9Case", c, false).await.unwrap()["close_state"].clone();
        let t = tick().await;
        // An engine's write closes it; follow_targets then marks the target met, with no new version.
        let mut tx = w.k.db.system_tenant_tx(w.tenant).await.unwrap();
        w.k.set_values_tx(&w.admin, &mut tx, "S9Case", c, obj(json!({"status": "Closed"}))).await.unwrap();
        tx.commit().await.unwrap();
        let now = w.k.get(&w.admin, "S9Case", c, false).await.unwrap()["close_state"].clone();
        assert_ne!(now, open, "the target moved: {open} to {now}");
        let a = w.k.get_as_of(&w.admin, "S9Case", c, t).await.unwrap();
        assert_eq!(a["close_state"], open, "follow_targets' write is on the trail: {a:?}");
    });
}
