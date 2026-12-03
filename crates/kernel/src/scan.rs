//! Malware scanning of what people upload, through a ClamAV daemon (`FERRUM_CLAMAV_ADDR`).
//!
//! Every file passes here before it is stored: [`Kernel::store_file`] for what reaches the server,
//! [`Kernel::scan_stream`] for what browsers send straight to the bucket. What the scanner finds is
//! refused and recorded on the audit trail, and is never stored. With a scanner configured, one that
//! cannot answer refuses the upload too: a scanner being down must not be a way in. A file past the
//! scanner's size limit is stored and marked `unscanned`. That limit is told to us
//! (`FERRUM_CLAMAV_MAX_MB`) rather than found out: a scanner that hits it mid-stream closes the
//! connection, and the reset can destroy its answer, leaving an outage to tell it from.

use crate::ctx::Ctx;
use crate::error::{Error, Result};
use crate::jobs::{Job, JobHandler, NewJob};
use crate::{Kernel, audit};
use async_trait::async_trait;
use futures::{Stream, StreamExt};
use serde_json::{Value, json};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use uuid::Uuid;

/// How long one conversation with the scanner may take.
const SCAN_TIMEOUT: Duration = Duration::from_secs(120);
/// The most sent to the scanner in one frame of its protocol.
const FRAME: usize = 1 << 20;

/// What the scanner says of a file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Verdict {
    Clean,
    Infected(String),
    /// Past the scanner's size limit: it did not look.
    TooLarge,
}

fn read_verdict(answer: &str) -> Result<Verdict> {
    let answer = answer.trim_end_matches(['\0', '\n', ' ']);
    if answer.ends_with("size limit exceeded. ERROR") {
        return Ok(Verdict::TooLarge);
    }
    let body = answer.strip_prefix("stream: ").unwrap_or(answer);
    if body == "OK" {
        return Ok(Verdict::Clean);
    }
    match body.strip_suffix(" FOUND") {
        Some(signature) => Ok(Verdict::Infected(signature.to_string())),
        None => Err(Error::Unavailable(format!("the malware scanner answered: {answer}"))),
    }
}

async fn send_to_scanner<S, B>(addr: &str, mut chunks: S) -> Result<Verdict>
where
    S: Stream<Item = Result<B>> + Unpin,
    B: AsRef<[u8]>,
{
    let down = |e: std::io::Error| Error::Unavailable(format!("the malware scanner cannot be reached: {e}"));
    let mut conn = TcpStream::connect(addr).await.map_err(down)?;
    conn.write_all(b"zINSTREAM\0").await.map_err(down)?;
    while let Some(chunk) = chunks.next().await {
        let chunk = chunk?;
        for frame in chunk.as_ref().chunks(FRAME) {
            // A scanner past its limit answers and closes: that answer is the verdict.
            if conn.write_all(&(frame.len() as u32).to_be_bytes()).await.is_err() || conn.write_all(frame).await.is_err() {
                return answer(&mut conn).await;
            }
        }
    }
    let _ = conn.write_all(&[0u8; 4]).await;
    answer(&mut conn).await
}

/// The scanner's signature database version (ClamAV's daily number, the middle of `ClamAV 1.4.1/27450/…`), asked at
/// most once a minute; none when it cannot say.
static SIGNATURES: Mutex<Option<(String, Instant, Option<i32>)>> = Mutex::new(None);

fn version_of(answer: &str) -> Option<i32> {
    answer.trim_end_matches(['\0', '\n']).split('/').nth(1)?.trim().parse().ok()
}

async fn ask_signatures(addr: &str) -> Option<i32> {
    let ask = async {
        let mut conn = TcpStream::connect(addr).await.ok()?;
        conn.write_all(b"zVERSION\0").await.ok()?;
        let mut out = Vec::new();
        conn.take(256).read_to_end(&mut out).await.ok()?;
        version_of(&String::from_utf8_lossy(&out))
    };
    tokio::time::timeout(Duration::from_secs(5), ask).await.ok().flatten()
}

