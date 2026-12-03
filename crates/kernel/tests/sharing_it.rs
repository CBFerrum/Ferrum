//! Sharing one record with a person or a team (gapclose/design/S9-sharing.md §2.6, R1-R9, R13, R14, R16; slice S9-2),
//! against a real PostgreSQL. A share reaches one record within the grantee's own rights (never an entity, a company or
//! a field group they lack), for seeing and, written, for editing fields that decide no one's reach; it ends at once;
//! only someone whose rules change the record shares it, never an agent; a team share follows the team.

mod s9w;

use ferrum_kernel::ctx::Made;
use ferrum_kernel::share::{ShareInput, TeamRef};
use ferrum_kernel::{Ctx, Error, ListQuery};
use s9w::{go, id_of, obj, world};
use serde_json::{Value, json};
use uuid::Uuid;

async fn share(w: &s9w::W, by: &Ctx, deal: Uuid, user: Option<Uuid>, team: Option<Uuid>, access: &str, until: Option<&str>) -> ferrum_kernel::Result<Value> {
    let s = ShareInput {
        entity: "S9Deal".into(),
        id: deal,
        user,
        team: team.map(|id| TeamRef { entity: "S9Team".into(), id }),
        access: access.into(),
        until: until.map(str::to_string),
    };
    let mut tx = w.k.db.tenant_tx(w.tenant).await?;
    let out = w.k.share_tx(by, &mut tx, &s).await;
    match out {
        Ok(v) => {
            tx.commit().await?;
            Ok(v)
        }
        Err(e) => {
            tx.rollback().await?;
            Err(e)
        }
    }
}

async fn unshare(w: &s9w::W, by: &Ctx, deal: Uuid, share: Uuid) -> ferrum_kernel::Result<Value> {
    let mut tx = w.k.db.tenant_tx(w.tenant).await?;
    let out = w.k.unshare_tx(by, &mut tx, "S9Deal", deal, share).await?;
    tx.commit().await?;
    Ok(out)
}

fn share_id(v: &Value) -> Uuid {
    v["share"]["id"].as_str().unwrap().parse().unwrap()
}

/// Owner `own` (Plain) with a deal in the south; `rep` (Plain) and `bea` (Plain) are peers; `nobody` reads no deals.
struct S {
    w: s9w::W,
    own: Ctx,
    rep: Ctx,
    bea: Ctx,
    deal: Uuid,
}

async fn setup() -> S {
    let w = world().await;
    let (_, own) = w.person("own@s9.test", &["Plain"]).await;
    let (_, rep) = w.person("rep@s9.test", &["Plain"]).await;
    let (_, bea) = w.person("bea@s9.test", &["Plain"]).await;
    let deal = w.deal(&own, "own's", json!({"territory": "south"})).await;
    S { w, own, rep, bea, deal }
}

#[test]
fn a_share_never_reaches_someone_without_a_rule_for_the_entity() {
    go(|| async {
        let s = setup().await;
        let (nobody_id, nobody) = s.w.person("nobody@s9.test", &["People"]).await;
        let e = share(&s.w, &s.own, s.deal, Some(nobody_id), None, "read", None).await.unwrap_err();
        assert!(matches!(&e, Error::Validation(v) if v[0].field == "user"), "{e:?}");
        // A row written behind the platform's back still gives nothing: no rule for the entity, 403 as before.
        let mut tx = s.w.k.db.system_tenant_tx(s.w.tenant).await.unwrap();
        sqlx::query("insert into record_share (tenant_id, id, entity, record_id, user_id, access, created_by) values ($1, gen_random_uuid(), 'S9Deal', $2, $3, 'write', $4)")
            .bind(s.w.tenant)
            .bind(s.deal)
            .bind(nobody_id)
            .bind(s.own.user)
            .execute(&mut *tx)
            .await
            .unwrap();
        tx.commit().await.unwrap();
        assert!(matches!(s.w.k.view(&nobody, "S9Deal", s.deal, false).await, Err(Error::Forbidden(_))));
    });
}

#[test]
fn a_read_share_changes_nothing() {
    go(|| async {
        let s = setup().await;
        share(&s.w, &s.own, s.deal, Some(s.rep.user), None, "read", None).await.unwrap();
        assert!(s.w.sees(&s.rep, s.deal).await && s.w.listed(&s.rep).await.contains(&s.deal));
        assert!(matches!(s.w.k.update(&s.rep, "S9Deal", s.deal, obj(json!({"amount": 1})), None).await, Err(Error::NotFound(_))));
        assert!(s.w.k.delete(&s.rep, "S9Deal", s.deal, None).await.is_err());
        assert!(!s.w.sees(&s.bea, s.deal).await, "a peer gets nothing");
    });
}

