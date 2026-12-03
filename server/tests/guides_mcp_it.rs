//! Apps' guides over MCP (gapclose/design/A4-A5-A10-mcp.md A5.10, row P8) against a real PostgreSQL
//! (`FERRUM_GUIDES_TEST_DATABASE_URL`, default `postgres://ferrum:ferrum@localhost:5432/ferrum_guides_test`; reset once
//! per run): an enabled app's `shell.assistant` contribution is a resource `ferrum://guide/{app}` and a prompt
//! `{app}-guide`; a disabled app has none; a zone that does not show the app's packages hides its guide. Each test has
//! its own workspace on one kernel.

mod common;

use ferrum_kernel::tenant::NewTenant;
use ferrum_kernel::zones::{Credential, Entry, Placed, Zones};
use ferrum_kernel::{Ctx, Db, DbConfig, HookRegistry, Kernel, KernelSettings};
use ferrum_mcp::ToolProvider;
use ferrum_meta::Catalog;
use ferrum_plugins::PluginHost;
use ferrum_server::appmgr::AppManager;
use ferrum_server::appmgr_mcp::AppTools;
use ferrum_server::state::{AppsSettings, Uploads};
use loco_rs::storage::{Storage, drivers::mem};
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::future::Future;
use std::path::Path;
use std::sync::{Arc, OnceLock};

const PASSWORD: &str = "Correct-Horse-9";

const GUIDE_YAML: &str = r#"id: guidebook
name: Guidebook
version: 0.1.0
publisher: cbferrum
summary: Field guides
categories: [productivity]
runtime: native
platform: ">=0.4, <0.5"
packages: [guidebook]
contributes:
  shell.assistant:
    - id: main
      title: Guidebook assistant
      instructions: Pages are field guides; find one with search_records on GbPage before writing a new one.
      suggestions: ["Which guides changed this week?", "Draft a guide for the north site"]
"#;

fn guide_package() -> ferrum_meta::Package {
    let files: BTreeMap<String, String> = [
        ("package.yaml", "package: guidebook\nversion: 0.1.0\ndepends: [core]\n"),
        ("entities/page.yaml", "name: GbPage\nlabel: Guide page\nkind: master\nfields:\n  - {name: title, type: data}\n"),
    ]
    .into_iter()
    .map(|(p, d)| (p.to_string(), d.to_string()))
    .collect();
    ferrum_meta::catalog::load_package_files(&files).expect("the guide's package")
}

struct World {
    k: Arc<Kernel>,
    tools: AppTools,
}

/// One runtime for every test of the file, so that they share one kernel.
fn run(test: impl Future<Output = ()> + Send + 'static) {
    static RT: OnceLock<tokio::runtime::Runtime> = OnceLock::new();
    let rt = RT.get_or_init(|| tokio::runtime::Builder::new_multi_thread().enable_all().thread_stack_size(16 << 20).build().unwrap());
    rt.block_on(async { tokio::spawn(test).await.unwrap() });
}

async fn world() -> &'static World {
    static WORLD: tokio::sync::OnceCell<World> = tokio::sync::OnceCell::const_new();
    WORLD
        .get_or_init(|| async {
            let url = std::env::var("FERRUM_GUIDES_TEST_DATABASE_URL").unwrap_or_else(|_| "postgres://ferrum:ferrum@localhost:5432/ferrum_guides_test".into());
            let db = Db::connect(DbConfig { url: url.clone(), max_connections: 10, ..Default::default() }).await.expect("connect");
            common::reset(&db.pool).await;
            common::open_vault(&db, &url).await;
            let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("../packages");
            let core = ferrum_meta::catalog::load_package_dir(&dir.join("core")).expect("core");
            let host = PluginHost::new(false).unwrap();
            let mut hooks = HookRegistry::default();
            host.use_vault(hooks.platform_vault());
            let catalog = Catalog::from_packages(vec![core, guide_package()]).unwrap();
            let k = Kernel::boot(db, catalog, hooks, KernelSettings::default(), None).await.expect("boot");
            let settings = AppsSettings { registries: String::new(), trusted_keys: String::new(), uploads: Uploads::Cluster, allow_unsigned_uploads: true };
            let natives = vec![ferrum_apps::AppManifest::parse(GUIDE_YAML).expect("the guide's manifest")];
            let apps = AppManager::new(k.clone(), host, Arc::new(Storage::single(mem::new())), &settings, natives).expect("app manager");
            World { k, tools: AppTools(Arc::new(apps)) }
        })
        .await
}

/// A workspace `slug` with the guide app installed and enabled: its administrator and a clerk.
async fn workspace(slug: &str) -> (Ctx, Ctx) {
    let w = world().await;
    let tenant =
        w.k.create_tenant(NewTenant {
            slug: slug.into(),
            name: slug.into(),
            admin_email: format!("admin@{slug}.test"),
            admin_password: PASSWORD.into(),
            admin_name: None,
            packages: vec!["core".into()],
            settings: None,
        })
        .await
        .expect("a workspace");
    let session = w.k.login(slug, &format!("admin@{slug}.test"), PASSWORD).await.unwrap();
    let admin = w.k.load_ctx(tenant, session.user, None, "it".into()).await.unwrap();
    let apps = &w.tools.0;
    let plan = apps.plan(&admin, "guidebook", None).await.expect("a plan");
    apps.install(&admin, "guidebook", None, &plan.digest, false).await.map_err(|_| "installed").unwrap();
    let admin = w.k.load_ctx(tenant, session.user, None, "it".into()).await.unwrap();
    let clerk = w.k.create_user(&admin, &format!("clerk@{slug}.test"), "Clerk", Some(PASSWORD), &[], false).await.unwrap();
    (admin, w.k.load_ctx(tenant, clerk, None, "it".into()).await.unwrap())
}

