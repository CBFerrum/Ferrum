//! Files over MCP through short-lived links (gapclose/design/A4-A5-A10-mcp.md A5.9, row P6) against a real PostgreSQL
//! (`FERRUM_FILES_MCP_TEST_DATABASE_URL`, default `postgres://ferrum:ferrum@localhost:5432/ferrum_files_mcp_test`; reset
//! once per run). Who may have a link, an app's own kind of file, and a file the scanner holds back are asked of a store
//! that cannot sign links (refused before the store is asked); the links themselves, with `FERRUM_TEST_S3_ENDPOINT`
//! (CI's S3 emulator), are skipped without it. Each test has its own workspace on one kernel.

mod common;

use ferrum_kernel::tenant::NewTenant;
use ferrum_kernel::{Ctx, Db, DbConfig, Error, HookRegistry, Kernel, KernelSettings};
use ferrum_mcp::ToolProvider;
use ferrum_meta::Catalog;
use ferrum_server::files_mcp::{FileTools, link_ttl, link_type};
use ferrum_server::objects::Objects;
use ferrum_server::state::Settings;
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::future::Future;
use std::path::Path;
use std::sync::{Arc, OnceLock};
use std::time::Duration;
use uuid::Uuid;

const PASSWORD: &str = "Correct-Horse-9";

const PACKAGE: &str = r#"package: filetest
version: 0.1.0
depends: [core]
roles:
  - name: Own Folders
    permissions:
      - {entity: FtFolder, read: true, write: true, create: true, if_owner: true}
"#;

const FOLDER: &str = "name: FtFolder\nlabel: Folder\nkind: master\nfields:\n  - {name: title, type: data}\n";
/// Reads of it are recorded (crate::controls), each record opened.
const DOSSIER: &str = "name: FtDossier\nlabel: Dossier\nkind: master\nrecord_reads: open\nfields:\n  - {name: title, type: data}\n";

fn package() -> ferrum_meta::Package {
    let files = BTreeMap::from([
        ("package.yaml".to_string(), PACKAGE.to_string()),
        ("entities/folder.yaml".to_string(), FOLDER.to_string()),
        ("entities/dossier.yaml".to_string(), DOSSIER.to_string()),
    ]);
    ferrum_meta::catalog::load_package_files(&files).expect("package")
}

fn run(test: impl Future<Output = ()> + Send + 'static) {
    static RT: OnceLock<tokio::runtime::Runtime> = OnceLock::new();
    let rt = RT.get_or_init(|| tokio::runtime::Builder::new_multi_thread().enable_all().thread_stack_size(16 << 20).build().unwrap());
    rt.block_on(async { tokio::spawn(test).await.unwrap() });
}

async fn kernel() -> &'static Arc<Kernel> {
    static K: tokio::sync::OnceCell<Arc<Kernel>> = tokio::sync::OnceCell::const_new();
    K.get_or_init(|| async {
        let url =
            std::env::var("FERRUM_FILES_MCP_TEST_DATABASE_URL").unwrap_or_else(|_| "postgres://ferrum:ferrum@localhost:5432/ferrum_files_mcp_test".into());
        let db = Db::connect(DbConfig { url: url.clone(), max_connections: 10, ..Default::default() }).await.expect("connect");
        common::reset(&db.pool).await;
        common::open_vault(&db, &url).await;
        let core = ferrum_meta::catalog::load_package_dir(&Path::new(env!("CARGO_MANIFEST_DIR")).join("../packages/core")).expect("core");
        let catalog = Catalog::from_packages(vec![core, package()]).unwrap();
        Kernel::boot(db, catalog, HookRegistry::default(), KernelSettings::default(), None).await.expect("boot")
    })
    .await
}

/// Tools on a store that cannot sign links (a local directory).
fn unsigned() -> FileTools {
    let dir = std::env::temp_dir().join("ferrum-files-mcp-it");
    std::fs::create_dir_all(&dir).unwrap();
    FileTools { objects: Arc::new(Objects::local(dir.to_str().unwrap()).unwrap()), max_upload_bytes: 10 << 20, link_seconds: 300 }
}

