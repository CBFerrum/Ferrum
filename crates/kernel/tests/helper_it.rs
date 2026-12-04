//! Confined helpers, streamed files, office files to PDF and the held-record function (S7-P2), against a real
//! PostgreSQL (`FERRUM_TEST_DATABASE_URL`, reset first). Its own `main` (harness = false): this test program is also the
//! program a helper runs as (`<program> __helper <name>`), as the server is.

use ferrum_kernel::files::FileStore;
use ferrum_kernel::helper::{self, Limits};
use ferrum_kernel::tenant::NewTenant;
use ferrum_kernel::{Db, DbConfig, Error, HookRegistry, Kernel, KernelSettings};
use ferrum_meta::Catalog;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use uuid::Uuid;

/// The helper under test: what `args.do` says.
fn work(input: &[u8], args: &Value) -> Result<Vec<u8>, String> {
    match args["do"].as_str() {
        Some("echo") => Ok(input.to_vec()),
        Some("sleep") => {
            std::thread::sleep(Duration::from_secs(60));
            Ok(vec![])
        }
        Some("grow") => {
            let mut held = Vec::new();
            loop {
                held.push(vec![1u8; 1 << 20]);
            }
        }
        Some("flood") => Ok(vec![b'x'; 1 << 20]),
        Some("panic") => panic!("a parser's bug"),
        // Where it runs: its working directory, whether that was empty and private, and how many variables it was given
        // (macOS's CoreFoundation sets its own text encoding in the process as it starts: not given).
        Some("where") => {
            let dir = std::env::current_dir().map_err(|e| e.to_string())?;
            let empty = std::fs::read_dir(&dir).map_err(|e| e.to_string())?.next().is_none();
            #[cfg(unix)]
            let mode = std::os::unix::fs::PermissionsExt::mode(&std::fs::metadata(&dir).map_err(|e| e.to_string())?.permissions()) & 0o777;
            #[cfg(not(unix))]
            let mode = 0o700;
            Ok(serde_json::to_vec(
                &json!({"dir": dir, "empty": empty, "mode": mode, "vars": std::env::vars_os().filter(|(k, _)| k != "__CF_USER_TEXT_ENCODING").count()}),
            )
            .unwrap())
        }
        // Starts a process of its own (marked by its argument), then outlives its wall time.
        Some("fork") => {
            std::process::Command::new("/bin/sleep").arg(args["marker"].as_str().unwrap_or("59")).spawn().map_err(|e| e.to_string())?;
            std::thread::sleep(Duration::from_secs(60));
            Ok(vec![])
        }
        _ => Err("not a file it reads".into()),
    }
}

fn hooks() -> HookRegistry {
    let mut h = HookRegistry::default();
    h.app("tool", &[], |h| h.add_helper("tool.work", work));
    h
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    if let Some(name) = helper::asked(&args) {
        helper::serve(&hooks(), name);
    }
    let rt = tokio::runtime::Builder::new_multi_thread().enable_all().thread_stack_size(16 << 20).build().unwrap();
    rt.block_on(async { tokio::spawn(scenario()).await.unwrap() });
    println!("helper_it: every check held");
}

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

/// A stand-in for the renderer: what reached it (the request line and body), and a PDF back; a file named `bad.*` is
/// one it cannot convert.
async fn gotenberg(seen: Arc<Mutex<Vec<(String, Vec<u8>)>>>) -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move {
        loop {
            let Ok((mut s, _)) = listener.accept().await else { return };
            let seen = seen.clone();
            tokio::spawn(async move {
                let mut buf = Vec::new();
                let mut piece = [0u8; 65536];
                // Headers, then as much body as content-length says.
                let (head, length) = loop {
                    let n = s.read(&mut piece).await.unwrap_or(0);
                    if n == 0 {
                        return;
                    }
                    buf.extend_from_slice(&piece[..n]);
                    if let Some(end) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                        let head = String::from_utf8_lossy(&buf[..end]).to_string();
                        let length = head
                            .lines()
                            .find_map(|l| l.to_ascii_lowercase().strip_prefix("content-length:").map(|v| v.trim().parse::<usize>().unwrap()))
                            .unwrap_or(0);
                        buf.drain(..end + 4);
                        break (head, length);
                    }
                };
                while buf.len() < length {
                    let n = s.read(&mut piece).await.unwrap_or(0);
                    if n == 0 {
                        break;
                    }
                    buf.extend_from_slice(&piece[..n]);
                }
                let bad = String::from_utf8_lossy(&buf).contains("filename=\"bad.");
                seen.lock().unwrap().push((head.lines().next().unwrap_or_default().to_string(), buf));
                let (status, body) = if bad { ("400 Bad Request", "cannot convert") } else { ("200 OK", "%PDF-1.7 converted") };
                let _ =
                    s.write_all(format!("HTTP/1.1 {status}\r\ncontent-type: application/pdf\r\ncontent-length: {}\r\n\r\n{body}", body.len()).as_bytes()).await;
            });
        }
    });
    addr
}

