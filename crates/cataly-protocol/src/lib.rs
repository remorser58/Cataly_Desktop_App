//! Private, ordered desktop/host IPC. One outstanding call per connection.
//! An invalid frame ends the connection; a lost reply never triggers a retry.

#[cfg(unix)]
mod connection;
#[cfg(unix)]
pub use connection::{Capabilities, Connection, HostRole, OPENING_LIMIT, accept};
#[cfg(unix)]
mod deadline;
#[cfg(unix)]
pub use deadline::Deadline;
mod evidence;
pub use evidence::{ApplyResult, ApplyStep, RecordDetail, RecordEvidence};
#[cfg(any(target_os = "linux", target_os = "macos"))]
mod launch;
#[cfg(all(target_os = "macos", feature = "macos-probe"))]
pub use launch::trusted_executable;
#[cfg(any(target_os = "linux", target_os = "macos"))]
pub use launch::{HostLaunch, SpawnedHost};
mod hub;
pub use hub::{
    HubArea, HubLatency, HubReport, HubStats, HubSummary, JobSummary, WorkSummary, WorkerSummary,
};

use serde::{Deserialize, Serialize, de::DeserializeOwned};
use std::io::{self, ErrorKind, Read, Write};

pub const MAX_ENTRIES: usize = 256;
pub const MAX_TEXT: usize = 128 * 1024;
pub const MAX_REVIEW_FILES: usize = 16;
pub const MAX_DRAFT_FILES: u32 = 4;
/// One decision window per request. Only the host can grant permission;
/// consumers use the same interval for display and transport timeouts.
pub const APPROVAL_WINDOW: std::time::Duration = std::time::Duration::from_secs(30);
pub const MAX_CHECK_ARGS: usize = 128;
pub const MAX_CHECK_INPUT: usize = 16 * 1024;
// Compact JSON can double in size when quoted inside CheckOffer. Keep room
// for the digest, session, decision phrase and frame even in that case.
pub const MAX_CHECK_MANIFEST: usize = 64 * 1024;
// v2: a preview header is followed by a separately bounded raw UTF-8 page.
// No duplicate escaped body, and never interpret a v1 response as a page.
pub const VERSION: u16 = 2;
pub const MAX_REQUEST: usize = 32 * 1024;
pub const MAX_REPLY: usize = 192 * 1024;

#[derive(Serialize, Deserialize, Debug)]
#[serde(deny_unknown_fields)]
pub enum Request {
    /// The initial window is 0. Other identifiers are server-issued, never reused.
    OpenWindow,
    CloseWindow {
        window: u64,
    },
    InWindow {
        window: u64,
        request: Box<Request>,
    },
    OpenTranscript {
        path: String,
        leaf: Option<String>,
    },
    OpenExcerpts {
        path: String,
        leaf: Option<String>,
    },
    ListBranches {
        path: String,
    },
    BranchPage {
        catalog: u64,
        first: u32,
    },
    OpenBranch {
        catalog: u64,
        leaf: String,
        digest: [u8; 32],
    },
    OpenBranchExcerpts {
        catalog: u64,
        leaf: String,
        digest: [u8; 32],
    },
    Pieces {
        document: u64,
        first: u32,
    },
    CloseBranches {
        catalog: u64,
    },
    CloseTranscript {
        document: u64,
    },
    Text {
        source: TextSource,
        query: TextQuery,
    },
    PendingRecords,
    Recovery,
    /// Only on a dedicated recovery connection. Never reads a path from the client.
    RecordDetail {
        session: String,
        kind: RecordKind,
    },
    /// Read a saved public status export, never a live hub.
    HubSnapshot {
        area: HubArea,
        path: String,
    },
    Resources,
    /// Read-only admission snapshot, not a reservation.
    Memory,
    /// Local configuration and holds only; never probe the provider.
    ProviderStatus,
    TurnUsage {
        session: String,
        version: u64,
    },
    /// Explicit allocation ceiling, not a reservation or launch permission.
    SetCapacity {
        jobs: u32,
    },
    OfferChat {
        previous: Option<String>,
        message: String,
    },
    /// A single answer with explicit retention of the original OMP file.
    OfferSavedChat {
        message: String,
    },
    /// Approves only the turn. Writing draft.txt needs a separate decision.
    OfferDraft {
        message: String,
    },
    /// Approves one turn, not any of its individually reviewed scratch writes.
    OfferDraftSet {
        count: u32,
        instruction: String,
    },
    DraftStatus {
        session: String,
    },
    DecideDraft {
        session: String,
        call: String,
        sha256: [u8; 32],
        input: String,
    },
    /// A set approval must echo the reviewed part as well as the call and digest.
    DecideDraftPart {
        session: String,
        call: String,
        sha256: [u8; 32],
        input: String,
        part: DraftPart,
    },
    PrepareResume {
        session: String,
        message: String,
    },
    OfferResume {
        revision: u64,
        sha256: [u8; 32],
    },
    PrepareContext {
        source: ContextSource,
        instruction: String,
    },
    OfferContext {
        revision: u64,
        sha256: [u8; 32],
    },
    EndChat {
        conversation: String,
    },
    Revoke,
    Open {
        path: String,
    },
    List {
        dir: String,
    },
    /// Start with null, then pass the preceding page's token in the same window.
    DirectoryPage {
        dir: String,
        #[serde(deserialize_with = "Option::deserialize")]
        cursor: Option<u64>,
    },
    CloseDirectory {
        cursor: u64,
    },
    Preview {
        path: String,
    },
    Page {
        cursor: u64,
        forward: bool,
    },
    Baseline {
        paths: Vec<String>,
    },
    Compare {
        baseline: u64,
    },
    ReadReview {
        revision: u64,
        index: u32,
        side: ReviewSide,
    },
    ReleaseReview {
        baseline: u64,
    },
    PrepareEdit {
        paths: Vec<String>,
        instruction: String,
    },
    /// Preview one confirmed scratch write against a user-selected existing file.
    /// This does not grant permission to write the project.
    StageDraft {
        session: String,
        version: u64,
        path: String,
    },
    /// Bind each verified scratch file to the target at the same index.
    StageDraftSet {
        session: String,
        version: u64,
        paths: Vec<String>,
    },
    ReadEdits {
        session: String,
    },
    OfferApply {
        session: String,
        sha256: [u8; 32],
        indices: Vec<u32>,
    },
    DecideApply {
        session: String,
        input: String,
    },
    PrepareReview {
        revision: u64,
        indices: Vec<u32>,
        instruction: String,
    },
    VerifyReview {
        revision: u64,
        sha256: [u8; 32],
    },
    OfferTurn {
        revision: u64,
        sha256: [u8; 32],
    },
    DecideTurn {
        session: String,
        input: String,
    },
    WatchTurns,
    /// Only on a fresh inherited standby descriptor; never restores grants.
    ResumeTurns,
    DetachTurns {
        sessions: Vec<String>,
    },
    RecoverReview {
        path: String,
    },
    /// Explicitly open the whole verified conversation, including approved
    /// inputs. Files only. The receipt determines the tip; no leaf override.
    OpenReviewTranscript {
        path: String,
    },
    /// Same receipt checks, but expose gaps instead of requiring all text.
    OpenReviewExcerpts {
        path: String,
    },
    ReadTurn {
        session: String,
        version: u64,
        offset: u64,
    },
    /// Bind this window's selection to the current end, not future deltas.
    PinTurn {
        session: String,
        version: u64,
        partial_copy: bool,
    },
    StopTurn {
        session: String,
    },
    ForgetTurn {
        session: String,
        version: u64,
    },
    OfferCheck {
        tool: String,
        paths: Vec<String>,
        args: Vec<String>,
    },
    OfferSuggestedCheck {
        session: String,
        version: u64,
        tool: String,
        paths: Vec<String>,
        args: Vec<String>,
    },
    /// Check the proposed bytes at these increasing, zero-based preview indices.
    /// `tool` must be the canonical absolute executable path.
    /// The reply names a fresh check, not the parent edit session.
    OfferEditCheck {
        session: String,
        sha256: [u8; 32],
        indices: Vec<u32>,
        paths: Vec<String>,
        tool: String,
        args: Vec<String>,
    },
    DecideCheck {
        session: String,
        input: String,
        sha256: [u8; 32],
    },
    WatchCheck {
        session: String,
    },
    StopCheck {
        session: String,
    },
    ReadCheck {
        session: String,
        offset: u64,
    },
    ForgetCheck {
        session: String,
    },
    Check,
    PrepareCancel,
    Decide {
        input: String,
    },
    OpenSession,
    Sessions,
    /// Arm one hint on the dedicated socket before returning a fresh snapshot.
    /// Consume that hint before arming again. `Sessions` never changes the arm.
    WatchSessions,
    RefreshSession {
        id: String,
    },
    CloseSession {
        id: String,
    },
    /// Remove only the terminal snapshot that the client has observed.
    AcknowledgeSession(SessionInfo),
}

#[derive(Serialize, Deserialize, Debug)]
#[serde(deny_unknown_fields)]
pub struct Entry {
    pub name: String,
    pub directory: bool,
}

#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct DraftPart {
    /// Zero-based scratch file index, not the order of arrival of tool calls.
    pub index: u32,
    pub count: u32,
}

#[derive(Serialize, Deserialize, Debug)]
#[serde(deny_unknown_fields)]
pub enum Reply {
    Recovery(Vec<RecoveryRecord>),
    RecordDetail(RecordDetail),
    HubSnapshot(HubReport),
    Window {
        window: u64,
    },
    WindowClosed {
        window: u64,
    },
    Transcript {
        document: u64,
        session: String,
        leaf: String,
        digest: [u8; 32],
        bytes: u64,
        blocks: u32,
    },
    Excerpts {
        document: u64,
        session: String,
        leaf: String,
        digest: [u8; 32],
        coverage: Coverage,
        pieces: u32,
        gaps: u32,
        bytes: u64,
    },
    Pieces {
        document: u64,
        first: u32,
        total: u32,
        entries: Vec<PieceInfo>,
    },
    Branches {
        catalog: u64,
        session: String,
        digest: [u8; 32],
        first: u32,
        total: u32,
        entries: Vec<BranchTip>,
    },
    Located {
        index: u32,
        block: TextBlock,
    },
    /// A contiguous slice of a pinned transcript. The first and last blocks
    /// retain their full document ranges even if the visible text clips them.
    Viewport {
        document: u64,
        cursor: u64,
        offset: u64,
        total: u64,
        first: u32,
        blocks: Vec<TextBlock>,
        #[serde(skip)]
        text: String,
    },
    TextMatch {
        range: Option<(u64, u64)>,
    },
    /// Original UTF-8 byte coordinates, with an exclusive end. No body follows.
    TextRange {
        from: u64,
        to: u64,
    },
    Blocks {
        entries: Vec<TextBlock>,
    },
    PendingRecords {
        sessions: Vec<String>,
    },
    Resources {
        jobs: u32,
        occupied: u32,
        conversations: u32,
        reserved: u64,
        body_limit: u64,
        control: u64,
        revoked: bool,
    },
    Memory {
        available: Option<u64>,
        starting: u32,
        watching: bool,
        level: MemoryLevel,
        can_launch: bool,
        can_continue: bool,
    },
    ProviderStatus {
        port: u16,
        model: String,
        // Missing status is not evidence of an unblocked provider.
        #[serde(deserialize_with = "Option::deserialize")]
        hold: Option<ProviderHold>,
    },
    TurnPin {
        pin: u64,
        session: String,
        version: u64,
        bytes: u64,
        content: TurnContent,
    },
    TurnUsage {
        session: String,
        version: u64,
        /// Size at the one-shot relay boundary; not proof of delivery.
        attempted_body_bytes: Option<u64>,
        tokens: Option<TokenUsage>,
    },
    Capacity {
        jobs: u32,
    },
    ChatOffer {
        conversation: String,
        session: String,
        phrase: String,
        destination: String,
        sha256: [u8; 32],
    },
    DraftApproval {
        session: String,
        call: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        part: Option<DraftPart>,
        phrase: String,
        sha256: [u8; 32],
        bytes: u64,
        #[serde(skip)]
        text: String,
    },
    ChatClosed {
        conversation: String,
    },
    Revoked,
    Listing {
        root: String,
        dir: String,
        entries: Vec<Entry>,
        partial: bool,
    },
    /// Sorted within this page only. `skipped` is sticky across the stream;
    /// only `next: null` ends it, even when an entire page was skipped.
    DirectoryPage {
        root: String,
        dir: String,
        entries: Vec<Entry>,
        #[serde(deserialize_with = "Option::deserialize")]
        next: Option<u64>,
        skipped: bool,
    },
    Preview {
        path: String,
        offset: u64,
        total: u64,
        cursor: u64,
        #[serde(skip)]
        text: String,
    },
    Review {
        baseline: u64,
        revision: u64,
        files: Vec<ReviewFile>,
    },
    Released,
    ReviewBundle {
        revision: u64,
        bytes: u64,
        sha256: [u8; 32],
        #[serde(skip)]
        text: String,
    },
    EditPreview {
        session: String,
        root: String,
        paths: Vec<String>,
        sha256: [u8; 32],
        bytes: u64,
        #[serde(skip)]
        text: String,
    },
    ApplyOffer {
        session: String,
        phrase: String,
        indices: Vec<u32>,
        sha256: [u8; 32],
    },
    ApplyReport {
        session: String,
        files: Vec<ApplyFile>,
        storage_failed: bool,
    },
    TurnOffer {
        session: String,
        phrase: String,
        destination: String,
        revision: u64,
        sha256: [u8; 32],
    },
    Turn(TurnInfo),
    Turns(Vec<TurnInfo>),
    CheckOffer {
        session: String,
        phrase: String,
        sha256: [u8; 32],
        manifest: String,
    },
    CheckStatus(CheckInfo),
    Detached,
    Verified,
    Checked,
    Session(SessionInfo),
    Sessions(Vec<SessionInfo>),
    Acknowledged {
        id: String,
    },
    Confirm {
        session: String,
        phrase: String,
    },
    Cancelled,
    Incomplete {
        outcome: CommandOutcome,
        storage_failed: bool,
        cleanup_failed: bool,
    },
    Error(Fault),
}

#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReviewSide {
    Before,
    After,
    Diff,
}

#[derive(Serialize, Deserialize, Debug)]
#[serde(deny_unknown_fields)]
pub struct ReviewFile {
    pub path: String,
    pub before: Result<u64, Fault>,
    pub after: Option<Result<u64, Fault>>,
    /// Absent unless both versions were read in full.
    pub changed: Option<bool>,
}

#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Eq)]
pub enum SessionPhase {
    Opening,
    Ready,
    Checking,
    Closing,
    Closed,
    Lost,
}

#[derive(Serialize, Deserialize, Debug, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct SessionInfo {
    pub id: String,
    pub phase: SessionPhase,
    /// Number of matched, validated state replies in this generation.
    pub revision: u64,
    /// First failure, independent of whether cleanup could be confirmed.
    pub cause: Option<Fault>,
    pub cleanup_failed: bool,
}

