//! What keys did (gapclose/design/A11-app-apis.md 2.10, 2.14.9; API-6): counted per key and per app, a day's quota,
//! refusals logged without bodies, recording that keeps no secret and lasts at most a day, erasure, and deprecation
//! notices. Against a real PostgreSQL (`FERRUM_TEST_DATABASE_URL`; the kit empties it).

use ferrum_kernel::api::Narrowing;
use ferrum_kernel::api_usage::{Call, KeyKind, REDACTED};
use ferrum_kernel::{Ctx, HookRegistry, Made};
use ferrum_meta::{MetaError, Package};
use ferrum_testkit::{App, Kit, database, run};
use serde_json::{Value, json};
use std::collections::BTreeMap;
use uuid::Uuid;

const TILL: &str = "package: till\nversion: 0.1.0\ndepends: [core]\n";
const TAB: &str = r#"
- name: Tab
  label: Tab
  kind: master
  fields:
    - {name: qty, label: Qty, type: int}
  actions:
    - name: look
      label: Look
      read_only: true
      permission: read
      contract: {effect: query, completion: The tab, returns: {type: object, properties: {qty: {type: integer}}}}
    - name: look_v1
      label: Look (old)
      read_only: true
      permission: read
      contract: {effect: query, completion: The tab, returns: {type: object, properties: {qty: {type: integer}}}, deprecated: look replaces it, deprecated_since: 2026-09-01, sunset: 2099-01-01}
    - name: pay
      label: Pay
      permission: write
      params: [{name: card, label: Card, type: data, secret: true}, {name: note, label: Note, type: data}]
"#;

fn load(files: &[(&str, &str)]) -> Result<Vec<Package>, MetaError> {
    let files: BTreeMap<String, String> = files.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect();
    Ok(vec![ferrum_meta::catalog::load_package_files(&files)?])
}

fn apps() -> [App; 1] {
    [App { id: "till", packages: || load(&[("package.yaml", TILL), ("entities/tab.yaml", TAB)]), register: |_: &mut HookRegistry| {}, reports: Vec::new }]
}

fn screen(ctx: &Ctx) -> Ctx {
    Ctx { made: Made::Screen, ..ctx.clone() }
}

/// A key of `ctx`'s person, `per_day` calls a day at most.
async fn key(k: &ferrum_kernel::Kernel, ctx: &Ctx, per_day: Option<i64>) -> Uuid {
    let n = Narrowing { per_day, ..Default::default() };
    k.create_api_key_with(&screen(ctx), ctx.user, "server", None, &[], &n).await.expect("a key").0
}

/// One call of `operation` by `key` answered `status`.
fn call<'a>(tenant: Uuid, key: Uuid, operation: &'a str, status: u16) -> Call<'a> {
    Call {
        tenant,
        key,
        method: "POST",
        operation,
        status,
        code: (status >= 400).then_some("not_found"),
        message: None,
        ms: 3,
        request_id: "it",
        address: Some("203.0.113.0"),
        customer: None,
        recording: false,
        input: None,
        output: None,
        deprecated: false,
    }
}

#[test]
fn a_secret_key_past_its_day_quota_is_refused_until_midnight() {
    run(async {
        let kit = Kit::boot(&database("FERRUM_TEST_DATABASE_URL"), &apps()).await;
        let (k, ws) = (kit.k.clone(), kit.workspace("quota", &["till"], Value::Null).await);
        let id = key(&k, &ws.admin, Some(2)).await;
        for _ in 0..2 {
            k.api_key_turn(ws.tenant, id).await.expect("within the day's calls");
            k.note_call(call(ws.tenant, id, "till.tab.look", 200)).await;
        }
        // Guard: `day.today >= max` in api_key_turn.
        match k.api_key_turn(ws.tenant, id).await {
            Err(ferrum_kernel::Error::Refused { code: "quota", status: 429, message, .. }) => assert!(message.contains("midnight"), "{message}"),
            other => panic!("a third call of a key allowed two a day: {other:?}"),
        }
        // The next UTC day: its calls start again.
        k.flush_api_usage().await.unwrap();
        let mut tx = k.db.system_tx().await.unwrap();
        sqlx::query("update api_usage set day = day - 1 where key_id = $1").bind(id).execute(&mut *tx).await.unwrap();
        tx.commit().await.unwrap();
        k.forget_key_day(id);
        k.api_key_turn(ws.tenant, id).await.expect("a new day's calls");
        // A key with no quota is never refused for it.
        let free = key(&k, &ws.admin, None).await;
        for _ in 0..5 {
            k.note_call(call(ws.tenant, free, "till.tab.look", 200)).await;
        }
        k.api_key_turn(ws.tenant, free).await.expect("no quota");
    });
}