/// The signature version the scanner has now (cached a minute).
async fn signatures(addr: &str) -> Option<i32> {
    if let Some((was, at, v)) = &*SIGNATURES.lock().unwrap_or_else(|e| e.into_inner())
        && was == addr
        && at.elapsed() < Duration::from_secs(60)
    {
        return *v;
    }
    let v = ask_signatures(addr).await;
    *SIGNATURES.lock().unwrap_or_else(|e| e.into_inner()) = Some((addr.to_string(), Instant::now(), v));
    v
}

/// The signature version the last scan was made with, as far as this process knows (what a file scanned clean now
/// records).
pub fn last_signatures() -> Option<i32> {
    SIGNATURES.lock().unwrap_or_else(|e| e.into_inner()).as_ref().and_then(|(_, _, v)| *v)
}

/// The refusal of a quarantined file, to someone who may read its record.
pub fn quarantined(name: &str, finding: Option<&str>) -> Error {
    Error::Refused {
        code: "quarantined",
        status: 403,
        message: format!(
            "{name} is held back: the malware scanner found {} in it. An administrator can delete it or release it.",
            finding.unwrap_or("malware")
        ),
        pointer: None,
    }
}

async fn answer(conn: &mut TcpStream) -> Result<Verdict> {
    let mut out = Vec::new();
    conn.take(4096).read_to_end(&mut out).await.map_err(|e| Error::Unavailable(format!("the malware scanner did not answer: {e}")))?;
    read_verdict(&String::from_utf8_lossy(&out))
}

impl Kernel {
    /// Passes what `chunks` yields through the scanner, if there is one. What it finds is refused
    /// here, and put on the audit trail. Answers the file's `scan_status`.
    pub async fn scan_stream<S, B>(&self, ctx: &Ctx, file_name: &str, size: u64, chunks: S) -> Result<&'static str>
    where
        S: Stream<Item = Result<B>> + Unpin,
        B: AsRef<[u8]>,
    {
        let live = self.live();
        let Some(addr) = &live.clamd else { return Ok("unscanned") };
        if size > live.clamd_max_bytes {
            tracing::warn!(file = file_name, size, "stored unscanned: past the malware scanner's size limit");
            return Ok("unscanned");
        }
        let verdict = tokio::time::timeout(SCAN_TIMEOUT, send_to_scanner(addr, chunks))
            .await
            .map_err(|_| Error::Unavailable("the malware scanner did not answer in time".into()))??;
        signatures(addr).await;
        match verdict {
            Verdict::Clean => Ok("clean"),
            Verdict::TooLarge => {
                tracing::warn!(file = file_name, "stored unscanned: past the malware scanner's size limit");
                Ok("unscanned")
            }
            Verdict::Infected(signature) => {
                tracing::warn!(file = file_name, %signature, "upload refused: malware");
                let mut tx = self.db.tenant_tx(ctx.tenant).await?;
                audit::record_admin(&mut tx, ctx, "File", Uuid::now_v7(), "malware_refused", None, json!({"file_name": file_name, "signature": signature}))
                    .await?;
                tx.commit().await?;
                Err(Error::Refused {
                    code: "malware_found",
                    status: 422,
                    message: format!("{file_name} was not stored: the scanner found {signature} in it"),
                    pointer: None,
                })
            }
        }
    }

    /// [`Kernel::scan_stream`] for bytes held whole (an upload through the server's own route).
    pub async fn scan_bytes(&self, ctx: &Ctx, file_name: &str, data: &[u8]) -> Result<&'static str> {
        self.scan_stream(ctx, file_name, data.len() as u64, futures::stream::iter([Ok::<_, Error>(data)])).await
    }

    /// Whether the scanner is there, if one is configured (`ferrum task doctor`).
    pub async fn scanner_ok(&self) -> Option<Result<()>> {
        let live = self.live();
        let addr = live.clamd.as_deref()?;
        Some(ping(addr).await)
    }
}

/// Whether the scanner at `addr` answers `PONG`.
async fn ping(addr: &str) -> Result<()> {
    let mut conn = TcpStream::connect(addr).await.map_err(|e| Error::Unavailable(e.to_string()))?;
    conn.write_all(b"zPING\0").await.map_err(|e| Error::Unavailable(e.to_string()))?;
    let mut out = [0u8; 8];
    let n = tokio::time::timeout(Duration::from_secs(10), conn.read(&mut out))
        .await
        .map_err(|_| Error::Unavailable("it did not answer".into()))?
        .map_err(|e| Error::Unavailable(e.to_string()))?;
    if out[..n].starts_with(b"PONG") { Ok(()) } else { Err(Error::Unavailable("it answered something other than PONG".into())) }
}

