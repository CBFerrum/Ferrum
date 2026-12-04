//! Uploads and the malware scanner, against a real PostgreSQL (`FERRUM_TEST_DATABASE_URL`; the
//! database is reset first) and a stand-in for ClamAV's daemon speaking its protocol on a local
//! port: what it finds is not stored, a scanner that cannot answer stops uploads, and a file past
//! its limit is stored and marked. With `FERRUM_TEST_CLAMD` (CI's ClamAV), the same against the
//! real daemon: a clean file is stored as clean, and the EICAR test file is refused.

use ferrum_kernel::files::FileStore;
use ferrum_kernel::tenant::NewTenant;
use ferrum_kernel::{Db, DbConfig, Error, HookRegistry, Kernel, KernelSettings};
use ferrum_meta::Catalog;
use std::collections::HashMap;
use std::path::Path;
use std::sync::atomic::{AtomicI32, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use uuid::Uuid;

const EICAR: &[u8] = b"X5O!P%@AP[4\\PZX54(P^)7CC)7}$EICAR-STANDARD-ANTIVIRUS-TEST-FILE!$H+H*";
/// The stand-in's `StreamMaxLength`.
const LIMIT: usize = 64 * 1024;

#[derive(Default)]
struct MemFiles(Mutex<HashMap<String, Vec<u8>>>);

#[async_trait::async_trait]
impl FileStore for MemFiles {
    async fn put(&self, key: &str, data: &[u8]) -> ferrum_kernel::Result<()> {
        self.0.lock().unwrap().insert(key.to_string(), data.to_vec());
        Ok(())
    }
    async fn get(&self, key: &str) -> ferrum_kernel::Result<Vec<u8>> {
        self.0.lock().unwrap().get(key).cloned().ok_or_else(|| Error::NotFound("object".into()))
    }
    async fn delete(&self, key: &str) -> ferrum_kernel::Result<()> {
        self.0.lock().unwrap().remove(key);
        Ok(())
    }
}

/// What the stand-in says of its signatures, and how many files it was sent.
#[derive(Default)]
struct Stand {
    version: AtomicI32,
    scans: AtomicUsize,
    /// A file it rewrites in place (same size, other bytes) while it scans: bytes swapped between scan and store.
    swap: Mutex<Option<std::path::PathBuf>>,
}

async fn clamd() -> String {
    clamd_with(Arc::default()).await
}

async fn clamd_with(stand: Arc<Stand>) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap().to_string();
    tokio::spawn(async move {
        loop {
            let (mut conn, _) = listener.accept().await.unwrap();
            let stand = stand.clone();
            tokio::spawn(async move {
                let mut command = [0u8; 10];
                if conn.read_exact(&mut command[..6]).await.is_err() {
                    return;
                }
                if &command[..6] == b"zPING\0" {
                    let _ = conn.write_all(b"PONG\0").await;
                    return;
                }
                if &command[..6] == b"zVERSI" {
                    let mut rest = [0u8; 3];
                    conn.read_exact(&mut rest).await.unwrap();
                    let _ = conn.write_all(format!("ClamAV 1.4.1/{}/Mon Nov 18 09:25:43 2026\0", stand.version.load(Ordering::SeqCst)).as_bytes()).await;
                    return;
                }
                conn.read_exact(&mut command[6..]).await.unwrap();
                assert_eq!(&command, b"zINSTREAM\0");
                stand.scans.fetch_add(1, Ordering::SeqCst);
                let mut seen = Vec::new();
                loop {
                    let mut size = [0u8; 4];
                    if conn.read_exact(&mut size).await.is_err() {
                        return;
                    }
                    let size = u32::from_be_bytes(size) as usize;
                    if size == 0 {
                        break;
                    }
                    let start = seen.len();
                    seen.resize(start + size, 0);
                    conn.read_exact(&mut seen[start..]).await.unwrap();
                    assert!(seen.len() <= LIMIT, "sent past the limit it was told");
                }
                if let Some(path) = stand.swap.lock().unwrap().take() {
                    std::fs::write(&path, vec![b'Z'; seen.len()]).unwrap();
                }
                let found = seen.windows(EICAR.len()).any(|w| w == EICAR);
                let _ = conn.write_all(if found { b"stream: Win.Test.EICAR_HDB-1 FOUND\0" as &[u8] } else { b"stream: OK\0" }).await;
            });
        }
    });
    addr
}