#[test]
fn usage_is_flushed_and_shown_per_key() {
    run(async {
        let kit = Kit::boot(&database("FERRUM_TEST_DATABASE_URL"), &apps()).await;
        let k = kit.k.clone();
        let (a, b) = (kit.workspace("ua", &["till"], Value::Null).await, kit.workspace("ub", &["till"], Value::Null).await);
        let (one, two, theirs) = (key(&k, &a.admin, None).await, key(&k, &a.admin, None).await, key(&k, &b.admin, None).await);
        for (tenant, id, n, status) in [(a.tenant, one, 3, 200), (a.tenant, one, 1, 404), (a.tenant, two, 2, 200), (b.tenant, theirs, 7, 200)] {
            for _ in 0..n {
                k.note_call(call(tenant, id, "till.tab.look", status)).await;
            }
        }
        k.flush_api_usage().await.unwrap();
        let o = k.api_overview(&a.admin).await.unwrap();
        let of = |id: Uuid| o["keys"].as_array().unwrap().iter().find(|x| x["id"] == id.to_string()).cloned().expect("the key");
        assert_eq!((of(one)["calls_30d"].as_i64(), of(one)["refused_30d"].as_i64()), (Some(4), Some(1)), "{o}");
        assert_eq!(of(two)["calls_30d"].as_i64(), Some(2));
        // Per app, and never another workspace's: the till's 6 calls here, not the 7 of `ub`.
        let till = o["apps"].as_array().unwrap().iter().find(|x| x["app"] == "till").cloned().expect("the till");
        assert_eq!(till["calls_30d"].as_i64(), Some(6), "another workspace's calls counted here: {till}");
        assert!(till["last_call"].is_string(), "{till}");
        assert!(!o.to_string().contains(&theirs.to_string()), "another workspace's key shown");
    });
}

#[test]
fn refusals_are_logged_without_bodies() {
    run(async {
        let kit = Kit::boot(&database("FERRUM_TEST_DATABASE_URL"), &apps()).await;
        let (k, ws) = (kit.k.clone(), kit.workspace("refused", &["till"], Value::Null).await);
        let id = key(&k, &ws.admin, None).await;
        let input = json!({"params": {"note": "the customer's birthday"}});
        let output = json!({"error": "not_found"});
        // Not recording: a refusal is logged (status and code), its bodies are not; an answered call is only counted.
        k.note_call(Call { input: Some(&input), output: Some(&output), ..call(ws.tenant, id, "till.tab.pay", 404) }).await;
        k.note_call(Call { input: Some(&input), ..call(ws.tenant, id, "till.tab.look", 200) }).await;
        let calls = k.api_calls(&screen(&ws.admin), Some(id), None, 200).await.unwrap();
        assert_eq!(calls.len(), 1, "only the refusal is logged: {calls:?}");
        assert_eq!((calls[0]["status"].as_str(), calls[0]["code"].as_i64()), (Some("refused"), Some(404)), "{calls:?}");
        // Guard: no bodies unless recording (`note_call`).
        assert!(calls[0].get("input").is_none() && calls[0].get("output").is_none(), "a refusal's bodies were kept: {calls:?}");
        assert!(!serde_json::to_string(&calls).unwrap().contains("birthday"));
        let ok = k.api_calls(&screen(&ws.admin), Some(id), Some("ok"), 200).await.unwrap();
        assert!(ok.is_empty(), "{ok:?}");
    });
}

#[test]
fn recording_keeps_no_token_handle_or_answer_once_value_and_lasts_a_day() {
    run(async {
        let kit = Kit::boot(&database("FERRUM_TEST_DATABASE_URL"), &apps()).await;
        let (k, ws) = (kit.k.clone(), kit.workspace("record", &["till"], Value::Null).await);
        let id = key(&k, &ws.admin, None).await;
        let admin = screen(&ws.admin);
        // Off by default.
        let log = k.key_log(&admin, KeyKind::Secret, id).await.unwrap();
        assert_eq!(log["recording"], json!(false), "{log}");
        // Guard: at most 24 hours (`LOG_HOURS_MAX` in set_key_log).
        assert!(k.set_key_log(&admin, KeyKind::Secret, id, 25).await.is_err(), "recording for more than a day");
        let on = k.set_key_log(&admin, KeyKind::Secret, id, 24).await.unwrap();
        let until: chrono::DateTime<chrono::Utc> = serde_json::from_value(on["log_until"].clone()).unwrap();
        assert!(until <= chrono::Utc::now() + chrono::Duration::hours(24) && until > chrono::Utc::now() + chrono::Duration::hours(23), "{on}");
        assert!(k.api_key_turn(ws.tenant, id).await.unwrap(), "the key records now");
        let input = json!({"id": Uuid::now_v7(), "params": {"card": "4111 1111 1111 1111", "note": "kept", "nested": {"access_token": "tok"}}});
        let output = json!({"capability": "till.tab.pay", "result": {"ok": true}, "handle": {"token": "hdl"}, "answered_once": "once"});
        k.note_call(Call { recording: true, input: Some(&input), output: Some(&output), ..call(ws.tenant, id, "till.tab.pay", 200) }).await;
        k.flush_api_usage().await.unwrap();
        // Read straight from the table: what is kept is what was written (redacted when written, not when read).
        let mut tx = k.db.system_tx().await.unwrap();
        let (kept_in, kept_out): (Value, Value) =
            sqlx::query_as("select input, output from api_call where key_id = $1").bind(id).fetch_one(&mut *tx).await.unwrap();
        tx.commit().await.unwrap();
        // Guard: `redact_input` in note_call: the secret param, any token; `kept_output`: no handle, no answer-once value.
        assert_eq!(kept_in["params"]["card"], json!(REDACTED), "a secret parameter kept: {kept_in}");
        assert_eq!(kept_in["params"]["nested"]["access_token"], json!(REDACTED), "{kept_in}");
        assert_eq!(kept_in["params"]["note"], json!("kept"));
        assert!(kept_out.get("handle").is_none() && kept_out.get("answered_once").is_none(), "a handle or an answer-once value kept: {kept_out}");
        // Guard: readable only by whoever may manage the key (`manages_key`).
        let other = ws.user("other@till.test", &[]).await;
        assert!(k.key_log(&screen(&other), KeyKind::Secret, id).await.is_err(), "another member read the key's recording");
        assert!(k.api_calls(&screen(&other), Some(id), None, 200).await.is_err(), "another member read the key's calls");
        assert!(k.api_calls(&screen(&other), None, None, 200).await.unwrap().is_empty(), "another member's own calls hold none of this key's");
        assert!(k.set_key_log(&screen(&other), KeyKind::Secret, id, 1).await.is_err(), "another member turned recording on");
        // A day later the bodies are gone (the upkeep), the call stays for its 7 days.
        let mut tx = k.db.system_tx().await.unwrap();
        sqlx::query("update api_call set at = now() - interval '25 hours' where key_id = $1").bind(id).execute(&mut *tx).await.unwrap();
        tx.commit().await.unwrap();
        k.api_upkeep().await.unwrap();
        let calls = k.api_calls(&admin, Some(id), None, 200).await.unwrap();
        assert_eq!(calls.len(), 1);
        assert!(calls[0].get("input").is_none() && calls[0].get("output").is_none(), "bodies kept past a day: {calls:?}");
    });
}