// ── rescans (S7-P1) ──

pub const RESCAN_KIND: &str = "ferrum.files.rescan";
/// The most one rescan looks at: files, and bytes.
const RESCAN_FILES: i64 = 500;
const RESCAN_BYTES: i64 = 2 << 30;
/// What is read of a stored file at once on its way to the scanner.
const PIECE: u64 = 8 << 20;

impl Kernel {
    /// Hourly: a rescan queued for each active workspace with files that need a look, when a scanner is configured.
    pub(crate) async fn queue_rescans(&self) -> Result<u64> {
        if self.live().clamd.is_none() {
            return Ok(0);
        }
        let mut tx = self.db.system_tx().await?;
        let tenants: Vec<uuid::Uuid> = sqlx::query_scalar(
            "select t.id from tenant t where t.status = 'active' and not ferrum_workspace_held(t.id) \
               and exists (select 1 from file_object f where f.tenant_id = t.id and (f.scan_status = 'unscanned' and f.scanned_at is null \
                 or f.scan_status = 'clean' and f.created_at > now() - interval '7 days'))",
        )
        .fetch_all(&mut *tx)
        .await?;
        for &tenant in &tenants {
            let mut job = NewJob::new(RESCAN_KIND, json!({}));
            job.priority = crate::outbox::PRIORITY_BULK;
            job.dedupe_key = Some("rescan".into());
            crate::jobs::enqueue(&mut tx, tenant, None, job).await?;
        }
        tx.commit().await?;
        Ok(tenants.len() as u64)
    }