/// The suites here reset the database: one at a time.
static SERIAL: Mutex<()> = Mutex::new(());

#[test]
fn what_the_scanner_finds_is_not_stored() {
    let _one = SERIAL.lock().unwrap_or_else(|p| p.into_inner());
    let rt = tokio::runtime::Builder::new_multi_thread().enable_all().thread_stack_size(16 << 20).build().unwrap();
    rt.block_on(async { tokio::spawn(scenario()).await.unwrap() });
}

async fn scenario() {
    let url = std::env::var("FERRUM_TEST_DATABASE_URL").unwrap_or_else(|_| "postgres://ferrum:ferrum@localhost:5432/ferrum_test".into());
    let connect = || async { Db::connect(DbConfig { url: url.clone(), max_connections: 10, ..Default::default() }).await.expect("connect") };
    let db = connect().await;
    sqlx::raw_sql("drop schema if exists public cascade; drop schema if exists vault cascade; create schema public;").execute(&db.pool).await.expect("reset");
    let catalog = || Catalog::load_dir(&Path::new(env!("CARGO_MANIFEST_DIR")).join("../../packages")).expect("catalog");
    let settings = KernelSettings { clamd: Some(clamd().await), clamd_max_bytes: LIMIT as u64, ..Default::default() };
    let k = Kernel::boot(db, catalog(), HookRegistry::default(), settings, None).await.expect("boot");
    let files = Arc::new(MemFiles::default());
    k.set_file_store(files.clone());
    let tenant = k
        .create_tenant(NewTenant {
            slug: "acme".into(),
            name: "Acme".into(),
            admin_email: "admin@acme.test".into(),
            admin_password: "Correct-Horse-9".into(),
            admin_name: None,
            packages: vec!["core".into()],
            settings: None,
        })
        .await
        .expect("workspace");
    let session = k.login("acme", "admin@acme.test", "Correct-Horse-9").await.unwrap();
    let admin = k.load_ctx(tenant, session.user, Some(session.token_version), "it".into()).await.unwrap();
    let status = |id: Uuid| {
        let k = k.clone();
        async move {
            let mut tx = k.db.tenant_tx(tenant).await.unwrap();
            let s: String = sqlx::query_scalar("select scan_status from file_object where tenant_id = $1 and id = $2")
                .bind(tenant)
                .bind(id)
                .fetch_one(&mut *tx)
                .await
                .unwrap();
            tx.commit().await.unwrap();
            s
        }
    };
    let id = |v: serde_json::Value| v["id"].as_str().unwrap().parse::<Uuid>().unwrap();

    assert!(k.scanner_ok().await.expect("configured").is_ok());
    let clean = k.store_file(&admin, None, "note.txt", "text/plain", b"nothing wrong here").await.expect("stored");
    assert_eq!(status(id(clean)).await, "clean");

    let before = files.0.lock().unwrap().len();
    let refused = k.store_file(&admin, None, "invoice.pdf", "application/pdf", EICAR).await;
    // Typed, so that a caller (Mail) tells it from an unreadable input (S7 design 2.2).
    assert!(matches!(&refused, Err(Error::Refused { code: "malware_found", status: 422, message, .. }) if message.contains("EICAR")), "{refused:?}");
    assert_eq!(files.0.lock().unwrap().len(), before, "no bytes kept");
    let mut tx = k.db.tenant_tx(tenant).await.unwrap();
    let (rows, audited): (i64, i64) = sqlx::query_as(
        "select (select count(*) from file_object where tenant_id = $1 and file_name = 'invoice.pdf'), (select count(*) from audit_event where tenant_id = $1 and action = 'malware_refused')",
    )
    .bind(tenant)
    .fetch_one(&mut *tx)
    .await
    .unwrap();
    tx.commit().await.unwrap();
    assert_eq!((rows, audited), (0, 1), "no record of a file, and a record of the attempt");

    // Past the scanner's limit it is not sent at all, and says so.
    let long = vec![b'.'; LIMIT + 10];
    let stored = k.store_file(&admin, None, "big.bin", "application/octet-stream", &long).await.expect("past the scanner's limit");
    assert_eq!(status(id(stored)).await, "unscanned", "stored, and it says so");

    // Found in a later frame of the protocol too.
    let mut deep = vec![b'.'; LIMIT - EICAR.len() - 10];
    deep.extend_from_slice(EICAR);
    assert!(matches!(k.store_file(&admin, None, "deep.bin", "application/octet-stream", &deep).await, Err(Error::Refused { code: "malware_found", .. })));

    // The scanner goes away: an outage is no way in.
    let db = connect().await;
    let down = KernelSettings { clamd: Some("127.0.0.1:1".into()), ..Default::default() };
    let k2 = Kernel::boot(db, catalog(), HookRegistry::default(), down, None).await.expect("boot");
    k2.set_file_store(files.clone());
    let admin2 = k2.load_ctx(tenant, admin.user, None, "it".into()).await.unwrap();
    let before = files.0.lock().unwrap().len();
    assert!(matches!(k2.store_file(&admin2, None, "note.txt", "text/plain", b"fine").await, Err(Error::Unavailable(_))));
    assert_eq!(files.0.lock().unwrap().len(), before);
    assert!(k2.scanner_ok().await.expect("configured").is_err());

    // Nothing configured: stored, and marked.
    let db = connect().await;
    let k3 = Kernel::boot(db, catalog(), HookRegistry::default(), KernelSettings::default(), None).await.expect("boot");
    k3.set_file_store(files.clone());
    let admin3 = k3.load_ctx(tenant, admin.user, None, "it".into()).await.unwrap();
    let plain = k3.store_file(&admin3, None, "note.txt", "text/plain", b"fine").await.expect("stored");
    assert_eq!(status(id(plain)).await, "unscanned");
    assert!(k3.scanner_ok().await.is_none());

    // ClamAV itself, when there is one to ask.
    let Ok(real) = std::env::var("FERRUM_TEST_CLAMD") else {
        eprintln!("ClamAV: skipped, FERRUM_TEST_CLAMD is not set");
        return;
    };
    let db = connect().await;
    let settings = KernelSettings { clamd: Some(real), clamd_max_bytes: 1 << 20, ..Default::default() };
    let k4 = Kernel::boot(db, catalog(), HookRegistry::default(), settings, None).await.expect("boot");
    k4.set_file_store(files.clone());
    let admin4 = k4.load_ctx(tenant, admin.user, None, "it".into()).await.unwrap();
    // It loads its signatures for a minute or two after it starts.
    let mut waited = 0;
    while k4.scanner_ok().await.expect("configured").is_err() {
        assert!(waited < 180, "ClamAV did not answer within three minutes");
        tokio::time::sleep(std::time::Duration::from_secs(2)).await;
        waited += 2;
    }
    let clean = k4.store_file(&admin4, None, "note.txt", "text/plain", b"nothing wrong here").await.expect("stored");
    assert_eq!(status(id(clean)).await, "clean");
    let found = k4.store_file(&admin4, None, "eicar.com", "application/octet-stream", EICAR).await;
    assert!(matches!(&found, Err(Error::Refused { code: "malware_found", message, .. }) if message.to_lowercase().contains("eicar")), "{found:?}");
}

