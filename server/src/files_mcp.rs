//! Files over MCP through short-lived signed links (gapclose/design/A4-A5-A10-mcp.md A5.9): `start_upload`,
//! `complete_upload` and `file_link`. No bytes pass through a tool call: an agent sends a file to the presigned URL
//! `start_upload` gives and reads one from the link `file_link` gives, which works for at most five minutes, for one
//! file, as an attachment. A link is given only to whoever may download the file by the platform's own route (an app's
//! own kind of file is nobody's here), never for a file the malware scanner found something in, nor, where a scanner is
//! configured, for one it has not looked at yet. A file of an entity whose reads are recorded has its read recorded when
//! the link is issued: the issue is the read.
//!
//! Without object storage that signs links, the three tools refuse, saying so.

use crate::controllers::system::DIRECT_LINK_MAX_SECS;
use crate::objects::{self, NewUpload, Objects};
use ferrum_kernel::{Ctx, Error, Kernel, Result};
use ferrum_mcp::{ToolProvider, tool_definition};
use serde_json::{Value, json};
use std::sync::Arc;
use std::time::Duration;
use uuid::Uuid;

/// The file tools, made for a request with the settings in force then.
pub struct FileTools {
    pub objects: Arc<Objects>,
    /// `direct_upload_max_bytes`.
    pub max_upload_bytes: u64,
    /// `files_direct_link_seconds`, kept within [`DIRECT_LINK_MAX_SECS`] by [`link_ttl`].
    pub link_seconds: u64,
}

/// How long a link works: the setting, at least a second and at most five minutes.
pub fn link_ttl(seconds: u64) -> Duration {
    Duration::from_secs(seconds.clamp(1, DIRECT_LINK_MAX_SECS))
}

/// The type a link answers with: a type a browser would run is sent as plain bytes.
pub fn link_type(content_type: &str) -> &str {
    if content_type.trim().is_empty() || ferrum_kernel::files::runs_in_browser(content_type) { "application/octet-stream" } else { content_type }
}

/// Whether a file in scan state `status` is held back from every link: the scanner found something in it (`infected`),
/// or, with a scanner configured, it has not been looked at (`unscanned`).
pub fn held_back(status: &str, scanner: bool) -> bool {
    status == "infected" || (scanner && status == "unscanned")
}

fn no_store() -> Error {
    Error::Unavailable("files need object storage that signs links".into())
}

#[async_trait::async_trait]
impl ToolProvider for FileTools {
    /// An agent reads a file by a link, and uploads only what is its own, within its day's bytes (A2-A3 2.9.3).
    fn agent_use(&self, name: &str) -> ferrum_mcp::AgentUse {
        match name {
            "file_link" => ferrum_mcp::AgentUse::Read,
            "start_upload" | "complete_upload" => ferrum_mcp::AgentUse::Bounded,
            _ => ferrum_mcp::AgentUse::No,
        }
    }

    fn tools(&self, _: &Ctx) -> Vec<Value> {
        let id = |d: &str| json!({"type": "string", "format": "uuid", "description": d});
        vec![
            tool_definition(
                "start_upload",
                "Start a file upload",
                "A presigned request to send one file's bytes straight to storage (PUT, with the headers given) within its expiry, then complete_upload. With entity and record_id the file is attached to that record, which you must be allowed to change.",
                json!({
                    "file_name": {"type": "string", "maxLength": 200},
                    "content_type": {"type": "string", "description": "e.g. application/pdf"},
                    "size": {"type": "integer", "minimum": 1, "description": "Bytes, exactly as sent"},
                    "entity": {"type": "string", "description": "Entity of the record to attach it to"},
                    "record_id": id("The record to attach it to"),
                }),
                &["file_name", "size"],
                false,
                false,
                false,
            ),
            tool_definition(
                "complete_upload",
                "Complete a file upload",
                "Records a file whose bytes were sent to start_upload's URL: its id (for an attach field, or file_link), name, size and SHA-256.",
                json!({"upload_id": id("From start_upload")}),
                &["upload_id"],
                false,
                false,
                true,
            ),
            tool_definition(
                "file_link",
                "Get a link to read a file",
                "A link that reads one file you may download, as an attachment, for at most five minutes: fetch it at once. Files the malware scanner holds back get none.",
                json!({"file": id("The file's id, as a record's attach field names it")}),
                &["file"],
                true,
                false,
                false,
            ),
        ]
    }