impl SessionInfo {
    fn valid(&self) -> bool {
        if !check_session(&self.id) {
            return false;
        }
        let clean = self.cause.is_none() && !self.cleanup_failed;
        match self.phase {
            SessionPhase::Opening => self.revision == 0 && clean,
            SessionPhase::Ready | SessionPhase::Checking => self.revision != 0 && clean,
            // Closing can interrupt startup before the first confirmation.
            SessionPhase::Closing | SessionPhase::Closed => clean,
            SessionPhase::Lost => match self.cause {
                Some(Fault::Cleanup) => self.cleanup_failed,
                Some(Fault::MemoryUnknown | Fault::MemoryPressure) => {
                    self.revision == 0 && !self.cleanup_failed
                }
                // Cleanup failure preserves any earlier owner fault.
                Some(
                    Fault::Missing
                    | Fault::Unavailable
                    | Fault::Isolation
                    | Fault::Deadline
                    | Fault::Protocol
                    | Fault::Storage
                    | Fault::Exited
                    | Fault::Denied,
                ) => true,
                _ => false,
            },
        }
    }
}

#[derive(Serialize, Deserialize, Debug)]
#[serde(deny_unknown_fields)]
pub struct ApplyFile {
    pub path: String,
    pub status: ApplyStatus,
}

#[derive(Serialize, Deserialize, Debug, PartialEq, Eq)]
pub enum ApplyStatus {
    Applied,
    Failed(Fault),
    NotApplied,
    Uncertain { backup: String },
}

#[derive(Serialize, Deserialize, Debug)]
#[serde(deny_unknown_fields)]
pub enum ContextSource {
    Delegate {
        session: String,
        version: u64,
    },
    Branch {
        path: String,
        leaf: String,
        digest: [u8; 32],
    },
    Check {
        session: String,
    },
}

#[derive(Serialize, Deserialize, Debug)]
#[serde(deny_unknown_fields)]
pub enum TextSource {
    Transcript { document: u64 },
    Piece { document: u64, index: u32 },
    Turn { session: String, version: u64 },
    TurnPin { pin: u64, bytes: u64 },
}

#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub enum TurnContent {
    Draft,
    Confirmed,
    MissingTail { from: u64 },
    Unconfirmed,
}

#[derive(Serialize, Deserialize, Debug)]
#[serde(deny_unknown_fields)]
pub enum TextQuery {
    Page {
        from: u64,
    },
    PreviousPage {
        before: u64,
    },
    Copy {
        from: u64,
        to: u64,
    },
    /// Resolve a native selection on an unmodified UTF-8 page, not rendered text.
    /// `offset` and `bytes` delimit that page; the other two fields count UTF-16 units.
    Utf16Range {
        offset: u64,
        bytes: u32,
        location: u32,
        length: u32,
    },
    Find {
        from: u64,
        query: String,
    },
    FindPrevious {
        before: u64,
        query: String,
    },
    Blocks {
        first: u32,
    },
    Locate {
        at: u64,
    },
    /// Forward from the UTF-8 scalar containing `at` (strictly before EOF).
    /// Only for a pinned transcript, not a live turn or a partial excerpt.
    Viewport {
        at: u64,
    },
    /// Backward to an exclusive UTF-8 boundary, without rounding `before`.
    PreviousViewport {
        before: u64,
    },
}

#[derive(Serialize, Deserialize, Debug, Clone)]
#[serde(deny_unknown_fields)]
pub struct TextBlock {
    pub id: String,
    pub user: bool,
    pub start: u64,
    pub end: u64,
}

#[derive(Serialize, Deserialize, Debug, Clone)]
#[serde(deny_unknown_fields)]
pub struct BranchTip {
    pub leaf: String,
    /// Entries on the path, including the tip.
    pub depth: u32,
    /// Message entries, not a guarantee that the path is readable.
    pub messages: u32,
}

#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Eq)]
pub enum Coverage {
    TextOnly,
    Partial,
    Unknown,
}

#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Eq)]
pub enum PieceKind {
    User,
    Assistant,
    Thinking,
    Tool,
    Media,
    Truncated,
    Unknown,
}

impl PieceKind {
    pub fn visible(self) -> bool {
        matches!(self, Self::User | Self::Assistant)
    }
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct PieceInfo {
    /// Multiple parts of one entry share this id; only the piece index addresses text.
    pub id: String,
    pub kind: PieceKind,
    pub bytes: u64,
}

pub fn valid_entry_id(id: &str) -> bool {
    id.len() == 8 && id.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

pub fn valid_transcript_session(session: &str) -> bool {
    (1..=128).contains(&session.len())
        && session
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
}

pub fn valid_tool_call(id: &str) -> bool {
    valid_transcript_session(id)
}

fn draft_set_names(count: u32) -> Option<&'static [&'static str]> {
    const NAMES: [&str; MAX_DRAFT_FILES as usize] =
        ["draft-1.txt", "draft-2.txt", "draft-3.txt", "draft-4.txt"];
    if count < 2 {
        return None;
    }
    NAMES.get(..count as usize)
}

/// The only scratch name for this zero-based index and turn kind.
pub fn draft_name(count: u32, index: u32) -> Option<&'static str> {
    if count == 1 {
        return (index == 0).then_some("draft.txt");
    }
    draft_set_names(count)?.get(index as usize).copied()
}

/// Exact bytes reviewed and sent for a set. Project targets are selected separately.
pub fn draft_set_prompt(count: u32, instruction: &str) -> Option<String> {
    const INTRO: &str = "In one response, call the write tool exactly once per scratch file, in order. Write complete, nonempty text. Use no other tools or paths:";
    const TASK: &str = "\n\nTask:\n";
    let names = draft_set_names(count)?;
    let bytes = INTRO.len()
        + names.iter().map(|name| 1 + name.len()).sum::<usize>()
        + TASK.len()
        + instruction.len();
    if bytes > 4096 {
        return None;
    }
    let start = instruction.trim_start();
    if start.is_empty() || start.starts_with(['/', '!']) || instruction.contains('\0') {
        return None;
    }
    let mut prompt = String::with_capacity(bytes);
    prompt.push_str(INTRO);
    for name in names {
        prompt.push('\n');
        prompt.push_str(name);
    }
    prompt.push_str(TASK);
    prompt.push_str(instruction);
    Some(prompt)
}

/// A startup snapshot is neither an attachment nor a grant. In particular
/// there is no path, raw output, tool argument or resume capability here.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct RecoveryRecord {
    pub session: String,
    pub kind: RecordKind,
    pub state: RecordState,
    pub archived: bool,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
pub enum RecordKind {
    Review,
    Apply,
    Check,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
pub enum RecordState {
    Pending,
    Busy,
    Confirmed,
    ConfirmedStorageFailed,
    NotSent,
    StorageFailed,
    CleanupFailed,
    Unknown,
    Rejected,
    Failed,
    Applied,
    Exited(i32),
}

impl RecordState {
    pub fn unresolved(self) -> bool {
        matches!(
            self,
            Self::Pending
                | Self::Busy
                | Self::StorageFailed
                | Self::ConfirmedStorageFailed
                | Self::CleanupFailed
                | Self::Unknown
        )
    }
}

impl RecoveryRecord {
    fn valid(&self) -> bool {
        use RecordKind::*;
        use RecordState::*;
        check_session(&self.session)
            && (!self.archived || (self.kind == Review && self.state == Confirmed))
            && matches!(
                (self.kind, self.state),
                (_, Pending | Busy | Unknown)
                    | (
                        Review,
                        Confirmed
                            | ConfirmedStorageFailed
                            | NotSent
                            | StorageFailed
                            | CleanupFailed
                    )
                    | (Apply, Applied | Rejected | Failed)
                    | (Check, Exited(_))
            )
    }
}

pub const MAX_JOBS: usize = 32;
/// Admission preference for this platform. Keep the common v2 decode
/// ceiling independent of the macOS diagnostic calibration.
pub const SESSION_CAPACITY: usize = if cfg!(target_os = "macos") {
    TURN_LIMIT
} else {
    MAX_JOBS
};
pub const MAX_RELAY_BODY: usize = 1 << 20;

#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProviderHold {
    /// The receipt inventory or a provider failure left permission unresolved.
    Unresolved,
    Authentication,
    Payment,
    RateLimit,
}

pub fn valid_provider_endpoint(port: u16, model: &str) -> bool {
    port >= 1024
        && (1..=96).contains(&model.len())
        && model.as_bytes()[0].is_ascii_alphanumeric()
        && !model.contains("..")
        && model
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'_' | b':'))
}

#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Eq)]
pub enum MemoryLevel {
    Normal,
    Reclaim,
    Limited,
    Critical,
    Unknown,
}

/// Only disjoint counters from a completed assistant message. Never a bill.
#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct TokenUsage {
    pub input: u64,
    pub output: u64,
    pub cache_read: u64,
    pub cache_write: u64,
}

impl TokenUsage {
    pub fn total(self) -> Option<u64> {
        self.input
            .checked_add(self.cache_read)?
            .checked_add(self.cache_write)?
            .checked_add(self.output)
    }

    pub fn cache_basis_points(self) -> Option<u16> {
        let input = self.total()? - self.output;
        (input != 0).then(|| (u128::from(self.cache_read) * 10_000 / u128::from(input)) as u16)
    }
}
/// Bound the complete WatchTurns frame before accepting work. Host paths
/// reject control characters, so quotes and backslashes at most double their
/// encoded size. Leave space for envelope and all non-path fields.
pub const WATCH_ROOT_BYTES: usize = (MAX_REPLY - 512 * (MAX_JOBS + 1)) / 2;
pub const MAX_WINDOWS: usize = 8;
pub const MAX_DOCUMENT: u64 = 8 << 20;
pub const MAX_BRANCH_NODES: usize = 65_536;
pub const MAX_BLOCKS: u32 = 16_384;
pub const BLOCK_PAGE: usize = 128;
pub const TURN_LIMIT: usize = 4;
pub const TURN_PAGE: usize = 16 * 1024;

#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Eq)]
pub enum TurnPhase {
    Starting,
    Sending,
    Responding,
    Stopping,
    Finished,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct TurnInfo {
    pub editable: bool,
    pub session: String,
    pub root: String,
    pub version: u64,
    pub phase: TurnPhase,
    pub started: bool,
    pub success: bool,
    pub bytes: u64,
    pub cause: Option<Fault>,
    pub storage_failed: bool,
}

/// A response is not evidence of a file write or of durable text storage.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TurnOutcome {
    Pending,
    NotSent,
    ResponseConfirmed,
    Unknown,
}

impl TurnInfo {
    pub fn outcome(&self) -> TurnOutcome {
        if self.phase != TurnPhase::Finished {
            TurnOutcome::Pending
        } else if !self.started {
            TurnOutcome::NotSent
        } else if self.success {
            TurnOutcome::ResponseConfirmed
        } else {
            TurnOutcome::Unknown
        }
    }

    fn valid(&self) -> bool {
        self.session.len() == 36
            && !self.root.is_empty()
            && self.version != 0
            && self.bytes <= MAX_TEXT as u64
            && (self.started || self.bytes == 0)
            && (!self.success
                || (self.started
                    && self.bytes > 0
                    && self.phase == TurnPhase::Finished
                    && self.cause.is_none()))
            && (self.phase == TurnPhase::Finished || self.cause.is_none())
    }
}

#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Eq)]
pub enum CheckPhase {
    Queued,
    Running,
    Stopping,
    Finished,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct CheckInfo {
    pub session: String,
    pub phase: CheckPhase,
    pub started: bool,
    /// Only a witnessed process exit, never inferred from a stop request.
    pub exit: Option<i32>,
    pub bytes: u64,
    pub cause: Option<Fault>,
    pub storage_failed: bool,
}

impl CheckInfo {
    fn valid(&self) -> bool {
        match self.phase {
            CheckPhase::Finished => match self.exit {
                Some(0..=255) => {
                    self.started && self.cause.is_none() && self.bytes <= MAX_TEXT as u64
                }
                None => self.cause.is_some() && self.bytes == 0,
                _ => false,
            },
            CheckPhase::Queued if self.started => false,
            CheckPhase::Running if !self.started => false,
            _ => {
                self.exit.is_none()
                    && self.cause.is_none()
                    && !self.storage_failed
                    && self.bytes == 0
            }
        }
    }
}

fn check_session(session: &str) -> bool {
    session.len() == 36
        && session.bytes().enumerate().all(|(i, b)| match i {
            8 | 13 | 18 | 23 => b == b'-',
            _ => b.is_ascii_hexdigit(),
        })
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct CheckFile {
    path: String,
    bytes: usize,
    sha256: [u8; 32],
}

// The last element is present only for proposed edits. Re-encoding also
// rejects an explicit null in place of the omitted element for copy checks.
#[derive(Serialize, Deserialize)]
struct CheckManifest(
    String,
    String,
    String,
    [u8; 32],
    Vec<String>,
    Vec<CheckFile>,
    String,
    #[serde(default, skip_serializing_if = "Option::is_none")] Option<(String, [u8; 32], Vec<u32>)>,
);

// Compare the compact serialization in place: the digest covers exactly what
// the user sees, without alternate escaping, duplicate keys or extra fields.
struct Expected<'a>(&'a [u8]);

impl Write for Expected<'_> {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.0 = self.0.strip_prefix(bytes).ok_or(ErrorKind::InvalidData)?;
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// Untrusted operands only. A model never selects the executable or grants permission.
#[derive(Debug, PartialEq, Eq)]
pub struct CheckSuggestion {
    pub paths: Vec<String>,
    pub args: Vec<String>,
}

impl CheckSuggestion {
    pub fn parse(text: &str) -> Option<Self> {
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Suggestion<'a> {
            action: &'a str,
            paths: Vec<String>,
            args: Vec<String>,
        }
        // Leave room for a quoted 4 KiB executable path and the frame.
        if text.len() > MAX_REQUEST - 9 * 1024 || !text.trim_start().starts_with('{') {
            return None;
        }
        let Suggestion {
            action,
            paths,
            args,
        } = serde_json::from_str(text).ok()?;
        (action == "check-copy" && valid_operands(&paths, &args)).then_some(Self { paths, args })
    }
}

fn valid_operands(paths: &[String], args: &[String]) -> bool {
    (1..=MAX_REVIEW_FILES).contains(&paths.len())
        && args.len() <= MAX_CHECK_ARGS
        && paths.iter().chain(args).map(String::len).sum::<usize>() <= MAX_CHECK_INPUT
        && !args.iter().any(|a| a.contains('\0'))
        && paths.iter().enumerate().all(|(i, path)| {
            !path.is_empty()
                && !path.starts_with('/')
                && !path.contains('\0')
                && !paths[..i].contains(path)
        })
}

fn valid_edit_path(path: &str) -> bool {
    !path.contains(char::is_control) && !path.split('/').any(|s| matches!(s, "" | "." | ".."))
}