/// Tools on CI's S3 emulator, with `link_seconds` asked for; none without `FERRUM_TEST_S3_ENDPOINT`.
fn signed(link_seconds: u64) -> Option<FileTools> {
    let Ok(endpoint) = std::env::var("FERRUM_TEST_S3_ENDPOINT") else {
        eprintln!("S3: skipped, FERRUM_TEST_S3_ENDPOINT is not set");
        return None;
    };
    let bucket = std::env::var("FERRUM_TEST_S3_BUCKET").unwrap_or_else(|_| "ferrum-ci".into());
    let settings: Settings = serde_json::from_value(json!({"s3_bucket": bucket, "s3_region": "us-east-1", "s3_endpoint": endpoint})).unwrap();
    Some(FileTools { objects: Arc::new(Objects::new(&settings).unwrap()), max_upload_bytes: 10 << 20, link_seconds })
}

/// A workspace `slug` with the test package: its administrator and a clerk who keeps their own folders, both at a
/// screen (a request's context: reads are recorded for it).
async fn workspace(slug: &str) -> (Ctx, Ctx) {
    let k = kernel().await;
    let tenant = k
        .create_tenant(NewTenant {
            slug: slug.into(),
            name: slug.into(),
            admin_email: format!("admin@{slug}.test"),
            admin_password: PASSWORD.into(),
            admin_name: None,
            packages: vec!["filetest".into()],
            settings: None,
        })
        .await
        .expect("a workspace");
    let session = k.login(slug, &format!("admin@{slug}.test"), PASSWORD).await.unwrap();
    let admin = k.load_ctx(tenant, session.user, None, "it".into()).await.unwrap();
    let clerk = k.create_user(&admin, &format!("clerk@{slug}.test"), "Clerk", Some(PASSWORD), &["Own Folders".to_string()], false).await.unwrap();
    let clerk = k.load_ctx(tenant, clerk, None, "it".into()).await.unwrap();
    (common::at_screen(k, &admin).await, common::at_screen(k, &clerk).await)
}

async fn record(ctx: &Ctx, entity: &str) -> Uuid {
    let doc = kernel().await.insert(ctx, entity, json!({"title": "x"}).as_object().cloned().unwrap()).await.expect("a record");
    doc["id"].as_str().unwrap().parse().unwrap()
}

/// A stored file's row, as an upload records one (its bytes are not needed to sign a link to them).
async fn file(ctx: &Ctx, entity: Option<&str>, record: Option<Uuid>, content_type: &str, status: &str) -> Uuid {
    let k = kernel().await;
    let id = Uuid::now_v7();
    let mut tx = k.db.tenant_tx(ctx.tenant).await.unwrap();
    sqlx::query(
        "insert into file_object (tenant_id, id, entity, record_id, file_name, content_type, size_bytes, storage_key, sha256, created_by, scan_status, scan_finding) \
         values ($1, $2, $3, $4, 'page.html', $5, 5, $6, 'e3b0c442', $7, $8, case when $8 = 'infected' then 'Eicar-Test-Signature' end)",
    )
    .bind(ctx.tenant)
    .bind(id)
    .bind(entity)
    .bind(record)
    .bind(content_type)
    .bind(format!("tenants/{}/{id}", ctx.tenant))
    .bind(ctx.user)
    .bind(status)
    .execute(&mut *tx)
    .await
    .unwrap();
    tx.commit().await.unwrap();
    id
}

async fn link(tools: &FileTools, ctx: &Ctx, file: Uuid) -> ferrum_kernel::Result<Value> {
    tools.call(kernel().await, ctx, "file_link", &json!({"file": file})).await.expect("a tool of these")
}

#[track_caller]
fn not_found(r: ferrum_kernel::Result<Value>, why: &str) {
    assert!(matches!(&r, Err(Error::NotFound(what)) if what == "file"), "{why}: {r:?}");
}

