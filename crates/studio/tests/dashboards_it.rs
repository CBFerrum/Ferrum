//! Dashboards a package ships, their operations and their cache (design S8: S8-1, S8-2, S8-3), against a real
//! PostgreSQL (`FERRUM_STUDIO_TEST_DATABASE_URL`; the database is reset first). One scenario, in the order a workspace
//! lives it: a package `deals` ships a card, charts and a dashboard as `studio:` items before Studio is installed; Studio
//! arrives and so do they; people open them with their own rights (by role, by address, not at all); a release changes
//! and drops items; agents call the operations, inside a run and under the agents' fence (A2-A3 AG-6); widgets are kept
//! per person and bounded; an erasure and the package's removal take what they should. Each phase is named after the
//! design's test (section 5).

use ferrum_kernel::agent::{claim_run, open_run};
use ferrum_kernel::capability::{Invocation, Receipt};
use ferrum_kernel::tenant::NewTenant;
use ferrum_kernel::zones::{Credential, Entry, Placed, Zones};
use ferrum_kernel::{Ctx, Db, DbConfig, Doc, HookRegistry, Kernel, KernelSettings};
use ferrum_meta::agents::Class;
use ferrum_meta::{Catalog, Package};
use ferrum_studio::builder::{self, CARD, CHART, DASHBOARD};
use ferrum_testkit::{agent_run, at_screen, refused};
use rust_decimal::Decimal;
use serde_json::{Map, Value, json};
use std::collections::BTreeMap;
use std::str::FromStr;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use uuid::Uuid;

const DEAL: &str = r#"
- name: Deal
  label: Deal
  kind: master
  title_field: code
  fields:
    - {name: code, type: data, required: true, unique: true}
    - {name: stage, type: select, options: [Open, Won, Lost], in_filter: true}
    - {name: region, type: select, options: [North, South], in_filter: true}
    - {name: amount, type: decimal, perm_group: money}
"#;

const ROLES: &str = r#"roles:
  - name: Deal Viewer
    permissions:
      - {entity: Deal, read: true, read_groups: [money]}
  - name: Deal Reader
    permissions:
      - {entity: Deal, read: true}
  - name: Deal Owner
    permissions:
      - {entity: Deal, read: true, create: true, if_owner: true, read_groups: [money], write_groups: [money]}
"#;

fn shared() -> Value {
    json!({"sharing": "roles", "roles": [{"role": "Deal Viewer"}, {"role": "Deal Reader"}, {"role": "Deal Owner"}]})
}

fn with(mut record: Value, more: Value) -> Value {
    for (k, v) in more.as_object().unwrap() {
        record[k] = v.clone();
    }
    record
}

/// The `deals` package at `version`: release 1 ships five items, release 2 changes the card's target, drops the matrix
/// and the old chart, and takes the matrix off its dashboard.
fn deals(release: u8) -> Package {
    let card = with(
        json!({"module": "deals", "format": "decimal", "target": if release == 1 { "1000" } else { "2000" },
            "spec": {"entity": "Deal", "filters": [["stage", "=", "Open"]], "measures": [{"fn": "sum", "field": "amount"}]}}),
        shared(),
    );
    let by_region = json!({"source": "query", "spec": {"entity": "Deal", "group_by": [{"field": "region"}], "measures": [{"fn": "count"}]}});
    let mut items = vec![
        json!({"entity": "NumberCard", "name": "Open deals", "record": card}),
        json!({"entity": "DashboardChart", "name": "Deals by region", "record": with(with(by_region.clone(), json!({"chart_type": "bar"})), shared())}),
    ];
    let mut layout = vec![
        json!({"i": "open", "x": 0, "y": 0, "w": 3, "h": 2, "type": "card", "card": "Open deals"}),
        json!({"i": "region", "x": 3, "y": 0, "w": 6, "h": 4, "type": "chart", "chart": "Deals by region"}),
        json!({"i": "note", "x": 9, "y": 0, "w": 3, "h": 2, "type": "markdown", "content": "Deals"}),
        json!({"i": "revenue", "x": 9, "y": 2, "w": 3, "h": 2, "type": "capability", "label": "Revenue", "capability": "metrics.metric.value",
            "record": {"metric_name": "Revenue"}, "view": "number"}),
    ];
    if release == 1 {
        items.push(json!({"entity": "DashboardChart", "name": "Stage by region", "record": {"chart_type": "matrix", "x_field": "stage", "group_field": "region",
            "source": "query", "spec": {"entity": "Deal", "group_by": [{"field": "stage"}, {"field": "region"}], "measures": [{"fn": "count"}]}, "sharing": "everyone"}}));
        items.push(json!({"entity": "DashboardChart", "name": "Old chart", "record": with(by_region, json!({"chart_type": "pie", "sharing": "everyone"}))}));
        layout.push(json!({"i": "matrix", "x": 0, "y": 4, "w": 6, "h": 4, "type": "chart", "chart": "Stage by region"}));
    }
    items
        .push(json!({"entity": "Dashboard", "name": "Deals", "record": with(json!({"module": "deals", "refresh_interval": 300, "layout": layout}), shared())}));
    let manifest = format!("package: deals\nversion: 1.{release}.0\ndepends: [core]\n{ROLES}studio: {}\n", Value::Array(items));
    let files = BTreeMap::from([("package.yaml".to_string(), manifest), ("entities/deal.yaml".to_string(), DEAL.to_string())]);
    ferrum_meta::catalog::load_package_files(&files).expect("the deals package")
}