#[test]
fn erasure_removes_a_customers_call_rows() {
    run(async {
        let kit = Kit::boot(&database("FERRUM_TEST_DATABASE_URL"), &apps()).await;
        let (k, ws) = (kit.k.clone(), kit.workspace("erase", &["till"], Value::Null).await);
        let pat = ws.user("pat@till.test", &[]).await;
        let pk = Uuid::now_v7();
        k.note_call(Call { customer: Some(pat.user), ..call(ws.tenant, pk, "till.tab.look", 404) }).await;
        k.note_call(call(ws.tenant, pk, "till.tab.look", 404)).await;
        k.flush_api_usage().await.unwrap();
        k.erase_personal_data(&ws.admin, "pat@till.test", "their request").await.unwrap();
        let mut tx = k.db.system_tx().await.unwrap();
        let (theirs, others): (i64, i64) =
            sqlx::query_as("select count(*) filter (where customer = $1), count(*) filter (where customer is null) from api_call where key_id = $2")
                .bind(pat.user)
                .bind(pk)
                .fetch_one(&mut *tx)
                .await
                .unwrap();
        tx.commit().await.unwrap();
        // Guard: the delete in erase_personal_data_of.
        assert_eq!((theirs, others), (0, 1), "the customer's calls outlived their erasure");
    });
}

#[test]
fn a_deprecated_operation_answers_sunset_and_tells_the_owner_once() {
    run(async {
        let kit = Kit::boot(&database("FERRUM_TEST_DATABASE_URL"), &apps()).await;
        let (k, ws) = (kit.k.clone(), kit.workspace("old", &["till"], Value::Null).await);
        let schema = k.registry.schema(ws.tenant).await.unwrap();
        let (since, sunset) = ferrum_kernel::api_usage::deprecation_of(&schema, "till.tab.look_v1").expect("deprecated");
        assert_eq!((since.to_string(), sunset.map(|s| s.to_string())), ("2026-09-01".to_string(), Some("2099-01-01".to_string())));
        assert!(ferrum_kernel::api_usage::deprecation_of(&schema, "till.tab.look").is_none());
        let id = key(&k, &ws.admin, None).await;
        for _ in 0..3 {
            k.note_call(Call { deprecated: true, ..call(ws.tenant, id, "till.tab.look_v1", 200) }).await;
        }
        let told = || {
            let k = k.clone();
            async move {
                let mut tx = k.db.system_tx().await.unwrap();
                let n: i64 = sqlx::query_scalar("select count(*) from notification where kind = 'api_deprecation'").fetch_one(&mut *tx).await.unwrap();
                tx.commit().await.unwrap();
                n
            }
        };
        k.api_upkeep().await.unwrap();
        // Guard: `tell_deprecated`: the key's owner told at first use, once.
        assert_eq!(told().await, 1, "the owner told of the first use");
        k.note_call(Call { deprecated: true, ..call(ws.tenant, id, "till.tab.look_v1", 200) }).await;
        k.api_upkeep().await.unwrap();
        assert_eq!(told().await, 1, "told again before the sunset's last 14 days");
        let o = k.api_overview(&ws.admin).await.unwrap();
        assert_eq!(o["deprecated"][0]["calls"].as_i64(), Some(4), "{o}");
    });
}