#[test]
fn upload_link_puts_and_completes() {
    run(async {
        let (admin, _) = workspace("files-upload").await;
        let k = kernel().await;
        let refused = unsigned().call(k, &admin, "start_upload", &json!({"file_name": "a.txt", "size": 5})).await.unwrap();
        assert!(matches!(&refused, Err(Error::Unavailable(m)) if m.contains("object storage that signs links")), "{refused:?}");
        let Some(tools) = signed(300) else { return };
        let started = tools.call(k, &admin, "start_upload", &json!({"file_name": "a.txt", "content_type": "text/plain", "size": 5})).await.unwrap().unwrap();
        let mut put = reqwest::Client::new()
            .request(reqwest::Method::from_bytes(started["method"].as_str().unwrap().as_bytes()).unwrap(), started["url"].as_str().unwrap());
        for (name, value) in started["headers"].as_object().unwrap() {
            put = put.header(name.as_str(), value.as_str().unwrap());
        }
        assert!(put.body(b"hello".to_vec()).send().await.unwrap().status().is_success(), "the presigned PUT");
        let done = tools.call(k, &admin, "complete_upload", &json!({"upload_id": started["upload_id"]})).await.unwrap().unwrap();
        assert_eq!(done["size"], json!(5));
        let id: Uuid = done["id"].as_str().unwrap().parse().unwrap();
        let got = link(&tools, &admin, id).await.expect("a link to the file just uploaded");
        let bytes = reqwest::get(got["url"].as_str().unwrap()).await.unwrap().bytes().await.unwrap();
        assert_eq!(bytes.as_ref(), b"hello", "no bytes through the tool: read from the store");
    });
}

#[test]
fn download_link_expires_within_300s() {
    run(async {
        assert_eq!(link_ttl(3600), Duration::from_secs(300), "never past five minutes (guard: expiry-300)");
        assert_eq!(link_ttl(0), Duration::from_secs(1));
        assert_eq!(link_ttl(60), Duration::from_secs(60));
        let (admin, _) = workspace("files-expiry").await;
        let Some(tools) = signed(3600) else { return };
        let id = file(&admin, None, None, "application/pdf", "clean").await;
        let got = link(&tools, &admin, id).await.expect("a link");
        let url = got["url"].as_str().unwrap();
        assert!(url.contains("X-Amz-Expires=300"), "five minutes at most, whatever the setting says: {url}");
        let ends: chrono::DateTime<chrono::Utc> = serde_json::from_value(got["expires_at"].clone()).unwrap();
        assert!(ends <= chrono::Utc::now() + chrono::Duration::seconds(300));
    });
}

#[test]
fn link_refused_without_read_right() {
    run(async {
        let (admin, clerk) = workspace("files-rights").await;
        let theirs = record(&admin, "FtFolder").await;
        let own = record(&clerk, "FtFolder").await;
        let on_theirs = file(&admin, Some("FtFolder"), Some(theirs), "application/pdf", "clean").await;
        let loose = file(&admin, None, None, "application/pdf", "clean").await;
        let tools = unsigned();
        not_found(link(&tools, &clerk, on_theirs).await, "a record it may not read (guard: read-right)");
        not_found(link(&tools, &clerk, loose).await, "someone else's file tied to no record");
        not_found(link(&tools, &clerk, Uuid::now_v7()).await, "no such file");
        let on_own = file(&clerk, Some("FtFolder"), Some(own), "application/pdf", "clean").await;
        let r = link(&tools, &clerk, on_own).await;
        assert!(matches!(&r, Err(Error::Unavailable(m)) if m.contains("signs links")), "its own record's file: only the store refuses here: {r:?}");
    });
}

#[test]
fn app_kind_file_is_not_found() {
    run(async {
        let (_, clerk) = workspace("files-kind").await;
        // A kind of file an app keeps for its own work, even one its caller made: nobody's through these tools.
        let kept = file(&clerk, Some("ftapp.thumbs"), None, "image/png", "clean").await;
        not_found(link(&unsigned(), &clerk, kept).await, "an app's own kind of file (guard: kind-not-found)");
        if let Some(tools) = signed(300) {
            not_found(link(&tools, &clerk, kept).await, "on a store that signs too");
        }
    });
}

#[test]
fn html_is_served_as_octet_stream() {
    run(async {
        for active in ["text/html", "image/svg+xml", "application/xml", "text/javascript; charset=utf-8", ""] {
            assert_eq!(link_type(active), "application/octet-stream", "{active:?} would run on the store's address");
        }
        assert_eq!(link_type("application/pdf"), "application/pdf");
        let (admin, _) = workspace("files-html").await;
        let Some(tools) = signed(300) else { return };
        let page = file(&admin, None, None, "text/html", "clean").await;
        let url = link(&tools, &admin, page).await.expect("a link")["url"].as_str().unwrap().to_string();
        assert!(url.contains("response-content-type=application%2Foctet-stream"), "{url}");
        assert!(url.contains("response-content-disposition=attachment"), "{url}");
    });
}