#[test]
fn rescans_and_quarantine() {
    let _one = SERIAL.lock().unwrap_or_else(|p| p.into_inner());
    let rt = tokio::runtime::Builder::new_multi_thread().enable_all().thread_stack_size(16 << 20).build().unwrap();
    rt.block_on(async { tokio::spawn(rescans()).await.unwrap() });
}

/// Runs the jobs that are due, rescans among them.
async fn work(k: &Kernel) {
    while k.run_jobs_once(4).await.unwrap() > 0 {}
}

async fn queue_rescan(k: &Kernel, tenant: Uuid) {
    let mut tx = k.db.system_tx().await.unwrap();
    ferrum_kernel::jobs::enqueue(&mut tx, tenant, None, ferrum_kernel::jobs::NewJob::new(ferrum_kernel::scan::RESCAN_KIND, serde_json::json!({})))
        .await
        .unwrap();
    tx.commit().await.unwrap();
}

async fn rescans() {
    let url = std::env::var("FERRUM_TEST_DATABASE_URL").unwrap_or_else(|_| "postgres://ferrum:ferrum@localhost:5432/ferrum_test".into());
    let connect = || async { Db::connect(DbConfig { url: url.clone(), max_connections: 10, ..Default::default() }).await.expect("connect") };
    let db = connect().await;
    sqlx::raw_sql("drop schema if exists public cascade; drop schema if exists vault cascade; create schema public;").execute(&db.pool).await.expect("reset");
    let catalog = || Catalog::load_dir(&Path::new(env!("CARGO_MANIFEST_DIR")).join("../../packages")).expect("catalog");
    let files = Arc::new(MemFiles::default());
    // Before any scanner: what is stored stays unscanned, malware included.
    let plain = Kernel::boot(db, catalog(), HookRegistry::default(), KernelSettings::default(), None).await.expect("boot");
    plain.set_file_store(files.clone());
    let tenant = plain
        .create_tenant(NewTenant {
            slug: "acme".into(),
            name: "Acme".into(),
            admin_email: "admin@acme.test".into(),
            admin_password: "Correct-Horse-9".into(),
            admin_name: None,
            packages: vec!["core".into()],
            settings: None,
        })
        .await
        .expect("workspace");
    let session = plain.login("acme", "admin@acme.test", "Correct-Horse-9").await.unwrap();
    let admin0 = plain.load_ctx(tenant, session.user, None, "it".into()).await.unwrap();
    let id = |v: serde_json::Value| v["id"].as_str().unwrap().parse::<Uuid>().unwrap();
    let old = id(plain.store_file(&admin0, None, "old.txt", "text/plain", b"from before the scanner").await.unwrap());
    let bad = id(plain.store_file(&admin0, None, "bad.bin", "application/octet-stream", EICAR).await.unwrap());

    // Now a scanner, at signature version 100, and a kind of file an app keeps.
    let stand = Arc::new(Stand::default());
    stand.version.store(100, Ordering::SeqCst);
    let mut hooks = HookRegistry::default();
    let mut kind = None;
    hooks.app("shelf", &[], |h| kind = Some(h.file_kind("backup")));
    let kind = kind.unwrap();
    let settings = KernelSettings { clamd: Some(clamd_with(stand.clone()).await), clamd_max_bytes: LIMIT as u64, ..Default::default() };
    let k = Kernel::boot(connect().await, catalog(), hooks, settings, None).await.expect("boot");
    k.set_file_store(files.clone());
    let admin = k.load_ctx(tenant, admin0.user, None, "it".into()).await.unwrap();
    let mut member = admin.clone();
    member.is_admin = false;
    member.user = Uuid::now_v7();
    let state = |f: Uuid| {
        let k = k.clone();
        async move {
            let mut tx = k.db.system_tx().await.unwrap();
            let s: (String, Option<i32>, Option<String>) =
                sqlx::query_as("select scan_status, scan_signatures, scan_finding from file_object where id = $1").bind(f).fetch_one(&mut *tx).await.unwrap();
            tx.commit().await.unwrap();
            s
        }
    };
    let new = id(k.store_file(&admin, None, "new.txt", "text/plain", b"scanned on the way in").await.unwrap());
    assert_eq!(state(new).await, ("clean".into(), Some(100), None), "an upload scanned clean says with which signatures");
    let scans = || stand.scans.load(Ordering::SeqCst);

    // ── rescan_reaches_files_stored_before_the_scanner ──
    let before = scans();
    queue_rescan(&k, tenant).await;
    work(&k).await;
    assert_eq!(scans() - before, 2, "the two from before; the new one is at today's signatures");
    assert_eq!(state(old).await, ("clean".into(), Some(100), None));

    // ── rescan_marks_a_file_infected_and_every_read_refuses_it ──
    let (status, _, finding) = state(bad).await;
    assert_eq!((status.as_str(), finding.as_deref()), ("infected", Some("Win.Test.EICAR_HDB-1")));
    let quarantined = |r: ferrum_kernel::Result<()>, what: &str| match r {
        Err(Error::Refused { code: "quarantined", status: 403, message, .. }) => {
            assert!(message.contains("bad.bin") && message.contains("EICAR"), "{what}: {message}")
        }
        other => panic!("{what}: {other:?}"),
    };
    quarantined(k.read_file(&admin, bad).await.map(drop), "read");
    quarantined(k.file_info(&admin, bad).await.map(drop), "its facts");
    quarantined(k.copy_file(&admin, bad, None).await.map(drop), "a copy");
    let mut tx = k.db.system_tx().await.unwrap();
    let (audited, told): (i64, i64) = sqlx::query_as(
        "select (select count(*) from audit_event where tenant_id = $1 and action = 'malware_found'), \
                (select count(*) from notification where tenant_id = $1 and user_id = $2 and title like '%bad.bin%')",
    )
    .bind(tenant)
    .bind(admin.user)
    .fetch_one(&mut *tx)
    .await
    .unwrap();
    tx.commit().await.unwrap();
    assert_eq!((audited, told), (1, 1), "on the record, and the administrator told");
    // A kind's file the scanner holds back is its app's no more either.
    let kept = id(kind.keep(&k, tenant, Uuid::now_v7(), "db.dump", "application/octet-stream", b"a backup").await.unwrap());
    let mut tx = k.db.system_tx().await.unwrap();
    sqlx::query("update file_object set scan_status = 'infected', scan_finding = 'Test.Sig' where id = $1").bind(kept).execute(&mut *tx).await.unwrap();
    tx.commit().await.unwrap();
    assert!(matches!(kind.read(&k, tenant, kept).await, Err(Error::Refused { code: "quarantined", .. })), "a kind's read");

    // ── a_quarantined_file_is_not_found_for_who_cannot_read_its_record ──
    assert!(matches!(k.read_file(&member, bad).await, Err(Error::NotFound(_))), "nothing said of it to anyone else");

    // ── recent_files_are_rescanned_once_per_signature_version ──
    let before = scans();
    queue_rescan(&k, tenant).await;
    work(&k).await;
    assert_eq!(scans(), before, "nothing new to look at");
    stand.version.store(101, Ordering::SeqCst);
    queue_rescan(&k, tenant).await;
    work(&k).await;
    assert_eq!(scans() - before, 2, "the recent clean ones, once, against the new signatures; the held one not again");
    queue_rescan(&k, tenant).await;
    work(&k).await;
    assert_eq!(scans() - before, 2, "once per version");

    // ── release_needs_an_administrator_and_a_reason ──
    assert!(matches!(k.release_file(&member, bad, "fine").await, Err(Error::Forbidden(_))));
    assert!(k.release_file(&admin, bad, "  ").await.is_err(), "a reason is given");
    k.release_file(&admin, bad, "the test file of the scanner, on purpose").await.expect("released");
    assert_eq!(k.read_file(&admin, bad).await.unwrap().2, EICAR, "served again");
    assert!(matches!(k.release_file(&admin, bad, "again").await, Err(Error::NotFound(_))), "only what is held back");
    assert!(k.quarantined_files(&admin).await.unwrap().iter().all(|f| f["id"] != serde_json::json!(bad)));

    // ── one_file_it_cannot_scan_does_not_stop_the_rest (S7 review M2) ──
    let lost = id(plain.store_file(&admin0, None, "lost.txt", "text/plain", b"its object goes missing").await.unwrap());
    let after = id(plain.store_file(&admin0, None, "after.txt", "text/plain", b"stored after it").await.unwrap());
    files.0.lock().unwrap().retain(|key, _| !key.ends_with(&lost.to_string()));
    queue_rescan(&k, tenant).await;
    work(&k).await;
    assert_eq!(state(after).await.0, "clean", "the files after it are reached");
    let mut tx = k.db.system_tx().await.unwrap();
    let tried: bool = sqlx::query_scalar("select scanned_at is not null from file_object where id = $1").bind(lost).fetch_one(&mut *tx).await.unwrap();
    tx.commit().await.unwrap();
    assert!(tried, "the one it could not scan is marked tried and passed");

    // ── rescan_waits_without_an_attempt_when_the_scanner_is_down ──
    plain.store_file(&admin0, None, "later.txt", "text/plain", b"stored while it was off").await.unwrap();
    let down = KernelSettings { clamd: Some("127.0.0.1:1".into()), clamd_max_bytes: LIMIT as u64, ..Default::default() };
    let k2 = Kernel::boot(connect().await, catalog(), HookRegistry::default(), down, None).await.expect("boot");
    k2.set_file_store(files.clone());
    queue_rescan(&k2, tenant).await;
    work(&k2).await;
    let mut tx = k2.db.system_tx().await.unwrap();
    let (status, attempts, error): (String, i32, Option<String>) =
        sqlx::query_as("select status, attempts, last_error from job where tenant_id = $1 and kind = $2 order by created_at desc limit 1")
            .bind(tenant)
            .bind(ferrum_kernel::scan::RESCAN_KIND)
            .fetch_one(&mut *tx)
            .await
            .unwrap();
    tx.commit().await.unwrap();
    assert_eq!((status.as_str(), attempts), ("queued", 0), "waits, costing no attempt: {error:?}");
}