    /// One rescan of `tenant`'s files: the backlog stored unscanned (under the scanner's limit, not a kind an app keeps),
    /// then files of the last seven days scanned with older signatures, at most [`RESCAN_FILES`] or [`RESCAN_BYTES`].
    /// A scanner that is down makes it wait, costing no attempt; what it found is held back from every read.
    pub(crate) async fn rescan(&self, tenant: uuid::Uuid) -> Result<Value> {
        let live = self.live();
        let Some(addr) = live.clamd.clone() else { return Ok(json!({"scanned": 0, "why": "no scanner"})) };
        // Asked afresh: a new signature version is what sends recent files round again.
        let current = ask_signatures(&addr).await;
        *SIGNATURES.lock().unwrap_or_else(|e| e.into_inner()) = Some((addr.clone(), Instant::now(), current));
        let mut tx = self.db.system_tenant_tx(tenant).await?;
        type Row = (uuid::Uuid, String, i64, String, Option<String>, Option<uuid::Uuid>);
        let rows: Vec<Row> = sqlx::query_as(
            "select id, file_name, size_bytes, storage_key, entity, record_id from file_object where tenant_id = $1 \
               and (scan_status = 'unscanned' and scanned_at is null and size_bytes <= $2 and (entity is null or strpos(entity, '.') = 0) \
                 or scan_status = 'clean' and created_at > now() - interval '7 days' and $3::int is not null and coalesce(scan_signatures, 0) < $3) \
             order by created_at, id limit $4",
        )
        .bind(tenant)
        .bind(live.clamd_max_bytes as i64)
        .bind(current)
        .bind(RESCAN_FILES)
        .fetch_all(&mut *tx)
        .await?;
        tx.commit().await?;
        let store = self.file_store()?.clone();
        let ctx = Ctx::system(tenant, self.registry.schema(tenant).await?);
        let (mut bytes, mut scanned, mut found) = (0i64, 0u64, 0u64);
        for (id, name, size, key, entity, record) in rows {
            if bytes > 0 && bytes + size > RESCAN_BYTES {
                break;
            }
            bytes += size;
            // Never whole in memory: a piece at a time.
            let pieces = futures::stream::unfold(0u64, |at| {
                let (store, key) = (store.clone(), key.clone());
                async move {
                    if at >= size as u64 {
                        return None;
                    }
                    let end = (at + PIECE).min(size as u64);
                    // Told apart from the scanner's own failures: an object that is gone is this file's; any other
                    // storage error is storage's, and the run waits for it (`Retryable`).
                    let piece = store.get_range(&key, at..end).await.map_err(|e| match e {
                        Error::NotFound(m) => Error::NotFound(m),
                        e => Error::Retryable(format!("storage: {e}")),
                    });
                    Some((piece, end))
                }
            });
            let verdict = match tokio::time::timeout(SCAN_TIMEOUT, send_to_scanner(&addr, Box::pin(pieces))).await {
                Ok(Ok(v)) => v,
                // Object storage cannot give the bytes now: nothing about this file; the whole run waits, costing nothing.
                Ok(Err(Error::Retryable(why))) => return Err(Error::Wait(format!("object storage is not answering: {why}"), 300)),
                // This file alone: its object is gone, or the scanner failed on it (an error, a scan past its time) and
                // still answers a ping. Marked tried at these signatures and passed, so the files after it are still
                // reached (S7 review M2, F4). A scanner that no longer answers makes the whole run wait.
                other => {
                    let gone = matches!(other, Ok(Err(Error::NotFound(_))));
                    let why = match other {
                        Err(_) => "the scan took longer than its time".to_string(),
                        Ok(Err(e)) => e.to_string(),
                        Ok(Ok(_)) => unreachable!(),
                    };
                    if !gone && ping(&addr).await.is_err() {
                        return Err(Error::Wait("the malware scanner is down".into(), 300));
                    }
                    tracing::warn!(%tenant, file = %id, "rescan: passed over: {why}");
                    let mut tx = self.db.system_tenant_tx(tenant).await?;
                    sqlx::query("update file_object set scanned_at = now(), scan_signatures = coalesce($3, scan_signatures) where tenant_id = $1 and id = $2")
                        .bind(tenant)
                        .bind(id)
                        .bind(current)
                        .execute(&mut *tx)
                        .await?;
                    tx.commit().await?;
                    continue;
                }
            };
            let (status, finding) = match &verdict {
                Verdict::Clean => ("clean", None),
                Verdict::TooLarge => ("unscanned", None),
                Verdict::Infected(s) => ("infected", Some(s.chars().take(200).collect::<String>())),
            };
            let mut tx = self.db.system_tenant_tx(tenant).await?;
            let n = sqlx::query(
                "update file_object set scan_status = $3, scanned_at = now(), scan_signatures = $4, scan_finding = $5 \
                 where tenant_id = $1 and id = $2 and scan_status <> 'infected'",
            )
            .bind(tenant)
            .bind(id)
            .bind(status)
            .bind(current)
            .bind(&finding)
            .execute(&mut *tx)
            .await?
            .rows_affected();
            if let (Some(signature), 1) = (&finding, n) {
                found += 1;
                let about = json!({"file": id, "file_name": name, "entity": entity, "record_id": record, "signature": signature});
                audit::record_admin(&mut tx, &ctx, "File", id, "malware_found", None, about.clone()).await?;
                crate::outbox::enqueue(&mut tx, tenant, "ferrum.file.quarantined", Some("File"), Some(id), about).await?;
                let admins: Vec<uuid::Uuid> = sqlx::query_scalar("select id from app_user where tenant_id = $1 and is_admin and is_active and kind = 'member'")
                    .bind(tenant)
                    .fetch_all(&mut *tx)
                    .await?;
                let title = format!("A stored file was held back: {name}");
                let at = chrono::Utc::now().format("%Y-%m-%d %H:%M UTC");
                let body = format!(
                    "The malware scanner found {signature} in it. Delete it or release it under Quarantined files. \
                     Copies exported or cached before {at} may still hold the file."
                );
                for admin in admins {
                    crate::notify::send(&mut tx, tenant, admin, &title, Some(&body), None, None).await?;
                }
            }
            tx.commit().await?;
            scanned += 1;
        }
        Ok(json!({"scanned": scanned, "found": found}))
    }