async fn rpc(ctx: &Ctx, method: &str, params: Value) -> Value {
    let w = world().await;
    let msg = json!({"jsonrpc": "2.0", "id": 1, "method": method, "params": params});
    ferrum_mcp::handle_with(&w.k, ctx, msg, &[&w.tools]).await.expect("an answer")
}

fn uris(list: &Value) -> Vec<String> {
    list["result"]["resources"].as_array().expect("resources").iter().map(|r| r["uri"].as_str().unwrap().to_string()).collect()
}

fn prompt_names(list: &Value) -> Vec<String> {
    list["result"]["prompts"].as_array().expect("prompts").iter().map(|p| p["name"].as_str().unwrap().to_string()).collect()
}

/// Whether `reply` gave the guide back (a resource read's or a prompt's text), not a refusal.
fn answered(reply: &Value) -> bool {
    reply["result"]["contents"][0]["text"].is_string() || reply["result"]["messages"][0]["content"]["text"].is_string()
}

#[test]
fn guide_of_an_enabled_app_is_a_resource_and_a_prompt() {
    run(async {
        let (_, clerk) = workspace("guide-shown").await;
        assert!(uris(&rpc(&clerk, "resources/list", json!({})).await).contains(&"ferrum://guide/guidebook".to_string()));
        let read = rpc(&clerk, "resources/read", json!({"uri": "ferrum://guide/guidebook"})).await;
        let content = &read["result"]["contents"][0];
        assert_eq!(content["mimeType"], json!("text/markdown"), "{read}");
        let text = content["text"].as_str().unwrap();
        assert!(text.starts_with("# Guidebook\n\nPages are field guides"), "{text}");
        assert!(text.contains("## Questions people ask\n- Which guides changed this week?\n- Draft a guide for the north site"), "{text}");
        let templates = rpc(&clerk, "resources/templates/list", json!({})).await;
        assert!(templates["result"]["resourceTemplates"].as_array().unwrap().iter().any(|t| t["uriTemplate"] == "ferrum://guide/{app}"), "{templates}");
        let prompts = rpc(&clerk, "prompts/list", json!({})).await;
        let listed = prompts["result"]["prompts"].as_array().unwrap().iter().find(|p| p["name"] == "guidebook-guide").expect("the app's prompt");
        assert_eq!(listed["arguments"], json!([]), "no arguments");
        let prompt = rpc(&clerk, "prompts/get", json!({"name": "guidebook-guide"})).await;
        assert_eq!(
            prompt["result"]["messages"][0]["content"]["text"],
            json!("You are working in Guidebook in Ferrum. Pages are field guides; find one with search_records on GbPage before writing a new one.")
        );
    });
}

#[test]
fn disabled_app_has_no_guide() {
    run(async {
        let (admin, clerk) = workspace("guide-disabled").await;
        let w = world().await;
        w.tools.0.set_enabled(&admin, "guidebook", false).await.expect("disabled");
        assert!(!uris(&rpc(&clerk, "resources/list", json!({})).await).iter().any(|u| u.starts_with("ferrum://guide/")), "guard: enabled-only");
        assert!(!prompt_names(&rpc(&clerk, "prompts/list", json!({})).await).contains(&"guidebook-guide".to_string()), "guard: enabled-only");
        assert!(!answered(&rpc(&clerk, "resources/read", json!({"uri": "ferrum://guide/guidebook"})).await), "guard: enabled-only");
        assert!(!answered(&rpc(&clerk, "prompts/get", json!({"name": "guidebook-guide"})).await), "guard: enabled-only");
        assert!(w.tools.resources(&w.k, &clerk).await.is_empty());
        w.tools.0.set_enabled(&admin, "guidebook", true).await.expect("enabled again");
        assert!(answered(&rpc(&clerk, "resources/read", json!({"uri": "ferrum://guide/guidebook"})).await), "back with the app");
    });
}

#[test]
fn zone_hides_a_guide() {
    run(async {
        let (_, clerk) = workspace("guide-zone").await;
        let w = world().await;
        // A zone that shows staff the core package only: the guide app's package is not there.
        let zones = Arc::new(Zones::parse(r#"{"desk": {"staff": ["core"]}}"#, "", "", "").expect("zones"));
        let entry = Arc::new(Entry { zones, placed: Placed::In("desk".into()), address: "10.1.2.3".into(), credential: Credential::Token });
        let desk = w.k.request_ctx(clerk.tenant, clerk.user, None, "it".into(), &entry).await.expect("in the zone");
        assert!(!desk.sees_package("guidebook"));
        assert!(!uris(&rpc(&desk, "resources/list", json!({})).await).iter().any(|u| u.starts_with("ferrum://guide/")), "guard: zone-hides");
        assert!(!prompt_names(&rpc(&desk, "prompts/list", json!({})).await).contains(&"guidebook-guide".to_string()), "guard: zone-hides");
        assert!(!answered(&rpc(&desk, "resources/read", json!({"uri": "ferrum://guide/guidebook"})).await), "guard: zone-hides");
        assert!(!answered(&rpc(&desk, "prompts/get", json!({"name": "guidebook-guide"})).await), "guard: zone-hides");
        assert!(answered(&rpc(&clerk, "resources/read", json!({"uri": "ferrum://guide/guidebook"})).await), "outside the zone it is there");
    });
}