// ───────────── S7 review L3, L5 and F4 ─────────────

/// A kernel with a scanner (signatures at 100) and the shelf app's kind of file, a workspace, its administrator, and the
/// store. The database is reset.
async fn scanning(stand: Arc<Stand>, files: Arc<dyn FileStore>) -> (Arc<Kernel>, ferrum_kernel::Ctx, ferrum_kernel::files::FileKind) {
    let url = std::env::var("FERRUM_TEST_DATABASE_URL").unwrap_or_else(|_| "postgres://ferrum:ferrum@localhost:5432/ferrum_test".into());
    let db = Db::connect(DbConfig { url, max_connections: 10, ..Default::default() }).await.expect("connect");
    sqlx::raw_sql("drop schema if exists public cascade; drop schema if exists vault cascade; create schema public;").execute(&db.pool).await.expect("reset");
    stand.version.store(100, Ordering::SeqCst);
    let mut hooks = HookRegistry::default();
    let mut kind = None;
    hooks.app("shelf", &[], |h| kind = Some(h.file_kind("backup")));
    let settings = KernelSettings { clamd: Some(clamd_with(stand).await), clamd_max_bytes: LIMIT as u64, ..Default::default() };
    let catalog = Catalog::load_dir(&Path::new(env!("CARGO_MANIFEST_DIR")).join("../../packages")).expect("catalog");
    let k = Kernel::boot(db, catalog, hooks, settings, None).await.expect("boot");
    k.set_file_store(files);
    let tenant = k
        .create_tenant(NewTenant {
            slug: "acme".into(),
            name: "Acme".into(),
            admin_email: "admin@acme.test".into(),
            admin_password: "Correct-Horse-9".into(),
            admin_name: None,
            packages: vec!["core".into()],
            settings: None,
        })
        .await
        .expect("workspace");
    let session = k.login("acme", "admin@acme.test", "Correct-Horse-9").await.unwrap();
    let admin = k.load_ctx(tenant, session.user, None, "it".into()).await.unwrap();
    (k, admin, kind.unwrap())
}