#[test]
fn a_write_share_edits_fields_and_nothing_more() {
    go(|| async {
        let s = setup().await;
        share(&s.w, &s.own, s.deal, Some(s.rep.user), None, "write", None).await.unwrap();
        s.w.k.update(&s.rep, "S9Deal", s.deal, obj(json!({"amount": 7})), None).await.unwrap();
        assert!(s.w.k.delete(&s.rep, "S9Deal", s.deal, None).await.is_err(), "delete is the rules'");
        assert!(s.w.k.submit(&s.rep, "S9Deal", s.deal, None).await.is_err(), "submit is the rules'");
        assert!(share(&s.w, &s.rep, s.deal, Some(s.bea.user), None, "read", None).await.is_err(), "passing it on is the rules'");
    });
}

#[test]
fn a_write_share_cannot_take_the_record() {
    go(|| async {
        let s = setup().await;
        share(&s.w, &s.own, s.deal, Some(s.rep.user), None, "write", None).await.unwrap();
        for patch in [json!({"assigned_to": "rep@s9.test"}), json!({"territory": "north"})] {
            let e = s.w.k.update(&s.rep, "S9Deal", s.deal, obj(patch.clone()), None).await.unwrap_err();
            assert!(matches!(&e, Error::Validation(v) if v[0].message.contains("keeps its owner and reach")), "{patch}: {e:?}");
        }
    });
}

#[test]
fn a_write_share_cannot_take_the_record_through_a_hook() {
    go(|| async {
        let s = setup().await;
        share(&s.w, &s.own, s.deal, Some(s.rep.user), None, "write", None).await.unwrap();
        let e = s.w.k.update(&s.rep, "S9Deal", s.deal, obj(json!({"title": "move:north"})), None).await.unwrap_err();
        assert!(matches!(&e, Error::Forbidden(m) if m.contains("would change who reaches")), "{e:?}");
    });
}

#[test]
fn a_hook_s_own_rule_still_saves_through_a_share() {
    go(|| async {
        let s = setup().await;
        share(&s.w, &s.own, s.deal, Some(s.rep.user), None, "write", None).await.unwrap();
        let mut tx = s.w.k.db.system_tenant_tx(s.w.tenant).await.unwrap();
        s.w.k.set_values_tx(&s.w.admin, &mut tx, "S9Deal", s.deal, obj(json!({"region": "n"}))).await.unwrap();
        tx.commit().await.unwrap();
        s.w.k.update(&s.rep, "S9Deal", s.deal, obj(json!({"amount": 2})), None).await.unwrap();
    });
}

#[test]
fn a_read_share_neither_deletes_nor_publishes_what_is_attached() {
    go(|| async {
        let s = setup().await;
        share(&s.w, &s.own, s.deal, Some(s.rep.user), None, "read", None).await.unwrap();
        let k = &s.w.k;
        assert!(k.attachments(&s.rep, "S9Deal", s.deal).await.is_ok(), "listing is seeing");
        assert!(k.add_comment_shared(&s.rep, "S9Deal", s.deal, "to the customer", &[], true).await.is_err(), "publishing is the rules'");
        let file = Uuid::now_v7();
        let mut tx = k.db.system_tenant_tx(s.w.tenant).await.unwrap();
        sqlx::query(
            "insert into file_object (tenant_id, id, entity, record_id, file_name, content_type, size_bytes, storage_key, sha256, created_by) \
             values ($1, $2, 'S9Deal', $3, 'a.txt', 'text/plain', 1, 'k/a', 'x', $4)",
        )
        .bind(s.w.tenant)
        .bind(file)
        .bind(s.deal)
        .bind(s.own.user)
        .execute(&mut *tx)
        .await
        .unwrap();
        tx.commit().await.unwrap();
        assert!(k.delete_file(&s.rep, file).await.is_err());
        assert!(k.share_file(&s.rep, file, true).await.is_err());
    });
}

#[test]
fn an_expired_share_reaches_nothing() {
    go(|| async {
        let s = setup().await;
        let v = share(&s.w, &s.own, s.deal, Some(s.rep.user), None, "read", Some("2999-01-01")).await.unwrap();
        assert!(s.w.sees(&s.rep, s.deal).await);
        let mut tx = s.w.k.db.system_tenant_tx(s.w.tenant).await.unwrap();
        sqlx::query("update record_share set expires_at = now() - interval '1 second' where id = $1").bind(share_id(&v)).execute(&mut *tx).await.unwrap();
        tx.commit().await.unwrap();
        assert!(!s.w.sees(&s.rep, s.deal).await && !s.w.listed(&s.rep).await.contains(&s.deal));
        assert!(share(&s.w, &s.own, s.deal, Some(s.rep.user), None, "read", Some("2001-01-01")).await.is_err(), "an end in the past");
    });
}

#[test]
fn an_unshared_record_is_gone_from_the_next_read_and_list() {
    go(|| async {
        let s = setup().await;
        let v = share(&s.w, &s.own, s.deal, Some(s.rep.user), None, "write", None).await.unwrap();
        assert!(s.w.listed(&s.rep).await.contains(&s.deal));
        assert_eq!(unshare(&s.w, &s.own, s.deal, share_id(&v)).await.unwrap()["removed"], json!(true));
        assert!(!s.w.sees(&s.rep, s.deal).await && !s.w.listed(&s.rep).await.contains(&s.deal));
        assert_eq!(unshare(&s.w, &s.own, s.deal, share_id(&v)).await.unwrap()["removed"], json!(false));
    });
}