#[test]
fn recorded_entity_records_the_read_at_issue() {
    run(async {
        let (admin, _) = workspace("files-recorded").await;
        let k = kernel().await;
        let dossier = record(&admin, "FtDossier").await;
        let f = file(&admin, Some("FtDossier"), Some(dossier), "application/pdf", "clean").await;
        let opened = async || {
            let mut tx = k.db.system_tx().await.unwrap();
            let n: i64 = sqlx::query_scalar(
                "select count(*) from audit_event where tenant_id = $1 and category = 'access' and action = 'open' and diff->>'record' = $2",
            )
            .bind(admin.tenant)
            .bind(dossier.to_string())
            .fetch_one(&mut *tx)
            .await
            .unwrap();
            tx.commit().await.unwrap();
            n
        };
        let before = opened().await;
        let tools = signed(300).unwrap_or_else(unsigned);
        // A request of its own: a read is recorded once per record per request.
        let asking = common::at_screen(k, &admin).await;
        let _ = link(&tools, &asking, f).await;
        assert_eq!(opened().await, before + 1, "the issue is the read: recorded when the link is asked for");
    });
}

#[test]
fn an_infected_file_gets_no_link() {
    run(async {
        let (admin, _) = workspace("files-infected").await;
        let folder = record(&admin, "FtFolder").await;
        let held = file(&admin, Some("FtFolder"), Some(folder), "application/pdf", "infected").await;
        for tools in [Some(unsigned()), signed(300)].into_iter().flatten() {
            let r = link(&tools, &admin, held).await;
            assert!(matches!(&r, Err(Error::Refused { code: "quarantined", .. })), "held back from every link (guard: scan-predicate): {r:?}");
            assert!(!format!("{r:?}").contains("http"), "no address of it anywhere");
        }
    });
}

/// Review M7: an agent attaches a file only through the gate (update_record), and completes only its own uploads, not
/// its owner's.
#[test]
fn an_agent_attaches_files_only_through_the_gate() {
    run(async {
        let (admin, clerk) = workspace("files-agent").await;
        let k = kernel().await;
        k.update_tenant_settings(&admin, json!({"agents": {"enabled": true}}).as_object().unwrap()).await.expect("agents on");
        let made =
            k.create_agent(&admin, &json!({"name": "Filer", "owner": clerk.user, "grants": {"entities": {"*": ["read", "write", "create"]}}})).await.unwrap();
        let agent: Uuid = made["id"].as_str().unwrap().parse().unwrap();
        let actx = k.agent_ctx(&clerk, agent).await.expect("its context");
        let folder = record(&clerk, "FtFolder").await;
        let trace = ferrum_kernel::Trace { agent: Arc::new(OnceLock::from(agent)), ..Default::default() };
        let attach = json!({"file_name": "a.txt", "size": 5, "entity": "FtFolder", "record_id": folder});
        let r = trace.clone().scope(unsigned().call(k, &actx, "start_upload", &attach)).await.unwrap();
        assert!(matches!(&r, Err(Error::Validation(v)) if v[0].field == "entity"), "attaching is update_record's (guard: agent-no-attach): {r:?}");
        // Its owner's upload is not its to complete.
        let upload = Uuid::now_v7();
        let mut tx = k.db.tenant_tx(clerk.tenant).await.unwrap();
        sqlx::query(
            "insert into file_upload (tenant_id, id, file_name, content_type, size_bytes, storage_key, created_by, expires_at, parts) \
             values ($1, $2, 'a.txt', 'text/plain', 5, $3, $4, now() + interval '1 hour', false)",
        )
        .bind(clerk.tenant)
        .bind(upload)
        .bind(format!("tenants/{}/{upload}", clerk.tenant))
        .bind(clerk.user)
        .execute(&mut *tx)
        .await
        .unwrap();
        tx.commit().await.unwrap();
        let done = trace.scope(ferrum_server::objects::complete(k, &unsigned().objects, &actx, upload)).await;
        assert!(matches!(&done, Err(Error::NotFound(what)) if what == "upload"), "not its own upload (guard: agent-own-upload): {done:?}");
    });
}