fn serially(f: impl std::future::Future<Output = ()> + Send + 'static) {
    let _one = SERIAL.lock().unwrap_or_else(|p| p.into_inner());
    let rt = tokio::runtime::Builder::new_multi_thread().enable_all().thread_stack_size(16 << 20).build().unwrap();
    rt.block_on(async { tokio::spawn(f).await.unwrap() });
}

fn id_of(v: &serde_json::Value) -> Uuid {
    v["id"].as_str().unwrap().parse().unwrap()
}

async fn scan_state(k: &Kernel, f: Uuid) -> (String, Option<chrono::DateTime<chrono::Utc>>, Option<i32>) {
    let mut tx = k.db.system_tx().await.unwrap();
    let s = sqlx::query_as("select scan_status, scanned_at, scan_signatures from file_object where id = $1").bind(f).fetch_one(&mut *tx).await.unwrap();
    tx.commit().await.unwrap();
    s
}

fn temp_file(name: &str, bytes: &[u8]) -> std::path::PathBuf {
    let path = std::env::temp_dir().join(format!("ferrum-scan-it-{}-{name}", std::process::id()));
    std::fs::write(&path, bytes).unwrap();
    path
}

#[test]
fn a_derived_file_takes_its_sources_state() {
    serially(async {
        let stand = Arc::new(Stand::default());
        let (k, admin, _) = scanning(stand.clone(), Arc::new(MemFiles::default())).await;
        let source = id_of(&k.store_file(&admin, None, "photo.jpg", "image/jpeg", b"a photo").await.unwrap());
        let mut tx = k.db.system_tx().await.unwrap();
        sqlx::query("update file_object set scan_status = 'unscanned', scanned_at = null where id = $1").bind(source).execute(&mut *tx).await.unwrap();
        tx.commit().await.unwrap();
        let before = stand.scans.load(Ordering::SeqCst);
        let path = temp_file("thumb", b"a thumbnail");
        let made = id_of(&k.keep_file_from(&admin, None, "thumb.jpg", "image/jpeg", &path, Some(source)).await.expect("kept"));
        assert_eq!(scan_state(&k, made).await.0, "unscanned", "the source's state, not clean on the caller's word");
        assert_eq!(stand.scans.load(Ordering::SeqCst), before, "derived bytes are not scanned again");
        // Review M9: the source is read as the caller reads it; someone else's unattached file is not theirs.
        let mut stranger = admin.clone();
        (stranger.is_admin, stranger.user) = (false, Uuid::now_v7());
        let refused = k.keep_file_from(&stranger, None, "thumb.jpg", "image/jpeg", &path, Some(source)).await;
        assert!(matches!(&refused, Err(Error::NotFound(_)) | Err(Error::Forbidden(_))), "a_derived_file_needs_a_readable_source: {refused:?}");
        let mut tx = k.db.system_tx().await.unwrap();
        sqlx::query("update file_object set scan_status = 'infected', scan_finding = 'Test.Sig' where id = $1").bind(source).execute(&mut *tx).await.unwrap();
        tx.commit().await.unwrap();
        let refused = k.keep_file_from(&admin, None, "thumb.jpg", "image/jpeg", &path, Some(source)).await;
        assert!(refused.as_ref().is_err_and(|e| e.code() == "quarantined"), "nothing is made from a file held back: {refused:?}");
        assert!(matches!(k.keep_file_from(&admin, None, "x.jpg", "image/jpeg", &path, Some(Uuid::now_v7())).await, Err(Error::NotFound(_))));
        let _ = std::fs::remove_file(path);
    });
}

