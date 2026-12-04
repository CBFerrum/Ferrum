//! Streamed file IO for apps (S7-P2): a stored file written out a piece at a time, and a file of any size kept from a
//! path, so that no replica holds a large file whole ([`crate::files::MAX_READ_WHOLE`] is the most read at once).

use crate::error::{Error, Result};
use crate::files::{FileInfo, object_key};
use crate::{Ctx, Kernel};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::path::Path;
use tokio::io::{AsyncReadExt, AsyncSeekExt, AsyncWrite, AsyncWriteExt};
use uuid::Uuid;

/// What is read or written at once.
const PIECE: u64 = 8 << 20;

impl Kernel {
    /// Writes stored file `id` to `out`, a piece at a time, when `ctx` may download it and it is not held back by the
    /// malware scanner ([`Kernel::file_info`] decides): its name, type and size.
    pub async fn read_file_to<W: AsyncWrite + Unpin + Send>(&self, ctx: &Ctx, id: Uuid, out: &mut W) -> Result<FileInfo> {
        let f = self.file_info(ctx, id).await?;
        let store = self.file_store()?;
        let mut at = 0u64;
        while at < f.size as u64 {
            let piece = store.get_range(&f.key, at..(at + PIECE).min(f.size as u64)).await?;
            if piece.is_empty() {
                return Err(Error::internal(format!("{} is shorter in storage than its record says", f.name)));
            }
            out.write_all(&piece).await.map_err(Error::internal)?;
            at += piece.len() as u64;
        }
        out.flush().await.map_err(Error::internal)?;
        Ok(f)
    }

    /// Keeps the file at `path` (an app's own temporary file, of any size) as a stored file tied to `attach_to` (a record
    /// the caller may read), a piece at a time while it is hashed, counted against the workspace's storage:
    /// `{id, url, file_name, size, sha256}`, as [`Kernel::store_file`] answers. `derived_from`: for a file an app made
    /// from a stored one, that SOURCE FILE's id: the new file takes its scan state (`clean` or `unscanned`; one the caller
    /// cannot read is not found, one held back is refused), and is not scanned again; `None` scans it here, as an upload
    /// is. Scanning and storing read one open file: hashed while scanned, compared while stored, so bytes swapped in
    /// between are refused. Nothing past `size` is written, and the object is deleted on any failure after it was begun.
    #[allow(clippy::too_many_arguments)]
    pub async fn keep_file_from(
        &self,
        ctx: &Ctx,
        attach_to: Option<(&str, Uuid)>,
        file_name: &str,
        content_type: &str,
        path: &Path,
        derived_from: Option<Uuid>,
    ) -> Result<Value> {
        match attach_to {
            Some((entity, record)) if ctx.outside => self.may_attach(ctx, entity, record).await?,
            Some((entity, record)) => drop(self.get(ctx, entity, record, false).await?),
            None => {}
        }
        let mut file = tokio::fs::File::open(path).await.map_err(|e| Error::invalid(format!("{file_name}: {e}")))?;
        let size = file.metadata().await.map_err(|e| Error::invalid(format!("{file_name}: {e}")))?.len();
        self.check_storage_quota(ctx.tenant, size).await?;
        let (scanned, seen): (String, Option<Vec<u8>>) = match derived_from {
            Some(source) => (self.derived_state(ctx, source).await?, None),
            None => {
                // The same open file, read twice: a clone shares its offset, so the store pass starts again from 0.
                let scan_file = file.try_clone().await.map_err(Error::internal)?;
                // The digest and how many bytes it took: a scanner that reads nothing (none configured, a file past its
                // limit) or stops early compares nothing, and the file takes the state an upload of it would take.
                let hash = std::sync::Arc::new(std::sync::Mutex::new((Sha256::new(), 0u64)));
                let h = hash.clone();
                let pieces = futures::stream::unfold(Some(scan_file), move |f| {
                    let h = h.clone();
                    async move {
                        let mut f = f?;
                        let mut buf = Vec::with_capacity(PIECE as usize);
                        match (&mut f).take(PIECE).read_to_end(&mut buf).await {
                            Ok(0) => None,
                            Ok(_) => {
                                let mut h = h.lock().unwrap_or_else(|p| p.into_inner());
                                h.0.update(&buf);
                                h.1 += buf.len() as u64;
                                drop(h);
                                Some((Ok(buf), Some(f)))
                            }
                            Err(e) => Some((Err(Error::internal(e)), None)),
                        }
                    }
                });
                let status = self.scan_stream(ctx, file_name, size, Box::pin(pieces)).await?.to_string();
                let (digest, read) = std::mem::take(&mut *hash.lock().unwrap_or_else(|p| p.into_inner()));
                (status, (read == size).then(|| digest.finalize().to_vec()))
            }
        };
        file.seek(std::io::SeekFrom::Start(0)).await.map_err(Error::internal)?;
        let id = Uuid::now_v7();
        let key = object_key(ctx.tenant, id);
        let store = self.file_store()?;
        let mut writer = store.writer(&key).await?;
        let stored = async {
            let (mut hash, mut written) = (Sha256::new(), 0u64);
            loop {
                let mut buf = Vec::with_capacity(PIECE as usize);
                // Never past what was counted: a file that keeps growing stops at its size.
                let want = PIECE.min(size + 1 - written);
                let n = (&mut file).take(want).read_to_end(&mut buf).await.map_err(Error::internal)?;
                if n == 0 {
                    break;
                }
                written += n as u64;
                if written > size {
                    return Err(Error::invalid(format!("{file_name} changed while it was being kept")));
                }
                hash.update(&buf);
                writer.write(buf).await?;
            }
            writer.close().await?;
            if written != size {
                return Err(Error::invalid(format!("{file_name} changed while it was being kept")));
            }
            let digest = hash.finalize().to_vec();
            if seen.as_ref().is_some_and(|s| *s != digest) {
                return Err(Error::invalid("the file changed while it was being stored"));
            }
            Ok(hex::encode(digest))
        }
        .await;
        let sha = match stored {
            Ok(sha) => sha,
            Err(e) => {
                let _ = store.delete(&key).await;
                return Err(e);
            }
        };
        match self.record_file(ctx, attach_to, id, file_name, content_type, size, &sha, &scanned).await {
            Ok(v) => Ok(v),
            Err(e) => {
                let _ = store.delete(&key).await;
                Err(e)
            }
        }
    }

    /// The scan state a file made from stored file `source` takes: the source's, read as the caller reads it.
    async fn derived_state(&self, ctx: &Ctx, source: Uuid) -> Result<String> {
        let mut tx = self.db.tenant_tx(ctx.tenant).await?;
        let row: Option<(String, Option<String>, Option<Uuid>, Option<Uuid>, bool, String, Option<String>)> = sqlx::query_as(
            "select file_name, entity, record_id, created_by, shared, scan_status, scan_finding from file_object where tenant_id = $1 and id = $2",
        )
        .bind(ctx.tenant)
        .bind(source)
        .fetch_optional(&mut *tx)
        .await?;
        tx.commit().await?;
        let (name, entity, record, by, shared, status, finding) = row.ok_or_else(|| Error::NotFound("file".into()))?;
        // An app's own kind of file is its app's: the app derives from it as the system.
        if !(ctx.is_system && entity.as_deref().is_some_and(crate::files::is_kind)) {
            self.may_download_file(ctx, source, entity.as_deref(), record, by, shared).await?;
        }
        if status == "infected" {
            return Err(crate::scan::quarantined(&name, finding.as_deref()));
        }
        Ok(status)
    }
}
