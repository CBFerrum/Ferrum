//! `below`: an own-record rule's verbs that also reach the records of everyone below its holder in the reporting line
//! (gapclose/design/S9-sharing.md R2, R3, R4, R10, R13; slice S9-1), against a real PostgreSQL. The line reaches exactly
//! the verbs a rule lists, at the call sites §2.4 opts in, never anything else keyed by a record; a save reached only by
//! the line keeps the record's reach, hooks included; it lifts no field group; a move or an unticked verb counts at the
//! next read; a key narrowed to own records never reaches below.
//!
//! The line: boss (Lead) ← mid (Rep) ← ann (Plain); stray (Plain) is in no one's line.

mod s9w;

use ferrum_kernel::ctx::{Action, Made};
use ferrum_kernel::{Ctx, Error, ListQuery, view_scope};
use ferrum_meta::PermissionDef;
use s9w::{go, obj, world};
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};
use uuid::Uuid;

struct Line {
    w: s9w::W,
    boss: Ctx,
    mid: Ctx,
    ann: Ctx,
    stray: Ctx,
    /// ann's deal, mid's deal, stray's deal.
    ann_deal: Uuid,
    mid_deal: Uuid,
    stray_deal: Uuid,
}

async fn line() -> Line {
    let w = world().await;
    let (boss_id, boss) = w.person("boss@s9.test", &["Lead"]).await;
    let (mid_id, mid) = w.person("mid@s9.test", &["Rep"]).await;
    let (ann_id, ann) = w.person("ann@s9.test", &["Plain"]).await;
    let (_, stray) = w.person("stray@s9.test", &["Plain"]).await;
    w.line(mid_id, Some(boss_id)).await;
    w.line(ann_id, Some(mid_id)).await;
    let ann_deal = w.deal(&ann, "ann's", json!({"territory": "south"})).await;
    let mid_deal = w.deal(&mid, "mid's", json!({})).await;
    let stray_deal = w.deal(&stray, "stray's", json!({})).await;
    Line { w, boss, mid, ann, stray, ann_deal, mid_deal, stray_deal }
}

#[test]
fn a_below_rule_reaches_the_records_of_everyone_below_and_no_one_else() {
    go(|| async {
        let l = line().await;
        let seen: BTreeSet<Uuid> = l.w.listed(&l.boss).await.into_iter().collect();
        assert_eq!(seen, BTreeSet::from([l.ann_deal, l.mid_deal]), "everyone below, at every depth, and no one else");
        assert!(l.w.sees(&l.boss, l.ann_deal).await && !l.w.sees(&l.boss, l.stray_deal).await);
        // By an owner field too: a deal assigned to ann, made by stray.
        let assigned = l.w.deal(&l.stray, "for ann", json!({"assigned_to": " ANN@s9.test "})).await;
        assert!(l.w.sees(&l.boss, assigned).await);
        // Upwards reaches nothing: ann sees none of mid's.
        assert!(!l.w.sees(&l.ann, l.mid_deal).await);
    });
}

#[test]
fn a_below_rule_gives_only_its_own_verbs() {
    go(|| async {
        let l = line().await;
        // mid's rule lists `below: [read]`: ann's deal is read, never written or exported.
        assert!(l.w.sees(&l.mid, l.ann_deal).await);
        let e = l.w.k.update(&l.mid, "S9Deal", l.ann_deal, obj(json!({"amount": 5})), None).await.unwrap_err();
        assert!(matches!(e, Error::NotFound(_)), "{e:?}");
        assert!(matches!(l.w.k.delete(&l.mid, "S9Deal", l.ann_deal, None).await, Err(Error::NotFound(_)) | Err(Error::Forbidden(_))));
        // boss's lists `write` and `export` as well.
        l.w.k.update(&l.boss, "S9Deal", l.ann_deal, obj(json!({"amount": 5})), None).await.unwrap();
        let q = ListQuery { limit: Some(100), ..Default::default() };
        let out = l.w.k.list_as(&l.boss, "S9Deal", &q, 10_000, Action::Export).await.unwrap();
        assert!(out.rows.iter().any(|r| r["id"] == json!(l.ann_deal.to_string())), "export reaches below");
        assert!(l.w.k.delete(&l.boss, "S9Deal", l.ann_deal, None).await.is_err(), "delete is never a line verb");
    });
}