fn check_manifest(
    request: &Request,
    session: &str,
    phrase: &str,
    manifest: &str,
    digest: &[u8; 32],
) -> bool {
    if !check_session(session)
        || manifest.len() > MAX_CHECK_MANIFEST
        || review_digest(manifest.as_bytes()) != *digest
    {
        return false;
    }
    let Ok(parsed) = serde_json::from_str::<CheckManifest>(manifest) else {
        return false;
    };
    let CheckManifest(format, root, executable, _, argv, files, record, edit) = &parsed;
    let (tool, paths, args) = match (request, edit) {
        (
            Request::OfferCheck { tool, paths, args }
            | Request::OfferSuggestedCheck {
                tool, paths, args, ..
            },
            None,
        ) if format == "check-copy-v1"
            && phrase.strip_prefix("CHECK-ONCE ").is_some_and(|code| {
                code.len() == 8 && code.bytes().all(|b| b.is_ascii_hexdigit())
            }) =>
        {
            (tool, paths, args)
        }
        (
            Request::OfferEditCheck {
                session: parent,
                sha256,
                indices,
                paths,
                tool,
                args,
            },
            Some((staged, preview, selected)),
        ) if format == "check-edit-v1"
            && phrase
                .strip_prefix("CHECK-EDIT-ONCE ")
                .is_some_and(valid_entry_id)
            && check_session(parent)
            && !session.eq_ignore_ascii_case(parent)
            && staged == parent
            && preview == sha256
            && selected == indices
            && indices.len() == paths.len()
            && indices.iter().all(|&i| (i as usize) < MAX_REVIEW_FILES)
            && indices.windows(2).all(|pair| pair[0] < pair[1])
            && paths.iter().all(|p| valid_edit_path(p))
            && executable == tool
            && executable.strip_prefix('/').is_some_and(valid_edit_path) =>
        {
            (tool, paths, args)
        }
        _ => return false,
    };
    let mut remaining = MAX_TEXT;
    let mut expected = Expected(manifest.as_bytes());
    tool.starts_with('/')
        && !tool.contains('\0')
        && valid_operands(paths, args)
        && [root, executable, record]
            .iter()
            .all(|s| s.starts_with('/') && !s.contains('\0'))
        && argv == args
        && files.len() == paths.len()
        && files.iter().zip(paths).all(|(file, path)| {
            if file.bytes > remaining {
                return false;
            }
            remaining -= file.bytes;
            file.path == *path
        })
        && serde_json::to_writer(&mut expected, &parsed).is_ok()
        && expected.0.is_empty()
}

// Evidence for the original command, independent of its cancellation ACK.
#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Eq)]
pub enum CommandOutcome {
    Unknown,
    Succeeded,
    Failed,
    Cancelled,
}

