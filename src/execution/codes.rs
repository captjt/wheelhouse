//! Outcome, reason and error codes.

use serde::{Deserialize, Serialize};

use super::ids::{BindingId, DeliveryId, Revision, RunId};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Outcome {
    Completed,  // the role's required result was admitted (Review, Build roles: M4)
    Exited,     // the agent ended and the role requires no result (interactive)
    Failed,     // ended with a failure the worker proved (exit code, failed prepare after create)
    Canceled,   // stopped on request, with stop proof
    NotStarted, // provably never activated: declined, expired, prepare failed, not created
    Lost,       // positively gone with no terminal evidence (complete coverage, no process)
    Superseded, // replaced by an operator or policy while unknown or quarantined
}

impl Outcome {
    pub const ALL: [Outcome; 7] = [Outcome::Completed, Outcome::Exited, Outcome::Failed, Outcome::Canceled, Outcome::NotStarted, Outcome::Lost, Outcome::Superseded];
}

/// Why. Shown to people and kept on the record; never decides anything alone.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReasonCode {
    // admission
    DocketMissing,
    DocketClosed,
    DocketHeld,
    DocketNotWritable,
    SharedDocket,
    RoleBusy,
    // placement and queueing
    Pinned,
    PinnedWorkerOffline,
    PinnedWorkerDraining,
    NoEligibleWorker,
    NoCapacity,
    ProviderQueued,
    MissingTool,
    MissingAgent,
    UnsupportedMode,
    FolderHere,
    OnlyWorker,
    // offer and preparation
    OfferExpired,
    Declined,
    NewBoot,
    PrepareFailed,
    RevisionUnavailable,
    WorkspaceLocked,
    DiskLow,
    // start
    NotCreated,
    CreateUnknown,
    DuplicateWrapper,
    ActivationRefused,
    ActivationExpired,
    WrapperTimeout,
    ExecFailed,
    // running and waiting
    PermissionPrompt,
    Question,
    SignIn,
    Paused,
    Woken,
    // ending
    AgentExited,
    PaneClosed,
    ResultAdmitted,
    CanceledByOwner,
    CanceledByController,
    SupersededByRun,
    WorkerRevoked,
    Lost,
    // observation
    CoveragePartial,
    CoverageFailed,
    Unreachable,
    GapInStream,
    StreamConflict,
    IdentityConflict,
    LateResult,
    Unreconciled,
    // What a runtime or a worker observed: exits, sessions, panes, wrappers, restarts
    ObservedExit,
    NewSession,
    Left,
    JoinedElsewhere,
    WrapperGone,
    PenAway,
    RuntimeRestarted,
    // Admission and contention
    NotAdmitted,
    Contended,
    // What `step()` refuses with, and a stall
    NoEdge,
    AmbiguousEdge,
    Stalled,
    // M3: eligibility and placement
    WorkerDraining,
    WorkerQuarantined,
    WorkerUnreachable,
    NotInPool,
    GrantRole,
    GrantProject,
    MissingFeature,
    OsMismatch,
    RuntimeUnavailable,
    NoSource,
    InteractiveReserve,
    PreparingFull,
    PermitExhausted,
    FairShare,
    ProjectCap,
    Withdrawn,
    DeclinedHere,
    // M3: why a candidate won
    RepoCached,
    Origin,
    MostFree,
    HoldsLineage,
    // M3: the event store; `BelowFloor`, not "stale epoch"
    BelowFloor,
    // M4: results, workspaces and effects
    ResultMissing,
    ResultConflict,
    CheckpointIncomplete,
    CheckpointMismatch,
    LineageBusy,
    BundleFailed,
    InvalidInput,
    HeadMoved,
    DraftChanged,
    NewerVersion,
    StoodDown,
    BranchMoved,
    PrClosed,
    BundleBad,
    ParentFailed,
    ProviderRefused,
    LookupNeeded,
    PublisherRestarted,
    Restored,
    Resolved,
    Finished,
    Retried,
    // A provider's sandbox that never registered within `execution.sandbox_start_after`.
    SandboxStartTimeout,
    // S-180: docket cost cap or per-docket sandbox cap reached.
    BudgetExceeded,
    #[serde(other)]
    Other,
}