#[test]
fn own_rules_without_below_reach_no_report_s_records() {
    go(|| async {
        let w = world().await;
        let (top_id, top) = w.person("top@s9.test", &["Plain"]).await;
        let (low_id, low) = w.person("low@s9.test", &["Plain"]).await;
        w.line(low_id, Some(top_id)).await;
        let d = w.deal(&low, "low's", json!({})).await;
        assert!(!w.sees(&top, d).await && w.listed(&top).await.is_empty());
    });
}

#[test]
fn a_line_manager_s_save_cannot_change_reach_even_through_a_hook() {
    go(|| async {
        let l = line().await;
        // R3: a reach field named outright (the owner field, the territory a rule reads).
        for patch in [json!({"assigned_to": "boss@s9.test"}), json!({"territory": "north"})] {
            let e = l.w.k.update(&l.boss, "S9Deal", l.ann_deal, obj(patch.clone()), None).await.unwrap_err();
            assert!(matches!(&e, Error::Validation(v) if v[0].message.contains("keeps its owner and reach")), "{patch}: {e:?}");
        }
        // R4: the hook moves the territory from the title.
        let e = l.w.k.update(&l.boss, "S9Deal", l.ann_deal, obj(json!({"title": "move:north"})), None).await.unwrap_err();
        assert!(matches!(&e, Error::Forbidden(m) if m.contains("would change who reaches")), "{e:?}");
        let d = l.w.k.get(&l.w.admin, "S9Deal", l.ann_deal, false).await.unwrap();
        assert_eq!((d["title"].clone(), d["territory"].clone()), (json!("ann's"), json!("south")), "nothing written");
        // The owner by rules may.
        l.w.k.update(&l.ann, "S9Deal", l.ann_deal, obj(json!({"title": "move:east"})), None).await.unwrap();
    });
}

#[test]
fn a_hook_s_own_rule_still_saves_through_the_line() {
    go(|| async {
        let l = line().await;
        // Stored south with region n behind the pipeline's back: any save makes it north (the app's own rule).
        let mut tx = l.w.k.db.system_tenant_tx(l.w.tenant).await.unwrap();
        l.w.k.set_values_tx(&l.w.admin, &mut tx, "S9Deal", l.ann_deal, obj(json!({"region": "n"}))).await.unwrap();
        tx.commit().await.unwrap();
        l.w.k.update(&l.boss, "S9Deal", l.ann_deal, obj(json!({"amount": 9})), None).await.unwrap();
        assert_eq!(l.w.k.get(&l.w.admin, "S9Deal", l.ann_deal, false).await.unwrap()["territory"], json!("north"));
    });
}

#[test]
fn the_line_shows_no_field_group() {
    go(|| async {
        let l = line().await;
        let own = l.w.deal(&l.boss, "boss's", json!({})).await;
        assert_eq!(l.w.k.view(&l.boss, "S9Deal", own, false).await.unwrap()["margin"], json!("M-boss's"), "his rule's group on his own");
        let below = l.w.k.view(&l.boss, "S9Deal", l.ann_deal, false).await.unwrap();
        assert!(below.get("margin").is_none_or(Value::is_null), "the line lifts no group: {below:?}");
        let q = ListQuery { filters: vec![ferrum_kernel::Filter::eq("margin", "M-ann's")], ..Default::default() };
        assert!(l.w.k.view_list(&l.boss, "S9Deal", &q).await.is_err(), "nor filters by one");
        let e = l.w.k.update(&l.boss, "S9Deal", l.ann_deal, obj(json!({"margin": "X"})), None).await.unwrap_err();
        assert!(matches!(e, Error::Validation(_)), "{e:?}");
    });
}

#[test]
fn a_move_takes_effect_at_the_next_read() {
    go(|| async {
        let l = line().await;
        assert!(l.w.sees(&l.mid, l.ann_deal).await);
        l.w.line(l.ann.user, Some(l.stray.user)).await;
        assert!(!l.w.sees(&l.mid, l.ann_deal).await, "no cache outlives the move");
        assert!(!l.w.listed(&l.boss).await.contains(&l.ann_deal));
        l.w.line(l.ann.user, None).await;
        assert!(!l.w.sees(&l.stray, l.ann_deal).await, "stray's rule has no below");
    });
}

