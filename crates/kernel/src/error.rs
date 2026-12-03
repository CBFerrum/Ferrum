//! Kernel errors and the mapping from Postgres error codes to domain errors.

use serde::Serialize;

#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct FieldError {
    pub field: String,
    pub message: String,
    /// `(table field, 0-based row index)` for child-row errors; for an error on a line's own line, the line.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub row: Option<(String, usize)>,
    /// For an error on a line's own line (lines within lines, BD-06) only: each step from the record, the line's
    /// table and place, then the sub-line's: `[["tests", 1], ["evidence", 0]]`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub path: Option<Vec<(String, usize)>>,
}

impl FieldError {
    pub fn new(field: impl Into<String>, message: impl Into<String>) -> Self {
        FieldError { field: field.into(), message: message.into(), row: None, path: None }
    }
    pub fn in_row(mut self, table: &str, idx: usize) -> Self {
        self.row = Some((table.to_string(), idx));
        self
    }
    /// At `path` from the record: nowhere for the record's own fields, a row for a line, a row and a path for a line's
    /// own line.
    pub fn at(mut self, path: &[(&str, usize)]) -> Self {
        self.row = path.first().map(|(t, i)| (t.to_string(), *i));
        self.path = (path.len() > 1).then(|| path.iter().map(|(t, i)| (t.to_string(), *i)).collect());
        self
    }
}

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("{0} not found")]
    NotFound(String),
    /// Its text names each field and what is wrong with it, so that a failed automation or a dead event
    /// says why wherever it is read (the API answers with the fields themselves).
    #[error("validation failed: {}", .0.iter().map(|f| if f.field.is_empty() { f.message.clone() } else { format!("{}: {}", f.field, f.message) }).collect::<Vec<_>>().join("; "))]
    Validation(Vec<FieldError>),
    #[error("{0}")]
    Invalid(String),
    #[error("{0}")]
    Conflict(String),
    #[error("{0}")]
    Forbidden(String),
    #[error("{0}")]
    Unauthorized(String),
    #[error("{0}")]
    TooManyRequests(String),
    /// Not now: come back after this many seconds. A job waits without using up an attempt.
    #[error("{0}")]
    Wait(String, u64),
    #[error("temporary conflict, please retry: {0}")]
    Retryable(String),
    #[error("{0}")]
    Unavailable(String),
    /// `Unavailable`, and the service said when to come back (its `Retry-After`): a job tries again after this many
    /// seconds instead of its backoff, and it costs an attempt (unlike `Wait`).
    #[error("{0}")]
    RetryAfter(String, u64),
    #[error("database error: {0}")]
    Db(String),
    #[error("internal error: {0}")]
    Internal(String),
    /// A refusal with a stable code of its own (`ferrum_logic::refusal`): `input_changed`,
    /// `stale_approval`, `recovery_required` and the rest. Never retried: what may be tried again is
    /// `Retryable` or `Unavailable`.
    #[error("{message}")]
    Refused { code: &'static str, status: u16, message: String, pointer: Option<String> },
}

pub type Result<T, E = Error> = std::result::Result<T, E>;

impl Error {
    pub fn invalid(msg: impl Into<String>) -> Self {
        Error::Invalid(msg.into())
    }
    pub fn field(field: impl Into<String>, msg: impl Into<String>) -> Self {
        Error::Validation(vec![FieldError::new(field, msg)])
    }
    pub fn internal(msg: impl std::fmt::Display) -> Self {
        Error::Internal(msg.to_string())
    }

    /// HTTP status code for API responses.
    pub fn status(&self) -> u16 {
        match self {
            Error::NotFound(_) => 404,
            Error::Validation(_) | Error::Invalid(_) => 422,
            Error::Conflict(_) => 409,
            Error::Forbidden(_) => 403,
            Error::Unauthorized(_) => 401,
            Error::TooManyRequests(_) | Error::Wait(..) => 429,
            Error::Retryable(_) | Error::Unavailable(_) | Error::RetryAfter(..) => 503,
            Error::Db(_) | Error::Internal(_) => 500,
            Error::Refused { status, .. } => *status,
        }
    }

    pub fn code(&self) -> &'static str {
        match self {
            Error::NotFound(_) => "not_found",
            Error::Validation(_) => "validation_failed",
            Error::Invalid(_) => "invalid",
            Error::Conflict(_) => "conflict",
            Error::Forbidden(_) => "forbidden",
            Error::Unauthorized(_) => "unauthorized",
            Error::TooManyRequests(_) | Error::Wait(..) => "too_many_requests",
            Error::Retryable(_) => "retry",
            Error::Unavailable(_) | Error::RetryAfter(..) => "unavailable",
            Error::Db(_) => "database_error",
            Error::Internal(_) => "internal_error",
            Error::Refused { code, .. } => code,
        }
    }

    pub fn is_retryable(&self) -> bool {
        matches!(self, Error::Retryable(_))
    }

    /// The same error with each of `secrets` in its text shown as redacted (an action's secret parameters).
    pub fn redact(self, secrets: &[String]) -> Self {
        if secrets.is_empty() {
            return self;
        }
        let r = |s: String| secrets.iter().fold(s, |s, x| s.replace(x.as_str(), ferrum_meta::REDACTED));
        match self {
            Error::NotFound(s) => Error::NotFound(r(s)),
            Error::Validation(fs) => Error::Validation(fs.into_iter().map(|f| FieldError { message: r(f.message), ..f }).collect()),
            Error::Invalid(s) => Error::Invalid(r(s)),
            Error::Conflict(s) => Error::Conflict(r(s)),
            Error::Forbidden(s) => Error::Forbidden(r(s)),
            Error::Unauthorized(s) => Error::Unauthorized(r(s)),
            Error::TooManyRequests(s) => Error::TooManyRequests(r(s)),
            Error::Wait(s, n) => Error::Wait(r(s), n),
            Error::Retryable(s) => Error::Retryable(r(s)),
            Error::Unavailable(s) => Error::Unavailable(r(s)),
            Error::RetryAfter(s, n) => Error::RetryAfter(r(s), n),
            Error::Db(s) => Error::Db(r(s)),
            Error::Internal(s) => Error::Internal(r(s)),
            Error::Refused { code, status, message, pointer } => Error::Refused { code, status, message: r(message), pointer },
        }
    }
}