fn catalog(release: u8) -> Catalog {
    let mut packages = ferrum_domain::packages().expect("platform packages");
    packages.extend(ferrum_studio::packages().expect("studio packages"));
    packages.push(deals(release));
    Catalog::from_packages(packages).expect("catalog")
}

fn obj(v: Value) -> Doc {
    v.as_object().cloned().unwrap()
}

fn uid(v: &Value) -> Uuid {
    v.as_str().or_else(|| v["id"].as_str()).unwrap_or_else(|| panic!("no id in {v}")).parse().unwrap()
}

fn dec(v: &Value) -> Decimal {
    Decimal::from_str(v.as_str().unwrap_or_else(|| panic!("not a decimal: {v}"))).unwrap()
}

struct W {
    k: Arc<Kernel>,
    tenant: Uuid,
    admin: Uuid,
}

impl W {
    async fn ctx(&self, user: Uuid) -> Ctx {
        self.k.load_ctx(self.tenant, user, None, "it".into()).await.expect("ctx")
    }
    async fn admin(&self) -> Ctx {
        self.ctx(self.admin).await
    }
    async fn text(&self, sql: &str) -> Vec<String> {
        let mut tx = self.k.db.tenant_tx(self.tenant).await.unwrap();
        let out: Vec<String> = sqlx::query_scalar(sqlx::AssertSqlSafe(sql.to_string())).bind(self.tenant).fetch_all(&mut *tx).await.unwrap();
        tx.commit().await.unwrap();
        out
    }
    /// The package's standard items: `entity:label` sorted.
    async fn standard(&self) -> Vec<String> {
        let mut out = vec![];
        for (table, entity) in [
            ("e_report", "Report"),
            ("e_dashboard_chart", "DashboardChart"),
            ("e_number_card", "NumberCard"),
            ("e_dashboard", "Dashboard"),
            ("e_space", "Space"),
        ] {
            for l in self.text(&format!("select label from {table} where tenant_id = $1 and is_standard and package = 'deals'")).await {
                out.push(format!("{entity}:{l}"));
            }
        }
        out.sort();
        out
    }
    async fn id(&self, table: &str, label: &str) -> Uuid {
        let ids = self.text(&format!("select id::text from {table} where tenant_id = $1 and label = '{label}' order by is_standard desc")).await;
        ids.first().unwrap_or_else(|| panic!("no {label} in {table}")).parse().unwrap()
    }
    async fn board(&self, ctx: &Ctx, id: Uuid, fresh: bool) -> Map<String, Value> {
        let data = builder::dashboard_read(&self.k, ctx, id, &Map::new(), fresh).await.unwrap_or_else(|e| panic!("the dashboard for {}: {e:?}", ctx.email));
        data["items"].as_array().unwrap().iter().map(|i| (i["i"].as_str().unwrap().to_string(), i["widget"].clone())).collect()
    }
    async fn open_deals(&self, ctx: &Ctx, id: Uuid, fresh: bool) -> Decimal {
        let items = self.board(ctx, id, fresh).await;
        dec(&items.get("open").unwrap_or_else(|| panic!("{} sees no card: {items:?}", ctx.email))["value"])
    }
    async fn deal(&self, ctx: &Ctx, code: &str, stage: &str, region: &str, amount: &str) {
        let d = json!({"code": code, "stage": stage, "region": region, "amount": amount});
        self.k.insert(ctx, "Deal", obj(d)).await.unwrap_or_else(|e| panic!("deal {code}: {e:?}"));
    }
}

#[test]
fn dashboards_end_to_end() {
    // Same runtime shape as the server: unoptimized async hook chains need more than 2 MiB.
    let rt = tokio::runtime::Builder::new_multi_thread().enable_all().thread_stack_size(16 << 20).build().unwrap();
    rt.block_on(async { tokio::spawn(scenario()).await.unwrap() });
}