#[test]
fn bytes_swapped_between_scan_and_store_are_refused() {
    serially(async {
        let stand = Arc::new(Stand::default());
        let files = Arc::new(MemFiles::default());
        let (k, admin, _) = scanning(stand.clone(), files.clone()).await;
        let path = temp_file("swap", b"what the scanner saw");
        *stand.swap.lock().unwrap() = Some(path.clone());
        let refused = k.keep_file_from(&admin, None, "report.txt", "text/plain", &path, None).await;
        assert!(matches!(&refused, Err(Error::Invalid(m)) if m == "the file changed while it was being stored"), "{refused:?}");
        assert!(files.0.lock().unwrap().is_empty(), "the object begun is deleted");
        let kept = k.keep_file_from(&admin, None, "report.txt", "text/plain", &path, None).await.expect("unchanged bytes are kept");
        assert_eq!(scan_state(&k, id_of(&kept)).await.0, "clean");
        let _ = std::fs::remove_file(path);
        // Past the scanner's limit nothing is read to compare: kept, as an upload of it would be, unscanned (review H2).
        let big = temp_file("big", &vec![b'x'; LIMIT + 1]);
        let kept = k.keep_file_from(&admin, None, "big.bin", "application/octet-stream", &big, None).await;
        assert_eq!(scan_state(&k, id_of(&kept.expect("a_file_past_the_scanners_limit_is_kept"))).await.0, "unscanned");
        let _ = std::fs::remove_file(big);
    });
}