#[test]
fn only_someone_who_may_change_the_record_by_their_own_rules_shares_it() {
    go(|| async {
        let s = setup().await;
        // bea does not see it: not found; rep reads it through a share: still not theirs to share.
        assert!(matches!(share(&s.w, &s.bea, s.deal, Some(s.rep.user), None, "read", None).await, Err(Error::NotFound(_))));
        share(&s.w, &s.own, s.deal, Some(s.rep.user), None, "write", None).await.unwrap();
        assert!(matches!(share(&s.w, &s.rep, s.deal, Some(s.bea.user), None, "read", None).await, Err(Error::Forbidden(_))));
        share(&s.w, &s.w.admin.clone(), s.deal, Some(s.bea.user), None, "read", None).await.unwrap();
    });
}

#[test]
fn an_agent_cannot_share() {
    go(|| async {
        let s = setup().await;
        for made in [Made::Agent, Made::Key, Made::Automation] {
            let not_a_person = Ctx { made, in_person: false, ..s.own.clone() };
            let e = share(&s.w, &not_a_person, s.deal, Some(s.rep.user), None, "read", None).await.unwrap_err();
            assert!(matches!(e, Error::Refused { code: "at_screen", .. }), "{made:?}: {e:?}");
        }
    });
}

#[test]
fn a_team_share_follows_the_team_s_members_and_its_off_switch() {
    go(|| async {
        let s = setup().await;
        let team =
            s.w.k.insert(&s.w.admin, "S9Team", obj(json!({"name": "South", "manager": "rep@s9.test", "members": [{"person": "bea@s9.test"}]}))).await.unwrap();
        share(&s.w, &s.own, s.deal, None, Some(id_of(&team)), "read", None).await.unwrap();
        assert!(s.w.sees(&s.rep, s.deal).await && s.w.sees(&s.bea, s.deal).await, "manager and members");
        s.w.k.update(&s.w.admin, "S9Team", id_of(&team), obj(json!({"members": []})), None).await.unwrap();
        assert!(!s.w.sees(&s.bea, s.deal).await, "a member taken off loses it at once");
        s.w.k.update(&s.w.admin, "S9Team", id_of(&team), obj(json!({"disabled": true})), None).await.unwrap();
        assert!(!s.w.sees(&s.rep, s.deal).await && !s.w.listed(&s.rep).await.contains(&s.deal), "a team that is off reaches nothing");
    });
}

#[test]
fn a_team_is_shared_only_on_its_declared_entities() {
    go(|| async {
        let s = setup().await;
        let p = s.w.k.insert(&s.w.admin, "S9Person", obj(json!({"full_name": "X"}))).await.unwrap();
        let input = ShareInput {
            entity: "S9Deal".into(),
            id: s.deal,
            user: None,
            team: Some(TeamRef { entity: "S9Person".into(), id: id_of(&p) }),
            access: "read".into(),
            until: None,
        };
        let mut tx = s.w.k.db.tenant_tx(s.w.tenant).await.unwrap();
        let e = s.w.k.share_tx(&s.own, &mut tx, &input).await.unwrap_err();
        assert!(matches!(&e, Error::Validation(v) if v[0].field == "team"), "{e:?}");
    });
}

#[test]
fn team_ids_are_resolved_before_the_arm() {
    go(|| async {
        let s = setup().await;
        let team = s.w.k.insert(&s.w.admin, "S9Team", obj(json!({"name": "South", "manager": "rep@s9.test"}))).await.unwrap();
        share(&s.w, &s.own, s.deal, None, Some(id_of(&team)), "read", None).await.unwrap();
        let ent = s.rep.schema.entity("S9Deal").unwrap().clone();
        let mut scope = ferrum_kernel::view_scope(&s.rep, &ent, true).unwrap();
        let mut tx = s.w.k.db.tenant_tx(s.w.tenant).await.unwrap();
        scope.resolve(&mut tx).await.unwrap();
        let p = scope.person.as_ref().unwrap();
        assert_eq!(p.team_ids.as_ref().unwrap()[0].1, vec![id_of(&team)], "teams found once, before any statement");
        assert_eq!(p.shared_ids.as_deref(), Some(&[s.deal][..]));
        let mut qb = sqlx::QueryBuilder::new(format!("explain select a.id from {} a where a.tenant_id = ", ent.table));
        qb.push_bind(s.w.tenant);
        scope.push_sql(&mut qb, "a");
        let plan: Vec<String> = qb.build_query_scalar().fetch_all(&mut *tx).await.unwrap();
        tx.rollback().await.unwrap();
        let plan = plan.join("\n");
        assert!(!plan.contains("s9_team") && !plan.contains("record_share"), "no team or share table inside the arm: {plan}");
    });
}