async fn scenario() {
    let url = std::env::var("FERRUM_STUDIO_TEST_DATABASE_URL").unwrap_or_else(|_| "postgres://ferrum:ferrum@localhost:5432/ferrum_studio_test".into());
    let db = Db::connect(DbConfig { url, max_connections: 16, ..Default::default() }).await.expect("connect");
    sqlx::raw_sql("drop schema if exists public cascade; drop schema if exists vault cascade; create schema public;").execute(&db.pool).await.expect("reset");
    let mut hooks = HookRegistry::default();
    ferrum_domain::register(&mut hooks);
    let studio: Vec<String> = ferrum_studio::packages().expect("studio packages").iter().map(|p| p.name().to_string()).collect();
    hooks.app("studio", &studio, ferrum_studio::register).own("studio", &studio);
    let k = Kernel::boot(db, catalog(1), hooks, KernelSettings::default(), None).await.expect("boot");
    let tenant = k
        .create_tenant(NewTenant {
            slug: "deals".into(),
            name: "Deals".into(),
            admin_email: "admin@deals.test".into(),
            admin_password: "Correct-Horse-9".into(),
            admin_name: None,
            packages: vec!["deals".into()],
            settings: None,
        })
        .await
        .expect("tenant");
    let admin = k.login("deals", "admin@deals.test", "Correct-Horse-9").await.expect("login").user;
    let w = W { k: k.clone(), tenant, admin };

    // ───────────── S8-1: shipped items ─────────────
    // items_wait_for_studio_and_arrive_with_it
    assert!(w.admin().await.schema.entity("Dashboard").is_none(), "Studio is not installed yet");
    k.install_packages(tenant, &["studio".into()]).await.expect("Studio arrives");
    assert_eq!(
        w.standard().await,
        ["Dashboard:Deals", "DashboardChart:Deals by region", "DashboardChart:Old chart", "DashboardChart:Stage by region", "NumberCard:Open deals"],
        "items_wait_for_studio_and_arrive_with_it"
    );
    // package_items_install_as_standard: the layout names the package's own card by id.
    let a = w.admin().await;
    let deals_board = w.id("e_dashboard", "Deals").await;
    let open_card = w.id("e_number_card", "Open deals").await;
    let board_doc = k.get(&a, DASHBOARD, deals_board, false).await.unwrap();
    assert_eq!((board_doc["is_standard"].clone(), board_doc["package"].clone()), (json!(true), json!("deals")), "package_items_install_as_standard");
    assert!(board_doc["layout"].to_string().contains(&open_card.to_string()), "package_items_install_as_standard: {}", board_doc["layout"]);
    let listed = builder::list(&k, &a, DASHBOARD, None, None, Some("deals")).await.unwrap();
    assert_eq!(listed["rows"].as_array().unwrap().len(), 1, "?package= finds the package's dashboard");
    // installing_twice_changes_nothing
    let stamp = "select label || ' ' || updated_at::text from e_number_card where tenant_id = $1 union all select label || ' ' || updated_at::text from e_dashboard where tenant_id = $1 \
                 union all select label || ' ' || updated_at::text from e_dashboard_chart where tenant_id = $1 order by 1";
    let before = w.text(stamp).await;
    k.install_packages(tenant, &["deals".into(), "studio".into()]).await.expect("again");
    assert_eq!(w.text(stamp).await, before, "installing_twice_changes_nothing");

    // People: by role, by address, without either.
    let user = |email: &'static str, roles: &'static [&'static str]| {
        let (k, a) = (k.clone(), a.clone());
        async move { k.create_user(&a, email, email, Some("Correct-Horse-9"), &roles.iter().map(|r| r.to_string()).collect::<Vec<_>>(), false).await.unwrap() }
    };
    let viewer_id = user("viewer@deals.test", &["Deal Viewer", "Studio User"]).await;
    let reader_id = user("reader@deals.test", &["Deal Reader", "Studio User"]).await;
    let owner_id = user("owner@deals.test", &["Deal Owner", "Studio User"]).await;
    let outsider_id = user("outsider@deals.test", &["Studio User"]).await;
    let owner2_id = user("owner2@deals.test", &["Deal Owner", "Studio User"]).await;
    let pat_id = user("pat@deals.test", &[]).await;
    let (viewer, reader, owner, outsider, pat) =
        (w.ctx(viewer_id).await, w.ctx(reader_id).await, w.ctx(owner_id).await, w.ctx(outsider_id).await, w.ctx(pat_id).await);
    w.deal(&a, "D1", "Open", "North", "600").await;
    w.deal(&a, "D2", "Open", "South", "300").await;
    w.deal(&a, "D3", "Won", "North", "1000").await;
    w.deal(&owner, "D4", "Open", "South", "50").await;

    // Every figure with the viewer's own rights (CLOSE REVIEW).
    let seen = w.board(&viewer, deals_board, false).await;
    assert_eq!(dec(&seen["open"]["value"]), Decimal::from(950), "the viewer counts every open deal");
    assert_eq!(seen["open"]["status"], json!("at_risk"), "950 against 1000, 10% band");
    assert!(seen.contains_key("region") && seen.contains_key("note"));
    assert!(!seen.contains_key("revenue"), "capability_tile_absent_without_the_app: Metrics is not installed");
    let read = w.board(&reader, deals_board, false).await;
    assert!(!read.contains_key("open"), "the reader may not read amounts: no number at all, {read:?}");
    assert!(read.contains_key("region"), "but counts by region");
    assert_eq!(w.open_deals(&owner, deals_board, false).await, Decimal::from(50), "the owner counts their own deals only");
    // The viewer's screen value is kept; the same person through the assistant (egress: the money group withheld)
    // must neither be served it nor read the amount.
    let via = viewer.for_provider(ferrum_kernel::ctx::Egress::default());
    let asked = w.board(&via, deals_board, false).await;
    assert!(!asked.contains_key("open") && asked.contains_key("region"), "what goes to a provider is never served from the cache: {asked:?}");
    assert!(!ferrum_studio::cache::cacheable(&via));
    let e = builder::dashboard_read(&k, &outsider, deals_board, &Map::new(), false).await.expect_err("not shared with the outsider");
    assert_eq!(e.code(), "not_found", "its existence is not disclosed");

    // a_person_listed_in_people_opens_it (CLOSE REVIEW: removal of the row is the proof)
    let pats = k
        .insert(
            &a,
            DASHBOARD,
            obj(json!({"label": "Pat's board", "sharing": "private",
            "layout": [{"i": "open", "x": 0, "y": 0, "w": 3, "h": 2, "type": "card", "card": open_card.to_string()},
                       {"i": "note", "x": 3, "y": 0, "w": 3, "h": 2, "type": "markdown", "content": "Hello"}]})),
        )
        .await
        .unwrap();
    let pats_id = uid(&pats["id"]);
    assert!(builder::load(&k, &pat, DASHBOARD, pats_id).await.is_err(), "a_person_listed_in_people_opens_it: not yet listed");
    let listed = |ctx: Ctx| {
        let k = k.clone();
        async move { builder::list(&k, &ctx, DASHBOARD, None, None, None).await.unwrap()["rows"].to_string() }
    };
    assert!(!listed(pat.clone()).await.contains("Pat's board"));
    k.update(&a, DASHBOARD, pats_id, obj(json!({"people": [{"email": "Pat@Deals.test"}]})), None).await.expect("share with Pat");
    builder::load(&k, &pat, DASHBOARD, pats_id).await.expect("a_person_listed_in_people_opens_it");
    assert!(listed(pat.clone()).await.contains("Pat's board"), "and lists it");
    assert!(!listed(outsider.clone()).await.contains("Pat's board"), "a person not listed does not see it in a list");
    let pat_sees = w.board(&pat, pats_id, false).await;
    assert!(pat_sees.contains_key("note") && !pat_sees.contains_key("open"), "Pat may read no deal: the card is left out, {pat_sees:?}");

    // standard_content_refused_sharing_allowed
    let e = k.update(&a, CARD, open_card, obj(json!({"target": "5"})), None).await.expect_err("standard_content_refused_sharing_allowed");
    assert_eq!(e.code(), "forbidden", "{e}");
    k.update(&a, DASHBOARD, deals_board, obj(json!({"sharing": "everyone"})), None).await.expect("standard_content_refused_sharing_allowed: sharing");
    k.update(&a, CARD, open_card, obj(json!({"people": [{"email": "someone@deals.test"}]})), None)
        .await
        .expect("standard_content_refused_sharing_allowed: people");
    let out = w.board(&outsider, deals_board, false).await;
    assert!(
        out.contains_key("note") && !out.contains_key("open") && !out.contains_key("region"),
        "shared with everyone: still no figure without rights, {out:?}"
    );

    // an_item_a_workspace_dashboard_shows_is_kept (its dashboard first)
    let old_chart = w.id("e_dashboard_chart", "Old chart").await;
    k.insert(&a, DASHBOARD, obj(json!({"label": "Mine", "layout": [{"x": 0, "y": 0, "w": 6, "h": 4, "type": "chart", "chart": old_chart.to_string()}]})))
        .await
        .unwrap();

    // The second release.
    k.registry.set_catalog(Arc::new(catalog(2)));
    k.install_packages(tenant, &["deals".into()]).await.expect("release 2");
    let a = w.admin().await;
    let card = k.get(&a, CARD, open_card, false).await.unwrap();
    assert_eq!(dec(&card["target"]), Decimal::from(2000), "upgrade_updates_a_changed_item_and_keeps_its_sharing");
    assert!(card["people"].to_string().contains("someone@deals.test"), "upgrade_updates_a_changed_item_and_keeps_its_sharing: people");
    assert_eq!(k.get(&a, DASHBOARD, deals_board, false).await.unwrap()["sharing"], json!("everyone"), "upgrade_updates_a_changed_item_and_keeps_its_sharing");
    let now = w.standard().await;
    assert!(!now.contains(&"DashboardChart:Stage by region".to_string()), "upgrade_removes_an_item_no_longer_shipped: {now:?}");
    assert!(now.contains(&"DashboardChart:Old chart".to_string()), "an_item_a_workspace_dashboard_shows_is_kept: {now:?}");

    // ───────────── S8-2: operations and tiles ─────────────
    // dashboard_data_is_an_operation_agents_call
    let ask = |ctx: Ctx, cap: &'static str, input: Value| {
        let k = k.clone();
        async move { k.invoke(&ctx, Invocation::new(cap, input)).await }
    };
    let got = ask(viewer.clone(), "studio.dashboard.data", json!({"params": {"dashboard": deals_board.to_string()}}))
        .await
        .expect("dashboard_data_is_an_operation_agents_call");
    let item = got.result["items"].as_array().unwrap().iter().find(|i| i["i"] == "open").cloned().expect("the card");
    assert_eq!(dec(&item["widget"]["value"]), Decimal::from(950));
    assert!(item["widget"]["as_of"].is_string(), "every widget says when it was read");
    // a_member_without_a_studio_role_reads_a_shared_dashboard_through_the_gate (N1: Dashboard Viewer, held by every
    // member; removing it from Studio's package is the proof)
    assert!(pat.roles.is_empty() && pat.default_roles.iter().any(|r| r == "Dashboard Viewer"), "{:?}", pat.default_roles);
    let pats_data = ask(pat.clone(), "studio.dashboard.data", json!({"params": {"dashboard": pats_id.to_string()}}))
        .await
        .expect("a_member_without_a_studio_role_reads_a_shared_dashboard_through_the_gate");
    assert!(pats_data.result["items"].as_array().is_some_and(|i| i.iter().any(|i| i["i"] == "note")), "{}", pats_data.result);
    // an_unshared_dashboard_is_not_found: through the gate too, never forbidden
    let hidden = k.insert(&a, DASHBOARD, obj(json!({"label": "Admins only", "sharing": "private", "layout": []}))).await.unwrap();
    let e = ask(pat.clone(), "studio.dashboard.data", json!({"params": {"dashboard": uid(&hidden["id"]).to_string()}}))
        .await
        .expect_err("an_unshared_dashboard_is_not_found");
    assert_eq!(e.code(), "not_found", "an_unshared_dashboard_is_not_found: {e}");
    let e =
        ask(viewer.clone(), "studio.dashboard.data", json!({"params": {"dashboard": pats_id.to_string()}})).await.expect_err("Pat's board is not the viewer's");
    assert_eq!(e.code(), "not_found");
    // report_run_is_a_query_without_a_key
    let report = k
        .insert(
            &a,
            "Report",
            obj(json!({"label": "Deals", "kind": "group_by", "sharing": "everyone",
            "spec": {"entity": "Deal", "group_by": [{"field": "stage"}], "measures": [{"fn": "count"}]}})),
        )
        .await
        .unwrap();
    assert_eq!(k.capability(&viewer, "studio.report.run").unwrap().effect, ferrum_logic::capability::Effect::Query);
    let ran = ask(a.clone(), "studio.report.run", json!({"id": report["id"], "params": {}})).await.expect("report_run_is_a_query_without_a_key");
    assert_eq!(ran.result["data"]["rows"].as_array().unwrap().len(), 2, "Open and Won");
    // duplicate_deep_copies_widgets_once_per_key
    let counts = "select count(*)::text from e_dashboard where tenant_id = $1 union all select count(*)::text from e_number_card where tenant_id = $1 \
                  union all select count(*)::text from e_dashboard_chart where tenant_id = $1";
    let before = w.text(counts).await;
    let dup = |ctx: Ctx, key: &'static str| {
        let k = k.clone();
        async move {
            k.invoke(&ctx, Invocation::new("studio.dashboard.duplicate", json!({"params": {"dashboard": deals_board.to_string(), "deep": true}})).key(key))
                .await
        }
    };
    let first = dup(viewer.clone(), "copy-1").await.expect("duplicate_deep_copies_widgets_once_per_key");
    let again = dup(viewer.clone(), "copy-1").await.expect("the same key again");
    assert!(again.repeated && again.result["id"] == first.result["id"], "duplicate_deep_copies_widgets_once_per_key: one copy per key");
    let after: Vec<i64> = w.text(counts).await.iter().map(|n| n.parse().unwrap()).collect();
    let before: Vec<i64> = before.iter().map(|n| n.parse().unwrap()).collect();
    assert_eq!((after[0] - before[0], after[1] - before[1], after[2] - before[2]), (1, 1, 1), "a dashboard, its card and its chart");
    let copy = k.get(&a, DASHBOARD, uid(&first.result["id"]), false).await.unwrap();
    assert_eq!((copy["sharing"].clone(), copy["is_standard"].clone(), copy["label"].clone()), (json!("private"), json!(false), json!("Deals (copy)")));
    assert_eq!(copy["created_by"], json!(viewer.user.to_string()), "the caller owns it");
    assert!(!copy["layout"].to_string().contains(&open_card.to_string()), "it shows a copy of the card");
    let mine = |ctx: Ctx, board: Uuid| {
        let k = k.clone();
        async move { k.invoke(&ctx, Invocation::new("studio.dashboard.duplicate", json!({"params": {"dashboard": board.to_string()}})).key("copy-pat")).await }
    };
    assert_eq!(mine(viewer.clone(), pats_id).await.expect_err("Pat's board is not the viewer's").code(), "not_found", "a copy only of what one opens");
    // duplicate_refused_whole_when_a_widget_field_is_unreadable
    let before = w.text(counts).await;
    dup(reader.clone(), "copy-2").await.expect_err("duplicate_refused_whole_when_a_widget_field_is_unreadable");
    assert_eq!(w.text(counts).await, before, "duplicate_refused_whole_when_a_widget_field_is_unreadable: nothing kept");
    // capability_tile_refuses_a_writing_operation, capability_tile_record_key_must_be_unique
    let tile = |cap: &str, record: Value| json!([{"x": 0, "y": 0, "w": 3, "h": 2, "type": "capability", "label": "T", "capability": cap, "record": record, "view": "number"}]);
    let e =
        k.insert(&a, DASHBOARD, obj(json!({"label": "W", "layout": tile("studio.dashboard.duplicate", json!({}))}))).await.expect_err("a writing operation");
    assert!(format!("{e}").contains("only reads"), "capability_tile_refuses_a_writing_operation: {e}");
    let e =
        k.insert(&a, DASHBOARD, obj(json!({"label": "W", "layout": tile("studio.report.run", json!({"description": "x"}))}))).await.expect_err("not unique");
    assert!(format!("{e}").contains("one unique field"), "capability_tile_record_key_must_be_unique: {e}");
    let e = k.insert(&a, DASHBOARD, obj(json!({"label": "W", "layout": tile("nothing.here.value", json!({}))}))).await.expect_err("no such operation");
    assert!(format!("{e}").contains("nothing.here.value"), "{e}");
    // A tile of a whole dashboard is refused when saved; one saved before (written here past the checks) runs one
    // level and stops, never a dashboard inside a dashboard without end.
    let e = k.insert(&a, DASHBOARD, obj(json!({"label": "W", "layout": tile("studio.dashboard.data", json!({}))}))).await.expect_err("a tile of a dashboard");
    assert!(format!("{e}").contains("not a whole dashboard"), "{e}");
    let looped = k
        .insert(
            &a,
            DASHBOARD,
            obj(json!({"label": "Loop", "sharing": "everyone", "layout": [{"i": "note", "x": 0, "y": 0, "w": 3, "h": 2, "type": "markdown", "content": "x"}]})),
        )
        .await
        .unwrap();
    let loop_id = uid(&looped["id"]);
    let layout = json!([{"i": "note", "x": 0, "y": 0, "w": 3, "h": 2, "type": "markdown", "content": "x"},
        {"i": "loop", "x": 3, "y": 0, "w": 3, "h": 2, "type": "capability", "label": "Loop", "capability": "studio.dashboard.data",
         "params": {"dashboard": loop_id.to_string()}, "view": "number"}]);
    let mut tx = k.db.system_tx().await.unwrap();
    sqlx::query("update e_dashboard set layout = $1 where id = $2").bind(&layout).bind(loop_id).execute(&mut *tx).await.unwrap();
    tx.commit().await.unwrap();
    let started = std::time::Instant::now();
    let l = w.board(&a, loop_id, true).await;
    assert!(started.elapsed() < std::time::Duration::from_secs(10), "it stops at once");
    assert!(l["loop"]["error"]["message"].as_str().is_some_and(|m| m.contains("did not answer")), "the inner tile stopped, the outer one says why: {l:?}");
    // capability_tile_reads_as_the_viewer
    let tiles = k
        .insert(
            &a,
            DASHBOARD,
            obj(json!({"label": "Tiles", "sharing": "everyone", "layout": [{"i": "t", "x": 0, "y": 0, "w": 3, "h": 2, "type": "capability",
            "label": "Open", "capability": "studio.number_card.data", "params": {"card": open_card.to_string()}, "view": "number", "target": "900"}]})),
        )
        .await
        .unwrap();
    let tiles_id = uid(&tiles["id"]);
    let t = w.board(&viewer, tiles_id, false).await;
    assert_eq!((dec(&t["t"]["value"]), t["t"]["status"].clone()), (Decimal::from(950), json!("on_track")), "capability_tile_reads_as_the_viewer: {t:?}");
    assert_eq!(dec(&w.board(&owner, tiles_id, false).await["t"]["value"]), Decimal::from(50), "capability_tile_reads_as_the_viewer: the owner's");
    assert!(!w.board(&reader, tiles_id, false).await.contains_key("t"), "capability_tile_reads_as_the_viewer: no amount, no tile");

    // ───────────── Agents (A2-A3 AG-6): Studio under the fence ─────────────
    // studio_tables_carry_the_fence: every table of Studio's entities and of their lines, as every managed entity's.
    let schema = k.registry.schema(tenant).await.unwrap();
    let tables: Vec<String> = ferrum_meta::STUDIO_ENTITIES
        .iter()
        .map(|e| schema.entity(e).unwrap_or_else(|| panic!("{e}")))
        .flat_map(|e| std::iter::once(e.table.clone()).chain(e.children.values().map(|c| c.table.clone())))
        .collect();
    let mut tx = k.db.system_tx().await.unwrap();
    let fenced: Vec<String> =
        sqlx::query_scalar("select c.relname::text from pg_trigger t join pg_class c on c.oid = t.tgrelid where t.tgname = 'ferrum_agent_fence'")
            .fetch_all(&mut *tx)
            .await
            .unwrap();
    tx.commit().await.unwrap();
    let unfenced: Vec<&String> = tables.iter().filter(|t| !fenced.contains(t)).collect();
    assert!(tables.len() > 5 && unfenced.is_empty(), "studio_tables_carry_the_fence: {unfenced:?}");
    // Two agents of the viewer's an administrator made (only an administrator lets the money group go to an agent).
    let screen = at_screen(&k, &a).await;
    let agent_of = |name: &'static str, grants: Value| {
        let (k, screen, owner) = (k.clone(), screen.clone(), viewer.user);
        async move {
            let made =
                k.create_agent(&screen, &json!({"name": name, "owner": owner, "grants": {"entities": grants}, "data_policy": {"groups": ["money"]}})).await;
            uid(&made.unwrap_or_else(|e| panic!("{name}: {e}")))
        }
    };
    let as_agent = |agent: Uuid| {
        let (k, viewer) = (k.clone(), viewer.clone());
        async move {
            let entry =
                Arc::new(Entry { zones: Arc::new(Zones::default()), placed: Placed::Nowhere, address: "10.1.2.3".into(), credential: Credential::Agent });
            let request = k.request_ctx(viewer.tenant, viewer.user, None, "it".into(), &entry).await.expect("the owner's request");
            k.agent_ctx(&request, agent).await.expect("the agent's context")
        }
    };
    let copier = agent_of(
        "Board copier",
        json!({"Dashboard": ["read", "create"], "DashboardChart": ["read"], "NumberCard": ["read"], "Deal": ["read", "read field group money"]}),
    )
    .await;
    let no_cards = agent_of("Board reader", json!({"Dashboard": ["read"], "DashboardChart": ["read"], "Deal": ["read", "read field group money"]})).await;
    let (as_copier, as_no_cards) = (as_agent(copier).await, as_agent(no_cards).await);
    let (none, plain): ([Class; 0], [Class; 1]) = ([], [Class::Transactional]);
    // In an agent's call only the kernel's writers write Studio's tables (A2-A3 2.4 row 3), each guarding its row (row 2).
    let app_sql = agent_run(copier, &plain, false, async {
        let mut tx = k.db.tenant_tx(tenant).await?;
        if let Some(run) = claim_run() {
            open_run(&mut tx, &run).await?;
        }
        sqlx::query("update e_dashboard set label = 'by SQL' where tenant_id = $1 and id = $2").bind(tenant).bind(deals_board).execute(&mut *tx).await?;
        Ok::<_, ferrum_kernel::Error>(())
    })
    .await;
    refused(app_sql, "agent fence", "Dashboard: during an agent's call only the kernel writes here");
    let by_writer = agent_run(copier, &none, false, async {
        let mut tx = k.db.tenant_tx(tenant).await?;
        if let Some(run) = claim_run() {
            open_run(&mut tx, &run).await?;
        }
        k.insert_tx(&as_copier, &mut tx, DASHBOARD, obj(json!({"label": "By the writer"}))).await
    })
    .await;
    refused(by_writer, "agent step", "Dashboard create would be transactional");
    // an_agents_duplicate_writes_in_its_call_as_it_may: Studio's duplicate declares agent: {money: false, destructive:
    // false, decides: false}, so a run allowing a change runs it, through the kernel's writers in the call's own
    // transaction (the fence lets nothing else write), with the agent's grants: no copy of a chart or card it was not
    // given, none of a board its owner cannot open, and the copy its owner's.
    let dup = |ctx: Ctx, board: Uuid, deep: bool, key: &'static str| {
        let k = k.clone();
        async move {
            k.invoke(&ctx, Invocation::new("studio.dashboard.duplicate", json!({"params": {"dashboard": board.to_string(), "deep": deep}})).key(key)).await
        }
    };
    let n = |v: Vec<String>| -> Vec<i64> { v.iter().map(|x| x.parse().unwrap()).collect() };
    let before = n(w.text(counts).await);
    refused(
        agent_run(copier, &none, false, dup(as_copier.clone(), deals_board, false, "agent-copy-1")).await,
        "agent step",
        "Make A Copy would be transactional",
    );
    refused(agent_run(copier, &plain, false, dup(as_copier.clone(), deals_board, true, "agent-copy-2")).await, "forbidden", "create dashboardchart");
    assert_eq!(n(w.text(counts).await), before, "an_agents_duplicate_writes_in_its_call_as_it_may: nothing kept of a refused copy");
    let made = agent_run(copier, &plain, false, dup(as_copier.clone(), deals_board, false, "agent-copy-3"))
        .await
        .expect("an_agents_duplicate_writes_in_its_call_as_it_may: through the kernel's writers in its call's own transaction");
    assert_eq!(n(w.text(counts).await), [before[0] + 1, before[1], before[2]], "one dashboard, no chart or card");
    let copy = k.get(&a, DASHBOARD, uid(&made.result["id"]), false).await.unwrap();
    assert_eq!((copy["created_by"].clone(), copy["sharing"].clone()), (json!(viewer.user.to_string()), json!("private")), "its owner's, shared with nobody");
    refused(agent_run(copier, &plain, false, dup(as_copier.clone(), pats_id, false, "agent-copy-4")).await, "not found", "");
    // The shallow copy shows the package's own chart: gone again, so the package's removal below keeps only what it kept.
    k.delete(&viewer, DASHBOARD, uid(&made.result["id"]), None).await.expect("the agent's copy deleted by its owner");
    // a_tile_run_for_an_agent_is_checked_like_any_call_in_its_run: an agent's read of a dashboard runs each tile's
    // operation as the agent inside its run (a query: within any run), with its grants (a card it was not given is not its
    // to read through a tile either), and writes nothing, not even by a tile of a writing operation saved past the checks,
    // in a run that allows a change.
    let board = |ctx: Ctx, id: Uuid| {
        let k = k.clone();
        async move { k.invoke(&ctx, Invocation::new("studio.dashboard.data", json!({"params": {"dashboard": id.to_string()}}))).await }
    };
    let tile = |r: &Receipt, i: &str| r.result["items"].as_array().unwrap().iter().find(|x| x["i"] == i).map(|x| x["widget"].clone());
    let read = agent_run(copier, &none, false, board(as_copier.clone(), tiles_id)).await.expect("an agent reads a dashboard in a run that allows no change");
    let t = tile(&read, "t").expect("a_tile_run_for_an_agent_is_checked_like_any_call_in_its_run: the copier was given cards");
    assert_eq!(dec(&t["value"]), Decimal::from(950), "as its owner reads it: {t:?}");
    let read = agent_run(no_cards, &none, false, board(as_no_cards.clone(), tiles_id)).await.expect("the reader reads the dashboard");
    assert!(tile(&read, "t").is_none(), "a_tile_run_for_an_agent_is_checked_like_any_call_in_its_run: a card it was not given: {:?}", read.result);
    let note = json!({"i": "note", "x": 0, "y": 0, "w": 3, "h": 2, "type": "markdown", "content": "x"});
    let writing = uid(&k.insert(&a, DASHBOARD, obj(json!({"label": "Writing", "sharing": "everyone", "layout": [note]}))).await.unwrap()["id"]);
    let layout = json!([{"i": "w", "x": 0, "y": 0, "w": 3, "h": 2, "type": "capability", "label": "Copy", "capability": "studio.dashboard.duplicate",
        "params": {"dashboard": deals_board.to_string()}, "view": "number"}]);
    let mut tx = k.db.system_tx().await.unwrap();
    sqlx::query("update e_dashboard set layout = $1 where id = $2").bind(&layout).bind(writing).execute(&mut *tx).await.unwrap();
    tx.commit().await.unwrap();
    let before = w.text(counts).await;
    for allow in [&none[..], &plain[..]] {
        let read = agent_run(copier, allow, false, board(as_copier.clone(), writing)).await.expect("the read itself");
        assert!(tile(&read, "w").is_some_and(|t| t["error"].is_object()), "a writing tile shows the agent an error: {:?}", read.result);
    }
    assert_eq!(w.text(counts).await, before, "a_tile_run_for_an_agent_is_checked_like_any_call_in_its_run: a dashboard read writes nothing");

    // ───────────── S8-3: bounds and cache ─────────────
    // two_people_never_share_a_cached_value
    for _ in 0..2 {
        assert_eq!(w.open_deals(&viewer, deals_board, false).await, Decimal::from(950), "two_people_never_share_a_cached_value");
        assert_eq!(w.open_deals(&owner, deals_board, false).await, Decimal::from(50), "two_people_never_share_a_cached_value");
    }
    // Two people with the same roles and an own-records rule: identical rights, so only who they are keeps them apart.
    let owner2 = w.ctx(owner2_id).await;
    let theirs = w.board(&owner2, deals_board, false).await;
    assert_ne!(
        theirs.get("open").map(|o| o["value"].clone()),
        Some(json!("50")),
        "two_people_never_share_a_cached_value: the second owner made no open deal, {theirs:?}"
    );
    // a_role_change_reads_again_at_once
    k.set_user_roles(&a, owner_id, &["Deal Viewer".into(), "Studio User".into()]).await.unwrap();
    let owner = w.ctx(owner_id).await;
    assert_eq!(w.open_deals(&owner, deals_board, false).await, Decimal::from(950), "a_role_change_reads_again_at_once");
    // fresh_reads_again_after_ten_seconds
    w.deal(&a, "D5", "Open", "North", "100").await;
    assert_eq!(w.open_deals(&viewer, deals_board, false).await, Decimal::from(950), "kept: the new deal shows within the refresh interval");
    assert_eq!(w.open_deals(&viewer, deals_board, true).await, Decimal::from(950), "fresh_reads_again_after_ten_seconds: not before");
    // recorded_or_stepped_up_entities_are_never_cached
    let mut recorded = viewer.clone();
    let mut schema = (*recorded.schema).clone();
    schema.controls.reads.insert("Deal".into(), true);
    recorded.schema = Arc::new(schema);
    assert!(!ferrum_studio::cache::cacheable(&recorded) && ferrum_studio::cache::cacheable(&viewer));
    assert_eq!(w.open_deals(&recorded, deals_board, false).await, Decimal::from(1050), "recorded_or_stepped_up_entities_are_never_cached");
    tokio::time::sleep(std::time::Duration::from_millis(10_200)).await;
    assert_eq!(w.open_deals(&viewer, deals_board, true).await, Decimal::from(1050), "fresh_reads_again_after_ten_seconds");
    // a_slow_widget_fails_alone_after_twenty_seconds (the limit lowered to a second here)
    ferrum_studio::cache::WIDGET_MS.store(1_000, Ordering::Relaxed);
    let mut lock = k.db.pool.begin().await.unwrap();
    sqlx::query("lock table e_deal in access exclusive mode").execute(&mut *lock).await.unwrap();
    let slow = w.board(&a, deals_board, true).await;
    assert!(slow["open"]["error"].is_object(), "a_slow_widget_fails_alone_after_twenty_seconds: {slow:?}");
    assert_eq!(slow["note"]["content"], json!("Deals"), "the others show");
    lock.rollback().await.unwrap();
    ferrum_studio::cache::WIDGET_MS.store(20_000, Ordering::Relaxed);
    assert_eq!(w.open_deals(&a, deals_board, false).await, Decimal::from(1050), "an error is never kept");

    // erasure_takes_the_address_off_people
    k.erase_personal_data(&a, "pat@deals.test", "asked to be forgotten").await.expect("erasure");
    assert!(!k.get(&a, DASHBOARD, pats_id, false).await.unwrap()["people"].to_string().to_lowercase().contains("pat@"), "erasure_takes_the_address_off_people");
    assert!(builder::load(&k, &pat, DASHBOARD, pats_id).await.is_err(), "and Pat opens it no more");

    // The package removed: its items go, but for what a workspace's own dashboard shows.
    k.uninstall_packages(&a, &["deals".into()], false).await.expect("deals removed");
    assert_eq!(w.standard().await, ["DashboardChart:Old chart", "NumberCard:Open deals"], "kept: Mine shows the old chart, Pat's board the card");
    let _ = (CHART, reader, outsider);
}