#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Eq)]
pub enum Fault {
    Capacity,
    MemoryPressure,
    MemoryUnknown,
    Busy,
    UnknownSession,
    Deadline,
    Protocol,
    Exited,
    InvalidPath,
    Denied,
    Unavailable,
    Unsupported,
    TooLarge,
    NotText,
    Changed,
    Missing,
    Isolation,
    NotSent,
    Cleanup,
    Storage,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Frame<T> {
    version: u16,
    id: u64,
    body: T,
}

fn send<T: Serialize>(out: &mut impl Write, id: u64, body: T, max: usize) -> io::Result<()> {
    out.write_all(&encode(id, body, max)?.ok_or(ErrorKind::InvalidData)?)
}

/// One serialization pass into one buffer holding the length prefix and the
/// frame. `None`: the frame would exceed `max`; serialization stopped there,
/// so an oversized body is never buffered in full. Bytes match `write_block`.
fn encode<T: Serialize>(id: u64, body: T, max: usize) -> io::Result<Option<Vec<u8>>> {
    let mut out = Bounded {
        data: Vec::with_capacity(128),
        limit: max.saturating_add(4),
        overflow: false,
    };
    out.data.extend_from_slice(&[0; 4]);
    let frame = Frame {
        version: VERSION,
        id,
        body,
    };
    match serde_json::to_writer(&mut out, &frame) {
        Ok(()) => {}
        Err(_) if out.overflow => return Ok(None),
        Err(e) => return Err(e.into()),
    }
    let len = out.data.len() as u32 - 4;
    out.data[..4].copy_from_slice(&len.to_be_bytes());
    Ok(Some(out.data))
}

struct Bounded {
    data: Vec<u8>,
    limit: usize,
    overflow: bool,
}

impl Write for Bounded {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        if bytes.len() > self.limit - self.data.len() {
            self.overflow = true;
            return Err(ErrorKind::FileTooLarge.into());
        }
        self.data.extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

fn write_block(out: &mut impl Write, data: &[u8], max: usize) -> io::Result<()> {
    if data.len() > max {
        return Err(ErrorKind::InvalidData.into());
    }
    out.write_all(&(data.len() as u32).to_be_bytes())?;
    out.write_all(data)
}

fn read_block(input: &mut impl Read, max: usize) -> io::Result<Vec<u8>> {
    let mut len = [0; 4];
    // Only EOF before the first byte is a normal end to an idle connection.
    let n = input.read(&mut len)?;
    if n == 0 {
        return Err(ErrorKind::UnexpectedEof.into());
    }
    input.read_exact(&mut len[n..]).map_err(incomplete)?;
    let len = u32::from_be_bytes(len) as usize;
    if len > max {
        return Err(ErrorKind::InvalidData.into());
    }
    let mut data = vec![0; len];
    input.read_exact(&mut data).map_err(incomplete)?;
    Ok(data)
}

fn incomplete(error: io::Error) -> io::Error {
    if error.kind() == ErrorKind::UnexpectedEof {
        ErrorKind::InvalidData.into()
    } else {
        error
    }
}

fn recv<T: DeserializeOwned>(input: &mut impl Read, id: u64, max: usize) -> io::Result<T> {
    let frame: Frame<T> = serde_json::from_slice(&read_block(input, max)?)?;
    if frame.version != VERSION || frame.id != id {
        return Err(ErrorKind::InvalidData.into());
    }
    Ok(frame.body)
}

/// Streaming counterpart for approved tool binaries; reject an oversized
/// input instead of hashing a prefix that will not be the executed file.
pub fn bounded_digest(input: impl Read, limit: u64) -> io::Result<[u8; 32]> {
    use sha2::{Digest, Sha256};
    let mut digest = Sha256::new();
    let mut reader = input.take(limit.saturating_add(1));
    let mut buffer = [0; 16384];
    let mut remaining = limit;
    loop {
        let count = match reader.read(&mut buffer) {
            Ok(0) => break,
            Ok(n) => n,
            Err(e) if e.kind() == ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        };
        remaining = remaining
            .checked_sub(count as u64)
            .ok_or(ErrorKind::FileTooLarge)?;
        digest.update(&buffer[..count]);
    }
    Ok(digest.finalize().into())
}

/// Check consecutive receipt prefixes without rehashing earlier turns.
#[derive(Default)]
pub struct ReviewDigest(sha2::Sha256);

impl ReviewDigest {
    pub fn extend(&mut self, suffix: &[u8]) -> [u8; 32] {
        use sha2::Digest;
        self.0.update(suffix);
        self.0.clone().finalize().into()
    }
}

/// Fingerprint of the exact UTF-8 payload, not an approval or authentication token.
pub fn review_digest(bytes: &[u8]) -> [u8; 32] {
    use sha2::{Digest, Sha256};
    Sha256::digest(bytes).into()
}

fn valid_tips(first: u32, total: u32, entries: &[BranchTip]) -> bool {
    (1..=MAX_BRANCH_NODES as u32).contains(&total)
        && first <= total
        && entries.len() == BLOCK_PAGE.min((total - first) as usize)
        && entries.iter().enumerate().all(|(i, tip)| {
            valid_entry_id(&tip.leaf)
                && (1..=MAX_BRANCH_NODES as u32).contains(&tip.depth)
                && tip.messages <= tip.depth
                && !entries[..i].iter().any(|other| other.leaf == tip.leaf)
        })
}

fn valid_selection(
    request: &Request,
    id: u64,
    session: &str,
    leaf: &str,
    digest: &[u8; 32],
) -> bool {
    match request {
        Request::OpenReviewTranscript { path } | Request::OpenReviewExcerpts { path } => {
            // A resumed receipt has a new filename but keeps the original
            // OMP session ID. Neither identifier can replace the other.
            check_session(session)
                && path.starts_with('/')
                && path
                    .rsplit('/')
                    .next()
                    .and_then(|name| name.strip_suffix(".review"))
                    .is_some_and(check_session)
        }
        Request::OpenTranscript { leaf: selected, .. }
        | Request::OpenExcerpts { leaf: selected, .. } => {
            selected.as_deref().is_none_or(|l| l == leaf)
        }
        Request::OpenBranch {
            catalog,
            leaf: selected,
            digest: pinned,
        }
        | Request::OpenBranchExcerpts {
            catalog,
            leaf: selected,
            digest: pinned,
        } => (1..id).contains(catalog) && selected == leaf && pinned == digest,
        _ => false,
    }
}

fn valid_coverage(coverage: Coverage, pieces: u32, gaps: u32, bytes: u64) -> bool {
    (1..=MAX_BLOCKS).contains(&pieces)
        && gaps <= pieces
        && (coverage == Coverage::TextOnly) == (gaps == 0)
        && (bytes == 0) == (pieces == gaps)
        && (u64::from(pieces - gaps)..=MAX_DOCUMENT).contains(&bytes)
}

fn valid_pieces(first: u32, total: u32, entries: &[PieceInfo]) -> bool {
    if !(1..=MAX_BLOCKS).contains(&total)
        || first > total
        || entries.len() != BLOCK_PAGE.min((total - first) as usize)
    {
        return false;
    }
    let mut remaining = MAX_DOCUMENT;
    for piece in entries {
        if !valid_entry_id(&piece.id)
            || piece.kind.visible() != (piece.bytes > 0)
            || piece.bytes > remaining
        {
            return false;
        }
        remaining -= piece.bytes;
    }
    true
}

fn valid_block(index: u32, block: &TextBlock) -> bool {
    index < MAX_BLOCKS
        && (index == 0) == (block.start == 0)
        && u64::from(index) <= block.start
        && block.start < block.end
        && block.end <= MAX_DOCUMENT
        && valid_entry_id(&block.id)
}

fn valid_blocks(first: u32, entries: &[TextBlock]) -> bool {
    first <= MAX_BLOCKS
        && entries.len() <= BLOCK_PAGE
        && entries
            .iter()
            .enumerate()
            .all(|(i, b)| valid_block(first + i as u32, b))
        && entries.windows(2).all(|b| b[0].end == b[1].start)
}

// Validate the metadata before allocating the raw page. Unlike Page, a
// viewport may be short at a metadata ceiling even with bytes left to read.
fn read_viewport(
    stream: &mut impl Read,
    query: &TextQuery,
    offset: u64,
    total: u64,
    first: u32,
    blocks: &[TextBlock],
) -> io::Result<String> {
    let invalid = || io::Error::from(ErrorKind::InvalidData);
    let head = blocks.first().ok_or_else(invalid)?;
    let tail = blocks.last().ok_or_else(invalid)?;
    if total > MAX_DOCUMENT
        || !valid_blocks(first, blocks)
        || !(head.start..head.end).contains(&offset)
        || tail.end > total
        || (first as usize + blocks.len() == MAX_BLOCKS as usize && tail.end != total)
    {
        return Err(invalid());
    }
    let cap = (tail.end - offset).min(TURN_PAGE as u64);
    let limit = match query {
        TextQuery::Viewport { at } if (offset..offset + cap.min(4)).contains(at) => cap,
        TextQuery::PreviousViewport { before } if (offset + 1..=offset + cap).contains(before) => {
            before - offset
        }
        _ => return Err(invalid()),
    };
    let raw = read_block(stream, limit as usize).map_err(incomplete)?;
    let end = offset + raw.len() as u64;
    if end <= tail.start || raw.is_empty() || raw.contains(&0) {
        return Err(invalid());
    }
    let text = String::from_utf8(raw).map_err(|_| invalid())?;
    let full = text.len() >= TURN_PAGE - 3;
    let capped = blocks.len() == BLOCK_PAGE;
    let covers = match query {
        TextQuery::Viewport { at } => {
            let width = text.chars().next().ok_or_else(invalid)?.len_utf8() as u64;
            *at < offset + width && (full || end == total || (capped && end == tail.end))
        }
        TextQuery::PreviousViewport { before } => {
            end == *before && (full || offset == 0 || (capped && offset == head.start))
        }
        _ => unreachable!(),
    };
    if !covers
        || !blocks[1..]
            .iter()
            .all(|b| text.is_char_boundary((b.start - offset) as usize))
    {
        return Err(invalid());
    }
    Ok(text)
}

fn text_limit(source: &TextSource, id: u64) -> Option<u64> {
    match source {
        TextSource::Transcript { .. } => Some(MAX_DOCUMENT),
        TextSource::Piece { document, index } => {
            ((1..id).contains(document) && *index < MAX_BLOCKS).then_some(MAX_DOCUMENT)
        }
        TextSource::Turn { .. } => Some(MAX_TEXT as u64),
        TextSource::TurnPin { pin, bytes } => {
            ((1..id).contains(pin) && *bytes <= MAX_TEXT as u64).then_some(*bytes)
        }
    }
}

fn valid_match(limit: u64, query: &TextQuery, range: Option<(u64, u64)>) -> bool {
    let (query, from, to) = match query {
        TextQuery::Find { from, query } => (query, *from, limit),
        TextQuery::FindPrevious { before, query } => (query, 0, *before),
        _ => return false,
    };
    from <= to
        && to <= limit
        && (1..=4096).contains(&query.len())
        && !query.contains('\0')
        && range.is_none_or(|(start, end)| {
            start >= from && end <= to && end.checked_sub(start) == Some(query.len() as u64)
        })
}

fn valid_chat_offer(
    request: &Request,
    id: u64,
    session: &str,
    conversation: &str,
    phrase: &str,
    sha256: &[u8; 32],
) -> bool {
    if !check_session(session) || !check_session(conversation) {
        return false;
    }
    // Single turns have no continuing conversation. Even with identical
    // payloads, the approval phrase must name the exact requested operation.
    let distinct = || !session.eq_ignore_ascii_case(conversation);
    let matches_phrase = |prefix: &str| phrase.strip_prefix(prefix).is_some_and(valid_entry_id);
    let matches_message = |message: &str| {
        !message.is_empty()
            && !message.contains('\0')
            && review_digest(message.as_bytes()) == *sha256
    };
    match request {
        Request::OfferChat { message, .. } => {
            distinct() && matches_phrase("CHAT-ONCE ") && matches_message(message)
        }
        Request::OfferSavedChat { message } => {
            session == conversation && matches_phrase("SAVE-ONCE ") && matches_message(message)
        }
        Request::OfferDraft { message } => {
            session == conversation && matches_phrase("DRAFT-ONCE ") && matches_message(message)
        }
        Request::OfferDraftSet { count, instruction } => {
            session == conversation
                && matches_phrase("DRAFT-SET-ONCE ")
                && draft_set_prompt(*count, instruction)
                    .is_some_and(|prompt| review_digest(prompt.as_bytes()) == *sha256)
        }
        Request::OfferContext {
            revision,
            sha256: expected,
        } => {
            distinct()
                && matches_phrase("CONTEXT-ONCE ")
                && (1..id).contains(revision)
                && sha256 == expected
        }
        Request::OfferResume {
            revision,
            sha256: expected,
        } => {
            session == conversation
                && matches_phrase("RESUME-ONCE ")
                && (1..id).contains(revision)
                && sha256 == expected
        }
        _ => false,
    }
}

fn valid_draft_write(
    session: &str,
    actual: &str,
    call: &str,
    phrase: &str,
    part: Option<DraftPart>,
) -> bool {
    session == actual
        && check_session(session)
        && valid_tool_call(call)
        && part.is_none_or(|p| p.count > 1 && draft_name(p.count, p.index).is_some())
        && phrase
            .strip_prefix("WRITE-ONCE ")
            .is_some_and(valid_entry_id)
}

fn valid_edit_preview(request: &Request, session: &str, root: &str, paths: &[String]) -> bool {
    let (expected, version, targets) = match request {
        Request::ReadEdits { session: expected } => {
            return session == expected
                && !root.is_empty()
                && (1..=MAX_REVIEW_FILES).contains(&paths.len());
        }
        Request::StageDraft {
            session,
            version,
            path,
        } => (session, version, std::slice::from_ref(path)),
        Request::StageDraftSet {
            session,
            version,
            paths,
        } if (2..=MAX_DRAFT_FILES as usize).contains(&paths.len()) => {
            (session, version, paths.as_slice())
        }
        _ => return false,
    };
    session == expected
        && check_session(session)
        && *version != 0
        && root.starts_with('/')
        && !root.contains(char::is_control)
        && paths == targets
        && paths
            .iter()
            .enumerate()
            .all(|(i, path)| valid_edit_path(path) && !paths[..i].contains(path))
}

// A row is a single component, not an instruction to navigate. The host
// still resolves every subsequent lookup beneath its own pinned directory.
fn valid_listing(request: &Request, root: &str, dir: &str, entries: &[Entry]) -> bool {
    let Some(relative) = root.strip_prefix('/') else {
        return false;
    };
    (relative.is_empty() || valid_edit_path(relative))
        && match request {
            Request::Open { path } => {
                dir.is_empty() && (path == root || path.strip_suffix('/') == Some(root))
            }
            Request::List { dir: expected } | Request::DirectoryPage { dir: expected, .. } => {
                dir == expected && (dir.is_empty() || valid_edit_path(dir))
            }
            _ => false,
        }
        && entries.len() <= MAX_ENTRIES
        && entries
            .iter()
            .all(|e| !e.name.contains('/') && valid_edit_path(&e.name))
}

fn valid_sessions(items: &[SessionInfo]) -> bool {
    items.len() <= MAX_JOBS
        && items
            .iter()
            .enumerate()
            .all(|(i, item)| item.valid() && items[..i].iter().all(|earlier| earlier.id != item.id))
}

/// `id` is the caller's next request ID. A request too large to frame fails
/// with `InvalidInput` before any byte is written, so `id` stays unused and
/// the stream stays in sync; every other error leaves the stream unusable.
pub fn call(stream: &mut (impl Read + Write), id: u64, request: Request) -> io::Result<Reply> {
    let frame = request_frame(id, &request)?.ok_or(ErrorKind::InvalidInput)?;
    call_framed(stream, id, request, &frame)
}

/// `None`: the request exceeds the frame limit. Performs no I/O.
fn request_frame(id: u64, request: &Request) -> io::Result<Option<Vec<u8>>> {
    encode(id, request, MAX_REQUEST)
}

/// Sends a frame from `request_frame` for the same `id` and `request`.
fn call_framed(
    stream: &mut (impl Read + Write),
    id: u64,
    request: Request,
    frame: &[u8],
) -> io::Result<Reply> {
    stream.write_all(frame)?;
    let (request, in_window) = match request {
        Request::InWindow { request, .. } => (*request, true),
        request => (request, false),
    };
    let mut reply = recv(stream, id, MAX_REPLY)?;
    match (&request, &mut reply) {
        (Request::OpenWindow, Reply::Window { window }) if *window == id && id != 0 => {}
        (Request::CloseWindow { window }, Reply::WindowClosed { window: w }) if window == w => {}
        (
            Request::ListBranches { .. } | Request::BranchPage { .. },
            Reply::Branches {
                catalog,
                session,
                first,
                total,
                entries,
                ..
            },
        ) if *catalog != 0
            && match &request {
                Request::BranchPage {
                    catalog: expected,
                    first: start,
                } => expected == catalog && *catalog < id && start == first,
                _ => *catalog == id && *first == 0,
            }
            && valid_transcript_session(session)
            && valid_tips(*first, *total, entries) => {}
        (
            Request::OpenTranscript { .. }
            | Request::OpenBranch { .. }
            | Request::OpenReviewTranscript { .. },
            Reply::Transcript {
                document,
                session,
                leaf,
                digest,
                bytes,
                blocks,
            },
        ) if *document == id
            && valid_transcript_session(session)
            && valid_entry_id(leaf)
            && (1..=MAX_BLOCKS).contains(blocks)
            && (u64::from(*blocks)..=MAX_DOCUMENT).contains(bytes)
            && (!matches!(request, Request::OpenReviewTranscript { .. })
                || blocks.is_multiple_of(2))
            && valid_selection(&request, id, session, leaf, digest) => {}
        (
            Request::OpenExcerpts { .. }
            | Request::OpenBranchExcerpts { .. }
            | Request::OpenReviewExcerpts { .. },
            Reply::Excerpts {
                document,
                session,
                leaf,
                digest,
                coverage,
                pieces,
                gaps,
                bytes,
            },
        ) if *document == id
            && id != 0
            && valid_transcript_session(session)
            && valid_entry_id(leaf)
            && valid_selection(&request, id, session, leaf, digest)
            && valid_coverage(*coverage, *pieces, *gaps, *bytes) => {}
        (
            Request::Pieces {
                document: expected,
                first: start,
            },
            Reply::Pieces {
                document,
                first,
                total,
                entries,
            },
        ) if (1..id).contains(document)
            && expected == document
            && start == first
            && valid_pieces(*first, *total, entries) => {}
        (Request::CloseBranches { catalog }, Reply::Released) if (1..id).contains(catalog) => {}
        (Request::CloseTranscript { .. }, Reply::Released) | (Request::Revoke, Reply::Revoked) => {}
        (
            Request::Text {
                source: TextSource::Transcript { .. },
                query: TextQuery::Blocks { first },
            },
            Reply::Blocks { entries },
        ) if valid_blocks(*first, entries) => {}
        (
            Request::Text {
                source: TextSource::Transcript { document: expected },
                query: query @ (TextQuery::Viewport { .. } | TextQuery::PreviousViewport { .. }),
            },
            Reply::Viewport {
                document,
                cursor,
                offset,
                total,
                first,
                blocks,
                text,
            },
        ) if expected == document && (1..id).contains(document) && *cursor == id => {
            *text = read_viewport(stream, query, *offset, *total, *first, blocks)?;
        }
        (
            Request::Text {
                source: TextSource::Transcript { .. },
                query: TextQuery::Locate { at },
            },
            Reply::Located { index, block },
        ) if valid_block(*index, block) && (block.start..block.end).contains(at) => {}
        (
            Request::Text {
                source,
                query:
                    TextQuery::Utf16Range {
                        offset,
                        bytes,
                        location,
                        length,
                    },
            },
            Reply::TextRange { from, to },
        ) if match source {
            TextSource::Transcript { document } => (1..id).contains(document),
            TextSource::Piece { .. } | TextSource::TurnPin { .. } => true,
            TextSource::Turn { .. } => false,
        } && text_limit(source, id).is_some_and(|limit| {
            // Each UTF-16 unit accounts for 1..=3 UTF-8 bytes. Check both
            // spans independently, including zero-length insertion points.
            let fits = |start: u64, end: u64, units: u32| {
                let units = u64::from(units);
                end.checked_sub(start)
                    .is_some_and(|n| (units..=3 * units).contains(&n))
            };
            *bytes as usize <= TURN_PAGE
                && offset
                    .checked_add(u64::from(*bytes))
                    .is_some_and(|end| end <= limit && *to <= end)
                && fits(*offset, *from, *location)
                && fits(*from, *to, *length)
        }) => {}
        (Request::Text { source, query }, Reply::TextMatch { range })
            if text_limit(source, id).is_some_and(|limit| valid_match(limit, query, *range)) => {}
        (
            Request::Text { source, query },
            Reply::Preview {
                cursor,
                offset,
                total,
                text,
                ..
            },
        ) if *cursor == id
            && *offset <= *total
            && (*total != 0 || !matches!(source, TextSource::Piece { .. }))
            && !matches!(source, TextSource::TurnPin {bytes, ..} if bytes != total)
            && text_limit(source, id).is_some_and(|limit| *total <= limit) =>
        {
            let (min, max) = match query {
                TextQuery::Copy { from, to }
                    if *from == *offset
                        && *to >= *from
                        && *to <= *total
                        && *to - *from <= MAX_TEXT as u64 =>
                {
                    (*to - *from, *to - *from)
                }
                TextQuery::Page { from } if *from == *offset => {
                    let size = (*total - *from).min(TURN_PAGE as u64);
                    (size.min(1), size)
                }
                TextQuery::PreviousPage { before } if *offset <= *before && *before <= *total => {
                    let size = *before - *offset;
                    // Only a split UTF-8 scalar can shorten the page.
                    let minimum = if *before > TURN_PAGE as u64 {
                        TURN_PAGE as u64 - 3
                    } else {
                        *before
                    };
                    if !(minimum..=TURN_PAGE as u64).contains(&size) {
                        return Err(ErrorKind::InvalidData.into());
                    }
                    (size, size)
                }
                _ => return Err(ErrorKind::InvalidData.into()),
            };
            let raw = read_block(stream, max as usize).map_err(incomplete)?;
            if raw.contains(&0) || (raw.len() as u64) < min {
                return Err(ErrorKind::InvalidData.into());
            }
            *text = String::from_utf8(raw).map_err(|_| ErrorKind::InvalidData)?;
        }
        (
            Request::PinTurn {
                session, version, ..
            },
            Reply::TurnPin {
                pin,
                session: actual,
                version: revision,
                bytes,
                content,
            },
        ) if *pin == id
            && id != 0
            && session == actual
            && session.len() == 36
            && version == revision
            && *version > 0
            && *bytes <= MAX_TEXT as u64
            && match *content {
                TurnContent::Confirmed => *bytes != 0,
                TurnContent::MissingTail { from } => from == *bytes,
                TurnContent::Draft | TurnContent::Unconfirmed => true,
            } => {}
        (
            Request::TurnUsage { session, version },
            Reply::TurnUsage {
                session: actual,
                version: revision,
                attempted_body_bytes,
                tokens,
            },
        ) if session == actual
            && session.len() == 36
            && version == revision
            && *version != 0
            && attempted_body_bytes.is_none_or(|n| (1..=MAX_RELAY_BODY as u64).contains(&n))
            && tokens.is_none_or(|u| {
                attempted_body_bytes.is_some() && matches!(u.total(), Some(1..))
            }) => {}
        (
            Request::Memory,
            Reply::Memory {
                available,
                starting,
                level,
                can_launch,
                can_continue,
                ..
            },
        ) if *starting <= MAX_JOBS as u32
            && available.is_none() == (*level == MemoryLevel::Unknown)
            && *can_launch == matches!(level, MemoryLevel::Normal | MemoryLevel::Reclaim)
            && (!*can_launch || *can_continue)
            && (!*can_continue
                || !matches!(level, MemoryLevel::Critical | MemoryLevel::Unknown)) => {}
        (Request::ProviderStatus, Reply::ProviderStatus { port, model, .. })
            if valid_provider_endpoint(*port, model) => {}
        (Request::SetCapacity { jobs }, Reply::Capacity { jobs: actual })
            if jobs == actual && (1..=MAX_JOBS as u32).contains(actual) => {}
        (
            Request::Resources,
            Reply::Resources {
                jobs,
                occupied,
                conversations,
                reserved,
                body_limit,
                control,
                ..
            },
        ) if (1..=MAX_JOBS as u32).contains(jobs)
            && *occupied <= *jobs
            && *conversations <= *jobs
            && *reserved <= *body_limit
            && *control != 0 => {}
        (Request::OpenSession, Reply::Session(info))
            if !in_window && info.phase == SessionPhase::Opening && info.valid() => {}
        (Request::Sessions | Request::WatchSessions, Reply::Sessions(items))
            if !in_window && valid_sessions(items) => {}
        (Request::RefreshSession { id: expected }, Reply::Session(info))
            if !in_window
                && *expected == info.id
                && info.phase == SessionPhase::Checking
                && info.valid() => {}
        (Request::CloseSession { id: expected }, Reply::Session(info))
            if !in_window
                && *expected == info.id
                && matches!(
                    info.phase,
                    SessionPhase::Closing | SessionPhase::Closed | SessionPhase::Lost
                )
                && info.valid() => {}
        (Request::AcknowledgeSession(seen), Reply::Acknowledged { id: actual })
            if !in_window
                && seen.id == *actual
                && matches!(seen.phase, SessionPhase::Closed | SessionPhase::Lost)
                && !seen.cleanup_failed
                && seen.valid() => {}
        (Request::Recovery, Reply::Recovery(rows))
            if rows.len() <= 1024 && rows.iter().all(RecoveryRecord::valid) => {}
        (Request::RecordDetail { session, kind }, Reply::RecordDetail(detail))
            if detail.valid(session, *kind) => {}
        (Request::HubSnapshot { area, .. }, Reply::HubSnapshot(report)) if report.valid(*area) => {}
        (Request::PendingRecords, Reply::PendingRecords { sessions })
            if sessions.len() <= 1024 && sessions.iter().all(|s| s.len() == 36) => {}
        (
            request,
            Reply::ChatOffer {
                session,
                conversation,
                phrase,
                destination,
                sha256,
            },
        ) if !destination.is_empty()
            && valid_chat_offer(request, id, session, conversation, phrase, sha256) => {}
        (
            Request::DraftStatus { session },
            Reply::DraftApproval {
                session: actual,
                call,
                part,
                phrase,
                bytes,
                sha256,
                text,
            },
        ) if valid_draft_write(session, actual, call, phrase, *part) => {
            *text = verified_text(stream, *bytes, sha256)?;
        }
        (
            Request::DecideDraft {
                session,
                call,
                input,
                ..
            },
            Reply::Acknowledged { id },
        ) if valid_draft_write(session, id, call, input, None) => {}
        (
            Request::DecideDraftPart {
                session,
                call,
                input,
                part,
                ..
            },
            Reply::Acknowledged { id },
        ) if valid_draft_write(session, id, call, input, Some(*part)) => {}
        (
            Request::EndChat { conversation },
            Reply::ChatClosed {
                conversation: actual,
            },
        ) if conversation == actual => {}
        (
            request @ (Request::Open { .. } | Request::List { .. }),
            Reply::Listing {
                root, dir, entries, ..
            },
        ) if valid_listing(request, root, dir, entries) => {}
        (
            request @ Request::DirectoryPage { cursor, .. },
            Reply::DirectoryPage {
                root,
                dir,
                entries,
                next,
                skipped,
            },
        ) if id != 0
            && cursor.is_none_or(|token| (1..id).contains(&token))
            && next.is_none_or(|token| token == id && (*skipped || !entries.is_empty()))
            && valid_listing(request, root, dir, entries)
            && entries.windows(2).all(|pair| {
                let (a, b) = (&pair[0], &pair[1]);
                (a.directory && !b.directory) || (a.directory == b.directory && a.name < b.name)
            }) => {}
        (Request::CloseDirectory { cursor }, Reply::Released) if (1..id).contains(cursor) => {}
        (_, Reply::Error(_))
        | (Request::ReleaseReview { .. }, Reply::Released)
        | (Request::VerifyReview { .. }, Reply::Verified)
        | (Request::Check, Reply::Checked)
        | (Request::PrepareCancel, Reply::Confirm { .. })
        | (Request::Decide { .. }, Reply::Cancelled | Reply::Incomplete { .. }) => {}
        (
            Request::Baseline { paths },
            Reply::Review {
                baseline,
                revision,
                files,
            },
        ) if *baseline == id
            && *revision == id
            && files.len() == paths.len()
            && files.len() <= MAX_REVIEW_FILES
            && files
                .iter()
                .zip(paths)
                .all(|(f, p)| f.path == *p && f.after.is_none() && f.changed.is_none()) => {}
        (
            Request::Compare { baseline },
            Reply::Review {
                baseline: b,
                revision,
                files,
            },
        ) if *b == *baseline
            && *revision == id
            && !files.is_empty()
            && files.len() <= MAX_REVIEW_FILES
            && files.iter().all(|f| {
                f.after.is_some()
                    && f.changed.is_some() == (f.before.is_ok() && matches!(f.after, Some(Ok(_))))
            }) => {}
        (
            Request::PrepareReview { .. }
            | Request::PrepareEdit { .. }
            | Request::PrepareContext { .. }
            | Request::PrepareResume { .. },
            Reply::ReviewBundle {
                revision: returned,
                bytes,
                sha256,
                text,
            },
        ) if match &request {
            Request::PrepareReview { revision, .. } => returned == revision,
            Request::PrepareResume { session, message } => {
                id != 0
                    && *returned == id
                    && check_session(session)
                    && !message.is_empty()
                    && !message.contains('\0')
            }
            _ => id != 0 && *returned == id,
        } =>
        {
            *text = verified_text(stream, *bytes, sha256)?;
        }
        (
            request,
            Reply::EditPreview {
                session,
                root,
                paths,
                bytes,
                sha256,
                text,
            },
        ) if valid_edit_preview(request, session, root, paths) => {
            *text = verified_text(stream, *bytes, sha256)?;
        }
        (
            Request::OfferApply {
                session,
                sha256,
                indices,
            },
            Reply::ApplyOffer {
                session: s,
                phrase,
                indices: chosen,
                sha256: d,
            },
        ) if s == session && d == sha256 && indices == chosen && !phrase.is_empty() => {}
        (
            Request::DecideApply { session, .. },
            Reply::ApplyReport {
                session: s, files, ..
            },
        ) if s == session && (1..=MAX_REVIEW_FILES).contains(&files.len()) => {}
        (
            Request::OfferTurn { revision, sha256 },
            Reply::TurnOffer {
                revision: r,
                sha256: d,
                session,
                phrase,
                destination,
            },
        ) if r == revision
            && d == sha256
            && session.len() == 36
            && !phrase.is_empty()
            && !destination.is_empty() => {}
        (
            Request::DecideTurn { session, .. } | Request::StopTurn { session },
            Reply::Turn(info),
        ) if *session == info.session && info.valid() => {}
        (Request::DetachTurns { .. }, Reply::Detached) => {}
        (Request::WatchTurns | Request::ResumeTurns, Reply::Turns(items))
            if items.len() <= MAX_JOBS
                && items.iter().enumerate().all(|(i, item)| {
                    item.valid()
                        && !items[..i]
                            .iter()
                            .any(|earlier| earlier.session == item.session)
                }) => {}
        (Request::ForgetTurn { session, .. }, Reply::Acknowledged { id }) if session == id => {}
        (
            request,
            Reply::CheckOffer {
                session,
                phrase,
                sha256,
                manifest,
            },
        ) if check_manifest(request, session, phrase, manifest, sha256) => {}
        (
            Request::DecideCheck { session, .. }
            | Request::WatchCheck { session }
            | Request::StopCheck { session },
            Reply::CheckStatus(info),
        ) if *session == info.session && check_session(session) && info.valid() => {}
        (Request::ForgetCheck { session }, Reply::Acknowledged { id })
            if session == id && check_session(session) => {}
        (
            Request::ReadTurn {
                session, offset, ..
            }
            | Request::ReadCheck { session, offset },
            Reply::Preview {
                path,
                offset: start,
                total,
                cursor,
                text,
            },
        ) if path == session
            && start == offset
            && *offset < *total
            && *total <= MAX_TEXT as u64 =>
        {
            let remaining = (*total - *offset) as usize;
            let minimum = match request {
                Request::ReadTurn { version, .. } if *cursor == version => 1,
                Request::ReadCheck { .. } if *cursor == id && check_session(session) => {
                    // A full page may back up only to a UTF-8 boundary.
                    if remaining > TURN_PAGE {
                        TURN_PAGE - 3
                    } else {
                        remaining
                    }
                }
                _ => return Err(ErrorKind::InvalidData.into()),
            };
            let bytes = read_block(stream, remaining.min(TURN_PAGE)).map_err(incomplete)?;
            if bytes.len() < minimum || bytes.contains(&0) {
                return Err(ErrorKind::InvalidData.into());
            }
            *text = String::from_utf8(bytes).map_err(|_| ErrorKind::InvalidData)?;
        }
        (
            Request::Preview { .. }
            | Request::Page { .. }
            | Request::ReadReview { .. }
            | Request::RecoverReview { .. },
            Reply::Preview {
                path,
                text,
                offset,
                total,
                cursor,
            },
        ) => {
            let matches_source = match &request {
                Request::RecoverReview { path: expected } => path == expected && *offset == 0,
                Request::Preview { path: expected } => {
                    path == expected && *offset == 0 && valid_edit_path(path)
                }
                Request::Page {
                    cursor: previous, ..
                } => (1..id).contains(previous) && valid_edit_path(path),
                Request::ReadReview { .. } => *offset == 0 && valid_edit_path(path),
                _ => unreachable!(),
            };
            if !matches_source || *cursor != id || *offset > *total {
                return Err(ErrorKind::InvalidData.into());
            }
            let bytes = read_block(stream, (*total - *offset).min(MAX_TEXT as u64) as usize)
                .map_err(incomplete)?;
            if bytes.contains(&0)
                || (bytes.is_empty() && *total != 0)
                || (matches!(
                    request,
                    Request::ReadReview { .. } | Request::RecoverReview { .. }
                ) && bytes.len() as u64 != *total)
            {
                return Err(ErrorKind::InvalidData.into());
            }
            *text = String::from_utf8(bytes).map_err(|_| ErrorKind::InvalidData)?;
        }
        _ => return Err(ErrorKind::InvalidData.into()),
    }
    Ok(reply)
}

fn verified_text(stream: &mut impl Read, bytes: u64, digest: &[u8; 32]) -> io::Result<String> {
    if !(1..=MAX_TEXT as u64).contains(&bytes) {
        return Err(ErrorKind::InvalidData.into());
    }
    let body = read_block(stream, bytes as usize).map_err(incomplete)?;
    if body.len() != bytes as usize || body.contains(&0) || review_digest(&body) != *digest {
        return Err(ErrorKind::InvalidData.into());
    }
    String::from_utf8(body).map_err(|_| ErrorKind::InvalidData.into())
}

pub const SESSION_CHANGE: u8 = 1;

/// A wakeup is not state. After consuming it, call `WatchSessions` on the
/// control socket for the latest list. EOF ends only the subscription.
pub fn read_session_change(input: &mut impl Read) -> io::Result<()> {
    let mut hint = [0];
    input.read_exact(&mut hint)?;
    if hint[0] != SESSION_CHANGE {
        return Err(ErrorKind::InvalidData.into());
    }
    Ok(())
}

pub fn receive(input: &mut impl Read, id: u64) -> io::Result<Request> {
    recv(input, id, MAX_REQUEST)
}

pub fn respond(out: &mut impl Write, id: u64, reply: Reply) -> io::Result<()> {
    send(out, id, &reply, MAX_REPLY)?;
    match reply {
        Reply::Viewport { text, .. } => write_block(out, text.as_bytes(), TURN_PAGE),
        Reply::Preview { text, .. }
        | Reply::ReviewBundle { text, .. }
        | Reply::DraftApproval { text, .. }
        | Reply::EditPreview { text, .. } => write_block(out, text.as_bytes(), MAX_TEXT),
        _ => Ok(()),
    }
}

#[cfg(all(test, unix))]
mod session_replies_tests;

#[cfg(test)]
mod tests {
    use super::*;
    #[cfg(unix)]
    #[test]
    fn streamed_approval_binds_every_byte_or_rejects_the_tool() {
        let mut bytes = vec![0; 16385];
        bytes[16384] = 42;
        assert_eq!(
            bounded_digest(bytes.as_slice(), 16385).unwrap(),
            review_digest(&bytes)
        );
        assert_eq!(
            bounded_digest(bytes.as_slice(), 16384).unwrap_err().kind(),
            ErrorKind::FileTooLarge
        );
    }
    #[cfg(unix)]
    #[test]
    fn a_review_bundle_must_match_its_revision_length_and_digest() {
        use std::os::unix::net::UnixStream;
        for (revision, declared, body) in [(3, 2, "{}"), (2, 3, "{}"), (2, 2, "[]")] {
            let (mut client, mut server) = UnixStream::pair().unwrap();
            respond(
                &mut server,
                4,
                Reply::ReviewBundle {
                    revision,
                    bytes: declared,
                    sha256: review_digest(b"{}"),
                    text: body.into(),
                },
            )
            .unwrap();
            server.shutdown(std::net::Shutdown::Write).unwrap();
            let request = Request::PrepareReview {
                revision: 2,
                indices: vec![0],
                instruction: "review".into(),
            };
            assert_eq!(
                call(&mut client, 4, request).unwrap_err().kind(),
                ErrorKind::InvalidData
            );
        }
    }