#[test]
fn a_read_share_holder_cannot_assign_tag_or_publish() {
    go(|| async {
        let s = setup().await;
        share(&s.w, &s.own, s.deal, Some(s.rep.user), None, "read", None).await.unwrap();
        let k = &s.w.k;
        assert!(k.tags(&s.rep, "S9Deal", s.deal).await.is_ok());
        assert!(k.set_tags(&s.rep, "S9Deal", s.deal, &["x".into()]).await.is_err());
        assert!(k.assign(&s.rep, "S9Deal", s.deal, s.rep.user, None, None, None).await.is_err());
        assert!(k.add_comment_shared(&s.rep, "S9Deal", s.deal, "out", &[], true).await.is_err());
    });
}

#[test]
fn a_share_holder_prints_the_shared_record() {
    go(|| async {
        let s = setup().await;
        assert!(s.w.k.print_choices(&s.rep, "S9Deal", Some(s.deal)).await.is_err());
        share(&s.w, &s.own, s.deal, Some(s.rep.user), None, "read", None).await.unwrap();
        assert!(s.w.k.print_choices(&s.rep, "S9Deal", Some(s.deal)).await.is_ok());
    });
}

#[test]
fn an_automation_cannot_move_a_record_a_share_holder_edited() {
    go(|| async {
        let s = setup().await;
        share(&s.w, &s.own, s.deal, Some(s.rep.user), None, "write", None).await.unwrap();
        s.w.k.update(&s.rep, "S9Deal", s.deal, obj(json!({"amount": 3})), None).await.unwrap();
        let auto = Ctx { made: Made::Automation, ..s.w.admin.clone() };
        let mut tx = s.w.k.db.tenant_tx(s.w.tenant).await.unwrap();
        let e = s.w.k.update_keeping_reach(&auto, &mut tx, "S9Deal", s.deal, obj(json!({"territory": "north"}))).await.unwrap_err();
        assert!(format!("{e:?}").contains("an automation does not move it"), "{e:?}");
    });
}

#[test]
fn outside_people_never_reach_a_record_through_a_share() {
    go(|| async {
        let s = setup().await;
        share(&s.w, &s.own, s.deal, Some(s.rep.user), None, "read", None).await.unwrap();
        let outside = Ctx { outside: true, ..s.rep.clone() };
        assert!(!s.w.sees(&outside, s.deal).await);
        assert!(share(&s.w, &outside, s.deal, Some(s.bea.user), None, "read", None).await.is_err());
    });
}

#[test]
fn a_share_does_not_cross_the_grantee_s_company_scope() {
    go(|| async {
        let s = setup().await;
        // rep is scoped to another deal: their scopes hold over every arm.
        let other = s.w.deal(&s.own, "other", json!({})).await;
        let mut tx = s.w.k.db.system_tenant_tx(s.w.tenant).await.unwrap();
        sqlx::query("insert into user_scope (tenant_id, user_id, entity, value) values ($1, $2, 'S9Deal', $3)")
            .bind(s.w.tenant)
            .bind(s.rep.user)
            .bind(other)
            .execute(&mut *tx)
            .await
            .unwrap();
        tx.commit().await.unwrap();
        s.w.k.invalidate_tenant_users(s.w.tenant);
        let e = share(&s.w, &s.own, s.deal, Some(s.rep.user), None, "read", None).await.unwrap_err();
        assert!(matches!(&e, Error::Validation(v) if v[0].field == "user"), "{e:?}");
    });
}

#[test]
fn a_shared_record_shows_no_field_group_and_cannot_be_filtered_by_one() {
    go(|| async {
        let w = world().await;
        let (_, lead) = w.person("lead@s9.test", &["Lead"]).await;
        let (_, other) = w.person("other@s9.test", &["Lead"]).await;
        let deal = w.deal(&lead, "lead's", json!({})).await;
        share(&w, &lead, deal, Some(other.user), None, "write", None).await.unwrap();
        let d = w.k.view(&other, "S9Deal", deal, false).await.unwrap();
        assert!(d.get("margin").is_none_or(Value::is_null), "{d:?}");
        let q = ListQuery { filters: vec![ferrum_kernel::Filter::eq("margin", "M-lead's")], ..Default::default() };
        assert!(w.k.view_list(&other, "S9Deal", &q).await.is_err());
        assert!(w.k.update(&other, "S9Deal", deal, obj(json!({"margin": "X"})), None).await.is_err());
    });
}