#[test]
fn an_administrator_deletes_an_infected_app_file() {
    serially(async {
        let (k, admin, kind) = scanning(Arc::new(Stand::default()), Arc::new(MemFiles::default())).await;
        let tenant = admin.tenant;
        let held = id_of(&kind.keep(&k, tenant, Uuid::now_v7(), "backup.tar", "application/x-tar", b"a backup").await.unwrap());
        let fine = id_of(&kind.keep(&k, tenant, Uuid::now_v7(), "other.tar", "application/x-tar", b"another").await.unwrap());
        let mut tx = k.db.system_tx().await.unwrap();
        sqlx::query("update file_object set scan_status = 'infected', scan_finding = 'Test.Sig' where id = $1").bind(held).execute(&mut *tx).await.unwrap();
        tx.commit().await.unwrap();
        let mut member = admin.clone();
        member.is_admin = false;
        assert!(matches!(k.delete_file(&member, held).await, Err(Error::NotFound(_))), "not a member's");
        assert!(matches!(k.delete_file(&admin, fine).await, Err(Error::NotFound(_))), "a kind's file that is not held back stays its app's");
        k.delete_file(&admin, held).await.expect("an administrator deletes what is held back");
        let mut tx = k.db.system_tx().await.unwrap();
        let audited: serde_json::Value =
            sqlx::query_scalar("select diff from audit_event where tenant_id = $1 and entity = 'File' and action = 'delete' and record_id = $2")
                .bind(tenant)
                .bind(held)
                .fetch_one(&mut *tx)
                .await
                .unwrap();
        tx.commit().await.unwrap();
        assert_eq!(audited["infected"], serde_json::json!(true));
    });
}