/// A logic refusal in Ferrum's words: the codes Ferrum already has keep their variants, so callers that
/// match on `Forbidden` or `Conflict` see these too.
impl From<ferrum_logic::refusal::Refusal> for Error {
    fn from(r: ferrum_logic::refusal::Refusal) -> Self {
        use ferrum_logic::refusal::Code;
        match r.code {
            Code::PermissionDenied => Error::Forbidden(r.message),
            Code::Conflict => Error::Conflict(r.message),
            Code::RateLimited => Error::TooManyRequests(r.message),
            Code::DependencyUnavailable => Error::Unavailable(r.message),
            Code::DefinitelyNotSent => Error::Retryable(r.message),
            code => Error::Refused { code: code.as_str(), status: code.status(), message: r.message, pointer: r.pointer },
        }
    }
}

impl From<sqlx::Error> for Error {
    fn from(e: sqlx::Error) -> Self {
        match &e {
            sqlx::Error::RowNotFound => Error::NotFound("record".into()),
            sqlx::Error::PoolTimedOut => Error::Unavailable("database pool exhausted".into()),
            sqlx::Error::PoolClosed => Error::Unavailable("database pool closed".into()),
            sqlx::Error::Io(_) | sqlx::Error::Tls(_) => Error::Unavailable(format!("database unreachable: {e}")),
            sqlx::Error::Database(db) => {
                let msg = db.message().to_string();
                let constraint = db.constraint().unwrap_or_default().to_string();
                match db.code().as_deref().unwrap_or_default() {
                    "23505" => Error::Conflict(constraint_message_for(&constraint).unwrap_or_else(|| friendly_unique(&constraint))),
                    "23503" if msg.starts_with("update or delete on table") || msg.contains("still referenced") => {
                        Error::Conflict("cannot delete or change this record: other records link to it".into())
                    }
                    "23503" => Error::Invalid(format!("a linked record does not exist ({constraint})")),
                    // No partition holds the row's key (its date): the server's own fault, never the person's input.
                    "23514" if msg.starts_with("no partition of relation") => Error::Internal(format!(
                        "{msg}: no partition holds this row's date ({}); partitions are made ahead by the server (see the doctor)",
                        db.try_downcast_ref::<sqlx::postgres::PgDatabaseError>().and_then(|e| e.detail()).unwrap_or("its key")
                    )),
                    "23514" => Error::Invalid(format!("value violates rule {constraint}")),
                    "23502" => Error::Invalid(format!("missing required value: {msg}")),
                    "23P01" => Error::Conflict(constraint_message_for(&constraint).unwrap_or_else(|| "this overlaps an existing record".into())),
                    "40001" | "40P01" | "55P03" => Error::Retryable(msg),
                    "57014" => Error::Unavailable("query took too long and was cancelled".into()),
                    "P0001" => Error::Invalid(msg.trim_start_matches("ferrum: ").to_string()),
                    // The agents' fences (A2-A3 2.4, crates/kernel/migrations/…_agent_fence.sql): refused, saying where.
                    "FA005" => Error::Refused { code: "agent_money", status: 403, message: msg, pointer: None },
                    c if c.starts_with("FA0") => Error::Refused { code: "agent_fence", status: 403, message: msg, pointer: None },
                    "22P02" | "22003" | "22007" | "22008" | "22023" => Error::Invalid(msg),
                    "53300" | "57P01" | "57P03" => Error::Unavailable(msg),
                    "25006" => Error::Unavailable(
                        "this database takes no changes just now: another region writes, the installation is moving, or this workspace is moving".into(),
                    ),
                    _ => Error::Db(msg),
                }
            }
            _ => Error::Db(e.to_string()),
        }
    }
}

static CONSTRAINT_MESSAGES: std::sync::LazyLock<std::sync::RwLock<std::collections::HashMap<String, String>>> = std::sync::LazyLock::new(Default::default);

/// Sets what users read when the database constraint `constraint` (unique or exclusion) refuses a
/// write, e.g. "This technician is already booked at that time". Packages call it from
/// `register()` for constraints their SQL creates; metadata exclusions with a `message` register
/// themselves.
pub fn set_constraint_message(constraint: &str, message: &str) {
    if let Ok(mut m) = CONSTRAINT_MESSAGES.write() {
        m.insert(constraint.to_string(), message.to_string());
    }
}

fn constraint_message_for(constraint: &str) -> Option<String> {
    CONSTRAINT_MESSAGES.read().ok()?.get(constraint).cloned()
}

fn friendly_unique(constraint: &str) -> String {
    if constraint.contains("_number") {
        "this number is already used".into()
    } else if constraint.is_empty() {
        "duplicate value".into()
    } else {
        format!("duplicate value ({constraint})")
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn constraint_messages() {
        assert_eq!(super::constraint_message_for("bk_staff_overlap"), None);
        super::set_constraint_message("bk_staff_overlap", "This staff member is already booked then");
        assert_eq!(super::constraint_message_for("bk_staff_overlap").as_deref(), Some("This staff member is already booked then"));
    }
}