#[test]
fn a_line_reader_cannot_assign_tag_or_publish() {
    go(|| async {
        let l = line().await;
        let k = &l.w.k;
        assert!(k.tags(&l.mid, "S9Deal", l.ann_deal).await.is_ok(), "listing is seeing");
        assert!(k.comments(&l.mid, "S9Deal", l.ann_deal).await.is_ok());
        assert!(k.add_comment_shared(&l.mid, "S9Deal", l.ann_deal, "internal", &[], false).await.is_ok(), "an internal comment is one's own");
        assert!(k.set_tags(&l.mid, "S9Deal", l.ann_deal, &["hot".into()]).await.is_err());
        assert!(k.assign(&l.mid, "S9Deal", l.ann_deal, l.mid.user, None, None, None).await.is_err());
        assert!(k.add_comment_shared(&l.mid, "S9Deal", l.ann_deal, "to the customer", &[], true).await.is_err(), "publishing is the rules'");
        // The line's `write` tags.
        assert!(k.set_tags(&l.boss, "S9Deal", l.ann_deal, &["hot".into()]).await.is_ok());
    });
}

#[test]
fn a_line_manager_prints_a_report_s_record() {
    go(|| async {
        let l = line().await;
        assert!(l.w.k.print_choices(&l.mid, "S9Deal", Some(l.ann_deal)).await.is_ok());
        assert!(matches!(l.w.k.print_choices(&l.stray, "S9Deal", Some(l.ann_deal)).await, Err(Error::NotFound(_))));
    });
}

#[test]
fn a_path_s_last_field_is_a_reach_field() {
    go(|| async {
        let l = line().await;
        let ent = l.w.admin.schema.entity("S9Person").unwrap().clone();
        let mut tx = l.w.k.db.tenant_tx(l.w.tenant).await.unwrap();
        let fields = ferrum_kernel::reach::fields(&l.w.admin, &mut tx, &ent).await.unwrap();
        tx.commit().await.unwrap();
        assert!(fields.contains("user_email") && fields.contains("reports_to"), "the line's person and manager: {fields:?}");
        let deal = l.w.admin.schema.entity("S9Deal").unwrap().clone();
        let mut tx = l.w.k.db.tenant_tx(l.w.tenant).await.unwrap();
        let fields = ferrum_kernel::reach::fields(&l.w.admin, &mut tx, &deal).await.unwrap();
        tx.commit().await.unwrap();
        assert!(fields.contains("assigned_to") && fields.contains("territory"), "{fields:?}");
    });
}

#[test]
fn an_automation_cannot_move_a_record_a_manager_edited_through_the_line() {
    go(|| async {
        let l = line().await;
        l.w.k.update(&l.boss, "S9Deal", l.ann_deal, obj(json!({"amount": 3})), None).await.unwrap();
        // The automation reacting to that save writes the record through `update_keeping_reach`.
        let auto = Ctx { made: Made::Automation, ..l.w.admin.clone() };
        let mut tx = l.w.k.db.tenant_tx(l.w.tenant).await.unwrap();
        let e = l.w.k.update_keeping_reach(&auto, &mut tx, "S9Deal", l.ann_deal, obj(json!({"territory": "north"}))).await.unwrap_err();
        assert!(format!("{e:?}").contains("an automation does not move it"), "{e:?}");
        l.w.k.update_keeping_reach(&auto, &mut tx, "S9Deal", l.ann_deal, obj(json!({"amount": 4}))).await.unwrap();
        tx.commit().await.unwrap();
    });
}

#[test]
fn unticking_below_read_removes_that_reach_and_nothing_else() {
    go(|| async {
        let l = line().await;
        let own = l.w.deal(&l.mid, "mid's second", json!({})).await;
        let rule: PermissionDef = serde_json::from_value(json!({"entity": "S9Deal", "read": true, "write": true, "create": true, "if_owner": true})).unwrap();
        l.w.k.set_role_permission(&l.w.admin, "Rep", &rule).await.unwrap();
        let mid = l.w.ctx(l.mid.user).await;
        assert!(!l.w.sees(&mid, l.ann_deal).await, "below's reach gone");
        assert!(l.w.sees(&mid, own).await && l.w.sees(&mid, l.mid_deal).await, "the rule's own reach stays");
    });
}

#[test]
fn a_key_limited_to_own_records_never_reaches_below() {
    go(|| async {
        let l = line().await;
        let grants = BTreeMap::from([("S9Deal".to_string(), BTreeSet::from(["read (own records)".to_string()]))]);
        let mut key = l.boss.clone();
        key.perms = std::sync::Arc::new(key.perms.limited_to(&grants, &BTreeSet::new(), &key.schema));
        key.in_person = false;
        key.made = Made::Key;
        assert!(!l.w.sees(&key, l.ann_deal).await, "narrowed to own records: no line");
        assert!(l.w.listed(&key).await.is_empty());
    });
}