    async fn call(&self, k: &Kernel, ctx: &Ctx, name: &str, args: &Value) -> Option<Result<Value>> {
        let text = |key: &str| args.get(key).and_then(Value::as_str).map(str::to_string);
        let uuid = |key: &str| text(key).and_then(|v| v.trim().parse::<Uuid>().ok()).ok_or_else(|| Error::field(key, "must be an id (UUID)"));
        Some(match name {
            "start_upload" => {
                let attach_to = match (text("entity"), args.get("record_id").filter(|v| !v.is_null())) {
                    (Some(e), Some(_)) => match uuid("record_id") {
                        Ok(r) => Some((e, r)),
                        Err(e) => return Some(Err(e)),
                    },
                    (None, None) => None,
                    _ => return Some(Err(Error::field("record_id", "entity and record_id go together"))),
                };
                // An agent attaches a file by update_record, through the gate (review M7), never here.
                if ctx.agent.is_some() && attach_to.is_some() {
                    return Some(Err(Error::field("entity", "an agent uploads the file, then attaches it with update_record")));
                }
                let up = NewUpload {
                    file_name: text("file_name").unwrap_or_default(),
                    content_type: text("content_type").unwrap_or_default(),
                    size: args.get("size").and_then(Value::as_u64).unwrap_or(0),
                    attach_to,
                    parts: false,
                };
                if !self.objects.direct_uploads() {
                    return Some(Err(no_store()));
                }
                objects::start(k, &self.objects, ctx, self.max_upload_bytes, up).await
            }
            "complete_upload" => match uuid("upload_id") {
                Err(e) => Err(e),
                Ok(_) if !self.objects.direct_uploads() => Err(no_store()),
                Ok(id) => objects::complete(k, &self.objects, ctx, id).await,
            },
            "file_link" => match uuid("file") {
                Ok(file) => self.link(k, ctx, file).await,
                Err(e) => Err(e),
            },
            _ => return None,
        })
    }
}

impl FileTools {
    /// A link reading `file` for [`link_ttl`]: `{url, expires_at, file_name, size, sha256}`.
    async fn link(&self, k: &Kernel, ctx: &Ctx, file: Uuid) -> Result<Value> {
        type Row = (String, String, String, Option<String>, Option<Uuid>, Option<Uuid>, bool, i64, String, String, Option<String>);
        let mut tx = k.db.tenant_tx(ctx.tenant).await?;
        let row: Option<Row> = sqlx::query_as(
            "select file_name, content_type, storage_key, entity, record_id, created_by, shared, size_bytes, sha256, scan_status, scan_finding \
             from file_object where tenant_id = $1 and id = $2",
        )
        .bind(ctx.tenant)
        .bind(file)
        .fetch_optional(&mut *tx)
        .await?;
        tx.commit().await?;
        let (name, ctype, key, entity, record, by, shared, size, sha, status, finding) = row.ok_or_else(|| Error::NotFound("file".into()))?;
        // As `GET /files/{id}`: whoever may read its record, or its uploader for a file tied to none; an app's own kind of
        // file is not found. Reading the record here records the read where the workspace marks its entity.
        k.may_download_file(ctx, file, entity.as_deref(), record, by, shared).await?;
        if held_back(&status, k.live().clamd.is_some()) {
            return Err(if status == "infected" {
                ferrum_kernel::scan::quarantined(&name, finding.as_deref())
            } else {
                Error::Refused {
                    code: "not_scanned",
                    status: 409,
                    message: format!("{name} has not been scanned yet: no link is given until the malware scanner has looked at it"),
                    pointer: None,
                }
            });
        }
        if !self.objects.direct_uploads() {
            return Err(no_store());
        }
        let ttl = link_ttl(self.link_seconds);
        let disposition = format!("attachment; filename=\"{}\"", name.replace(['"', '\\'], ""));
        let url = self.objects.presign_download(&key, ttl, link_type(&ctype), &disposition).await?;
        let expires_at = chrono::Utc::now() + chrono::Duration::from_std(ttl).unwrap_or_default();
        Ok(json!({"url": url, "expires_at": expires_at, "file_name": name, "size": size, "sha256": sha}))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn held_back_files_get_no_link() {
        assert!(held_back("infected", false) && held_back("infected", true), "found: never");
        assert!(held_back("unscanned", true), "not looked at, where a scanner is configured");
        assert!(!held_back("unscanned", false), "no scanner: nothing is looked at, as every read path serves it");
        assert!(!held_back("clean", true));
    }
}