fn limits() -> Limits {
    Limits { memory_mb: 256, cpu_secs: 5, wall_secs: 10, max_output: 8 << 20 }
}

async fn scenario() {
    let url = std::env::var("FERRUM_TEST_DATABASE_URL").unwrap_or_else(|_| "postgres://ferrum:ferrum@localhost:5432/ferrum_test".into());
    let db = Db::connect(DbConfig { url, max_connections: 8, ..Default::default() }).await.expect("connect");
    sqlx::raw_sql("drop schema if exists public cascade; drop schema if exists vault cascade; create schema public;").execute(&db.pool).await.expect("reset");
    let catalog = Catalog::load_dir(&Path::new(env!("CARGO_MANIFEST_DIR")).join("../../packages")).expect("catalog");
    let seen = Arc::default();
    // A pass-through in place of the operator's sandbox: what the platform enforces by itself is what is tested here.
    let settings =
        KernelSettings { pdf_url: Some(gotenberg(Arc::clone(&seen)).await), helper_sandbox: Some(vec!["/usr/bin/env".into()]), ..Default::default() };
    let k = Kernel::boot(db, catalog.clone(), hooks(), settings, None).await.expect("boot");
    k.set_file_store(Arc::new(MemFiles::default()));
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
    let invalid = |r: ferrum_kernel::Result<Vec<u8>>, says: &str, what: &str| match r {
        Err(Error::Invalid(m)) => assert!(m.contains(says), "{what}: {m}"),
        other => panic!("{what}: {other:?}"),
    };

    // ── a_helper_answers_its_output (input larger than a pipe holds, both ways) ──
    let big: Vec<u8> = (0..3_000_000u32).map(|i| (i % 251) as u8).collect();
    assert_eq!(k.run_helper("tool.work", &json!({"do": "echo"}), &big, limits()).await.unwrap(), big);
    invalid(k.run_helper("tool.work", &json!({"do": "other"}), b"x", limits()).await, "cannot be read: not a file it reads", "its own refusal");
    invalid(k.run_helper("tool.none", &json!({}), b"x", limits()).await, "no helper", "a helper nobody declared");

    // ── a_helper_past_its_wall_time_is_killed ──
    let started = Instant::now();
    invalid(k.run_helper("tool.work", &json!({"do": "sleep"}), b"x", Limits { wall_secs: 2, ..limits() }).await, "took longer than 2s", "wall time");
    assert!(started.elapsed() < Duration::from_secs(10), "stopped at its time, not when it was done");

    // ── a_helper_past_its_memory_is_stopped (Linux: macOS keeps no memory limit) ──
    #[cfg(target_os = "linux")]
    invalid(k.run_helper("tool.work", &json!({"do": "grow"}), b"x", Limits { memory_mb: 128, ..limits() }).await, "stopped", "memory");

    // ── a_helper_output_past_its_cap_is_refused ──
    invalid(k.run_helper("tool.work", &json!({"do": "flood"}), b"x", Limits { max_output: 1000, ..limits() }).await, "more than 1000 bytes", "output");

    // ── a_panicking_helper_is_an_invalid_file_not_a_crash ──
    invalid(k.run_helper("tool.work", &json!({"do": "panic"}), b"x", limits()).await, "stopped", "a panic");
    assert_eq!(k.run_helper("tool.work", &json!({"do": "echo"}), b"still here", limits()).await.unwrap(), b"still here");

    // ── without_a_sandbox_every_helper_is_refused ──
    let url = std::env::var("FERRUM_TEST_DATABASE_URL").unwrap_or_else(|_| "postgres://ferrum:ferrum@localhost:5432/ferrum_test".into());
    let bare_db = Db::connect(DbConfig { url, max_connections: 2, ..Default::default() }).await.expect("connect");
    let bare = Kernel::boot(bare_db, catalog, hooks(), KernelSettings::default(), None).await.expect("boot without a sandbox");
    match bare.run_helper("tool.work", &json!({"do": "echo"}), b"x", limits()).await {
        Err(Error::Unavailable(m)) => assert_eq!(m, helper::NOT_CONFIGURED),
        other => panic!("no sandbox, no helper: {other:?}"),
    }

    // ── a_helper_runs_in_a_private_empty_directory_with_no_environment_and_it_is_gone_afterwards ──
    let seen_at = |out: Vec<u8>| serde_json::from_slice::<Value>(&out).unwrap();
    let first = seen_at(k.run_helper("tool.work", &json!({"do": "where"}), b"", limits()).await.unwrap());
    let second = seen_at(k.run_helper("tool.work", &json!({"do": "where"}), b"", limits()).await.unwrap());
    let dir = std::path::PathBuf::from(first["dir"].as_str().unwrap());
    assert!(dir.file_name().unwrap().to_string_lossy().starts_with("ferrum-helper-"), "its own directory: {first}");
    assert_ne!(first["dir"], second["dir"], "a new one each run");
    assert_eq!((first["empty"].clone(), first["mode"].clone(), first["vars"].clone()), (json!(true), json!(0o700), json!(0)), "{first}");
    assert!(!dir.exists(), "removed when the run ended");

    // ── a_helper_past_its_wall_time_is_killed_with_what_it_started ──
    let marker = |n: u32| format!("{n}.{}", std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().subsec_nanos());
    let running = |marker: &str| {
        let ps = std::process::Command::new("ps").args(["-axo", "command="]).output().unwrap();
        assert!(ps.status.success() && !ps.stdout.is_empty(), "ps answers: {ps:?}");
        String::from_utf8_lossy(&ps.stdout).lines().any(|l| l.contains(&format!("sleep {marker}")))
    };
    let gone = |marker: String| async move {
        let waited = Instant::now();
        while running(&marker) && waited.elapsed() < Duration::from_secs(5) {
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        !running(&marker)
    };
    let timed = marker(58);
    invalid(k.run_helper("tool.work", &json!({"do": "fork", "marker": timed}), b"x", Limits { wall_secs: 2, ..limits() }).await, "took longer", "fork");
    assert!(gone(timed).await, "the process it started went with its group");

    // ── a_helper_its_caller_stops_waiting_for_is_killed_with_what_it_started (S7 re-read F2) ──
    let dropped = marker(57);
    let input = json!({"do": "fork", "marker": dropped});
    let call = k.run_helper("tool.work", &input, b"x", Limits { wall_secs: 60, ..limits() });
    assert!(tokio::time::timeout(Duration::from_secs(2), call).await.is_err(), "the caller stopped waiting");
    assert!(gone(dropped).await, "what it started went with it when the call was dropped");

    // ── read_file_to_streams_and_refuses_what_ctx_cannot_download ──
    let data: Vec<u8> = (0..(9u32 << 20)).map(|i| (i % 253) as u8).collect();
    let stored = k.store_file(&admin, None, "long.bin", "application/octet-stream", &data).await.unwrap();
    let id: Uuid = stored["id"].as_str().unwrap().parse().unwrap();
    let mut out = Vec::new();
    let info = k.read_file_to(&admin, id, &mut out).await.unwrap();
    assert_eq!((info.size, out == data), (data.len() as i64, true), "every piece, in order");
    let mut member = admin.clone();
    member.is_admin = false;
    member.user = Uuid::now_v7();
    assert!(matches!(k.read_file_to(&member, id, &mut Vec::new()).await, Err(Error::NotFound(_))), "not theirs to read");
    let mut tx = k.db.system_tx().await.unwrap();
    sqlx::query("update file_object set scan_status = 'infected', scan_finding = 'Test.Sig' where id = $1").bind(id).execute(&mut *tx).await.unwrap();
    tx.commit().await.unwrap();
    assert!(matches!(k.read_file_to(&admin, id, &mut Vec::new()).await, Err(Error::Refused { code: "quarantined", .. })), "held back");

    // ── keep_file_from_counts_quota_and_hashes ──
    let path = std::env::temp_dir().join(format!("ferrum-keep-{}", Uuid::now_v7()));
    tokio::fs::write(&path, &data).await.unwrap();
    let kept = k.keep_file_from(&admin, None, "derived.bin", "application/octet-stream", &path, None).await.unwrap();
    assert_eq!(kept["sha256"], json!(hex::encode(Sha256::digest(&data))), "hashed as it was written");
    assert_eq!(kept["size"], json!(data.len()));
    let kept_id: Uuid = kept["id"].as_str().unwrap().parse().unwrap();
    assert_eq!(k.read_file(&admin, kept_id).await.unwrap().2, data, "stored whole");
    assert!(
        matches!(k.keep_file_from(&admin, None, "x.bin", "application/octet-stream", &path, Some(id)).await, Err(Error::Refused { code: "quarantined", .. })),
        "a file made from a held-back file takes its state: refused"
    );
    let mut tx = k.db.system_tx().await.unwrap();
    sqlx::query("update tenant set quotas = jsonb_build_object('storage_bytes', 1000) where id = $1").bind(tenant).execute(&mut *tx).await.unwrap();
    tx.commit().await.unwrap();
    assert!(matches!(k.keep_file_from(&admin, None, "more.bin", "application/octet-stream", &path, None).await, Err(Error::Conflict(_))), "past the quota");
    let _ = tokio::fs::remove_file(&path).await;

    // ── convert_to_pdf_posts_the_office_route ──
    let pdf = k.convert_to_pdf("report \"q3\".docx", b"PK office bytes").await.unwrap();
    assert!(pdf.starts_with(b"%PDF"));
    let (line, body) = seen.lock().unwrap().last().cloned().unwrap();
    assert_eq!(line, "POST /forms/libreoffice/convert HTTP/1.1");
    let body = String::from_utf8_lossy(&body).to_string();
    assert!(body.contains("filename=\"reportq3.docx\"") && body.contains("PK office bytes"), "the file, its name made safe: {body}");
    assert!(matches!(k.convert_to_pdf("bad.docx", b"x").await, Err(Error::Invalid(_))), "what it cannot convert is the file's fault");

    // ── record_held_function_matches_the_guard ──
    let record = Uuid::now_v7();
    let held = |k: Arc<Kernel>| async move {
        let mut tx = k.db.system_tx().await.unwrap();
        let h: bool = sqlx::query_scalar("select ferrum_record_held($1, 'Note', $2)").bind(tenant).bind(record).fetch_one(&mut *tx).await.unwrap();
        tx.commit().await.unwrap();
        h
    };
    assert!(!held(k.clone()).await);
    let mut tx = k.db.system_tx().await.unwrap();
    sqlx::query("insert into legal_hold (tenant_id, id, entity, record_id, reason, created_by) values ($1, $2, 'Note', $3, 'a matter', $4)")
        .bind(tenant)
        .bind(Uuid::now_v7())
        .bind(record)
        .bind(admin.user)
        .execute(&mut *tx)
        .await
        .unwrap();
    tx.commit().await.unwrap();
    assert!(held(k.clone()).await, "a hold in force");
    let mut tx = k.db.system_tx().await.unwrap();
    sqlx::query("update legal_hold set released_at = now(), released_by = $2 where tenant_id = $1")
        .bind(tenant)
        .bind(admin.user)
        .execute(&mut *tx)
        .await
        .unwrap();
    tx.commit().await.unwrap();
    assert!(!held(k.clone()).await, "a released hold holds nothing");

    // ── an_index_an_interrupted_migration_left_half_built_is_built_again ──
    sqlx::raw_sql("drop index file_object_rescan; delete from _sqlx_migrations where version = 20261201000007").execute(&k.db.direct).await.unwrap();
    // A concurrent build that fails part way leaves its index behind, INVALID, under the migration's name.
    let failed = sqlx::query("create index concurrently file_object_rescan on file_object ((1 / (length(storage_key) * 0)))").execute(&k.db.direct).await;
    assert!(failed.is_err(), "the stand-in build fails on the rows there are");
    let index = || async {
        sqlx::query_as::<_, (bool, String)>(
            "select i.indisvalid, pg_get_indexdef(i.indexrelid) from pg_index i where i.indexrelid = 'file_object_rescan'::regclass",
        )
        .fetch_one(&k.db.direct)
        .await
        .unwrap()
    };
    assert!(!index().await.0, "left half built");
    k.db.migrate().await.expect("the migration runs again");
    let (valid, def) = index().await;
    assert!(valid && def.contains("created_at"), "built again, whole: {def}");
}
