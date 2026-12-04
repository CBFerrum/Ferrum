//! The platform's country-code backfill on a `history: true` entity, against a real PostgreSQL
//! (`FERRUM_TEST_DATABASE_URL`; the database is reset first): each row it fills is on the record's trail, so "as of" a
//! moment before it still answers no code (S9 R20).

use ferrum_kernel::tenant::NewTenant;
use ferrum_kernel::{Ctx, Db, DbConfig, HookRegistry, Kernel, KernelSettings};
use ferrum_meta::Catalog;
use serde_json::{Value, json};
use std::collections::BTreeMap;
use uuid::Uuid;

const PACKAGE: &str = "package: places\nversion: 0.1.0\nlabel: Places\ndepends: [core]\n";
const PLACES: &str = "- name: Place\n  label: Place\n  kind: master\n  title_field: name\n  history: true\n  fields:\n    - {name: name, type: data, required: true}\n    - {name: country, type: data}\n    - {name: country_code, type: data}\n";

#[tokio::test(flavor = "multi_thread")]
async fn the_country_code_backfill_leaves_its_event() {
    let url = std::env::var("FERRUM_TEST_DATABASE_URL").unwrap_or_else(|_| "postgres://ferrum:ferrum@localhost:5432/ferrum_test".into());
    let db = Db::connect(DbConfig { url, max_connections: 10, ..Default::default() }).await.expect("connect");
    sqlx::raw_sql("drop schema if exists public cascade; drop schema if exists vault cascade; create schema public;").execute(&db.pool).await.expect("reset");
    let mut packages = ferrum_domain::packages().expect("packages");
    let files = BTreeMap::from([("package.yaml".to_string(), PACKAGE.to_string()), ("entities/places.yaml".to_string(), PLACES.to_string())]);
    packages.push(ferrum_meta::catalog::load_package_files(&files).expect("places"));
    let k = Kernel::boot(db, Catalog::from_packages(packages).expect("catalog"), HookRegistry::default(), KernelSettings::default(), None).await.expect("boot");
    let tenant = k
        .create_tenant(NewTenant {
            slug: "places".into(),
            name: "Places".into(),
            admin_email: "admin@places.test".into(),
            admin_password: "Correct-Horse-9".into(),
            admin_name: None,
            packages: vec!["places".into()],
            settings: None,
        })
        .await
        .expect("workspace");
    let s = k.login("places", "admin@places.test", "Correct-Horse-9").await.unwrap();
    let admin = k.load_ctx(tenant, s.user, None, "it".into()).await.unwrap();
    k.turn_on_history(tenant).await.unwrap();
    let place = k.insert(&admin, "Place", json!({"name": "Office", "country": "India"}).as_object().cloned().unwrap()).await.unwrap();
    let id: Uuid = place["id"].as_str().unwrap().parse().unwrap();
    tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    let before = chrono::Utc::now();
    tokio::time::sleep(std::time::Duration::from_millis(20)).await;

    let sys = Ctx::system(tenant, k.registry.schema(tenant).await.unwrap());
    let mut tx = k.db.system_tenant_tx(tenant).await.unwrap();
    assert!(ferrum_domain::countries::backfill(&sys, &mut tx, "Place").await.unwrap().is_empty());
    tx.commit().await.unwrap();

    assert_eq!(k.get(&admin, "Place", id, false).await.unwrap()["country_code"], json!("IN"), "filled");
    let then = k.get_as_of(&admin, "Place", id, before).await.unwrap();
    assert!(then.get("country_code").is_none_or(Value::is_null), "no code then: the backfill is on the trail: {then:?}");
}