#[test]
fn a_share_does_not_open_generated_documents() {
    go(|| async {
        let s = setup().await;
        share(&s.w, &s.own, s.deal, Some(s.rep.user), None, "write", None).await.unwrap();
        let file = Uuid::now_v7();
        let mut tx = s.w.k.db.system_tenant_tx(s.w.tenant).await.unwrap();
        sqlx::query(
            "insert into file_object (tenant_id, id, entity, record_id, file_name, content_type, size_bytes, storage_key, sha256, created_by, document) \
             values ($1, $2, 'S9Deal', $3, 'quote.pdf', 'application/pdf', 1, 'k/q', 'x', $4, 'quote')",
        )
        .bind(s.w.tenant)
        .bind(file)
        .bind(s.deal)
        .bind(s.own.user)
        .execute(&mut *tx)
        .await
        .unwrap();
        tx.commit().await.unwrap();
        assert!(matches!(s.w.k.file_info(&s.rep, file).await, Err(Error::NotFound(_))), "the workspace's view is the rules'");
        assert!(s.w.k.file_info(&s.own, file).await.is_ok());
        assert!(s.w.k.delete_file(&s.rep, file).await.is_err());
    });
}

#[test]
fn a_grantee_sees_only_their_own_share() {
    go(|| async {
        let s = setup().await;
        share(&s.w, &s.own, s.deal, Some(s.rep.user), None, "read", None).await.unwrap();
        share(&s.w, &s.own, s.deal, Some(s.bea.user), None, "read", None).await.unwrap();
        let theirs = s.w.k.shares(&s.rep, "S9Deal", s.deal).await.unwrap();
        assert_eq!((theirs["shares"].as_array().unwrap().len(), theirs["can_share"].clone()), (1, json!(false)), "{theirs}");
        assert_eq!(theirs["shares"][0]["user"], json!(s.rep.user));
        assert_eq!(s.w.k.shares(&s.own, "S9Deal", s.deal).await.unwrap()["shares"].as_array().unwrap().len(), 2);
        let mine = s.w.k.shared_with_me(&s.rep, None).await.unwrap();
        assert_eq!(mine["records"][0]["id"], json!(s.deal));
    });
}

#[test]
fn the_caps_hold_under_racing_shares() {
    go(|| async {
        let s = setup().await;
        // Two shares of one record to one grantee at once: one row (the unique index and the record's lock).
        let (a, b) =
            tokio::join!(share(&s.w, &s.own, s.deal, Some(s.rep.user), None, "read", None), share(&s.w, &s.own, s.deal, Some(s.rep.user), None, "write", None));
        assert!(a.is_ok() && b.is_ok(), "{a:?} {b:?}");
        let n = s.w.k.shares(&s.own, "S9Deal", s.deal).await.unwrap()["shares"].as_array().unwrap().len();
        assert_eq!(n, 1);
        assert_eq!(ferrum_kernel::share::PER_RECORD, 200);
        assert_eq!(ferrum_kernel::share::PER_GRANTEE, 2_000);
    });
}

#[test]
fn deleting_merging_and_amending_carry_or_drop_shares() {
    go(|| async {
        let s = setup().await;
        let count = |deal: Uuid| {
            let (k, tenant) = (s.w.k.clone(), s.w.tenant);
            async move {
                let mut tx = k.db.system_tenant_tx(tenant).await.unwrap();
                let n: i64 = sqlx::query_scalar("select count(*) from record_share where record_id = $1").bind(deal).fetch_one(&mut *tx).await.unwrap();
                tx.commit().await.unwrap();
                n
            }
        };
        // Merge: the duplicate's shares move to the record that stays.
        let dup = s.w.deal(&s.own, "dup", json!({})).await;
        share(&s.w, &s.own, dup, Some(s.rep.user), None, "write", None).await.unwrap();
        s.w.k.merge_records(&s.w.admin, "S9Deal", s.deal, dup, "same deal").await.unwrap();
        assert_eq!((count(s.deal).await, count(dup).await), (1, 0));
        // Amend: the original's live shares are copied.
        s.w.k.submit(&s.w.admin, "S9Deal", s.deal, None).await.unwrap();
        s.w.k.cancel(&s.w.admin, "S9Deal", s.deal, None).await.unwrap();
        let amended = id_of(&s.w.k.amend(&s.w.admin, "S9Deal", s.deal).await.unwrap());
        assert_eq!(count(amended).await, 1);
        // Delete: gone with the record.
        s.w.k.delete(&s.w.admin, "S9Deal", amended, None).await.unwrap();
        assert_eq!(count(amended).await, 0);
    });
}

#[test]
fn erasing_a_person_removes_the_shares_to_them() {
    go(|| async {
        let s = setup().await;
        share(&s.w, &s.own, s.deal, Some(s.rep.user), None, "read", None).await.unwrap();
        s.w.k.erase_personal_data(&s.w.admin, "rep@s9.test", "asked").await.unwrap();
        let mut tx = s.w.k.db.system_tenant_tx(s.w.tenant).await.unwrap();
        let n: i64 = sqlx::query_scalar("select count(*) from record_share where user_id = $1").bind(s.rep.user).fetch_one(&mut *tx).await.unwrap();
        tx.commit().await.unwrap();
        assert_eq!(n, 0);
    });
}