    #[cfg(unix)]
    fn exchange(request: Request, reply: Reply) -> io::Result<Reply> {
        use std::os::unix::net::UnixStream;
        let (mut client, mut server) = UnixStream::pair().unwrap();
        respond(&mut server, 7, reply).unwrap();
        server.shutdown(std::net::Shutdown::Write).unwrap();
        call(
            &mut client,
            7,
            Request::InWindow {
                window: 2,
                request: Box::new(request),
            },
        )
    }

    #[cfg(unix)]
    fn rejects(result: io::Result<Reply>) {
        assert_eq!(result.unwrap_err().kind(), ErrorKind::InvalidData);
    }

    #[cfg(unix)]
    #[test]
    fn directory_pages_require_explicit_continuation_and_the_requested_directory() {
        let read = |cursor| Request::DirectoryPage {
            dir: "src".into(),
            cursor,
        };
        let reply = |dir: &str, names: &[&str], next, skipped| Reply::DirectoryPage {
            root: "/workspace".into(),
            dir: dir.into(),
            entries: names
                .iter()
                .map(|name| Entry {
                    name: (*name).into(),
                    directory: false,
                })
                .collect(),
            next,
            skipped,
        };
        assert!(matches!(
            exchange(read(None), reply("src", &[], Some(7), true)),
            Ok(Reply::DirectoryPage { next: Some(7), .. })
        ));
        assert!(matches!(
            exchange(read(Some(3)), reply("src", &["a", "b"], None, false)),
            Ok(Reply::DirectoryPage { next: None, .. })
        ));
        for bad in [
            reply("other", &["a"], None, false),
            reply("src", &["b", "a"], None, false),
            reply("src", &["a", "a"], None, false),
            reply("src", &["../a"], None, false),
            reply("src", &[], Some(7), false),
            reply("src", &["a"], Some(3), false),
            Reply::Listing {
                root: "/workspace".into(),
                dir: "src".into(),
                entries: vec![],
                partial: false,
            },
        ] {
            rejects(exchange(read(Some(3)), bad));
        }
        for cursor in [0, 7, u64::MAX] {
            rejects(exchange(
                read(Some(cursor)),
                reply("src", &["a"], None, false),
            ));
            rejects(exchange(
                Request::CloseDirectory { cursor },
                Reply::Released,
            ));
        }
        rejects(exchange(
            Request::List { dir: "src".into() },
            reply("src", &[], None, false),
        ));
        assert!(serde_json::from_str::<Request>(r#"{"DirectoryPage":{"dir":"src"}}"#).is_err());
        assert!(
            serde_json::from_str::<Reply>(
                r#"{"DirectoryPage":{"root":"/workspace","dir":"src","entries":[],"skipped":true}}"#
            )
            .is_err()
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_window_cannot_display_a_different_directory_or_the_wrong_file() {
        let list = || Request::List { dir: "src".into() };
        let listing = |dir: &str, name: &str| Reply::Listing {
            root: "/workspace".into(),
            dir: dir.into(),
            entries: vec![Entry {
                name: name.into(),
                directory: false,
            }],
            partial: true,
        };
        assert!(matches!(
            exchange(list(), listing("src", "한글.txt")),
            Ok(Reply::Listing { .. })
        ));
        rejects(exchange(list(), listing("other", "한글.txt")));
        rejects(exchange(
            Request::Open {
                path: "/other".into(),
            },
            listing("", "한글.txt"),
        ));
        assert!(matches!(
            exchange(
                Request::Open {
                    path: "/workspace/".into()
                },
                listing("", "한글.txt")
            ),
            Ok(Reply::Listing { .. })
        ));
        for name in ["", ".", "..", "sub/file", "two\nlines"] {
            rejects(exchange(list(), listing("src", name)));
        }
        let preview = |path: &str, offset| Reply::Preview {
            path: path.into(),
            text: "x".into(),
            cursor: 7,
            offset,
            total: offset + 1,
        };
        let file = || Request::Preview {
            path: "src/file".into(),
        };
        rejects(exchange(file(), preview("src/other", 0)));
        rejects(exchange(file(), preview("src/file", 1)));
        rejects(exchange(
            Request::RecoverReview {
                path: "/records/a.review".into(),
            },
            preview("/records/b.review", 0),
        ));
    }

    #[cfg(unix)]
    #[test]
    fn receipt_details_must_match_both_keys_and_stop_at_the_first_failed_exchange() {
        use ApplyStep::*;
        let session = "12345678-0000-4000-8000-000000000000";
        let attempt = "abcdef01-0000-4000-8000-000000000000";
        let request = || Request::RecordDetail {
            session: session.into(),
            kind: RecordKind::Apply,
        };
        let detail = |id: &str, state, indices, steps| {
            Reply::RecordDetail(RecordDetail {
                record: RecoveryRecord {
                    session: id.into(),
                    kind: RecordKind::Apply,
                    state,
                    archived: false,
                },
                evidence: RecordEvidence::Apply {
                    attempt: attempt.into(),
                    diff: [7; 32],
                    indices,
                    outcome: ApplyResult::Finished(steps),
                },
            })
        };
        let valid = || {
            detail(
                session,
                RecordState::Failed,
                vec![0, 2, 3],
                vec![Applied, Failed, NotApplied],
            )
        };
        assert!(matches!(
            exchange(request(), valid()),
            Ok(Reply::RecordDetail(_))
        ));
        rejects(exchange(
            Request::RecordDetail {
                session: session.into(),
                kind: RecordKind::Review,
            },
            valid(),
        ));
        for forged in [
            detail(attempt, RecordState::Applied, vec![0], vec![Applied]),
            detail(session, RecordState::Applied, vec![0], vec![Unknown]),
            detail(session, RecordState::Applied, vec![], vec![]),
            detail(
                session,
                RecordState::Applied,
                vec![MAX_REVIEW_FILES as u32],
                vec![Applied],
            ),
            detail(
                session,
                RecordState::Applied,
                vec![2, 2],
                vec![Applied, Applied],
            ),
            detail(session, RecordState::Applied, vec![0, 1], vec![Applied]),
            detail(
                session,
                RecordState::Failed,
                vec![0, 1],
                vec![Failed, Applied],
            ),
            detail(
                session,
                RecordState::Unknown,
                vec![0, 1],
                vec![Unknown, Failed],
            ),
            detail(
                session,
                RecordState::Unknown,
                vec![0, 1],
                vec![NotApplied, Unknown],
            ),
        ] {
            rejects(exchange(request(), forged));
        }
    }

    #[cfg(unix)]
    #[test]
    fn context_preview_requires_its_own_generation_and_exact_utf8_payload() {
        let preview = |revision, bytes, body: &str| {
            exchange(
                Request::PrepareContext {
                    source: ContextSource::Branch {
                        path: "/sample.jsonl".into(),
                        leaf: "00000001".into(),
                        digest: [1; 32],
                    },
                    instruction: "continue".into(),
                },
                Reply::ReviewBundle {
                    revision,
                    bytes,
                    sha256: review_digest("é".as_bytes()),
                    text: body.into(),
                },
            )
        };
        assert!(matches!(
            preview(7, 2, "é"),
            Ok(Reply::ReviewBundle { text, .. }) if text == "é"
        ));
        rejects(preview(6, 2, "é"));
        rejects(preview(7, 1, "é"));
        rejects(preview(7, 3, "é"));
        rejects(preview(7, 2, "ab"));
    }

    #[cfg(unix)]
    #[test]
    fn context_offers_cannot_swap_chat_authority_ids_or_approved_bytes() {
        let session = "12345678-0000-4000-8000-000000000000";
        let conversation = "abcdef01-0000-4000-8000-000000000000";
        let phrase = "CONTEXT-ONCE abcdef01";
        let digest = review_digest(b"preview");
        let request = |revision| Request::OfferContext {
            revision,
            sha256: digest,
        };
        let offer = |id: &str, phrase: &str, destination: &str, sha256| Reply::ChatOffer {
            session: session.into(),
            conversation: id.into(),
            phrase: phrase.into(),
            destination: destination.into(),
            sha256,
        };
        let valid = || offer(conversation, phrase, "local", digest);
        assert!(matches!(
            exchange(request(2), valid()),
            Ok(Reply::ChatOffer { .. })
        ));
        rejects(exchange(request(0), valid()));
        rejects(exchange(request(7), valid()));
        for forged in [
            offer(session, phrase, "local", digest),
            offer(
                "xxxxxxxx-0000-4000-8000-000000000000",
                phrase,
                "local",
                digest,
            ),
            offer(conversation, phrase, "", digest),
            offer(conversation, phrase, "local", [0; 32]),
            offer(conversation, "CHAT-ONCE abcdef01", "local", digest),
            offer(conversation, "CONTEXT-ONCE ABCDEF01", "local", digest),
            offer(conversation, "CONTEXT-ONCE abcdef0", "local", digest),
        ] {
            rejects(exchange(request(2), forged));
        }
        rejects(exchange(
            Request::OfferChat {
                previous: None,
                message: "preview".into(),
            },
            valid(),
        ));
    }

    #[cfg(unix)]
    mod native {
        use super::*;

        const SESSION: &str = "abcdef01-0000-4000-8000-000000000000";
        const OTHER: &str = "12345678-0000-4000-8000-000000000000";
        const WRITE: &str = "WRITE-ONCE deadbeef";

        #[test]
        fn same_bytes_do_not_authorize_other_turn_kinds() {
            let payload = draft_set_prompt(2, "payload").unwrap();
            let digest = review_digest(payload.as_bytes());
            let request = |kind: &str| match kind {
                "CHAT" => Request::OfferChat {
                    previous: None,
                    message: payload.clone(),
                },
                "SAVE" => Request::OfferSavedChat {
                    message: payload.clone(),
                },
                "DRAFT" => Request::OfferDraft {
                    message: payload.clone(),
                },
                "DRAFT-SET" => Request::OfferDraftSet {
                    count: 2,
                    instruction: "payload".into(),
                },
                "RESUME" => Request::OfferResume {
                    revision: 6,
                    sha256: digest,
                },
                _ => unreachable!(),
            };
            let offer = |kind: &str, conversation: &str, sha256| Reply::ChatOffer {
                session: SESSION.into(),
                conversation: conversation.into(),
                phrase: format!("{kind}-ONCE deadbeef"),
                destination: "local".into(),
                sha256,
            };
            for kind in ["SAVE", "DRAFT", "DRAFT-SET", "RESUME"] {
                assert!(matches!(
                    exchange(request(kind), offer(kind, SESSION, digest)),
                    Ok(Reply::ChatOffer { .. })
                ));
                rejects(exchange(request(kind), offer(kind, OTHER, digest)));
                rejects(exchange(
                    request(kind),
                    offer(kind, &SESSION.to_uppercase(), digest),
                ));
                rejects(exchange(request(kind), offer(kind, SESSION, [0; 32])));
                for other in [
                    "SAVE",
                    "DRAFT",
                    "DRAFT-SET",
                    "RESUME",
                    "CHAT",
                    "CONTEXT",
                    "WRITE",
                ] {
                    if other != kind {
                        rejects(exchange(request(kind), offer(other, SESSION, digest)));
                    }
                }
                rejects(exchange(request("CHAT"), offer(kind, OTHER, digest)));
            }
            rejects(exchange(request("CHAT"), offer("CHAT", SESSION, digest)));
            for revision in [0, 7, 8] {
                rejects(exchange(
                    Request::OfferResume {
                        revision,
                        sha256: digest,
                    },
                    offer("RESUME", SESSION, digest),
                ));
            }
        }

        #[test]
        fn draft_sets_bind_the_composed_prompt_and_only_named_scratch_files() {
            assert_eq!(draft_name(1, 0), Some("draft.txt"));
            assert_eq!(draft_name(1, 1), None);
            let instruction = "  write two versions\n";
            let prompt = draft_set_prompt(2, instruction).unwrap();
            assert!(prompt.ends_with(instruction));
            let offer = |count, phrase: &str, reviewed: &str| {
                exchange(
                    Request::OfferDraftSet {
                        count,
                        instruction: instruction.into(),
                    },
                    Reply::ChatOffer {
                        session: SESSION.into(),
                        conversation: SESSION.into(),
                        phrase: phrase.into(),
                        destination: "local".into(),
                        sha256: review_digest(reviewed.as_bytes()),
                    },
                )
            };
            let phrase = "DRAFT-SET-ONCE deadbeef";
            rejects(offer(2, phrase, instruction));
            rejects(offer(3, phrase, &prompt));
            rejects(offer(2, "DRAFT-SET-ONCE DEADBEEF", &prompt));
            for count in [0, 1, 5, u32::MAX] {
                assert_eq!(draft_set_prompt(count, instruction), None);
                rejects(offer(count, phrase, &prompt));
            }
            for count in 2..=4 {
                let prompt = draft_set_prompt(count, instruction).unwrap();
                assert!(!prompt.contains("draft.txt"));
                for index in 0..count {
                    let name = format!("draft-{}.txt", index + 1);
                    assert_eq!(draft_name(count, index), Some(name.as_str()));
                    assert_eq!(prompt.matches(&name).count(), 1);
                }
                assert_eq!(draft_name(count, count), None);
                assert!(!prompt.contains(&format!("draft-{}.txt", count + 1)));
                assert!(matches!(
                    offer(count, phrase, &prompt),
                    Ok(Reply::ChatOffer { .. })
                ));
            }
        }

        #[test]
        fn draft_set_limits_include_the_wrapper_and_utf8_bytes() {
            for invalid in ["", " \n", "\t!run", "\n /command", "text\0more"] {
                assert_eq!(draft_set_prompt(2, invalid), None);
            }
            let overhead = draft_set_prompt(4, "a").unwrap().len() - 1;
            let mut instruction = "a".repeat(4096 - overhead);
            assert_eq!(draft_set_prompt(4, &instruction).unwrap().len(), 4096);
            instruction.pop();
            instruction.push('é');
            assert_eq!(draft_set_prompt(4, &instruction), None);
        }

        #[test]
        fn resume_binds_the_preview_not_just_the_new_message() {
            let preview = |revision, text: &str| {
                exchange(
                    Request::PrepareResume {
                        session: SESSION.into(),
                        message: "next".into(),
                    },
                    Reply::ReviewBundle {
                        revision,
                        bytes: 8,
                        sha256: review_digest(b"old\nnext"),
                        text: text.into(),
                    },
                )
            };
            assert!(matches!(
                preview(7, "old\nnext"),
                Ok(Reply::ReviewBundle { text, .. }) if text == "old\nnext"
            ));
            rejects(preview(6, "old\nnext"));
            rejects(preview(7, "new\nnext"));
            rejects(preview(7, "next"));
        }

        #[test]
        fn draft_diff_cannot_substitute_a_target_or_restore_an_old_payload() {
            let preview = |paths: &[&str], text: &str| {
                exchange(
                    Request::StageDraft {
                        session: SESSION.into(),
                        version: 4,
                        path: "원본.rs".into(),
                    },
                    Reply::EditPreview {
                        session: SESSION.into(),
                        root: "/project".into(),
                        paths: paths.iter().map(|s| s.to_string()).collect(),
                        sha256: review_digest(b"+ok"),
                        bytes: text.len() as u64,
                        text: text.into(),
                    },
                )
            };
            assert!(matches!(
                preview(&["원본.rs"], "+ok"),
                Ok(Reply::EditPreview { .. })
            ));
            rejects(preview(&["other.rs"], "+ok"));
            rejects(preview(&["원본.rs", "other.rs"], "+ok"));
            rejects(preview(&["원본.rs"], "+no"));
        }

        #[test]
        fn draft_set_preview_binds_every_target_in_order_to_one_session_and_diff() {
            let preview = |targets: &[&str], version, session: &str, paths: &[&str], text: &str| {
                exchange(
                    Request::StageDraftSet {
                        session: SESSION.into(),
                        version,
                        paths: targets.iter().map(|p| p.to_string()).collect(),
                    },
                    Reply::EditPreview {
                        session: session.into(),
                        root: "/project".into(),
                        paths: paths.iter().map(|p| p.to_string()).collect(),
                        bytes: text.len() as u64,
                        sha256: review_digest(b"+ok"),
                        text: text.into(),
                    },
                )
            };
            let targets = &["src/b", "a"];
            assert!(matches!(
                preview(targets, 4, SESSION, targets, "+ok"),
                Ok(Reply::EditPreview { text, .. }) if text == "+ok"
            ));
            rejects(preview(targets, 0, SESSION, targets, "+ok"));
            rejects(preview(targets, 4, OTHER, targets, "+ok"));
            rejects(preview(targets, 4, SESSION, targets, "+no"));
            rejects(preview(targets, 4, SESSION, &["a", "src/b"], "+ok"));
            rejects(preview(targets, 4, SESSION, &["src/b", "other"], "+ok"));
            rejects(preview(targets, 4, SESSION, &["src/b"], "+ok"));
            for bad in [
                &[][..],
                &["a"],
                &["a", "a"],
                &["a", ""],
                &["a", "/b"],
                &["../a", "b"],
                &["a", "b", "c", "d", "e"],
            ] {
                rejects(preview(bad, 4, SESSION, bad, "+ok"));
            }
        }

        fn status() -> Request {
            Request::DraftStatus {
                session: SESSION.into(),
            }
        }

        fn approval(session: &str, call: &str, phrase: &str, text: &str) -> Reply {
            Reply::DraftApproval {
                session: session.into(),
                call: call.into(),
                part: None,
                phrase: phrase.into(),
                bytes: text.len() as u64,
                sha256: review_digest(text.as_bytes()),
                text: text.into(),
            }
        }

        #[test]
        fn draft_part_cannot_claim_a_single_or_an_out_of_range_scratch_file() {
            let single = approval(SESSION, "tool", WRITE, "ok");
            let header = serde_json::to_value(&single).unwrap();
            assert!(header["DraftApproval"].get("part").is_none());
            let draft = |session, index, count| {
                let mut reply = approval(session, "tool", WRITE, "ok");
                let Reply::DraftApproval { part, .. } = &mut reply else {
                    unreachable!()
                };
                *part = Some(DraftPart { index, count });
                exchange(status(), reply)
            };
            assert!(matches!(
                draft(SESSION, 3, 4),
                Ok(Reply::DraftApproval {
                    part: Some(DraftPart { index: 3, count: 4 }),
                    ..
                })
            ));
            rejects(draft(OTHER, 0, 2));
            for (index, count) in [(0, 0), (0, 1), (2, 2), (4, 4), (0, 5), (u32::MAX, 3)] {
                rejects(draft(SESSION, index, count));
            }
        }

        #[test]
        fn draft_set_decisions_require_a_valid_part_and_the_same_session() {
            let ack = |index, count, input: &str, id: &str| {
                exchange(
                    Request::DecideDraftPart {
                        session: SESSION.into(),
                        call: "tool".into(),
                        sha256: review_digest(b"ok"),
                        input: input.into(),
                        part: DraftPart { index, count },
                    },
                    Reply::Acknowledged { id: id.into() },
                )
            };
            assert!(matches!(
                ack(1, 2, WRITE, SESSION),
                Ok(Reply::Acknowledged { .. })
            ));
            rejects(ack(1, 2, WRITE, OTHER));
            rejects(ack(1, 2, "DRAFT-SET-ONCE deadbeef", SESSION));
            rejects(ack(0, 1, WRITE, SESSION));
            rejects(ack(2, 2, WRITE, SESSION));
            rejects(ack(0, 5, WRITE, SESSION));
        }

        #[test]
        fn draft_requires_a_matching_call_and_separate_write_decision() {
            let draft = |call: &str| approval(SESSION, call, WRITE, "é\n");
            let decide = |call: &str, input: &str| Request::DecideDraft {
                session: SESSION.into(),
                call: call.into(),
                sha256: review_digest("é\n".as_bytes()),
                input: input.into(),
            };
            let ack = |session: &str| Reply::Acknowledged { id: session.into() };
            let call = "aZ0-_";
            assert!(matches!(
                exchange(status(), draft(call)),
                Ok(Reply::DraftApproval { text, .. }) if text == "é\n"
            ));
            assert!(matches!(
                exchange(decide(call, WRITE), ack(SESSION)),
                Ok(Reply::Acknowledged { .. })
            ));
            rejects(exchange(status(), approval(OTHER, call, WRITE, "é\n")));
            rejects(exchange(decide(call, WRITE), ack(OTHER)));
            rejects(exchange(status(), ack(SESSION)));
            rejects(exchange(decide(call, WRITE), draft(call)));
            for phrase in [
                "DRAFT-ONCE deadbeef",
                "WRITE-ONCE DEADBEEF",
                "WRITE-ONCE deadbeef\n",
            ] {
                rejects(exchange(status(), approval(SESSION, call, phrase, "é\n")));
                rejects(exchange(decide(call, phrase), ack(SESSION)));
            }
            assert!(valid_tool_call(&"a".repeat(128)));
            for bad in ["", "a/b", "é", "a\n", &"a".repeat(129)] {
                rejects(exchange(status(), draft(bad)));
                rejects(exchange(decide(bad, WRITE), ack(SESSION)));
            }
        }

        #[test]
        fn draft_requires_exact_bounded_raw_utf8_even_when_digest_matches() {
            use std::os::unix::net::UnixStream;
            let raw = |bytes: u64, hashed: &[u8], body: Option<&[u8]>| {
                let (mut client, mut server) = UnixStream::pair().unwrap();
                let header = Reply::DraftApproval {
                    session: SESSION.into(),
                    call: "id".into(),
                    part: None,
                    phrase: WRITE.into(),
                    sha256: review_digest(hashed),
                    bytes,
                    text: String::new(),
                };
                send(&mut server, 7, header, MAX_REPLY).unwrap();
                if let Some(body) = body {
                    write_block(&mut server, body, MAX_TEXT).unwrap();
                }
                server.shutdown(std::net::Shutdown::Write).unwrap();
                call(&mut client, 7, status())
            };
            rejects(raw(2, b"ok", None));
            rejects(raw(2, b"ok", Some(b"no")));
            rejects(raw(1, b"ok", Some(b"ok")));
            rejects(raw(3, b"ok", Some(b"ok")));
            rejects(raw(0, b"", Some(b"")));
            rejects(raw(u64::MAX, b"ok", Some(b"ok")));
            rejects(raw(1, b"\0", Some(b"\0")));
            rejects(raw(1, b"\xff", Some(b"\xff")));
        }
    }

    #[cfg(unix)]
    #[test]
    fn provider_status_requires_a_local_endpoint_and_explicit_typed_hold() {
        let status = |port, model: &str, hold| Reply::ProviderStatus {
            port,
            model: model.into(),
            hold,
        };
        for hold in [None, Some(ProviderHold::RateLimit)] {
            assert!(matches!(
                exchange(Request::ProviderStatus, status(1024, "local-1:2", hold)),
                Ok(Reply::ProviderStatus { hold: actual, .. }) if actual == hold
            ));
        }
        rejects(exchange(Request::ProviderStatus, Reply::Checked));
        rejects(exchange(
            Request::ProviderStatus,
            status(1023, "local", None),
        ));
        for model in ["", "-local", "a..b", "a/b", "bad\nmodel", &"a".repeat(97)] {
            rejects(exchange(Request::ProviderStatus, status(1024, model, None)));
        }
        for invalid in [
            r#"{"ProviderStatus":{"port":1024,"model":"local"}}"#,
            r#"{"ProviderStatus":{"port":1024,"model":"local","hold":"HTTP 402"}}"#,
            r#"{"ProviderStatus":{"port":1024,"model":"local","hold":null,"error":"text"}}"#,
        ] {
            assert!(serde_json::from_str::<Reply>(invalid).is_err());
        }
    }

    #[cfg(unix)]
    mod history {
        use super::*;

        fn text(query: TextQuery) -> Request {
            Request::Text {
                source: TextSource::Transcript { document: 2 },
                query,
            }
        }

        #[test]
        fn native_ranges_bind_both_endpoints_to_a_bounded_immutable_page() {
            let query = || TextQuery::Utf16Range {
                offset: 10,
                bytes: 7,
                location: 1,
                length: 2,
            };
            let range = || Reply::TextRange { from: 13, to: 17 };
            assert!(matches!(
                exchange(text(query()), range()),
                Ok(Reply::TextRange { .. })
            ));
            for (from, to) in [(9, 13), (10, 14), (14, 16), (13, 12), (13, 13), (13, 18)] {
                rejects(exchange(text(query()), Reply::TextRange { from, to }));
            }
            for source in [
                TextSource::Transcript { document: 7 },
                TextSource::Piece {
                    document: 2,
                    index: MAX_BLOCKS,
                },
                TextSource::Turn {
                    session: "session".into(),
                    version: 1,
                },
                TextSource::TurnPin { pin: 3, bytes: 16 },
            ] {
                rejects(exchange(
                    Request::Text {
                        source,
                        query: query(),
                    },
                    range(),
                ));
            }
            for (offset, bytes) in [(10, TURN_PAGE as u32 + 1), (u64::MAX, 7)] {
                rejects(exchange(
                    text(TextQuery::Utf16Range {
                        offset,
                        bytes,
                        location: 1,
                        length: 2,
                    }),
                    range(),
                ));
            }
        }

        #[test]
        fn continued_receipt_opens_only_its_requested_projection() {
            let path = "/records/11111111-1111-4111-8111-111111111111.review";
            let original = "22222222-2222-4222-8222-222222222222";
            let open = || Request::OpenReviewTranscript { path: path.into() };
            let reply = |session: &str, document, blocks| Reply::Transcript {
                document,
                session: session.into(),
                leaf: "0000000a".into(),
                digest: [5; 32],
                bytes: 120,
                blocks,
            };
            assert!(matches!(
                exchange(open(), reply(original, 7, 4)),
                Ok(Reply::Transcript { .. })
            ));
            rejects(exchange(open(), reply(original, 6, 4)));
            rejects(exchange(open(), reply(original, 7, 3)));
            rejects(exchange(open(), reply("unrelated", 7, 4)));
            rejects(exchange(
                Request::OpenReviewExcerpts { path: path.into() },
                reply(original, 7, 4),
            ));
            rejects(exchange(
                Request::OpenReviewTranscript {
                    path: "/records/unbound.jsonl".into(),
                },
                reply(original, 7, 4),
            ));
        }

        #[test]
        fn pinned_text_cannot_extend_or_rebind_a_selection() {
            let session = "11111111-2222-4333-8444-555555555555";
            let request = || Request::PinTurn {
                session: session.into(),
                version: 3,
                partial_copy: false,
            };
            let reply = |pin, version, from| Reply::TurnPin {
                pin,
                session: session.into(),
                version,
                bytes: 3,
                content: TurnContent::MissingTail { from },
            };
            rejects(exchange(request(), reply(6, 3, 3)));
            rejects(exchange(request(), reply(7, 2, 3)));
            rejects(exchange(request(), reply(7, 3, 4)));
            let read = |pin| Request::Text {
                source: TextSource::TurnPin { pin, bytes: 3 },
                query: TextQuery::Page { from: 0 },
            };
            let page = |total| Reply::Preview {
                path: String::new(),
                offset: 0,
                total,
                cursor: 7,
                text: "앞".into(),
            };
            rejects(exchange(read(7), page(3)));
            rejects(exchange(read(4), page(6)));
            assert!(
                matches!(exchange(read(4),page(3)).unwrap(),Reply::Preview{text,..} if text=="앞")
            );
        }

        #[test]
        fn branch_pages_bind_generation_position_and_exact_remaining_count() {
            let tip = BranchTip {
                leaf: "abcd0123".into(),
                depth: 1,
                messages: 0,
            };
            let page = |catalog, first, total, entries| Reply::Branches {
                catalog,
                session: "sample".into(),
                digest: [1; 32],
                first,
                total,
                entries,
            };
            let list = || Request::ListBranches {
                path: "/sample.jsonl".into(),
            };
            let next = || Request::BranchPage {
                catalog: 2,
                first: 1,
            };
            assert!(matches!(
                exchange(next(), page(2, 1, 1, vec![])),
                Ok(Reply::Branches { entries, .. }) if entries.is_empty()
            ));
            rejects(exchange(list(), page(2, 0, 1, vec![tip.clone()])));
            rejects(exchange(list(), page(7, 1, 1, vec![])));
            rejects(exchange(next(), page(3, 1, 1, vec![])));
            rejects(exchange(next(), page(2, 0, 1, vec![tip.clone()])));
            rejects(exchange(next(), page(2, 1, 2, vec![])));
            rejects(exchange(list(), page(7, 0, 0, vec![])));
            rejects(exchange(
                list(),
                page(7, 0, 2, vec![tip.clone(), tip.clone()]),
            ));
            for (leaf, depth, messages) in [
                ("abcd012G", 1, 1),
                ("ABCD0123", 1, 1),
                ("abcd0123", 0, 0),
                ("abcd0123", 1, 2),
                ("abcd0123", 65_537, 0),
            ] {
                let entry = BranchTip {
                    leaf: leaf.into(),
                    depth,
                    messages,
                };
                rejects(exchange(list(), page(7, 0, 1, vec![entry])));
            }
        }

        #[test]
        fn branch_open_binds_leaf_digest_and_document_generation() {
            let open = |document, leaf: &str, digest| {
                exchange(
                    Request::OpenBranch {
                        catalog: 2,
                        leaf: "00000001".into(),
                        digest: [3; 32],
                    },
                    Reply::Transcript {
                        document,
                        session: "sample".into(),
                        leaf: leaf.into(),
                        digest,
                        bytes: 4,
                        blocks: 1,
                    },
                )
            };
            assert!(matches!(
                open(7, "00000001", [3; 32]),
                Ok(Reply::Transcript { document: 7, .. })
            ));
            rejects(open(2, "00000001", [3; 32]));
            rejects(open(7, "00000002", [3; 32]));
            rejects(open(7, "00000001", [4; 32]));
        }

        #[test]
        fn excerpts_bind_the_selected_snapshot_and_never_replace_a_strict_open() {
            let branch = |catalog| Request::OpenBranchExcerpts {
                catalog,
                leaf: "00000001".into(),
                digest: [3; 32],
            };
            let opened = |document, leaf: &str, digest| Reply::Excerpts {
                document,
                session: "sample".into(),
                leaf: leaf.into(),
                digest,
                coverage: Coverage::Partial,
                pieces: 2,
                gaps: 1,
                bytes: 4,
            };
            let snapshot = || opened(7, "00000001", [3; 32]);
            assert!(matches!(
                exchange(branch(2), snapshot()),
                Ok(Reply::Excerpts { document: 7, .. })
            ));
            rejects(exchange(branch(0), snapshot()));
            rejects(exchange(branch(7), snapshot()));
            rejects(exchange(branch(2), opened(2, "00000001", [3; 32])));
            rejects(exchange(branch(2), opened(7, "00000002", [3; 32])));
            rejects(exchange(branch(2), opened(7, "00000001", [4; 32])));
            rejects(exchange(
                Request::OpenExcerpts {
                    path: "/sample.jsonl".into(),
                    leaf: Some("00000002".into()),
                },
                snapshot(),
            ));
            rejects(exchange(
                Request::OpenTranscript {
                    path: "/sample.jsonl".into(),
                    leaf: None,
                },
                snapshot(),
            ));
        }

        #[test]
        fn excerpt_counts_allow_all_gaps_but_cannot_invent_visible_bytes() {
            use Coverage::{Partial, TextOnly, Unknown};
            let open = |coverage, pieces, gaps, bytes| {
                exchange(
                    Request::OpenExcerpts {
                        path: "/sample.jsonl".into(),
                        leaf: None,
                    },
                    Reply::Excerpts {
                        document: 7,
                        session: "sample".into(),
                        leaf: "00000001".into(),
                        digest: [3; 32],
                        coverage,
                        pieces,
                        gaps,
                        bytes,
                    },
                )
            };
            assert!(matches!(
                open(Unknown, 2, 2, 0),
                Ok(Reply::Excerpts { bytes: 0, .. })
            ));
            for (coverage, pieces, gaps, bytes) in [
                (TextOnly, 0, 0, 0),
                (TextOnly, MAX_BLOCKS + 1, 0, MAX_DOCUMENT),
                (TextOnly, 2, 1, 2),
                (Partial, 1, 0, 1),
                (Unknown, 1, 0, 1),
                (Unknown, 1, 2, 0),
                (Partial, 2, 2, 1),
                (Partial, 3, 1, 1),
                (TextOnly, 1, 0, MAX_DOCUMENT + 1),
            ] {
                rejects(open(coverage, pieces, gaps, bytes));
            }
        }

        #[test]
        fn piece_pages_bind_position_and_bound_the_visible_payload_per_page() {
            use PieceKind::{Assistant, Thinking};
            let piece = |kind, bytes| PieceInfo {
                id: "00000001".into(),
                kind,
                bytes,
            };
            let page = |document, first, total, entries| {
                exchange(
                    Request::Pieces {
                        document: 2,
                        first: 1,
                    },
                    Reply::Pieces {
                        document,
                        first,
                        total,
                        entries,
                    },
                )
            };
            let entries = vec![piece(Thinking, 0), piece(Assistant, 3)];
            assert!(matches!(
                page(2, 1, 3, entries.clone()),
                Ok(Reply::Pieces { entries: rows, .. }) if rows == entries
            ));
            assert!(matches!(
                page(2, 1, 1, vec![]),
                Ok(Reply::Pieces { entries, .. }) if entries.is_empty()
            ));
            rejects(page(3, 1, 3, entries.clone()));
            rejects(page(2, 0, 2, entries.clone()));
            rejects(page(2, 1, 4, entries));
            rejects(page(2, 1, 2, vec![piece(Thinking, 1)]));
            rejects(page(2, 1, 2, vec![piece(Assistant, 0)]));
            rejects(page(
                2,
                1,
                3,
                vec![piece(Assistant, MAX_DOCUMENT), piece(Assistant, 1)],
            ));
            let mut invalid = piece(Assistant, 1);
            invalid.id = "0000000G".into();
            rejects(page(2, 1, 2, vec![invalid]));
        }

        #[test]
        fn piece_reads_require_a_live_generation_valid_index_and_nonempty_source() {
            let read = |document, index, query| Request::Text {
                source: TextSource::Piece { document, index },
                query,
            };
            let copy = || TextQuery::Copy { from: 0, to: 2 };
            let preview = |total, text: &str| Reply::Preview {
                path: String::new(),
                cursor: 7,
                offset: 0,
                total,
                text: text.into(),
            };
            assert!(matches!(
                exchange(read(2, MAX_BLOCKS - 1, copy()), preview(2, "é")),
                Ok(Reply::Preview { text, .. }) if text == "é"
            ));
            rejects(exchange(read(2, 0, copy()), preview(2, "a")));
            rejects(exchange(
                read(2, 0, TextQuery::Page { from: 0 }),
                preview(0, ""),
            ));
            for (document, index) in [(0, 0), (7, 0), (2, MAX_BLOCKS)] {
                rejects(exchange(read(document, index, copy()), preview(2, "é")));
                rejects(exchange(
                    read(
                        document,
                        index,
                        TextQuery::Find {
                            from: 0,
                            query: "a".into(),
                        },
                    ),
                    Reply::TextMatch { range: None },
                ));
            }
            rejects(exchange(
                read(2, 0, TextQuery::Blocks { first: 0 }),
                Reply::Blocks { entries: vec![] },
            ));
            rejects(exchange(
                read(2, 0, TextQuery::Locate { at: 0 }),
                Reply::Located {
                    index: 0,
                    block: TextBlock {
                        id: "00000001".into(),
                        user: true,
                        start: 0,
                        end: 1,
                    },
                },
            ));
        }

        #[test]
        fn reverse_match_uses_byte_length_and_exclusive_upper_boundary() {
            let find = |before, range| {
                exchange(
                    text(TextQuery::FindPrevious {
                        before,
                        query: "é".into(),
                    }),
                    Reply::TextMatch { range },
                )
            };
            assert!(matches!(
                find(3, Some((1, 3))),
                Ok(Reply::TextMatch {
                    range: Some((1, 3))
                })
            ));
            rejects(find(2, Some((1, 3))));
            rejects(find(3, Some((2, 3))));
            rejects(find(3, Some((3, 1))));
            rejects(find(u64::MAX, None));
        }

        #[test]
        fn previous_page_must_end_at_requested_byte_without_splitting_utf8() {
            use std::os::unix::net::UnixStream;
            let read = |before, offset, total, cursor, raw: &[u8]| {
                let (mut client, mut server) = UnixStream::pair().unwrap();
                let reply = Reply::Preview {
                    path: String::new(),
                    offset,
                    total,
                    cursor,
                    text: String::new(),
                };
                send(&mut server, 7, reply, MAX_REPLY).unwrap();
                write_block(&mut server, raw, MAX_TEXT).unwrap();
                server.shutdown(std::net::Shutdown::Write).unwrap();
                call(&mut client, 7, text(TextQuery::PreviousPage { before }))
            };
            assert!(matches!(
                read(0, 0, 4, 7, b""),
                Ok(Reply::Preview { text, .. }) if text.is_empty()
            ));
            let end = TURN_PAGE as u64 + 1;
            assert!(matches!(
                read(end, 4, end, 7, &vec![b'x'; TURN_PAGE - 3]),
                Ok(Reply::Preview { offset: 4, .. })
            ));
            rejects(read(2, 0, 2, 6, b"ab"));
            rejects(read(2, 0, 1, 7, b"ab"));
            rejects(read(2, 0, 2, 7, b"a"));
            rejects(read(2, 0, 3, 7, b"abc"));
            rejects(read(2, 0, 2, 7, b"a\0"));
            rejects(read(2, 0, 2, 7, b"a\xc3"));
            rejects(read(end, 5, end, 7, &vec![b'x'; TURN_PAGE - 4]));
        }

        #[test]
        fn viewport_binds_the_document_range_and_every_visible_seam() {
            let forward = |at| text(TextQuery::Viewport { at });
            let back = |before| text(TextQuery::PreviousViewport { before });
            let page = |document, cursor, offset, total, bounds: &[(u64, u64)], raw: &str| {
                Reply::Viewport {
                    document,
                    cursor,
                    offset,
                    total,
                    first: 0,
                    blocks: bounds
                        .iter()
                        .enumerate()
                        .map(|(i, &(start, end))| TextBlock {
                            id: format!("{i:08x}"),
                            user: i == 0,
                            start,
                            end,
                        })
                        .collect(),
                    text: raw.into(),
                }
            };
            let valid = || page(2, 7, 1, 5, &[(0, 4), (4, 5)], "한x");
            assert!(
                matches!(exchange(forward(3), valid()), Ok(Reply::Viewport { text, .. }) if text == "한x")
            );
            rejects(exchange(forward(4), valid()));
            rejects(exchange(back(5), valid()));
            rejects(exchange(back(4), page(2, 7, 0, 5, &[(0, 5)], "abc")));
            rejects(exchange(
                Request::Text {
                    source: TextSource::Piece {
                        document: 2,
                        index: 0,
                    },
                    query: TextQuery::Viewport { at: 1 },
                },
                valid(),
            ));
            for bad in [
                page(1, 7, 1, 5, &[(0, 5)], "한x"),
                page(2, 6, 1, 5, &[(0, 5)], "한x"),
                page(2, 7, 1, 5, &[(0, 5)], "한"),
                page(2, 7, 1, 5, &[(0, 2), (2, 5)], "한x"),
                page(2, 7, 1, 5, &[(0, 3), (4, 5)], "한x"),
                page(2, 7, 1, 5, &[(0, 4)], "한x"),
                page(2, 7, 1, 5, &[(0, 5)], "한\0"),
                page(2, 7, 1, 6, &[(0, 5), (5, 6)], "한x"),
                page(2, 7, u64::MAX, 5, &[(0, 5)], ""),
                page(2, 7, 1, 5, &[], ""),
            ] {
                rejects(exchange(forward(1), bad));
            }
        }

        #[test]
        fn location_requires_the_containing_transcript_block_at_a_seam() {
            let query = || TextQuery::Locate { at: 4 };
            let located = |index, start, end| Reply::Located {
                index,
                block: TextBlock {
                    id: "00000002".into(),
                    user: false,
                    start,
                    end,
                },
            };
            assert!(matches!(
                exchange(text(query()), located(1, 4, 6)),
                Ok(Reply::Located { index: 1, .. })
            ));
            rejects(exchange(text(query()), located(0, 0, 4)));
            rejects(exchange(text(query()), located(1, 5, 6)));
            rejects(exchange(text(query()), located(1, 4, MAX_DOCUMENT + 1)));
            rejects(exchange(
                Request::Text {
                    source: TextSource::Turn {
                        session: "sample".into(),
                        version: 1,
                    },
                    query: query(),
                },
                located(1, 4, 6),
            ));
        }
    }

    #[cfg(unix)]
    #[test]
    fn hub_snapshot_rejects_wrong_area_or_impossible_counts() {
        let request = || Request::HubSnapshot {
            area: HubArea::Jobs,
            path: "jobs.json".into(),
        };
        for report in [
            HubReport::Workers(WorkerSummary::default()),
            HubReport::Jobs(JobSummary {
                needs_ack: 1,
                ..JobSummary::default()
            }),
            HubReport::Jobs(JobSummary {
                total: 1025,
                ..JobSummary::default()
            }),
        ] {
            assert_eq!(
                exchange(request(), Reply::HubSnapshot(report))
                    .unwrap_err()
                    .kind(),
                ErrorKind::InvalidData
            );
        }
        // Job flags may overlap, unlike worker and work states.
        let jobs = HubReport::Jobs(JobSummary {
            total: 1,
            enabled: 1,
            dry_run: 1,
            ..JobSummary::default()
        });
        assert!(matches!(
            exchange(request(), Reply::HubSnapshot(jobs.clone())),
            Ok(Reply::HubSnapshot(report)) if report == jobs
        ));
    }

    #[cfg(unix)]
    mod checks {
        use super::*;

        const SESSION: &str = "a1b2c3d4-0000-4000-8000-000000000000";

        #[test]
        fn approval_binds_exact_manifest_and_requested_selection() {
            let manifest = serde_json::to_string(&(
                "check-copy-v1",
                "/root",
                "/usr/bin/tool",
                [1u8; 32],
                ["--flag"],
                [CheckFile {
                    path: "a".into(),
                    bytes: 3,
                    sha256: [2; 32],
                }],
                "/receipt",
            ))
            .unwrap();
            let digest = review_digest(manifest.as_bytes());
            let padded = format!("{manifest} ");
            let extended = format!("{},null]", manifest.strip_suffix(']').unwrap());
            for suggested in [false, true] {
                let submit = |path: &str, arg: &str, text: &str, sha256| {
                    let tool = "/bin/tool".into();
                    let paths = vec![path.into()];
                    let args = vec![arg.into()];
                    let request = if suggested {
                        Request::OfferSuggestedCheck {
                            session: "12345678-0000-4000-8000-000000000000".into(),
                            version: 2,
                            tool,
                            paths,
                            args,
                        }
                    } else {
                        Request::OfferCheck { tool, paths, args }
                    };
                    exchange(
                        request,
                        Reply::CheckOffer {
                            session: SESSION.into(),
                            phrase: "CHECK-ONCE 12345678".into(),
                            sha256,
                            manifest: text.into(),
                        },
                    )
                };
                assert!(matches!(
                    submit("a", "--flag", &manifest, digest),
                    Ok(Reply::CheckOffer { .. })
                ));
                rejects(submit("b", "--flag", &manifest, digest));
                rejects(submit("a", "--other", &manifest, digest));
                rejects(submit("a", "--flag", &manifest, [0; 32]));
                rejects(submit(
                    "a",
                    "--flag",
                    &padded,
                    review_digest(padded.as_bytes()),
                ));
                rejects(submit(
                    "a",
                    "--flag",
                    &extended,
                    review_digest(extended.as_bytes()),
                ));
                rejects(submit("a", "--flag", "[]", review_digest(b"[]")));
            }
        }

        const PARENT: &str = "12345678-0000-4000-8000-000000000000";
        const EDIT_PHRASE: &str = "CHECK-EDIT-ONCE a1b2c3d4";

        fn edit_request(indices: &[u32], paths: &[&str]) -> Request {
            Request::OfferEditCheck {
                session: PARENT.into(),
                sha256: [3; 32],
                indices: indices.into(),
                paths: paths.iter().map(|p| p.to_string()).collect(),
                tool: "/usr/bin/tool".into(),
                args: vec!["--flag".into()],
            }
        }

        fn edit_manifest(indices: &[u32], paths: &[&str]) -> String {
            let files: Vec<_> = paths
                .iter()
                .map(|path| CheckFile {
                    path: path.to_string(),
                    bytes: 3,
                    sha256: [2; 32],
                })
                .collect();
            serde_json::to_string(&(
                "check-edit-v1",
                "/root",
                "/usr/bin/tool",
                [1u8; 32],
                ["--flag"],
                files,
                "/receipt",
                (PARENT, [3u8; 32], indices),
            ))
            .unwrap()
        }

        fn edit_offer(manifest: String) -> Reply {
            Reply::CheckOffer {
                session: SESSION.into(),
                phrase: EDIT_PHRASE.into(),
                sha256: review_digest(manifest.as_bytes()),
                manifest,
            }
        }

        #[test]
        fn edit_check_binds_the_parent_preview_and_ordered_subset() {
            let paths = &["src/b", "a"];
            let request = || edit_request(&[0, 2], paths);
            let manifest = edit_manifest(&[0, 2], paths);
            let submit = |text| exchange(request(), edit_offer(text));
            assert!(matches!(
                submit(manifest.clone()),
                Ok(Reply::CheckOffer { .. })
            ));
            for forged in [
                edit_manifest(&[0, 1], paths),
                edit_manifest(&[0, 2], &["a", "src/b"]),
                edit_manifest(&[0, 2], &["src/b", "other"]),
                edit_manifest(&[0, 2], &["src/b"]),
                manifest.replace(PARENT, SESSION),
                manifest.replace("[3,3,", "[4,3,"),
                manifest.replace("--flag", "--other"),
                manifest.replace("check-edit-v1", "check-copy-v1"),
                manifest.replace("/usr/bin/tool", "/usr/bin/other"),
                manifest.replace("\"bytes\":3", &format!("\"bytes\":{MAX_TEXT}")),
                manifest.replace("\"bytes\":3", "\"bytes\":3,\"bytes\":3"),
                manifest.replace("src/b", "src\\/b"),
                format!("{manifest} "),
                "[]".into(),
            ] {
                rejects(submit(forged));
            }
            let digest = review_digest(manifest.as_bytes());
            for (session, phrase, sha256) in [
                (PARENT, EDIT_PHRASE, digest),
                (SESSION, "CHECK-ONCE a1b2c3d4", digest),
                (SESSION, "CHECK-EDIT-ONCE A1B2C3D4", digest),
                (SESSION, EDIT_PHRASE, [0; 32]),
            ] {
                rejects(exchange(
                    request(),
                    Reply::CheckOffer {
                        session: session.into(),
                        phrase: phrase.into(),
                        sha256,
                        manifest: manifest.clone(),
                    },
                ));
            }
        }

        #[test]
        fn edit_check_rejects_invalid_subsets_even_if_echoed() {
            for (indices, paths) in [
                (&[][..], &[][..]),
                (&[1], &["a", "b"]),
                (&[1, 1], &["a", "b"]),
                (&[2, 1], &["a", "b"]),
                (&[MAX_REVIEW_FILES as u32], &["a"]),
                (&[0, 1], &["a", "a"]),
                (&[0], &["../a"]),
                (&[0], &["a//b"]),
            ] {
                rejects(exchange(
                    edit_request(indices, paths),
                    edit_offer(edit_manifest(indices, paths)),
                ));
            }
        }

        #[test]
        fn stop_cannot_claim_an_exit_without_evidence() {
            let status = CheckInfo {
                session: SESSION.into(),
                phase: CheckPhase::Finished,
                started: true,
                exit: Some(2),
                bytes: 0,
                cause: None,
                storage_failed: true,
            };
            let stop = |info| {
                exchange(
                    Request::StopCheck {
                        session: SESSION.into(),
                    },
                    Reply::CheckStatus(info),
                )
            };
            assert!(matches!(stop(status.clone()), Ok(Reply::CheckStatus(s)) if s == status));
            for invalid in [
                CheckInfo {
                    started: false,
                    ..status.clone()
                },
                CheckInfo {
                    exit: None,
                    ..status.clone()
                },
                CheckInfo {
                    exit: Some(-1),
                    ..status.clone()
                },
                CheckInfo {
                    cause: Some(Fault::Deadline),
                    ..status.clone()
                },
                CheckInfo {
                    bytes: MAX_TEXT as u64 + 1,
                    ..status.clone()
                },
                CheckInfo {
                    phase: CheckPhase::Stopping,
                    storage_failed: false,
                    ..status.clone()
                },
                CheckInfo {
                    session: SESSION.replace('a', "b"),
                    ..status
                },
            ] {
                assert_eq!(stop(invalid).unwrap_err().kind(), ErrorKind::InvalidData);
            }
        }

        #[test]
        fn immutable_page_requires_matching_cursor_and_complete_tail() {
            let read = |cursor, offset, total, text: &str| {
                exchange(
                    Request::ReadCheck {
                        session: SESSION.into(),
                        offset: 4,
                    },
                    Reply::Preview {
                        path: SESSION.into(),
                        cursor,
                        offset,
                        total,
                        text: text.into(),
                    },
                )
            };
            assert!(matches!(read(7, 4, 6, "é"), Ok(Reply::Preview { text, .. }) if text == "é"));
            for rejected in [
                read(6, 4, 6, "é"),
                read(7, 3, 5, "é"),
                read(7, 4, 4, ""),
                read(7, 4, 6, "a"),
                read(7, 4, 6, "a\0"),
                read(7, 4, 6, "abc"),
                read(7, 4, MAX_TEXT as u64 + 1, "é"),
            ] {
                assert_eq!(rejected.unwrap_err().kind(), ErrorKind::InvalidData);
            }
        }
    }

    #[test]
    fn cache_ratio_excludes_output_and_does_not_overflow() {
        let mut usage = TokenUsage {
            input: 2,
            output: 12,
            cache_read: 5,
            cache_write: 3,
        };
        assert_eq!(usage.cache_basis_points(), Some(5000));
        usage = TokenUsage {
            input: 0,
            output: 0,
            cache_read: u64::MAX,
            cache_write: 0,
        };
        assert_eq!(usage.cache_basis_points(), Some(10_000));
        usage.output = 1;
        assert_eq!(usage.cache_basis_points(), None);
        usage.cache_read = 0;
        assert_eq!(usage.cache_basis_points(), None);
    }

    #[cfg(unix)]
    #[test]
    fn usage_rejects_stale_or_impossible_reports() {
        use std::os::unix::net::UnixStream;
        let session = "a1b2c3d4-0000-4000-8000-000000000000";
        for (version, bytes, input) in [
            (2, Some(1), 1),
            (3, None, 1),
            (3, Some(0), 1),
            (3, Some(1), u64::MAX),
        ] {
            let (mut client, mut server) = UnixStream::pair().unwrap();
            respond(
                &mut server,
                1,
                Reply::TurnUsage {
                    session: session.into(),
                    version,
                    attempted_body_bytes: bytes,
                    tokens: Some(TokenUsage {
                        input,
                        output: 1,
                        cache_read: 0,
                        cache_write: 0,
                    }),
                },
            )
            .unwrap();
            let request = Request::TurnUsage {
                session: session.into(),
                version: 3,
            };
            assert_eq!(
                call(&mut client, 1, request).unwrap_err().kind(),
                ErrorKind::InvalidData
            );
        }
    }

    #[test]
    fn a_broken_hint_stream_is_not_a_change() {
        let mut hints = &[SESSION_CHANGE, 0][..];
        read_session_change(&mut hints).unwrap();
        assert_eq!(
            read_session_change(&mut hints).unwrap_err().kind(),
            ErrorKind::InvalidData
        );
        assert_eq!(
            read_session_change(&mut hints).unwrap_err().kind(),
            ErrorKind::UnexpectedEof
        );
    }

    #[test]
    fn never_dispatch_stale_or_incomplete_requests() {
        let mut buf = Vec::new();
        send(&mut buf, 1, Request::Check, MAX_REQUEST).unwrap();
        assert!(receive(&mut &buf[..], 2).is_err());
        for end in 0..buf.len() {
            assert!(receive(&mut &buf[..end], 1).is_err());
        }
        assert_eq!(
            receive(&mut &u32::MAX.to_be_bytes()[..], 1)
                .unwrap_err()
                .kind(),
            ErrorKind::InvalidData
        );
        for invalid in [
            r#"{"version":1,"id":1,"body":"Check"}"#,
            r#"{"version":2,"id":1,"body":{"Open":{"path":"/tmp","allow":true}}}"#,
            r#"{"version":2,"id":1,"body":{"PrepareContext":{"source":{"Check":{"session":"s","allow":true}},"instruction":"i"}}}"#,
        ] {
            let bytes = [
                &(invalid.len() as u32).to_be_bytes()[..],
                invalid.as_bytes(),
            ]
            .concat();
            assert!(receive(&mut &bytes[..], 1).is_err());
        }
    }
}