/// API and wire errors: a stable code, its HTTP status and retry disposition.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ErrorCode {
    Malformed,          // 400 never        bad JSON, duplicate field, bad ID
    UnsupportedVersion, // 400 never
    UnsupportedFeature, // 422 never        a `requires` entry this server doesn't know
    InvalidSpec,        // 422 never        normalization refused a field
    Unauthenticated,    // 401 never
    Forbidden,          // 403 never        or 404 not_found where existence is private
    NotFound,           // 404 never
    RequestConflict,    // 409 never        same request_id, different digest
    DocketClosed,       // 409 after_change
    DocketHeld,         // 409 after_change
    DocketNotWritable,  // 409 after_change pen away, read-only copy
    RoleBusy,           // 409 after_change a live run holds the role instance
    StaleRevision,      // 409 after_change expected_revision or attempt doesn't match
    AlreadyEnded,       // 409 never
    BindingManaged,     // 409 never        wh join from a pane another run holds
    DuplicateWrapper,   // 409 never        a second wrapper for one launch gets nothing
    DuplicateWorker,    // 409 never        two machines register as one worker
    LabelTaken,         // 409 after_change a live worker or provider has that label
    Gone,               // 410 never        a void launch, a token already claimed
    CursorExpired,      // 410 never        take a fresh snapshot
    AdmissionPressure,  // 429 later        retry_after_ms set
    Unavailable,        // 503 later
    OutcomeUnknown,     // 502 same_request the runtime may have acted: replay the request id
    RuntimeEnrolled,    // 409 never        a basic `rex:` start on an enrolled worker's Rex
    InvalidState,       // 409 after_change the run's state doesn't take that command
    BudgetExceeded,     // 409 after_change docket spend or sandbox cap exceeded
}

impl ErrorCode {
    pub const ALL: [ErrorCode; 26] = [
        ErrorCode::Malformed,
        ErrorCode::UnsupportedVersion,
        ErrorCode::UnsupportedFeature,
        ErrorCode::InvalidSpec,
        ErrorCode::Unauthenticated,
        ErrorCode::Forbidden,
        ErrorCode::NotFound,
        ErrorCode::RequestConflict,
        ErrorCode::DocketClosed,
        ErrorCode::DocketHeld,
        ErrorCode::DocketNotWritable,
        ErrorCode::RoleBusy,
        ErrorCode::StaleRevision,
        ErrorCode::AlreadyEnded,
        ErrorCode::BindingManaged,
        ErrorCode::DuplicateWrapper,
        ErrorCode::DuplicateWorker,
        ErrorCode::LabelTaken,
        ErrorCode::Gone,
        ErrorCode::CursorExpired,
        ErrorCode::AdmissionPressure,
        ErrorCode::Unavailable,
        ErrorCode::OutcomeUnknown,
        ErrorCode::RuntimeEnrolled,
        ErrorCode::InvalidState,
        ErrorCode::BudgetExceeded,
    ];

    /// The HTTP status this code answers with.
    pub fn status(self) -> u16 {
        use ErrorCode::*;
        match self {
            Malformed | UnsupportedVersion => 400,
            UnsupportedFeature | InvalidSpec => 422,
            Unauthenticated => 401,
            Forbidden => 403,
            NotFound => 404,
            RequestConflict | DocketClosed | DocketHeld | DocketNotWritable | RoleBusy | StaleRevision | AlreadyEnded | BindingManaged | DuplicateWrapper | DuplicateWorker
            | LabelTaken | RuntimeEnrolled | InvalidState | BudgetExceeded => 409,
            Gone | CursorExpired => 410,
            AdmissionPressure => 429,
            Unavailable => 503,
            OutcomeUnknown => 502,
        }
    }