#[test]
fn another_workspace_never_sees_a_share() {
    go(|| async {
        let s = setup().await;
        share(&s.w, &s.own, s.deal, Some(s.rep.user), None, "read", None).await.unwrap();
        let other = s9w::new_tenant(&s.w.k, "s9other").await;
        let mut tx = s.w.k.db.tenant_tx(other).await.unwrap();
        let n: i64 = sqlx::query_scalar("select count(*) from record_share").fetch_one(&mut *tx).await.unwrap();
        tx.commit().await.unwrap();
        assert_eq!(n, 0);
    });
}

#[test]
fn every_function_keyed_by_a_record_keeps_rules_alone() {
    go(|| async {
        let s = setup().await;
        share(&s.w, &s.own, s.deal, Some(s.rep.user), None, "write", None).await.unwrap();
        let k = &s.w.k;
        assert!(matches!(k.get(&s.rep, "S9Deal", s.deal, false).await, Err(Error::NotFound(_))), "get: rules");
        assert!(k.delete(&s.rep, "S9Deal", s.deal, None).await.is_err());
        let q = ListQuery { limit: Some(100), ..Default::default() };
        assert!(k.list(&s.rep, "S9Deal", &q).await.unwrap().rows.is_empty(), "list: rules");
        assert!(k.logic_runs_about(&s.rep, "S9Deal", s.deal).await.is_ok(), "process runs about it: opted in");
        assert!(matches!(k.run_action(&s.rep, "S9Deal", s.deal, "lock", json!({})).await, Err(Error::NotFound(_))), "writing actions: rules");
        assert!(k.submit(&s.rep, "S9Deal", s.deal, None).await.is_err(), "submit: rules");
        assert!(k.run_action(&s.own, "S9Deal", s.deal, "lock", json!({})).await.is_ok(), "the owner runs it");
        // A grantee whose own role exports its own deals: the share never reaches export or mail.
        let (_, lea) = s.w.person("lea@s9.test", &["Lead"]).await;
        share(&s.w, &s.own, s.deal, Some(lea.user), None, "write", None).await.unwrap();
        let out = k.list_as(&lea, "S9Deal", &q, 10_000, ferrum_kernel::ctx::Action::Export).await.unwrap();
        assert!(out.rows.iter().all(|r| r["id"] != json!(s.deal.to_string())), "export: rules");
        let ent = lea.schema.entity("S9Deal").unwrap().clone();
        let doc = k.view(&lea, "S9Deal", s.deal, false).await.unwrap();
        let mut tx = k.db.tenant_tx(s.w.tenant).await.unwrap();
        assert!(!ferrum_kernel::ctx::export_scope(&lea, &ent).unwrap().admits(&mut tx, s.w.tenant, &doc).await.unwrap(), "mail: the export scope");
        tx.rollback().await.unwrap();
        // History: who and when only; nothing as of.
        k.turn_on_history(s.w.tenant).await.unwrap();
        assert!(matches!(k.get_as_of(&lea, "S9Deal", s.deal, chrono::Utc::now()).await, Err(Error::NotFound(_))), "as of: rules or line");
        let trail = k.audit_trail(&lea, "S9Deal", s.deal).await.unwrap();
        assert!(trail["events"].as_array().unwrap().iter().filter(|e| e["action"] != json!("share")).all(|e| e["diff"].is_null()), "{trail}");
    });
}

#[test]
fn a_record_of_an_entity_not_shared_one_by_one_is_refused() {
    go(|| async {
        let s = setup().await;
        let p = id_of(&s.w.k.insert(&s.w.admin, "S9Person", obj(json!({"full_name": "X"}))).await.unwrap());
        let input = ShareInput { entity: "S9Person".into(), id: p, user: Some(s.rep.user), team: None, access: "read".into(), until: None };
        let mut tx = s.w.k.db.tenant_tx(s.w.tenant).await.unwrap();
        let e = s.w.k.share_tx(&s.w.admin, &mut tx, &input).await.unwrap_err();
        assert!(matches!(&e, Error::Invalid(m) if m.contains("not shared one by one")), "{e:?}");
    });
}

#[test]
fn only_an_active_member_is_shared_with() {
    go(|| async {
        let s = setup().await;
        let (guest, _) = s.w.person("guest@s9.test", &["Plain"]).await;
        let (gone, _) = s.w.person("gone@s9.test", &["Plain"]).await;
        let mut tx = s.w.k.db.system_tenant_tx(s.w.tenant).await.unwrap();
        sqlx::query("update app_user set kind = 'guest' where id = $1").bind(guest).execute(&mut *tx).await.unwrap();
        sqlx::query("update app_user set is_active = false where id = $1").bind(gone).execute(&mut *tx).await.unwrap();
        tx.commit().await.unwrap();
        s.w.k.invalidate_tenant_users(s.w.tenant);
        for (who, u) in [("a guest", guest), ("an inactive member", gone)] {
            let e = share(&s.w, &s.own, s.deal, Some(u), None, "read", None).await.unwrap_err();
            assert!(matches!(&e, Error::Validation(v) if v[0].field == "user"), "{who}: {e:?}");
        }
    });
}

