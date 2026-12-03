//! Streamed file IO for apps (S7-P2): a stored file written out a piece at a time, and a file of any size kept from a
//! path, so that no replica holds a large file whole ([`crate::files::MAX_READ_WHOLE`] is the most read at once).

use crate::error::{Error, Result};
use crate::files::{FileInfo, object_key};
use crate::{Ctx, Kernel};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::path::Path;
use tokio::io::{AsyncReadExt, AsyncWrite, AsyncWriteExt};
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
    /// from a stored one, that one's scan state (`clean` or `unscanned`), which it keeps (derived bytes are not scanned
    /// again); `None` scans it here, as an upload is.
    #[allow(clippy::too_many_arguments)]
    pub async fn keep_file_from(
        &self,
        ctx: &Ctx,
        attach_to: Option<(&str, Uuid)>,
        file_name: &str,
        content_type: &str,
        path: &Path,
        derived_from: Option<&str>,
    ) -> Result<Value> {
        match attach_to {
            Some((entity, record)) if ctx.outside => self.may_attach(ctx, entity, record).await?,
            Some((entity, record)) => drop(self.get(ctx, entity, record, false).await?),
            None => {}
        }
        let size = tokio::fs::metadata(path).await.map_err(|e| Error::invalid(format!("{file_name}: {e}")))?.len();
        self.check_storage_quota(ctx.tenant, size).await?;
        let scanned = match derived_from {
            Some(s @ ("clean" | "unscanned")) => s,
            Some(other) => return Err(Error::invalid(format!("a derived file is clean or unscanned, as its source; not {other}"))),
            None => {
                let pieces = futures::stream::unfold(Some(tokio::fs::File::open(path).await.map_err(Error::internal)?), |f| async move {
                    let mut f = f?;
                    let mut buf = Vec::with_capacity(PIECE as usize);
                    match (&mut f).take(PIECE).read_to_end(&mut buf).await {
                        Ok(0) => None,
                        Ok(_) => Some((Ok(buf), Some(f))),
                        Err(e) => Some((Err(Error::internal(e)), None)),
                    }
                });
                self.scan_stream(ctx, file_name, size, Box::pin(pieces)).await?
            }
        };
        let id = Uuid::now_v7();
        let key = object_key(ctx.tenant, id);
        let store = self.file_store()?;
        let mut file = tokio::fs::File::open(path).await.map_err(Error::internal)?;
        let mut writer = store.writer(&key).await?;
        let (mut hash, mut written) = (Sha256::new(), 0u64);
        loop {
            let mut buf = Vec::with_capacity(PIECE as usize);
            let n = (&mut file).take(PIECE).read_to_end(&mut buf).await.map_err(Error::internal)?;
            if n == 0 {
                break;
            }
            hash.update(&buf);
            written += n as u64;
            writer.write(buf).await?;
        }
        writer.close().await?;
        // It grew while it was kept: what was counted is not what is stored.
        if written != size {
            let _ = store.delete(&key).await;
            return Err(Error::invalid(format!("{file_name} changed while it was being kept")));
        }
        self.record_file(ctx, attach_to, id, file_name, content_type, size, &hex::encode(hash.finalize()), scanned).await
    }
}