    /// Whether, and when, the same call may be tried again.
    pub fn retry(self) -> Retry {
        use ErrorCode::*;
        match self {
            DocketClosed | DocketHeld | DocketNotWritable | RoleBusy | StaleRevision | LabelTaken | InvalidState | BudgetExceeded => Retry::AfterChange,
            AdmissionPressure | Unavailable => Retry::Later,
            OutcomeUnknown => Retry::SameRequest,
            Malformed | UnsupportedVersion | UnsupportedFeature | InvalidSpec | Unauthenticated | Forbidden | NotFound | RequestConflict | AlreadyEnded | BindingManaged
            | DuplicateWrapper | DuplicateWorker | Gone | CursorExpired | RuntimeEnrolled => Retry::Never,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Retry {
    Never,
    AfterChange,
    Later,
    SameRequest,
}

/// Every /api/v1 and /worker/v1 error body: {"error": ApiError}.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ApiError {
    pub code: ErrorCode,
    pub message: String, // display-safe, one or two sentences
    pub retry: Retry,
    pub correlation: String, // 8 hex: grep the hub log for it
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub revision: Option<Revision>, // the current revision, on stale_revision
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub run: Option<RunId>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub docket: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub retry_after_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub delivery: Option<DeliveryId>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub binding: Option<BindingId>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_unknown_reason_is_other_but_an_unknown_outcome_fails() {
        assert_eq!(serde_json::from_str::<ReasonCode>("\"from_the_future\"").unwrap(), ReasonCode::Other);
        assert_eq!(serde_json::from_str::<ReasonCode>("\"stalled\"").unwrap(), ReasonCode::Stalled);
        assert_eq!(serde_json::from_str::<ReasonCode>("\"no_edge\"").unwrap(), ReasonCode::NoEdge);
        assert_eq!(serde_json::from_str::<ReasonCode>("\"ambiguous_edge\"").unwrap(), ReasonCode::AmbiguousEdge);
        assert!(serde_json::from_str::<Outcome>("\"from_the_future\"").is_err());
        assert!(serde_json::from_str::<ErrorCode>("\"from_the_future\"").is_err());
    }

    #[test]
    fn error_codes_carry_section_3_5s_status_and_retry() {
        let cases = [
            ("malformed", 400, Retry::Never),
            ("unsupported_version", 400, Retry::Never),
            ("unsupported_feature", 422, Retry::Never),
            ("invalid_spec", 422, Retry::Never),
            ("unauthenticated", 401, Retry::Never),
            ("forbidden", 403, Retry::Never),
            ("not_found", 404, Retry::Never),
            ("request_conflict", 409, Retry::Never),
            ("docket_closed", 409, Retry::AfterChange),
            ("docket_held", 409, Retry::AfterChange),
            ("docket_not_writable", 409, Retry::AfterChange),
            ("role_busy", 409, Retry::AfterChange),
            ("stale_revision", 409, Retry::AfterChange),
            ("already_ended", 409, Retry::Never),
            ("binding_managed", 409, Retry::Never),
            ("duplicate_wrapper", 409, Retry::Never),
            ("duplicate_worker", 409, Retry::Never),
            ("label_taken", 409, Retry::AfterChange),
            ("gone", 410, Retry::Never),
            ("cursor_expired", 410, Retry::Never),
            ("admission_pressure", 429, Retry::Later),
            ("unavailable", 503, Retry::Later),
            ("outcome_unknown", 502, Retry::SameRequest),
            ("runtime_enrolled", 409, Retry::Never),
            ("invalid_state", 409, Retry::AfterChange),
            ("budget_exceeded", 409, Retry::AfterChange),
        ];
        assert_eq!(cases.len(), ErrorCode::ALL.len());
        for (i, (name, status, retry)) in cases.into_iter().enumerate() {
            let code: ErrorCode = serde_json::from_str(&format!("\"{name}\"")).unwrap();
            assert_eq!(code, ErrorCode::ALL[i], "{name}");
            assert_eq!((code.status(), code.retry()), (status, retry), "{name}");
        }
    }
}