#[test]
fn a_share_is_ended_by_its_giver_its_grantee_or_who_may_change_the_record() {
    go(|| async {
        let s = setup().await;
        let to_rep = share_id(&share(&s.w, &s.own, s.deal, Some(s.rep.user), None, "read", None).await.unwrap());
        share(&s.w, &s.own, s.deal, Some(s.bea.user), None, "read", None).await.unwrap();
        // bea sees the record through her own share, but rep's is not hers to end.
        assert!(matches!(unshare(&s.w, &s.bea, s.deal, to_rep).await, Err(Error::Forbidden(_))));
        assert!(s.w.sees(&s.rep, s.deal).await);
        // rep leaves it.
        assert_eq!(unshare(&s.w, &s.rep, s.deal, to_rep).await.unwrap()["removed"], json!(true));
        assert!(!s.w.sees(&s.rep, s.deal).await);
    });
}

#[test]
fn a_share_holder_reads_who_and_when_on_the_trail_never_a_value() {
    go(|| async {
        let s = setup().await;
        s.w.k.update(&s.own, "S9Deal", s.deal, obj(json!({"amount": 41})), None).await.unwrap();
        share(&s.w, &s.own, s.deal, Some(s.rep.user), None, "read", None).await.unwrap();
        let trail = s.w.k.audit_trail(&s.rep, "S9Deal", s.deal).await.unwrap();
        let events = trail["events"].as_array().unwrap();
        assert!(events.iter().any(|e| e["action"] == json!("update")), "who and when stay: {trail}");
        for e in events.iter().filter(|e| e["action"] != json!("share")) {
            assert!(e["diff"].is_null(), "no past value through a share (R17): {e}");
        }
        let own = s.w.k.audit_trail(&s.own, "S9Deal", s.deal).await.unwrap();
        assert!(own["events"].as_array().unwrap().iter().any(|e| e["diff"]["amount"][1] == json!(41)), "the rules read values: {own}");
    });
}

#[test]
fn a_merge_that_carries_shares_is_for_an_administrator_in_person() {
    go(|| async {
        let s = setup().await;
        let (_, m) = s.w.person("merger@s9.test", &["Merger"]).await;
        let keep = s.w.deal(&m, "keep", json!({})).await;
        let dup = s.w.deal(&m, "dup", json!({})).await;
        share(&s.w, &m, dup, Some(s.rep.user), None, "read", None).await.unwrap();
        let e = s.w.k.merge_records(&m, "S9Deal", keep, dup, "same deal").await.unwrap_err();
        assert!(matches!(&e, Error::Forbidden(t) if t.contains("an administrator merges them")), "a moved share counts (R19): {e:?}");
        assert!(!s.w.sees(&s.rep, keep).await, "taken back whole");
        let not_in_person = Ctx { in_person: false, made: Made::Key, ..s.w.admin.clone() };
        assert!(matches!(s.w.k.merge_records(&not_in_person, "S9Deal", keep, dup, "same deal").await, Err(Error::Forbidden(_))), "an administrator in person");
        let plain = s.w.deal(&m, "plain", json!({})).await;
        s.w.k.merge_records(&m, "S9Deal", keep, plain, "same deal").await.unwrap();
    });
}

#[test]
fn merging_two_teams_moves_their_shares_only_for_an_administrator_in_person() {
    go(|| async {
        let s = setup().await;
        let (_, m) = s.w.person("merger@s9.test", &["Merger"]).await;
        let keep = id_of(&s.w.k.insert(&m, "S9Team", obj(json!({"name": "Keep"}))).await.unwrap());
        let dup = id_of(&s.w.k.insert(&m, "S9Team", obj(json!({"name": "Dup", "manager": "bea@s9.test"}))).await.unwrap());
        share(&s.w, &s.own, s.deal, None, Some(dup), "read", None).await.unwrap();
        let e = s.w.k.merge_records(&m, "S9Team", keep, dup, "same team").await.unwrap_err();
        assert!(matches!(&e, Error::Forbidden(t) if t.contains("an administrator merges them")), "{e:?}");
        s.w.k.merge_records(&s.w.admin, "S9Team", keep, dup, "same team").await.unwrap();
        let theirs = s.w.k.shares(&s.own, "S9Deal", s.deal).await.unwrap();
        assert_eq!(theirs["shares"][0]["team"]["id"], json!(keep), "{theirs}");
    });
}

#[test]
fn the_trail_shows_a_grantee_only_their_own_share() {
    go(|| async {
        let s = setup().await;
        share(&s.w, &s.own, s.deal, Some(s.rep.user), None, "read", None).await.unwrap();
        share(&s.w, &s.own, s.deal, Some(s.bea.user), None, "write", Some("2999-01-01")).await.unwrap();
        let shares_seen = |trail: &Value| trail["events"].as_array().unwrap().iter().filter(|e| e["action"] == json!("share")).cloned().collect::<Vec<_>>();
        let rep = shares_seen(&s.w.k.audit_trail(&s.rep, "S9Deal", s.deal).await.unwrap());
        assert_eq!(rep.len(), 1, "{rep:?}");
        assert_eq!(rep[0]["diff"]["share"]["to"]["user"], json!(s.rep.user), "never bea's grant, access or end");
        assert_eq!(shares_seen(&s.w.k.audit_trail(&s.own, "S9Deal", s.deal).await.unwrap()).len(), 2, "the owner by rule sees every share");
    });
}