#[test]
fn every_function_keyed_by_a_record_keeps_rules_alone() {
    go(|| async {
        let l = line().await;
        let k = &l.w.k;
        // reach_it's table, as a line manager (boss reads, writes and exports ann's deal through the line).
        assert!(matches!(k.get(&l.boss, "S9Deal", l.ann_deal, false).await, Err(Error::NotFound(_))), "get: rules");
        assert!(k.delete(&l.boss, "S9Deal", l.ann_deal, None).await.is_err(), "delete: rules");
        assert!(k.submit(&l.boss, "S9Deal", l.ann_deal, None).await.is_err(), "submit: rules");
        assert!(matches!(k.run_action(&l.boss, "S9Deal", l.ann_deal, "lock", json!({})).await, Err(Error::NotFound(_))), "writing actions: rules");
        assert!(matches!(k.audit_trail(&l.boss, "S9Deal", l.ann_deal).await, Err(Error::NotFound(_))), "the trail: rules (R17)");
        let q = ListQuery { limit: Some(100), ..Default::default() };
        let rules_list = k.list(&l.boss, "S9Deal", &q).await.unwrap();
        assert!(rules_list.rows.iter().all(|r| r["id"] != json!(l.ann_deal.to_string())), "list: rules");
    });
}

/// The plan of a list of S9Deal as `ctx` sees it, through the builder and the arms requests use.
async fn plan(l: &Line, ctx: &Ctx, seqscan: bool) -> String {
    let ent = ctx.schema.entity("S9Deal").unwrap().clone();
    let mut scope = view_scope(ctx, &ent, true).unwrap();
    let mut tx = l.w.k.db.tenant_tx(l.w.tenant).await.unwrap();
    scope.resolve(&mut tx).await.unwrap();
    if !seqscan {
        sqlx::query("set local enable_seqscan = off").execute(&mut *tx).await.unwrap();
    }
    let mut qb = sqlx::QueryBuilder::new(format!("explain select a.id from {} a where a.tenant_id = ", ent.table));
    qb.push_bind(l.w.tenant);
    scope.push_sql(&mut qb, "a");
    let rows: Vec<String> = qb.build_query_scalar().fetch_all(&mut *tx).await.unwrap();
    tx.rollback().await.unwrap();
    rows.join("\n")
}

#[test]
fn sparse_reach_lists_use_the_owner_indexes() {
    go(|| async {
        let l = line().await;
        let p = plan(&l, &l.boss, false).await;
        assert!(p.contains("created_by = ANY"), "bound people: {p}");
        assert!(!p.contains("person_below"), "the line resolved before the statement: {p}");
        // An owner index (S9-1's `ixo_` on an owner field or `created_by`), never a scan of the table.
        assert!(p.contains("ixo_") && !p.contains("Seq Scan"), "the owner index: {p}");
    });
}

#[test]
fn wide_line_arms_use_exists_past_two_thousand_people() {
    go(|| async {
        let l = line().await;
        let mut tx = l.w.k.db.system_tenant_tx(l.w.tenant).await.unwrap();
        sqlx::query(
            "insert into app_user (tenant_id, id, email, full_name, manager_id) \
             select $1, gen_random_uuid(), 'w' || g || '@s9.test', 'W' || g, $2 from generate_series(1, 2001) g",
        )
        .bind(l.w.tenant)
        .bind(l.ann.user)
        .execute(&mut *tx)
        .await
        .unwrap();
        tx.commit().await.unwrap();
        let p = plan(&l, &l.boss, true).await;
        assert!(p.contains("person_below"), "past 2,000 people the arm probes the closure: {p}");
        // Still the same answer.
        assert!(l.w.sees(&l.boss, l.ann_deal).await);
    });
}

#[test]
fn a_line_manager_reads_no_trail_until_it_is_masked_per_version() {
    go(|| async {
        let l = line().await;
        assert!(l.w.sees(&l.boss, l.ann_deal).await, "boss reads ann's deal through the line");
        let e = l.w.k.audit_trail(&l.boss, "S9Deal", l.ann_deal).await.unwrap_err();
        assert!(matches!(e, Error::NotFound(_)), "the trail is the rules' (R17): {e:?}");
        assert!(l.w.k.audit_trail(&l.ann, "S9Deal", l.ann_deal).await.is_ok());
    });
}