/// A store whose reads fail as storage being down does.
struct Down;

#[async_trait::async_trait]
impl FileStore for Down {
    async fn put(&self, _: &str, _: &[u8]) -> ferrum_kernel::Result<()> {
        Ok(())
    }
    async fn get(&self, _: &str) -> ferrum_kernel::Result<Vec<u8>> {
        Err(Error::Unavailable("storage: connection refused".into()))
    }
    async fn delete(&self, _: &str) -> ferrum_kernel::Result<()> {
        Ok(())
    }
}

#[test]
fn a_storage_error_waits_and_marks_nothing() {
    serially(async {
        let (k, admin, _) = scanning(Arc::new(Stand::default()), Arc::new(Down)).await;
        let f = id_of(&k.store_file(&admin, None, "old.txt", "text/plain", b"kept before").await.unwrap());
        let mut tx = k.db.system_tx().await.unwrap();
        sqlx::query("update file_object set scan_status = 'unscanned', scanned_at = null, scan_signatures = null where id = $1")
            .bind(f)
            .execute(&mut *tx)
            .await
            .unwrap();
        tx.commit().await.unwrap();
        queue_rescan(&k, admin.tenant).await;
        work(&k).await;
        assert_eq!(scan_state(&k, f).await, ("unscanned".to_string(), None, None), "nothing marked: not tried, not passed");
        let mut tx = k.db.system_tx().await.unwrap();
        let (status, attempts): (String, i32) =
            sqlx::query_as("select status, attempts from job where tenant_id = $1 and kind = $2 order by created_at desc limit 1")
                .bind(admin.tenant)
                .bind(ferrum_kernel::scan::RESCAN_KIND)
                .fetch_one(&mut *tx)
                .await
                .unwrap();
        tx.commit().await.unwrap();
        assert_eq!((status.as_str(), attempts), ("queued", 0), "the run waits for storage, costing no attempt");
    });
}