#[test]
fn a_share_extends_reach_only_the_grantee_s_own_role_decides_fields() {
    go(|| async {
        let s = setup().await;
        s.w.k.update(&s.own, "S9Deal", s.deal, obj(json!({"amount": 5})), None).await.unwrap();
        let (hid_id, hid) = s.w.person("hid@s9.test", &["Hider"]).await;
        share(&s.w, &s.own, s.deal, Some(hid_id), None, "write", None).await.unwrap();
        // The giver reads and writes `amount`; the grantee's own role hides it.
        assert_eq!(s.w.k.view(&s.own, "S9Deal", s.deal, false).await.unwrap()["amount"], json!(5));
        let d = s.w.k.view(&hid, "S9Deal", s.deal, false).await.unwrap();
        assert!(d.get("amount").is_none_or(Value::is_null), "read: their own role: {d:?}");
        let e = s.w.k.update(&hid, "S9Deal", s.deal, obj(json!({"amount": 6})), None).await.unwrap_err();
        assert!(matches!(&e, Error::Validation(v) if v[0].field == "amount"), "write: their own role: {e:?}");
        s.w.k.update(&hid, "S9Deal", s.deal, obj(json!({"title": "renamed"})), None).await.unwrap();
    });
}

#[test]
fn a_refused_share_tells_nothing_of_the_grantee_s_rights() {
    go(|| async {
        let s = setup().await;
        let (guest, _) = s.w.person("guest@s9.test", &["Plain"]).await;
        let (nobody, _) = s.w.person("nobody@s9.test", &["People"]).await;
        let (scoped, _) = s.w.person("scoped@s9.test", &["Plain"]).await;
        let other = s.w.deal(&s.own, "other", json!({})).await;
        let mut tx = s.w.k.db.system_tenant_tx(s.w.tenant).await.unwrap();
        sqlx::query("update app_user set kind = 'guest' where id = $1").bind(guest).execute(&mut *tx).await.unwrap();
        sqlx::query("insert into user_scope (tenant_id, user_id, entity, value) values ($1, $2, 'S9Deal', $3)")
            .bind(s.w.tenant)
            .bind(scoped)
            .bind(other)
            .execute(&mut *tx)
            .await
            .unwrap();
        tx.commit().await.unwrap();
        s.w.k.invalidate_tenant_users(s.w.tenant);
        let mut said = std::collections::BTreeSet::new();
        for (u, access) in [(guest, "read"), (nobody, "read"), (nobody, "write"), (scoped, "read")] {
            match share(&s.w, &s.own, s.deal, Some(u), None, access, None).await.unwrap_err() {
                Error::Validation(v) => said.insert((v[0].field.clone(), v[0].message.clone())),
                e => panic!("{e:?}"),
            };
        }
        assert_eq!(said.len(), 1, "one answer, whatever the reason: {said:?}");
        assert!(!said.iter().next().unwrap().1.contains("nobody"), "{said:?}");
    });
}

#[test]
fn shares_to_one_team_take_turns_under_its_cap() {
    go(|| async {
        let s = setup().await;
        let team = id_of(&s.w.k.insert(&s.w.admin, "S9Team", obj(json!({"name": "South", "manager": "rep@s9.test"}))).await.unwrap());
        // Hold the team's lock: a share to it waits, as a racing one does, and counts after.
        let mut held = s.w.k.db.tenant_tx(s.w.tenant).await.unwrap();
        sqlx::query("select pg_advisory_xact_lock(hashtext('ferrum_share'), hashtext($1))")
            .bind(ferrum_kernel::share::team_lock_key(s.w.tenant, team, "S9Deal"))
            .execute(&mut *held)
            .await
            .unwrap();
        let (k, tenant, own, deal) = (s.w.k.clone(), s.w.tenant, s.own.clone(), s.deal);
        let racing = tokio::spawn(async move {
            let input = ShareInput {
                entity: "S9Deal".into(),
                id: deal,
                user: None,
                team: Some(TeamRef { entity: "S9Team".into(), id: team }),
                access: "read".into(),
                until: None,
            };
            let mut tx = k.db.tenant_tx(tenant).await.unwrap();
            k.share_tx(&own, &mut tx, &input).await.unwrap();
            tx.commit().await.unwrap();
        });
        tokio::time::sleep(std::time::Duration::from_millis(300)).await;
        assert!(!racing.is_finished(), "it waits for the team's turn");
        held.commit().await.unwrap();
        racing.await.unwrap();
        assert!(s.w.sees(&s.rep, s.deal).await);
    });
}