    /// Across the installation: files stored unscanned under the scanner's limit (rescans will look at them), and files
    /// held back (`ferrum task doctor`).
    pub async fn scan_backlog(&self) -> Result<(i64, i64)> {
        let mut tx = self.db.system_tx().await?;
        let counts: (i64, i64) = sqlx::query_as(
            "select count(*) filter (where scan_status = 'unscanned' and scanned_at is null and size_bytes <= $1), \
                    count(*) filter (where scan_status = 'infected') from file_object",
        )
        .bind(self.live().clamd_max_bytes as i64)
        .fetch_one(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(counts)
    }

    /// The files held back in the workspace (an administrator's): `{id, file_name, entity, record_id, size,
    /// scan_finding, scanned_at}`, newest first.
    pub async fn quarantined_files(&self, ctx: &Ctx) -> Result<Vec<Value>> {
        if !ctx.is_admin {
            return Err(Error::Forbidden("quarantined files are an administrator's".into()));
        }
        let mut tx = self.db.tenant_tx(ctx.tenant).await?;
        let rows = sqlx::query_scalar(
            "select jsonb_build_object('id', id, 'file_name', file_name, 'entity', entity, 'record_id', record_id, 'size', size_bytes, \
               'scan_finding', scan_finding, 'scanned_at', scanned_at) from file_object where tenant_id = $1 and scan_status = 'infected' \
             order by scanned_at desc nulls last, id limit 500",
        )
        .bind(ctx.tenant)
        .fetch_all(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(rows)
    }

    /// Releases a held-back file an administrator judged a false positive, with their reason: served again, audited.
    pub async fn release_file(&self, ctx: &Ctx, id: uuid::Uuid, reason: &str) -> Result<()> {
        if !ctx.is_admin {
            return Err(Error::Forbidden("quarantined files are an administrator's".into()));
        }
        let reason = reason.trim();
        if reason.is_empty() || reason.chars().count() > 500 {
            return Err(Error::field("reason", "say why it is safe, in at most 500 characters"));
        }
        let mut tx = self.db.tenant_tx(ctx.tenant).await?;
        let finding: Option<Option<String>> = sqlx::query_scalar(
            // Vouched for: never sent round again by a rescan (the highest version there is).
            "update file_object f set scan_status = 'clean', scan_finding = null, scan_signatures = 2147483647 from file_object o \
             where f.tenant_id = $1 and f.id = $2 and f.scan_status = 'infected' and o.tenant_id = f.tenant_id and o.id = f.id returning o.scan_finding",
        )
        .bind(ctx.tenant)
        .bind(id)
        .fetch_optional(&mut *tx)
        .await?;
        let Some(finding) = finding else { return Err(Error::NotFound("a quarantined file".into())) };
        audit::record_admin(&mut tx, ctx, "File", id, "malware_released", None, json!({"reason": reason, "signature": finding})).await?;
        tx.commit().await?;
        Ok(())
    }
}

struct Rescan;

#[async_trait]
impl JobHandler for Rescan {
    fn kind(&self) -> &'static str {
        RESCAN_KIND
    }

    fn title(&self) -> &'static str {
        "Scanning stored files again"
    }

    async fn run(&self, k: &Kernel, job: &Job) -> Result<Value> {
        k.rescan(job.tenant_id).await
    }

    fn timeout(&self) -> Duration {
        Duration::from_secs(3600)
    }
}

pub(crate) fn handler(kind: &str) -> Option<Arc<dyn JobHandler>> {
    (kind == RESCAN_KIND).then(|| Arc::new(Rescan) as Arc<dyn JobHandler>)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_scanners_answers() {
        assert_eq!(read_verdict("stream: OK\0").unwrap(), Verdict::Clean);
        assert_eq!(read_verdict("stream: Win.Test.EICAR_HDB-1 FOUND\0").unwrap(), Verdict::Infected("Win.Test.EICAR_HDB-1".into()));
        assert_eq!(read_verdict("INSTREAM size limit exceeded. ERROR\0").unwrap(), Verdict::TooLarge);
        assert!(matches!(read_verdict("stream: lstat() failed. ERROR\0"), Err(Error::Unavailable(_))), "anything else is not a pass");
        assert!(matches!(read_verdict(""), Err(Error::Unavailable(_))), "nor is silence");
        assert_eq!(version_of("ClamAV 1.4.1/27450/Mon Nov 18 09:25:43 2026\n\0"), Some(27450));
        assert_eq!(version_of("ClamAV 1.4.1"), None);
    }
}
