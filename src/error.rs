//! Engine level errors. The HTTP layer maps these onto RFC 9457 problems.

use crate::model::ErrorCode;

pub type Result<T, E = EngineError> = std::result::Result<T, E>;

#[derive(Debug, thiserror::Error)]
pub enum EngineError {
    /// The request is syntactically fine but semantically invalid (bad cron,
    /// empty workflow name, mutually exclusive fields, ...). HTTP 400.
    #[error("{0}")]
    InvalidRequest(String),

    /// The addressed resource does not exist. HTTP 404.
    #[error("{kind} {id} not found")]
    NotFound { kind: &'static str, id: String },

    /// The caller's lease is missing, expired and taken over, or the run is no
    /// longer running (cancelled, timed out, finished, deleted). HTTP 409.
    #[error("lease lost: {0}")]
    LeaseLost(String),

    /// The operation is not allowed in the current state (e.g. retrying a
    /// completed run, signalling a finished run). HTTP 409.
    #[error("{0}")]
    InvalidState(String),

    /// A step key was reused with a different step kind (non-deterministic
    /// workflow code). HTTP 409.
    #[error("{0}")]
    StepConflict(String),

    /// An idempotency key is already used by a run of another workflow. HTTP 409.
    #[error("idempotency key {key:?} is already used by run {run_id} of workflow {workflow:?}")]
    IdempotencyConflict {
        key: String,
        run_id: String,
        workflow: String,
    },

    /// A signal idempotency key is already used on the run by a signal of
    /// another name. HTTP 409 (`idempotency_conflict`).
    #[error(
        "idempotency key {key:?} was already used on this run for signal {name:?}, not \
         {requested:?}; use another key for another signal"
    )]
    SignalIdempotencyConflict {
        key: String,
        /// The signal the key was first used for.
        name: String,
        /// The signal this request tried to send with it.
        requested: String,
    },

    /// Storing the payload would exceed a size limit (for example the run's
    /// history limit). HTTP 413.
    #[error("{0}")]
    PayloadTooLarge(String),

    /// The server is shutting down. HTTP 503.
    #[error("server is shutting down")]
    Unavailable,

    /// The free space of the database's file system is below
    /// `--min-free-disk`: new work (runs, signals, schedules) is refused
    /// until space is freed ([`crate::disk`]). HTTP 507.
    #[error(
        "not enough free disk space: {} free on the database's file system, below \
         --min-free-disk ({}); starting runs, sending signals and triggering schedules is \
         refused until space is freed (finishing, cancelling and deleting runs still works)",
        crate::disk::human_bytes(*free_bytes),
        crate::disk::human_bytes(*min_free_bytes)
    )]
    InsufficientStorage {
        free_bytes: u64,
        min_free_bytes: u64,
    },

    /// Anything unexpected (I/O, SQLite, bugs). HTTP 500.
    #[error(transparent)]
    Internal(#[from] anyhow::Error),
}

impl EngineError {
    pub fn not_found(kind: &'static str, id: impl Into<String>) -> Self {
        EngineError::NotFound {
            kind,
            id: id.into(),
        }
    }

    pub fn invalid(msg: impl Into<String>) -> Self {
        EngineError::InvalidRequest(msg.into())
    }

    pub fn code(&self) -> ErrorCode {
        match self {
            EngineError::InvalidRequest(_) => ErrorCode::InvalidRequest,
            EngineError::NotFound { .. } => ErrorCode::NotFound,
            EngineError::LeaseLost(_) => ErrorCode::LeaseLost,
            EngineError::InvalidState(_) => ErrorCode::InvalidState,
            EngineError::StepConflict(_) => ErrorCode::StepConflict,
            EngineError::IdempotencyConflict { .. }
            | EngineError::SignalIdempotencyConflict { .. } => ErrorCode::IdempotencyConflict,
            EngineError::PayloadTooLarge(_) => ErrorCode::PayloadTooLarge,
            EngineError::Unavailable => ErrorCode::Unavailable,
            EngineError::InsufficientStorage { .. } => ErrorCode::InsufficientStorage,
            EngineError::Internal(_) => ErrorCode::Internal,
        }
    }
}

impl From<rusqlite::Error> for EngineError {
    fn from(e: rusqlite::Error) -> Self {
        EngineError::Internal(e.into())
    }
}

impl From<serde_json::Error> for EngineError {
    fn from(e: serde_json::Error) -> Self {
        EngineError::Internal(e.into())
    }
}
