//! The scheduler: grants units, queues requests and offers freed units.
//!
//! Scheduling works per identity group (linked units are one physical
//! thing). A group is busy while any member has a lease that is offered,
//! held, paused or cleaning; every check of that and the lease insert it
//! guards happen inside the caller's transaction, so one physical thing is
//! never leased twice.
//!
//! The one exception is borrowing (see `interrupt`): a paused lease keeps its
//! group busy, and exactly one more lease, its borrower's, may be written on
//! that group, and only while the paused lease is the group's sole live
//! lease.
//!
//! Health checks that can block (network and custom ones) never run inside
//! a transaction: scheduling reads a cached state and queues a check job for
//! a unit with no fresh result (see `checks`). A request that needs such a
//! unit stays queued until the result comes back; the engine's callers wait
//! for it first ([`Scheduler::acquire_unless_checking`]). Local checks run
//! in place. A healthy result stands for
//! [`checks::HEALTHY_TTL`], an unhealthy one for [`HEALTH_RECHECK_BACKOFF`].

pub mod checks;
mod dispatch;
mod forced;
mod hand;
mod interrupt;
mod lifecycle;
pub mod liveness;
pub mod session;

use std::collections::HashMap;
use std::collections::hash_map::Entry;
use std::fmt;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use serde::{Deserialize, Serialize};
use serde_json::json;
use thiserror::Error;

use crate::clock::Clock;
use crate::config::Config;
use crate::error::ErrorCode;
use crate::health::{self, Checked, HealthChecker, HealthContext, HealthResult, Opener};
use crate::inventory::{Inventory, InventoryError, View};
use crate::model::{
    BuiltinCheck, Caller, Check, DirtyInfo, EndCause, HealthSpec, HolderRef, Host, LeaseId,
    LeaseState, Priority, ProjectKey, RenderResource, RenderUnit, RequestId, Resource, ResourceId,
    ResourceType, Scope, ServiceMode, TagSet, TextError, Unit, UnitId, UnitNote, UnitSettings,
    UsageTemplate,
};
use crate::store::inventory::{self as inventory_sql, ScopeFilter};
use crate::store::leases::{self, LeaseRow, NewLease, NewRequest, RequestRow};
use crate::store::notices::{self, Notice};
use crate::store::{StoreError, Tx, audit, sessions as host_store};

use checks::{CheckBook, CheckJob, CheckState, CheckTicket, HEALTHY_TTL, context_for};
use dispatch::{HealthCache, QueueSnapshot};

pub use forced::LeaseEdit;
pub use hand::{Handed, HeldProcess};
pub use lifecycle::Confirm;

/// Runs a unit's health checks. Implemented by [`HealthChecker`]; tests use
/// stubs.
pub trait HealthProbe: Send + Sync {
    /// Run `spec` against the unit.
    fn check(
        &self,
        spec: &HealthSpec,
        resource: &ResourceId,
        unit: &UnitId,
        settings: &UnitSettings,
    ) -> HealthResult;

    /// Run `spec` against the unit for a request from `ctx`: the result
    /// for the requester and the shared one. The default ignores `ctx`,
    /// for probes whose answer does not depend on who asks.
    fn check_for(
        &self,
        spec: &HealthSpec,
        resource: &ResourceId,
        unit: &UnitId,
        settings: &UnitSettings,
        _ctx: &HealthContext,
    ) -> Checked {
        Checked::same(self.check(spec, resource, unit, settings))
    }

    /// The processes holding the unit open, each marked `own` for the
    /// requester in `ctx`, when `spec` looks at openers. Empty (the
    /// default) for probes that do not.
    fn openers(
        &self,
        _spec: &HealthSpec,
        _settings: &UnitSettings,
        _ctx: &HealthContext,
    ) -> Vec<Opener> {
        Vec::new()
    }

    /// Whether running `spec` can block, so that it must run off the engine
    /// thread. `false` (the default, for probes that answer at once) has
    /// scheduling run it in place.
    fn blocks(&self, _spec: &HealthSpec) -> bool {
        false
    }

    /// The path of a device unit with nothing at it; `None` for anything
    /// else. `None` (the default) for probes that do not look at the
    /// filesystem.
    fn absent_path(&self, _settings: &UnitSettings) -> Option<PathBuf> {
        None
    }
}

impl HealthProbe for HealthChecker {
    fn check(
        &self,
        spec: &HealthSpec,
        resource: &ResourceId,
        unit: &UnitId,
        settings: &UnitSettings,
    ) -> HealthResult {
        self.check_unit(spec, resource, unit, settings)
    }

    fn check_for(
        &self,
        spec: &HealthSpec,
        resource: &ResourceId,
        unit: &UnitId,
        settings: &UnitSettings,
        ctx: &HealthContext,
    ) -> Checked {
        self.check_unit_for(spec, resource, unit, settings, ctx)
    }

    fn openers(
        &self,
        spec: &HealthSpec,
        settings: &UnitSettings,
        ctx: &HealthContext,
    ) -> Vec<Opener> {
        match settings {
            UnitSettings::Device { path } if health::reads_openers(spec) => {
                health::openers(path, ctx).unwrap_or_default()
            }
            _ => Vec::new(),
        }
    }

    /// Network and custom checks can take up to the timeout; the local
    /// builtins are a few syscalls and run in place.
    fn blocks(&self, spec: &HealthSpec) -> bool {
        spec.checks.iter().any(|c| {
            matches!(
                c,
                Check::Custom { .. }
                    | Check::Builtin(BuiltinCheck::TcpConnect | BuiltinCheck::Http)
            )
        })
    }

    fn absent_path(&self, settings: &UnitSettings) -> Option<PathBuf> {
        match settings {
            UnitSettings::Device { path } if !health::path_exists(path) => Some(path.clone()),
            _ => None,
        }
    }
}

/// What a request asks for.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Target {
    /// Any eligible unit of the resource.
    Resource(ResourceId),
    /// One specific unit.
    Unit(ResourceId, UnitId),
}

/// A lease request.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AcquireRequest {
    pub target: Target,
    /// Expected duration of use.
    pub duration: Duration,
    pub interruptible: bool,
    pub priority: Priority,
    /// Short reason, shown to others who may see it.
    pub purpose: String,
    /// Set when the user said to take the unit regardless; stored and
    /// audited (the override behaviour itself belongs to interruption).
    pub override_reason: Option<String>,
    /// Grant the (specific) unit without running its health checks: the
    /// caller vouches for it, e.g. its own job already has it open. Never
    /// takes a unit from a lease holder.
    pub skip_checks: bool,
    /// Grant the unit straight to this running process (`--held-by`),
    /// handed by the caller (spec §13.1). Only for a grant made at once: a
    /// request that queues is the caller's, as any other.
    pub held_by: Option<u32>,
}

/// What a holder is told about what it leases: the resource's description,
/// the unit's description, the resource's usage template rendered for the
/// unit and the resource's tags. Shared by grants and lease views so every
/// path carries one brief.
struct Brief {
    resource_description: String,
    unit_description: String,
    unit_note: Option<UnitNote>,
    usage: String,
    resource_tags: TagSet,
}

fn brief(resource: &Resource, unit: &Unit) -> Brief {
    // The stored template passed `parse` when it was written.
    let usage = UsageTemplate::from_stored(resource.usage.clone()).render(
        &RenderResource {
            id: &resource.id,
            description: &resource.description,
        },
        &RenderUnit {
            id: &unit.id,
            description: &unit.description,
            settings: &unit.settings,
        },
    );
    Brief {
        resource_description: resource.description.clone(),
        unit_description: unit.description.clone(),
        unit_note: unit.note.clone(),
        usage,
        resource_tags: resource.tags.clone(),
    }
}

/// An immediate grant.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Grant {
    pub lease_id: LeaseId,
    pub resource: ResourceId,
    pub unit: UnitId,
    pub settings: UnitSettings,
    /// The resource's description.
    pub resource_description: String,
    /// The unit's description.
    pub unit_description: String,
    /// The note on the unit when it was granted: the state its last holder
    /// left it in.
    pub unit_note: Option<UnitNote>,
    /// The resource's usage template, rendered for this unit.
    pub usage: String,
    /// The resource's tags.
    pub resource_tags: TagSet,
    /// Unix milliseconds.
    pub ends_at: i64,
    /// The length the lease was asked for, in milliseconds.
    pub duration_ms: u64,
    /// Whether the lease can be asked to yield.
    pub interruptible: bool,
    /// Set when the unit was handed over without confirmed cleanup.
    pub dirty: Option<DirtyInfo>,
    /// The caller's other queued requests for this unit, cancelled by the
    /// grant. Absent from the answer when there are none.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub cancelled_requests: Vec<RequestId>,
    /// The caller's own processes holding the unit open, which its checks
    /// let through. Absent from the answer when there are none.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub own_openers: Vec<Opener>,
    /// What the caller must know about the unit it got, e.g. a device
    /// path with nothing at it. Absent from the answer when there is none.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub warnings: Vec<String>,
    /// The process the lease was granted to (`--held-by`); absent
    /// otherwise.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub held_by: Option<HeldProcess>,
}

/// The answer to an acquire.
// One short-lived value per call; boxing the grant would only add noise for callers.
#[allow(clippy::large_enum_variant)]
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "outcome", rename_all = "snake_case")]
pub enum AcquireOutcome {
    /// A unit is the caller's now.
    Granted(Grant),
    /// The request waits in the queue.
    ///
    /// Queues are per physical thing, not per resource: a request competes
    /// with every queued request whose target units share an identity group
    /// with its own, whichever resource those requests name.
    Queued {
        request_id: RequestId,
        /// 1 + the number of earlier queued requests (by priority, then
        /// clock time) whose target identity groups intersect this one's.
        position: u32,
        /// `None` when unknown: a target unit is free but being checked or
        /// failing its health check, nothing on the targets is leased, or a lease's remaining
        /// time is unknown (paused).
        estimated_wait: Option<Duration>,
        /// What keeps the request from a unit now; `None` when nothing
        /// specific does.
        blocked_by: Option<BlockedBy>,
        /// The lease an override displaced to make room for this request;
        /// `None` for a plain request.
        displaced: Option<Displaced>,
        /// The caller had already queued for this target: this is that
        /// request, unchanged, and no new one was made.
        existing: bool,
    },
    /// An override by a paused holder against its own borrower: the
    /// borrower is reclaimed and the unit returns to the paused lease.
    Reclaiming {
        /// The caller's paused lease, which gets the unit back.
        lease_id: LeaseId,
    },
    /// Nothing was done: a check of a free target unit is on its way, so
    /// ask again when it is back. Only
    /// [`Scheduler::acquire_unless_checking`] answers this.
    Checking,
}

/// The lease an override acquire displaced: it ends after its cleanup
/// window and the overrider is served first. Its holder and id are told only
/// when the caller may see its resource (it can be on a linked unit of
/// another project).
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Displaced {
    pub holder: Option<HolderRef>,
    pub lease_id: Option<LeaseId>,
}

/// What keeps a queued request from a unit when it is queued.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum BlockedBy {
    /// Every free target unit failed its last health check; each is checked
    /// again after `recheck_ms`.
    Unhealthy {
        units: Vec<UnhealthyUnit>,
        recheck_ms: u64,
    },
    /// Free target units are being health-checked; the request is offered
    /// one as soon as a check passes.
    Checking { units: Vec<UnitId> },
    /// Target units are held: the lease that ends first, and the others
    /// (for a request that any unit of the resource will do, every unit is
    /// held, soonest end first).
    Held {
        unit: UnitId,
        holder: HolderRef,
        lease_id: LeaseId,
        purpose: String,
        ends_at: Option<i64>,
        /// The command of a process holder; absent for other holders.
        #[serde(skip_serializing_if = "Option::is_none")]
        command: Option<String>,
        /// Held by a running process past its end (`ends_at`): it stays
        /// until the process exits or the lease is released, so only the
        /// user or `--override` frees it sooner. Absent otherwise.
        #[serde(skip_serializing_if = "std::ops::Not::not")]
        past_end: bool,
        /// The other held target units; absent when there are none.
        #[serde(skip_serializing_if = "Vec::is_empty")]
        also_held: Vec<HeldUnit>,
    },
    /// A unit linked to a target unit (the same physical thing) is leased:
    /// the lease that ends first. Its resource, unit, holder and purpose are
    /// told only when the caller may see its resource.
    Linked {
        unit: UnitId,
        held_resource: Option<ResourceId>,
        held_unit: Option<UnitId>,
        holder: Option<HolderRef>,
        purpose: Option<String>,
        ends_at: Option<i64>,
    },
}

/// A held target unit named next to the one that frees first.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct HeldUnit {
    pub unit: UnitId,
    pub holder: HolderRef,
    pub lease_id: LeaseId,
    pub purpose: String,
    pub ends_at: Option<i64>,
    /// As in [`BlockedBy::Held`].
    #[serde(skip_serializing_if = "Option::is_none")]
    pub command: Option<String>,
    /// As in [`BlockedBy::Held`].
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub past_end: bool,
}

/// A free unit whose last health check failed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct UnhealthyUnit {
    pub unit: UnitId,
    /// The check's message, e.g. `connect failed`.
    pub message: String,
    /// When it was checked (unix ms).
    pub checked_at: Option<i64>,
    /// For a `not-open` failure: the processes holding it open now, each
    /// marked for the caller (its own, or another agent session's). The
    /// message is shared and says nothing of whose they are. Absent when
    /// there are none.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub openers: Vec<Opener>,
}

/// A lease as seen by its holder.
// Independent facts about the lease, each its own field on the wire.
#[allow(clippy::struct_excessive_bools)]
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Lease {
    pub id: LeaseId,
    pub resource: ResourceId,
    pub unit: UnitId,
    pub settings: UnitSettings,
    /// The resource's description.
    pub resource_description: String,
    /// The unit's description.
    pub unit_description: String,
    /// The note on the unit now.
    pub unit_note: Option<UnitNote>,
    /// The resource's usage template, rendered for this unit.
    pub usage: String,
    /// The resource's tags.
    pub resource_tags: TagSet,
    pub state: LeaseState,
    pub holder: HolderRef,
    pub priority: Priority,
    pub interruptible: bool,
    pub purpose: String,
    pub duration: Duration,
    pub created_at: i64,
    pub ends_at: Option<i64>,
    pub claim_deadline: Option<i64>,
    /// When the cleanup window ends, while cleaning.
    pub cleanup_deadline: Option<i64>,
    pub override_reason: Option<String>,
    pub dirty: Option<DirtyInfo>,
    /// When the holder must answer a pending yield request.
    pub yield_deadline: Option<i64>,
    /// While paused: the time left on the lease when it was paused.
    pub paused_remaining: Option<Duration>,
    /// Once ended: why.
    pub end_cause: Option<EndCause>,
    /// The queued request the lease was offered for; `None` for a direct
    /// grant.
    pub request_id: Option<RequestId>,
    /// Held, its expiry warning is out, and it has not reached its end.
    pub expiring: bool,
    /// Held past its end: it stays until someone asks for the unit.
    pub overdue: bool,
    /// In the answer to a repeated `claim` or `confirm`: the lease was
    /// already so, and nothing changed.
    pub already: bool,
    /// In the answer to a `claim`: the holder's other queued requests for
    /// this unit, cancelled by it.
    pub cancelled_requests: Vec<RequestId>,
    /// In the answer to a `claim`: what the holder should know, as a
    /// grant's `warnings` (a device path with nothing at it).
    pub warnings: Vec<String>,
}

/// A queued request as seen by its holder.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct MyRequest {
    pub request_id: RequestId,
    pub resource: ResourceId,
    /// Set when the request targets one unit.
    pub unit: Option<UnitId>,
    /// 1 + the competing requests ahead (see [`AcquireOutcome::Queued`]).
    pub position: u32,
    pub priority: Priority,
    pub interruptible: bool,
    pub purpose: String,
    pub created_at: i64,
}

/// Everything a holder has: live leases and queued requests.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MyLeases {
    pub leases: Vec<Lease>,
    pub requests: Vec<MyRequest>,
}

/// Why a scheduler operation failed.
#[derive(Debug, Error)]
pub enum SchedulerError {
    /// No such resource, unit, lease or request is visible to the caller.
    #[error("no such resource, unit, lease or request")]
    NotFound,
    /// The caller already holds that unit.
    #[error("you already hold that unit")]
    AlreadyHeld,
    /// An extension was refused because someone more important waits.
    #[error("extension refused: a higher-priority request is waiting")]
    ExtendRefused {
        /// The waiter's purpose, when the caller may see it.
        waiting_purpose: Option<String>,
    },
    /// An extension must move the end later than it is now.
    #[error(
        "an extension must end later than the lease does now (its current end is in the details)"
    )]
    ExtendNotLater {
        /// The lease's current end, unix milliseconds.
        ends_at: i64,
    },
    /// The one cleanup extension was already used.
    #[error("the cleanup extension was already used")]
    ExtensionUsed,
    /// The caller is not the holder.
    #[error("you are not the holder")]
    NotHolder,
    /// A release of a lease another holder holds. The kind is named, never
    /// the holder.
    #[error(
        "that lease is held by another holder (kind: {}), not by you; only the user may end it: \
         `clerk release <lease> --force`, which an agent runs with --override \"<reason>\" \
         once the user said to",
        holder_kind.replace('_', " ")
    )]
    NotYours {
        /// The holder's kind (`agent_session`, `cli_process` or `user`).
        holder_kind: &'static str,
    },
    /// The targeted unit (or every unit of the resource) is being retired
    /// and will never be granted again.
    #[error("that unit is being retired; ask for another unit or resource")]
    Retiring,
    /// A reclaim before the borrower ran past its declared duration.
    #[error("the borrower has not run past its declared time; reclaim only after it does")]
    BorrowerNotOverrun {
        /// When the borrower's declared duration ends (unix ms); `None`
        /// while it has not claimed the unit yet.
        due_at: Option<i64>,
    },
    /// The resource has no units, so nothing could ever be granted.
    #[error("that resource has no units; add one or ask for another resource")]
    NoUnits,
    /// The lease is not in a state that allows this.
    #[error("the lease {}, which does not allow that", state_in_words(*state))]
    BadState { state: LeaseState },
    /// A pid that cannot hold a lease, and why.
    #[error("pid {pid} cannot hold a lease: {why}")]
    InvalidPid { pid: u32, why: &'static str },
    /// A borrower's lease handed to a process: its lender takes the unit
    /// back on a reclaim, which would end it under the running process.
    #[error(
        "this lease is a borrowed unit, which goes back to its lender when reclaimed, so it \
         cannot follow a process; acquire a unit of your own for the bench"
    )]
    Borrowed,
    /// A process-held lease made interruptible.
    #[error(
        "this lease is held by a process, which cannot answer a yield request, so it cannot be \
         interruptible"
    )]
    ProcessHeld,
    /// A note left with an offer declined, which was never the holder's.
    #[error(
        "an offered lease is declined, not released, and leaves no note: the unit was never \
         yours; release it without a note"
    )]
    NoteOnDecline,
    /// A note is too long.
    #[error(transparent)]
    Text(#[from] TextError),
    /// Storage failed.
    #[error(transparent)]
    Store(#[from] StoreError),
}

impl ErrorCode for SchedulerError {
    fn code(&self) -> &'static str {
        match self {
            SchedulerError::NotFound => "not_found",
            SchedulerError::AlreadyHeld => "already_held",
            SchedulerError::ExtendRefused { .. } => "extend_refused",
            SchedulerError::ExtendNotLater { .. } => "extend_not_later",
            SchedulerError::ExtensionUsed => "extension_used",
            SchedulerError::NotHolder => "not_holder",
            SchedulerError::NotYours { .. } => "not_yours",
            SchedulerError::Retiring => "retiring",
            SchedulerError::NoUnits => "no_units",
            SchedulerError::BorrowerNotOverrun { .. } => "borrower_not_overrun",
            SchedulerError::BadState { .. }
            | SchedulerError::Borrowed
            | SchedulerError::ProcessHeld
            | SchedulerError::NoteOnDecline => "bad_state",
            SchedulerError::InvalidPid { .. } => "invalid_pid",
            SchedulerError::Text(e) => e.code(),
            SchedulerError::Store(e) => e.code(),
        }
    }

    fn details(&self) -> Option<serde_json::Value> {
        match self {
            SchedulerError::ExtendRefused { waiting_purpose } => {
                Some(json!({ "waiting_purpose": waiting_purpose }))
            }
            SchedulerError::BorrowerNotOverrun { due_at } => Some(json!({ "due_at": due_at })),
            SchedulerError::ExtendNotLater { ends_at } => Some(json!({ "ends_at": ends_at })),
            SchedulerError::NotYours { holder_kind } => Some(json!({ "holder_kind": holder_kind })),
            SchedulerError::InvalidPid { pid, .. } => Some(json!({ "pid": pid })),
            _ => None,
        }
    }
}

/// A lease state as the end of "the lease …".
fn state_in_words(state: LeaseState) -> &'static str {
    match state {
        LeaseState::Offered => "is offered and not claimed yet",
        LeaseState::Held => "is held",
        LeaseState::Paused => "is paused",
        LeaseState::Cleaning => "is in cleanup",
        LeaseState::Ended => "has ended",
    }
}

/// Everything `status` reports.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct StatusView {
    pub resources: Vec<ResourceStatus>,
}

/// One resource in a status report.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ResourceStatus {
    pub id: ResourceId,
    #[serde(rename = "type")]
    pub ty: ResourceType,
    pub scope: Scope,
    /// The resource's description.
    pub description: String,
    /// The resource's tags.
    pub tags: TagSet,
    /// True when this project resource hides a user resource of the same id.
    pub shadows_user: bool,
    pub units: Vec<UnitStatus>,
    /// Requests queued on this resource, in queue order.
    pub queue: Vec<QueueEntry>,
}

/// Who held a lease, as the caller may be told.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum HistoryHolder {
    /// The calling agent session (or, for a user, a lease its CLI held as
    /// a user holder).
    You,
    /// Another agent session of the caller's project.
    ProjectAgent,
    /// An agent session of another project, or of none.
    OtherAgent,
    /// A process: `clerk run`, or a bench a lease was handed to.
    Process,
    /// The user.
    User,
}

/// One past or live lease of a unit, for [`Scheduler::unit_history`].
/// Carries no session id and no project.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct HistoryLease {
    /// Unix milliseconds the lease began.
    pub started_at: i64,
    /// Unix milliseconds it ended; absent while it is live or when the
    /// record predates end times.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ended_at: Option<i64>,
    /// Why it ended; absent while live.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub end_cause: Option<EndCause>,
    /// It ended without confirmed cleanup, leaving the unit dirty.
    pub dirty: bool,
    /// True while the lease is still held.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub live: bool,
    pub holder: HistoryHolder,
    /// What the holder said it was for, when the caller may see purposes.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub purpose: Option<String>,
}

/// The history of one unit.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct UnitHistory {
    pub unit: UnitId,
    /// The unit's current note, once for the unit: it is the state the last
    /// holder left, not a record of each lease.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub unit_note: Option<UnitNote>,
    /// The live lease first, then ended ones, newest first.
    pub leases: Vec<HistoryLease>,
}

/// One unit in a status report.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct UnitStatus {
    pub id: UnitId,
    /// The unit's description.
    pub description: String,
    /// The state the last holder left the unit in.
    pub unit_note: Option<UnitNote>,
    pub retiring: bool,
    pub dirty: Option<DirtyInfo>,
    pub last_health: Option<String>,
    pub last_health_at: Option<i64>,
    pub occupancy: Occupancy,
}

/// Who, if anyone, has a unit's identity group.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Occupancy {
    /// Nobody.
    Free,
    /// A holder the viewer may see.
    Held(HolderView),
    /// A holder whose resource the viewer may not see; nothing more is told.
    HeldInAnotherProject,
}

impl fmt::Display for Occupancy {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Occupancy::Free => f.write_str("free"),
            Occupancy::Held(h) => write!(f, "held for \"{}\"", h.purpose),
            Occupancy::HeldInAnotherProject => f.write_str("held by an agent in another project"),
        }
    }
}

/// A visible holder of a unit's group.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct HolderView {
    pub holder: HolderRef,
    pub lease_id: LeaseId,
    pub state: LeaseState,
    pub purpose: String,
    /// The resource and unit the lease is on (a linked unit may differ).
    pub resource: ResourceId,
    pub unit: UnitId,
    pub ends_at: Option<i64>,
    /// When the cleanup window ends, while cleaning.
    pub cleanup_deadline: Option<i64>,
    /// For the user: what the clerk told a process-held lease's holder
    /// while no handing session was there to hear it (each notice's action,
    /// oldest first). Absent when there is nothing.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub notices: Vec<String>,
}

/// One queued request in a status report.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct QueueEntry {
    pub request_id: RequestId,
    pub holder: HolderRef,
    pub priority: Priority,
    pub purpose: String,
    pub position: u32,
    /// Set when the request targets one unit.
    pub unit: Option<UnitId>,
    pub created_at: i64,
}

/// True when a caller in `project` may see a resource in `scope`: user-scope
/// resources are visible to everyone, project resources only to that project.
#[must_use]
pub fn can_see(project: Option<&ProjectKey>, scope: &Scope) -> bool {
    match scope {
        Scope::User => true,
        Scope::Project(key) => project == Some(key),
    }
}

/// The party a notice mentions besides its recipient.
#[derive(Debug, Clone, Copy)]
pub struct OtherParty<'a> {
    /// Scope of the resource the other party holds or asks for.
    pub scope: &'a Scope,
    /// The other party's stated purpose.
    pub purpose: &'a str,
}

/// Publish `notice`, filling `other_purpose` only when the recipient (in
/// `recipient_project`) may see the other party's resource. Every scheduler
/// notice goes through here.
///
/// # Errors
/// [`StoreError`] when the notice cannot be stored.
pub fn notify(
    tx: &Tx,
    mut notice: Notice,
    recipient_project: Option<&ProjectKey>,
    other: Option<OtherParty<'_>>,
) -> Result<(), StoreError> {
    notice.other_purpose = other
        .filter(|o| can_see(recipient_project, o.scope))
        .map(|o| o.purpose.to_owned());
    notices::publish(tx, &notice)
}

/// Milliseconds in `d`, saturating.
fn millis(d: Duration) -> i64 {
    i64::try_from(d.as_millis()).unwrap_or(i64::MAX)
}

/// A non-negative millisecond count as a duration.
fn from_millis(ms: i64) -> Duration {
    Duration::from_millis(u64::try_from(ms).unwrap_or(0))
}

/// The identity group of `unit_row`.
fn group(tx: &Tx, unit_row: i64) -> Result<Vec<i64>, SchedulerError> {
    Inventory::identity_group(tx, unit_row).map_err(|e| match e {
        InventoryError::Store(s) => SchedulerError::Store(s),
        // identity_group only ever fails in storage.
        _ => SchedulerError::Store(StoreError::Corrupt("unit_links")),
    })
}

/// True when any member of `group` has a live lease.
fn group_busy(tx: &Tx, group: &[i64]) -> Result<bool, SchedulerError> {
    Ok(leases::any_live_on(tx, group)?)
}

/// The health checks `unit` must pass.
fn health_spec(resource: &Resource, unit: &Unit) -> HealthSpec {
    let mode: Option<ServiceMode> = match &unit.settings {
        UnitSettings::Service { mode, .. } => Some(*mode),
        _ => None,
    };
    resource
        .health
        .clone()
        .unwrap_or_else(|| HealthSpec::default_for(resource.ty, mode))
}

/// A check result as recorded on the unit.
fn health_text(result: HealthResult) -> String {
    match result {
        HealthResult::Healthy => "healthy".to_owned(),
        HealthResult::Unhealthy(why) => format!("unhealthy: {why}"),
    }
}

/// The command of a process holder of `lease`, and whether it is a
/// process-held lease past its end at `now`.
fn process_facts(lease: &LeaseRow, now: i64) -> (Option<String>, bool) {
    let command = match lease.holder {
        HolderRef::CliProcess { pid, .. } => liveness::command_name(pid),
        _ => None,
    };
    let past_end = hand::process_held(lease)
        && lease.state == LeaseState::Held
        && lease.ends_at.is_some_and(|e| e <= now);
    (command, past_end)
}

/// The lease that ends first among the `held` target units at `now`, with
/// the other held units after it; `None` when none is held.
fn held_blocker(mut held: Vec<(&Unit, LeaseRow)>, now: i64) -> Option<BlockedBy> {
    held.sort_by_key(|(_, l)| l.ends_at.unwrap_or(i64::MAX));
    let mut held = held.into_iter();
    let (unit, lease) = held.next()?;
    let (command, past_end) = process_facts(&lease, now);
    Some(BlockedBy::Held {
        unit: unit.id.clone(),
        holder: lease.holder,
        lease_id: lease.id,
        purpose: lease.purpose,
        ends_at: lease.ends_at,
        command,
        past_end,
        also_held: held
            .map(|(unit, lease)| {
                let (command, past_end) = process_facts(&lease, now);
                HeldUnit {
                    unit: unit.id.clone(),
                    holder: lease.holder,
                    lease_id: lease.id,
                    purpose: lease.purpose,
                    ends_at: lease.ends_at,
                    command,
                    past_end,
                }
            })
            .collect(),
    })
}

/// What keeps a request just queued on the resource at `resource_row`
/// (only the unit at `pinned`, when set) from a unit: a free target unit
/// being checked (`checking` says which are), else every free target unit
/// unhealthy, else the held lease that ends first, else a leased linked
/// unit. `None` when a free target unit passed its last check: the acquire
/// dispatches first and then grants any free healthy unit, so that is never
/// what queued it.
fn blocked_by(
    tx: &Tx,
    who: &Caller,
    resource_row: i64,
    pinned: Option<i64>,
    now: i64,
    checking: impl Fn(i64) -> bool,
) -> Result<Option<BlockedBy>, SchedulerError> {
    // Loaded afresh: the acquire's health checks have just been recorded.
    let resource = inventory_sql::load_resource(tx, resource_row)?;
    let mut unhealthy = Vec::new();
    let mut being_checked = Vec::new();
    let mut free_healthy = false;
    let mut held: Vec<(&Unit, LeaseRow)> = Vec::new();
    let mut linked: Vec<(&Unit, LeaseRow)> = Vec::new();
    for unit in resource
        .units
        .iter()
        .filter(|u| !u.retiring && pinned.is_none_or(|p| p == u.row))
    {
        let live = leases::live_leases_on(tx, &group(tx, unit.row)?)?;
        if live.is_empty() {
            if checking(unit.row) {
                being_checked.push(unit.id.clone());
                continue;
            }
            match unit
                .last_health
                .as_deref()
                .and_then(|h| h.strip_prefix("unhealthy"))
            {
                Some(why) => unhealthy.push(UnhealthyUnit {
                    unit: unit.id.clone(),
                    message: why.trim_start_matches(':').trim().to_owned(),
                    checked_at: unit.last_health_at,
                    openers: Vec::new(),
                }),
                None => free_healthy = true,
            }
            continue;
        }
        for lease in live {
            if lease.unit_row == unit.row {
                held.push((unit, lease));
            } else {
                linked.push((unit, lease));
            }
        }
    }
    if !being_checked.is_empty() {
        return Ok(Some(BlockedBy::Checking {
            units: being_checked,
        }));
    }
    if free_healthy {
        return Ok(None);
    }
    if !unhealthy.is_empty() {
        return Ok(Some(BlockedBy::Unhealthy {
            units: unhealthy,
            recheck_ms: u64::try_from(HEALTH_RECHECK_BACKOFF.as_millis()).unwrap_or(u64::MAX),
        }));
    }
    if let Some(blocker) = held_blocker(held, now) {
        return Ok(Some(blocker));
    }
    let ending = |l: &LeaseRow| l.ends_at.unwrap_or(i64::MAX);
    if let Some((unit, lease)) = linked.into_iter().min_by_key(|(_, l)| ending(l)) {
        let held_on = inventory_sql::load_resource(tx, lease.resource_row)?;
        let visible = can_see(who.project.as_ref(), &held_on.scope);
        let held_unit = held_on
            .units
            .iter()
            .find(|u| u.row == lease.unit_row)
            .map(|u| u.id.clone());
        return Ok(Some(if visible {
            BlockedBy::Linked {
                unit: unit.id.clone(),
                held_resource: Some(held_on.id),
                held_unit,
                holder: Some(lease.holder),
                purpose: Some(lease.purpose),
                ends_at: lease.ends_at,
            }
        } else {
            BlockedBy::Linked {
                unit: unit.id.clone(),
                held_resource: None,
                held_unit: None,
                holder: None,
                purpose: None,
                ends_at: lease.ends_at,
            }
        }));
    }
    Ok(None)
}

/// A lease as [`Scheduler::unit_history`] tells it to `who`. A user's own
/// user holders are "you"; an agent session is "you" only for the same
/// session. A process is a process to everyone: it may be a bench an agent
/// handed a lease to, which a person must not take for its own.
fn history_lease(who: &Caller, lease: &LeaseRow, purposes_visible: bool) -> HistoryLease {
    let agent_caller = matches!(who.holder, HolderRef::AgentSession { .. });
    let holder = match &lease.holder {
        _ if lease.holder == who.holder => HistoryHolder::You,
        HolderRef::AgentSession { .. } if who.project.is_some() && lease.project == who.project => {
            HistoryHolder::ProjectAgent
        }
        HolderRef::AgentSession { .. } => HistoryHolder::OtherAgent,
        HolderRef::CliProcess { .. } => HistoryHolder::Process,
        HolderRef::User { .. } if !agent_caller => HistoryHolder::You,
        HolderRef::User { .. } => HistoryHolder::User,
    };
    let live = lease.state != LeaseState::Ended;
    HistoryLease {
        started_at: lease.created_at,
        ended_at: lease.ended_at,
        end_cause: lease.end_cause,
        dirty: lease.cleanup_confirmed == Some(false),
        live,
        holder,
        purpose: (purposes_visible && !lease.purpose.is_empty()).then(|| lease.purpose.clone()),
    }
}

/// The actor recorded for actions the scheduler takes on its own.
fn clerk_actor() -> Caller {
    Caller {
        holder: HolderRef::User {
            tag: "clerk".to_owned(),
        },
        project: None,
        override_reason: None,
    }
}

/// Who asks, for how long and why: the common part of an acquire and a
/// queued request.
#[derive(Clone, Copy)]
struct Ask<'a> {
    holder: &'a HolderRef,
    project: Option<&'a ProjectKey>,
    priority: Priority,
    interruptible: bool,
    purpose: &'a str,
    duration_ms: i64,
    override_reason: Option<&'a str>,
    /// The queued request being served; `None` for a direct grant.
    request_id: Option<&'a RequestId>,
    /// Who handed the lease to its process holder; `None` unless granted
    /// with `--held-by`.
    handed_by: Option<&'a HolderRef>,
}

/// A lease just written by [`Scheduler::hand_over`].
struct HandedOver {
    row: i64,
    id: LeaseId,
    ends_at: Option<i64>,
    claim_deadline: Option<i64>,
    dirty: Option<DirtyInfo>,
}

/// How long an unhealthy health-check result stands before the unit is
/// probed again.
pub const HEALTH_RECHECK_BACKOFF: Duration = Duration::from_secs(30);

/// What a health lookup found for a unit.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Verdict {
    Healthy,
    Unhealthy,
    /// A check is on its way; the result re-enters dispatch.
    Checking,
}

impl From<bool> for Verdict {
    fn from(healthy: bool) -> Self {
        if healthy {
            Self::Healthy
        } else {
            Self::Unhealthy
        }
    }
}

/// The scheduler service.
pub struct Scheduler {
    clock: Arc<dyn Clock>,
    config: Config,
    health: Arc<dyn HealthProbe>,
    /// Check states and the check jobs not yet handed to the pool.
    checks: Mutex<CheckBook>,
}

impl Scheduler {
    /// A scheduler reading time from `clock` and checking units with
    /// `health`.
    #[must_use]
    pub fn new(clock: Arc<dyn Clock>, config: Config, health: Arc<dyn HealthProbe>) -> Self {
        Self {
            clock,
            config,
            health,
            checks: Mutex::new(CheckBook::default()),
        }
    }

    fn now(&self) -> i64 {
        self.clock.now_ms()
    }

    /// Forget the kept health results of `units`, so they are probed again
    /// at the next chance (after an update of the unit or its resource). A
    /// check on its way is disowned: its result is dropped.
    pub fn forget_health(&self, units: &[i64]) {
        let mut book = self.check_book();
        for unit in units {
            book.forget(*unit);
        }
    }

    fn check_book(&self) -> MutexGuard<'_, CheckBook> {
        // Every operation leaves the book consistent, so a panic while it
        // was locked leaves nothing to repair.
        self.checks.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// The check jobs queued since the last call. The caller runs them once
    /// its transaction has ended and reports through
    /// [`Scheduler::check_done`].
    pub fn take_check_jobs(&self) -> Vec<CheckJob> {
        self.check_book().take_jobs()
    }

    /// A check came back: keep its result for the requester for its TTL,
    /// record the shared result on the unit and dispatch. An out-of-date ticket changes nothing. Then, and
    /// only after that dispatch has offered what it can, the requests still
    /// queued may ask holders to yield: asks were held back during the check.
    ///
    /// # Errors
    /// [`SchedulerError::Store`] on storage failure.
    pub fn check_done(
        &self,
        tx: &Tx,
        ticket: CheckTicket,
        checked: Checked,
    ) -> Result<(), SchedulerError> {
        let now = self.now();
        let healthy = checked.result == HealthResult::Healthy;
        let settled = self.check_book().settle(ticket, healthy, |healthy| {
            let ttl = if healthy {
                HEALTHY_TTL
            } else {
                HEALTH_RECHECK_BACKOFF
            };
            now.saturating_add(millis(ttl))
        });
        if !settled {
            return Ok(());
        }
        inventory_sql::record_health(tx, ticket.row, &health_text(checked.shared), now)?;
        self.dispatch(tx)?;
        let mut waiting = leases::queued_requests(tx)?;
        waiting.sort_by_key(dispatch::queue_key);
        for request in waiting {
            self.maybe_request_yield(tx, &request.id)?;
        }
        Ok(())
    }

    /// What is known of `unit`'s health, at most one in-place run per
    /// `cache`. Reads the check state: a fresh result stands (recorded when
    /// it came back), and with none a check is started. Only a probe that
    /// says the spec cannot block runs here, in the transaction; its
    /// unhealthy result stands for [`HEALTH_RECHECK_BACKOFF`] and its
    /// healthy one for this pass.
    fn healthy(
        &self,
        tx: &Tx,
        cache: &mut HealthCache,
        resource: &Resource,
        unit: &Unit,
        ctx: &HealthContext,
    ) -> Result<Verdict, SchedulerError> {
        let spec = health_spec(resource, unit);
        let key = (unit.row, context_for(&spec, ctx));
        if let Some(ok) = cache.get(&key) {
            return Ok(Verdict::from(*ok));
        }
        let now = self.now();
        {
            let mut book = self.check_book();
            match book.state(unit.row, ctx, &unit.settings, &spec, now) {
                CheckState::Fresh { healthy } => return Ok(Verdict::from(healthy)),
                CheckState::Checking => return Ok(Verdict::Checking),
                CheckState::Due => {}
            }
            if self.health.blocks(&spec) {
                book.begin(unit.row, ctx, &resource.id, &unit.id, &unit.settings, &spec);
                return Ok(Verdict::Checking);
            }
        }
        let checked = self
            .health
            .check_for(&spec, &resource.id, &unit.id, &unit.settings, &key.1);
        let ok = checked.result == HealthResult::Healthy;
        // The unit's record is shared: never one requester's verdict.
        inventory_sql::record_health(tx, unit.row, &health_text(checked.shared), now)?;
        let mut book = self.check_book();
        if ok {
            book.forget_for(unit.row, ctx, &spec);
        } else {
            let until = now.saturating_add(millis(HEALTH_RECHECK_BACKOFF));
            book.keep_unhealthy(unit.row, ctx, &unit.settings, &spec, until);
        }
        cache.insert(key, ok);
        Ok(Verdict::from(ok))
    }

    /// Write a lease on `unit` for `ask`, held (synchronous grant) or offered
    /// (asynchronous), and move the unit's dirty record onto it. The caller
    /// has checked, in this transaction, that the unit's group is free.
    fn hand_over(
        &self,
        tx: &Tx,
        resource: &Resource,
        unit: &Unit,
        ask: &Ask<'_>,
        state: LeaseState,
    ) -> Result<HandedOver, SchedulerError> {
        let now = self.now();
        let id = LeaseId::new();
        let (ends_at, claim_deadline) = if state == LeaseState::Held {
            (Some(now.saturating_add(ask.duration_ms)), None)
        } else {
            let window = millis(Duration::from_secs(self.config.claim_window));
            (None, Some(now.saturating_add(window)))
        };
        let row = leases::insert_lease(
            tx,
            &NewLease {
                id: &id,
                unit_row: unit.row,
                resource_row: resource.row,
                state,
                holder: ask.holder,
                project: ask.project,
                priority: ask.priority,
                interruptible: ask.interruptible,
                purpose: ask.purpose,
                duration_ms: ask.duration_ms,
                created_at: now,
                ends_at,
                claim_deadline,
                override_reason: ask.override_reason,
                dirty: unit.dirty.as_ref(),
                request_id: ask.request_id,
                handed_by: ask.handed_by,
            },
        )?;
        if unit.dirty.is_some() {
            inventory_sql::set_dirty(tx, unit.row, None)?;
        }
        Ok(HandedOver {
            row,
            id,
            ends_at,
            claim_deadline,
            dirty: unit.dirty.clone(),
        })
    }

    /// Ask for a unit. A free, healthy unit of the target is granted at once
    /// (state held); otherwise the request is queued. A queued request asks
    /// an interruptible holder to yield when the interrupt rule allows; one
    /// carrying `override_reason` instead takes the unit from the held lease
    /// that started earliest (see `interrupt`).
    ///
    /// The queue is settled first (a `dispatch`), so a newcomer never takes a
    /// unit that an earlier waiter could have been offered. A caller with an
    /// unclaimed offer on the target gets that offer's request back, marked
    /// `existing`, first in line.
    ///
    /// # Errors
    /// [`SchedulerError::NotFound`] for a target the caller cannot see;
    /// [`SchedulerError::AlreadyHeld`] when the caller already holds the
    /// targeted unit (or a unit linked to it);
    /// [`SchedulerError::NoUnits`] when the resource has no units at all.
    // By value: the agreed interface hands the request over to the scheduler.
    #[allow(clippy::needless_pass_by_value)]
    pub fn acquire(
        &self,
        tx: &Tx,
        who: &Caller,
        req: AcquireRequest,
    ) -> Result<AcquireOutcome, SchedulerError> {
        self.acquire_with(tx, who, &req, false)
    }

    /// [`Scheduler::acquire`], except that while no unit can be granted and
    /// a check of a free target unit is on its way it changes nothing and
    /// answers [`AcquireOutcome::Checking`]: asked again once the check is
    /// back, it answers as if the check had run in place. A caller already
    /// queued for the target gets its request back at once, unless it is
    /// overriding.
    ///
    /// # Errors
    /// As [`Scheduler::acquire`].
    // By value: as `acquire`.
    #[allow(clippy::needless_pass_by_value)]
    pub fn acquire_unless_checking(
        &self,
        tx: &Tx,
        who: &Caller,
        req: AcquireRequest,
    ) -> Result<AcquireOutcome, SchedulerError> {
        self.acquire_with(tx, who, &req, true)
    }

    fn acquire_with(
        &self,
        tx: &Tx,
        who: &Caller,
        req: &AcquireRequest,
        defer_on_check: bool,
    ) -> Result<AcquireOutcome, SchedulerError> {
        let (resource_id, unit_id) = match &req.target {
            Target::Resource(r) => (r, None),
            Target::Unit(r, u) => (r, Some(u)),
        };
        let row = inventory_sql::find_visible(tx, who.project.as_ref(), resource_id)?
            .ok_or(SchedulerError::NotFound)?;
        let process = req
            .held_by
            .map(|pid| hand::bench_holder(tx, who, pid))
            .transpose()?;
        let mut cache = HealthCache::new();
        self.dispatch_with(tx, &mut cache, self.now())?;
        // Loaded after dispatch, which may remove retiring units or move
        // dirty records.
        let resource = inventory_sql::load_resource(tx, row)?;
        if resource.units.is_empty() {
            return Err(SchedulerError::NoUnits);
        }
        let pinned = match unit_id {
            Some(u) => Some(
                resource
                    .units
                    .iter()
                    .find(|x| &x.id == u)
                    .ok_or(SchedulerError::NotFound)?,
            ),
            None => None,
        };
        // Asked again with an offer out: the offer is the answer. Nothing
        // new is queued or granted, or the agent would end up with a unit
        // it never meant to ask for twice.
        if let Some(request_id) = Self::own_offer(tx, who, resource.row, pinned.map(|u| u.row))? {
            return Ok(AcquireOutcome::Queued {
                request_id,
                position: 1,
                estimated_wait: None,
                blocked_by: None,
                displaced: None,
                existing: true,
            });
        }
        if let Some(unit) = pinned {
            let members = group(tx, unit.row)?;
            if leases::live_leases_on(tx, &members)?
                .iter()
                .any(|l| l.holder == who.holder)
            {
                return Err(SchedulerError::AlreadyHeld);
            }
        }
        // A retiring unit is never granted again: refuse now rather than
        // queue a request that the retiring sweep would later drop.
        let all_retiring = !resource.units.is_empty() && resource.units.iter().all(|u| u.retiring);
        if pinned.is_some_and(|u| u.retiring) || (pinned.is_none() && all_retiring) {
            return Err(SchedulerError::Retiring);
        }
        let mut ctx = dispatch::health_context(tx, &who.holder)?;
        // The process the lease is for may have the unit open already.
        if let Some(bench) = process.as_ref().and_then(hand::as_host) {
            ctx.benches.push(bench);
        }
        let ask = Ask {
            holder: &who.holder,
            project: who.project.as_ref(),
            priority: req.priority,
            interruptible: req.interruptible,
            purpose: &req.purpose,
            duration_ms: millis(req.duration),
            override_reason: req.override_reason.as_deref(),
            request_id: None,
            handed_by: None,
        };
        // A grant goes straight to the process; it is never interruptible,
        // as nobody could answer a yield request.
        let grant_ask = match &process {
            Some(holder) => Ask {
                holder,
                interruptible: false,
                handed_by: Some(&who.holder),
                ..ask
            },
            None => ask,
        };
        let candidates: Vec<&Unit> = match pinned {
            Some(u) => vec![u],
            None => resource.units.iter().collect(),
        };
        let mut checking = false;
        for unit in candidates {
            if unit.retiring || group_busy(tx, &group(tx, unit.row)?)? {
                continue;
            }
            if !req.skip_checks {
                match self.healthy(tx, &mut cache, &resource, unit, &ctx)? {
                    Verdict::Healthy => {}
                    Verdict::Unhealthy => continue,
                    Verdict::Checking => {
                        checking = true;
                        continue;
                    }
                }
            }
            return self.grant(tx, who, req, &resource, unit, &grant_ask, &ctx);
        }
        // A repeat need not wait: its request stands whatever the check
        // says. An override does, as it may displace a lease for nothing.
        let repeat = req.override_reason.is_none()
            && Self::own_queued_request(tx, who, resource.row, pinned.map(|u| u.row))?.is_some();
        if checking && defer_on_check && !repeat {
            return Ok(AcquireOutcome::Checking);
        }
        self.queue_request(tx, who, req, &resource, pinned, &ask)
    }

    /// Grant the free `unit` to `who` (checked for `ctx`) at once, ending
    /// its other requests for that unit. The grant names the caller's own
    /// processes its checks let through, and warns of a device path with
    /// nothing at it (`skip_checks` vouches for a board reached another
    /// way).
    // One argument over the lint's limit; `ctx` belongs to neither bundle.
    #[allow(clippy::too_many_arguments)]
    fn grant(
        &self,
        tx: &Tx,
        who: &Caller,
        req: &AcquireRequest,
        resource: &Resource,
        unit: &Unit,
        ask: &Ask<'_>,
        ctx: &HealthContext,
    ) -> Result<AcquireOutcome, SchedulerError> {
        let mut warnings = Vec::new();
        let own_openers = if req.skip_checks {
            warnings.extend(self.absent_warning(&unit.settings));
            Vec::new()
        } else {
            self.health
                .openers(&health_spec(resource, unit), &unit.settings, ctx)
                .into_iter()
                .filter(|o| o.own)
                .collect()
        };
        let handed = self.hand_over(tx, resource, unit, ask, LeaseState::Held)?;
        let held_by = match (ask.handed_by, ask.holder) {
            (Some(_), HolderRef::CliProcess { pid, .. }) => Some(HeldProcess {
                pid: *pid,
                command: liveness::command_name(*pid).unwrap_or_default(),
            }),
            _ => None,
        };
        audit::record(
            tx,
            self.now(),
            who,
            "granted",
            &json!({
                "lease": handed.id,
                "resource": resource.id,
                "unit": unit.id,
                "purpose": req.purpose,
                "override_reason": req.override_reason,
                "dirty": handed.dirty,
                "skip_checks": req.skip_checks,
                "warnings": warnings,
                "held_by": held_by,
            }),
        )?;
        let cancelled_requests = self.cancel_own_requests_for(tx, who, unit.row)?;
        let brief = brief(resource, unit);
        Ok(AcquireOutcome::Granted(Grant {
            lease_id: handed.id,
            resource: resource.id.clone(),
            unit: unit.id.clone(),
            settings: unit.settings.clone(),
            resource_description: brief.resource_description,
            unit_description: brief.unit_description,
            unit_note: brief.unit_note,
            usage: brief.usage,
            resource_tags: brief.resource_tags,
            // Invariant: a held hand-over always sets ends_at.
            ends_at: handed.ends_at.unwrap_or_default(),
            duration_ms: u64::try_from(ask.duration_ms).unwrap_or_default(),
            interruptible: ask.interruptible,
            dirty: handed.dirty,
            cancelled_requests,
            own_openers,
            warnings,
            held_by,
        }))
    }

    /// The warning for a device whose path has nothing at it: the holder
    /// reaches it another way (`skip_checks` vouched for it).
    fn absent_warning(&self, settings: &UnitSettings) -> Option<String> {
        self.health
            .absent_path(settings)
            .map(|path| format!("not present at {}; reach it another way", path.display()))
    }

    /// Cancel `who`'s queued requests for exactly the unit at `unit_row`,
    /// which it was just granted. Returns their ids.
    fn cancel_own_requests_for(
        &self,
        tx: &Tx,
        who: &Caller,
        unit_row: i64,
    ) -> Result<Vec<RequestId>, SchedulerError> {
        let mut cancelled = Vec::new();
        for request in leases::queued_requests(tx)? {
            if request.holder == who.holder && request.unit_row == Some(unit_row) {
                self.cancel(tx, who, &request.id)?;
                cancelled.push(request.id);
            }
        }
        Ok(cancelled)
    }

    /// `who`'s queued request for the same target (the same resource, and
    /// the same unit or the same whole-resource pool), first in queue order.
    fn own_queued_request(
        tx: &Tx,
        who: &Caller,
        resource_row: i64,
        unit_row: Option<i64>,
    ) -> Result<Option<RequestRow>, SchedulerError> {
        Ok(leases::queued_requests(tx)?
            .into_iter()
            .filter(|r| {
                r.holder == who.holder && r.resource_row == resource_row && r.unit_row == unit_row
            })
            .min_by_key(dispatch::queue_key))
    }

    /// The request behind `who`'s unclaimed offer on the same resource (and
    /// the same unit, when `unit_row` names one). The request itself left
    /// the queue when the offer was made.
    fn own_offer(
        tx: &Tx,
        who: &Caller,
        resource_row: i64,
        unit_row: Option<i64>,
    ) -> Result<Option<RequestId>, SchedulerError> {
        Ok(leases::live_leases(tx)?
            .into_iter()
            .filter(|l| {
                l.state == LeaseState::Offered
                    && l.holder == who.holder
                    && l.resource_row == resource_row
                    && unit_row.is_none_or(|u| u == l.unit_row)
            })
            .find_map(|l| l.request_id))
    }

    /// Queue an acquire that found no free unit, then either override the
    /// held lease it displaces (with `override_reason`) or ask a holder to
    /// yield. A caller already queued for the target gets that request back,
    /// unless this acquire is what displaces a lease: its override then
    /// replaces a plain request.
    fn queue_request(
        &self,
        tx: &Tx,
        who: &Caller,
        req: &AcquireRequest,
        resource: &Resource,
        pinned: Option<&Unit>,
        ask: &Ask<'_>,
    ) -> Result<AcquireOutcome, SchedulerError> {
        let eligible: Vec<&Unit> = match pinned {
            Some(u) => vec![u],
            None => resource.units.iter().collect(),
        }
        .into_iter()
        .filter(|u| !u.retiring)
        .collect();
        let displaced = match req.override_reason {
            Some(_) => Self::override_target(tx, who, &eligible)?,
            None => None,
        };
        if let (Some(target), Some(reason)) = (&displaced, &req.override_reason)
            && let Some(paused) = Self::own_borrowers_paused(tx, who, target)?
        {
            // Overriding one's own borrower is a reclaim, without waiting
            // for an overrun: the user asked for the unit back.
            self.start_reclaim(tx, who, &paused, target, Some(reason))?;
            return Ok(AcquireOutcome::Reclaiming {
                lease_id: paused.id,
            });
        }
        if let Some(existing) =
            Self::own_queued_request(tx, who, resource.row, pinned.map(|u| u.row))?
        {
            if displaced.is_none() || existing.override_lease.is_some() {
                if req.skip_checks && !existing.skip_checks {
                    // The caller now vouches for the unit: the request keeps
                    // its place and is offered past failing checks.
                    leases::set_request_skip_checks(tx, existing.row)?;
                    audit::record(
                        tx,
                        self.now(),
                        who,
                        "request_skip_checks",
                        &json!({ "request": existing.id }),
                    )?;
                }
                let queue = QueueSnapshot::load(tx)?;
                let (position, estimated_wait, blocked_by) =
                    self.queued_state(tx, who, &queue, existing.row, resource, pinned)?;
                return Ok(AcquireOutcome::Queued {
                    request_id: existing.id,
                    position,
                    estimated_wait,
                    blocked_by,
                    displaced: None,
                    existing: true,
                });
            }
            self.cancel(tx, who, &existing.id)?;
        }
        let mut outcome = self.enqueue(
            tx,
            who,
            req,
            resource,
            pinned,
            ask,
            displaced.as_ref().map(|l| l.row),
        )?;
        if let AcquireOutcome::Queued {
            request_id,
            displaced: shown,
            ..
        } = &mut outcome
        {
            match (&displaced, &req.override_reason) {
                (Some(lease), Some(reason)) => {
                    let other = OtherParty {
                        scope: &resource.scope,
                        purpose: &req.purpose,
                    };
                    self.apply_override(tx, who, lease, request_id, reason, other)?;
                    let held_on = inventory_sql::load_resource(tx, lease.resource_row)?;
                    *shown = Some(if can_see(who.project.as_ref(), &held_on.scope) {
                        Displaced {
                            holder: Some(lease.holder.clone()),
                            lease_id: Some(lease.id.clone()),
                        }
                    } else {
                        Displaced {
                            holder: None,
                            lease_id: None,
                        }
                    });
                }
                _ => self.maybe_request_yield(tx, request_id)?,
            }
        }
        Ok(outcome)
    }

    // One argument over the lint's limit; bundling them would only move the
    // list into a struct used once.
    #[allow(clippy::too_many_arguments)]
    fn enqueue(
        &self,
        tx: &Tx,
        who: &Caller,
        req: &AcquireRequest,
        resource: &Resource,
        pinned: Option<&Unit>,
        ask: &Ask<'_>,
        override_lease: Option<i64>,
    ) -> Result<AcquireOutcome, SchedulerError> {
        let before = QueueSnapshot::load(tx)?;
        let request_id = RequestId::new();
        let row = leases::insert_request(
            tx,
            &NewRequest {
                id: &request_id,
                resource_row: resource.row,
                unit_row: pinned.map(|u| u.row),
                holder: ask.holder,
                project: ask.project,
                priority: ask.priority,
                interruptible: ask.interruptible,
                purpose: ask.purpose,
                duration_ms: ask.duration_ms,
                created_at: self.now(),
                override_reason: ask.override_reason,
                override_lease,
                skip_checks: req.skip_checks,
            },
        )?;
        let after = QueueSnapshot::load(tx)?;
        self.publish_moves(tx, &before, &after)?;
        let (position, estimated_wait, blocked_by) =
            self.queued_state(tx, who, &after, row, resource, pinned)?;
        audit::record(
            tx,
            self.now(),
            who,
            "queued",
            &json!({
                "request": request_id,
                "resource": resource.id,
                "unit": pinned.map(|u| &u.id),
                "purpose": req.purpose,
                "position": position,
                "override_reason": req.override_reason,
                "skip_checks": req.skip_checks,
            }),
        )?;
        Ok(AcquireOutcome::Queued {
            request_id,
            position,
            estimated_wait,
            blocked_by,
            displaced: None,
            existing: false,
        })
    }

    /// Where the queued request at `row` stands in `queue`: its position,
    /// the estimated wait and what blocks it.
    fn queued_state(
        &self,
        tx: &Tx,
        who: &Caller,
        queue: &QueueSnapshot,
        row: i64,
        resource: &Resource,
        pinned: Option<&Unit>,
    ) -> Result<(u32, Option<Duration>, Option<BlockedBy>), SchedulerError> {
        let position = queue.position(row).ok_or(StoreError::Corrupt("requests"))?;
        let eligible: Vec<&Unit> = match pinned {
            Some(u) => vec![u],
            None => resource.units.iter().collect(),
        }
        .into_iter()
        .filter(|u| !u.retiring)
        .collect();
        let estimated_wait = self.estimate(tx, queue, row, &eligible)?;
        let mut blocked_by = {
            let book = self.check_book();
            blocked_by(
                tx,
                who,
                resource.row,
                pinned.map(|u| u.row),
                self.now(),
                |row| book.checking(row),
            )?
        };
        if let Some(BlockedBy::Unhealthy { units, .. }) = &mut blocked_by {
            self.mark_openers(tx, who, resource, units)?;
        }
        Ok((position, estimated_wait, blocked_by))
    }

    /// Name, for `who`, the processes holding open each unit that failed
    /// `not-open`: its own ones, and those of another agent session (whose
    /// host, or a bench it handed a lease to, is running and is the opener
    /// or its ancestor; or that is running and is named in the opener's
    /// environment).
    fn mark_openers(
        &self,
        tx: &Tx,
        who: &Caller,
        resource: &Resource,
        units: &mut [UnhealthyUnit],
    ) -> Result<(), SchedulerError> {
        let ctx = dispatch::health_context(tx, &who.holder)?;
        let mine = match &who.holder {
            HolderRef::AgentSession { session_id } => Some(session_id.as_str()),
            _ => None,
        };
        let mut others: Vec<Host> = host_store::hosts(tx)?
            .into_iter()
            .filter(|(session, _)| Some(session.as_str()) != mine)
            .map(|(_, host)| host)
            .collect();
        for lease in leases::live_leases(tx)? {
            if hand::process_held(&lease)
                && matches!(&lease.handed_by, Some(HolderRef::AgentSession { session_id })
                    if Some(session_id.as_str()) != mine)
                && let Some(bench) = hand::as_host(&lease.holder)
            {
                others.push(bench);
            }
        }
        for blocked in units
            .iter_mut()
            .filter(|u| u.message.starts_with(health::OPEN_BY))
        {
            let Some(unit) = resource.units.iter().find(|u| u.id == blocked.unit) else {
                continue;
            };
            let spec = health_spec(resource, unit);
            blocked.openers = self.health.openers(&spec, &unit.settings, &ctx);
            for opener in blocked.openers.iter_mut().filter(|o| !o.own) {
                opener.another_session =
                    others.iter().any(|h| health::descends_from(opener.pid, h))
                        || Self::started_by_another_session(tx, opener.pid, mine)?;
            }
        }
        Ok(())
    }

    /// Whether the environment of process `pid` names a running agent
    /// session other than `mine`: one that started it, wherever it was
    /// reparented.
    fn started_by_another_session(
        tx: &Tx,
        pid: u32,
        mine: Option<&str>,
    ) -> Result<bool, SchedulerError> {
        match health::session_of(pid) {
            Some(session) if Some(session.as_str()) != mine => hand::session_running(tx, &session),
            _ => Ok(false),
        }
    }

    /// The remaining time of live leases on the identity groups of the
    /// request's eligible (non-retiring) units, plus the declared durations
    /// of competing requests ahead, divided by the eligible unit count.
    ///
    /// `None` when no unit is eligible, when an eligible unit's group is free
    /// (the request queued only because of health, so no lease end will free
    /// it), when nothing is leased, or when a lease's remaining time is
    /// unknown (paused, or process-held past its end).
    fn estimate(
        &self,
        tx: &Tx,
        queue: &QueueSnapshot,
        row: i64,
        eligible: &[&Unit],
    ) -> Result<Option<Duration>, SchedulerError> {
        let Ok(units) = i64::try_from(eligible.len()) else {
            return Ok(None);
        };
        if units == 0 {
            return Ok(None);
        }
        let mut members: Vec<i64> = Vec::new();
        for unit in eligible {
            let unit_group = group(tx, unit.row)?;
            if !group_busy(tx, &unit_group)? {
                return Ok(None);
            }
            members.extend(unit_group);
        }
        members.sort_unstable();
        members.dedup();
        let live = leases::live_leases_on(tx, &members)?;
        if live.is_empty() {
            return Ok(None);
        }
        let now = self.now();
        let mut total: i64 = 0;
        for lease in live {
            let remaining = match lease.state {
                // Past its end, a process-held lease stays until its
                // process exits: when is unknown.
                LeaseState::Held
                    if hand::process_held(&lease) && lease.ends_at.is_none_or(|e| e <= now) =>
                {
                    None
                }
                LeaseState::Held => lease.ends_at.map(|e| e - now),
                LeaseState::Offered => Some(lease.duration_ms),
                LeaseState::Cleaning => lease.cleanup_deadline.map(|d| d - now),
                LeaseState::Paused | LeaseState::Ended => None,
            };
            let Some(remaining) = remaining else {
                return Ok(None);
            };
            total = total.saturating_add(remaining.max(0));
        }
        for ahead in queue.ahead_of(row) {
            total = total.saturating_add(ahead.duration_ms);
        }
        Ok(Some(from_millis(total / units)))
    }

    /// Claim an offered lease; its clock starts now. The holder's other
    /// queued requests for the same unit are cancelled and listed in the
    /// answer. Claiming a lease the caller already holds changes nothing and
    /// answers it with `already` set, so a retry is not an error.
    ///
    /// # Errors
    /// [`SchedulerError::NotFound`], [`SchedulerError::NotHolder`], or
    /// [`SchedulerError::BadState`] when the lease is not an open offer (an
    /// offer past its claim deadline reports `Ended`: it is withdrawn at the
    /// next dispatch).
    pub fn claim(&self, tx: &Tx, who: &Caller, id: &LeaseId) -> Result<Lease, SchedulerError> {
        let now = self.now();
        let lease = leases::find_lease(tx, id)?.ok_or(SchedulerError::NotFound)?;
        if lease.holder != who.holder {
            return Err(SchedulerError::NotHolder);
        }
        if lease.state == LeaseState::Held {
            let mut view = Self::lease_view(tx, lease)?;
            view.already = true;
            return Ok(view);
        }
        if lease.state != LeaseState::Offered {
            return Err(SchedulerError::BadState { state: lease.state });
        }
        if lease.claim_deadline.is_some_and(|d| now > d) {
            return Err(SchedulerError::BadState {
                state: LeaseState::Ended,
            });
        }
        let ends_at = now.saturating_add(lease.duration_ms);
        leases::set_held(tx, lease.row, ends_at)?;
        if lease.paused_for_lease.is_some() {
            // A borrower's declared duration, fixed now: extend moves
            // ends_at but not this.
            leases::set_borrow_due(tx, lease.row, ends_at)?;
        }
        audit::record(tx, now, who, "claimed", &json!({ "lease": id }))?;
        let cancelled_requests = self.cancel_own_requests_for(tx, who, lease.unit_row)?;
        let lease = leases::find_lease(tx, id)?.ok_or(SchedulerError::NotFound)?;
        let mut view = Self::lease_view(tx, lease)?;
        view.cancelled_requests = cancelled_requests;
        // Offered without its health checks (`skip_checks`), or with the
        // device gone since: either way the holder must know.
        view.warnings.extend(self.absent_warning(&view.settings));
        Ok(view)
    }

    fn lease_view(tx: &Tx, lease: LeaseRow) -> Result<Lease, SchedulerError> {
        let resource = inventory_sql::load_resource(tx, lease.resource_row)?;
        let unit = resource
            .units
            .iter()
            .find(|u| u.row == lease.unit_row)
            .ok_or(SchedulerError::NotFound)?;
        let brief = brief(&resource, unit);
        let held = lease.state == LeaseState::Held;
        Ok(Lease {
            expiring: held && lease.warning_sent && !lease.overdue,
            overdue: held && lease.overdue,
            already: false,
            cancelled_requests: Vec::new(),
            warnings: Vec::new(),
            id: lease.id,
            resource: resource.id,
            unit: unit.id.clone(),
            settings: unit.settings.clone(),
            resource_description: brief.resource_description,
            unit_description: brief.unit_description,
            unit_note: brief.unit_note,
            usage: brief.usage,
            resource_tags: brief.resource_tags,
            state: lease.state,
            holder: lease.holder,
            priority: lease.priority,
            interruptible: lease.interruptible,
            purpose: lease.purpose,
            duration: from_millis(lease.duration_ms),
            created_at: lease.created_at,
            ends_at: lease.ends_at,
            claim_deadline: lease.claim_deadline,
            cleanup_deadline: lease.cleanup_deadline,
            override_reason: lease.override_reason,
            dirty: lease.dirty,
            yield_deadline: lease.yield_deadline,
            paused_remaining: lease.paused_remaining_ms.map(from_millis),
            end_cause: lease.end_cause,
            request_id: lease.request_id,
        })
    }

    /// One of the caller's leases, in any state: one it holds, or a
    /// process-held one it may manage ([`Scheduler::may_manage`]).
    ///
    /// # Errors
    /// [`SchedulerError::NotFound`] for an unknown lease or one the caller
    /// may not manage (others' leases are not disclosed).
    pub fn get_lease(&self, tx: &Tx, who: &Caller, id: &LeaseId) -> Result<Lease, SchedulerError> {
        let lease = leases::find_lease(tx, id)?.ok_or(SchedulerError::NotFound)?;
        if !Self::may_manage(who, &lease) {
            return Err(SchedulerError::NotFound);
        }
        Self::lease_view(tx, lease)
    }

    /// Whether someone waits for the unit of lease `id`, a linked unit, or
    /// any unit of its resource.
    ///
    /// # Errors
    /// [`SchedulerError::NotFound`] for an unknown lease.
    pub fn lease_contended(tx: &Tx, id: &LeaseId) -> Result<bool, SchedulerError> {
        let lease = leases::find_lease(tx, id)?.ok_or(SchedulerError::NotFound)?;
        Self::has_waiter(tx, &lease)
    }

    /// Who the user's CLI, calling as `who`, acts as on live lease `id`:
    /// the lease's holder when it is a `User` holder (the CLI acts as that
    /// holder on leases it made), or `who` itself on a process-held lease,
    /// which the user may manage. Any other holder is not disclosed.
    ///
    /// # Errors
    /// [`SchedulerError::NotFound`] for an unknown or ended lease, or one
    /// held by anything else.
    pub fn user_holder(
        &self,
        tx: &Tx,
        who: &Caller,
        id: &LeaseId,
    ) -> Result<HolderRef, SchedulerError> {
        let lease = leases::find_lease(tx, id)?.ok_or(SchedulerError::NotFound)?;
        if lease.state == LeaseState::Ended {
            return Err(SchedulerError::NotFound);
        }
        match lease.holder {
            holder @ HolderRef::User { .. } => Ok(holder),
            _ if hand::process_held(&lease) && Self::may_manage(who, &lease) => {
                Ok(who.holder.clone())
            }
            _ => Err(SchedulerError::NotFound),
        }
    }

    /// The holder of request `id` while it is queued or its offer is
    /// pending, only when it is a `User` holder: the user's CLI acts as
    /// that holder to claim or cancel it. Any other holder is not
    /// disclosed.
    ///
    /// # Errors
    /// [`SchedulerError::NotFound`] for an unknown request, one that is
    /// neither queued nor offered, or one of anything but a `User` holder.
    pub fn user_request_holder(
        &self,
        tx: &Tx,
        id: &RequestId,
    ) -> Result<HolderRef, SchedulerError> {
        let holder = match leases::find_request(tx, id)? {
            Some(request) => request.holder,
            None => {
                leases::offer_for_request(tx, id)?
                    .ok_or(SchedulerError::NotFound)?
                    .holder
            }
        };
        match holder {
            HolderRef::User { .. } => Ok(holder),
            _ => Err(SchedulerError::NotFound),
        }
    }

    /// The caller's live leases (oldest first), the process-held ones it
    /// handed among them, and its queued requests (in queue order, with
    /// positions).
    ///
    /// # Errors
    /// [`SchedulerError::Store`] on storage failure.
    pub fn my_leases(&self, tx: &Tx, who: &Caller) -> Result<MyLeases, SchedulerError> {
        let mut mine = Vec::new();
        for lease in leases::live_leases(tx)? {
            if lease.holder == who.holder || lease.handed_by.as_ref() == Some(&who.holder) {
                mine.push(Self::lease_view(tx, lease)?);
            }
        }
        let requests = QueueSnapshot::load(tx)?
            .entries()
            .filter(|e| e.request.holder == who.holder)
            .map(|e| MyRequest {
                request_id: e.request.id.clone(),
                resource: e.resource.clone(),
                unit: e.unit.clone(),
                position: e.position,
                priority: e.request.priority,
                interruptible: e.request.interruptible,
                purpose: e.request.purpose.clone(),
                created_at: e.request.created_at,
            })
            .collect();
        Ok(MyLeases {
            leases: mine,
            requests,
        })
    }

    /// Withdraw a queued request. Waiters behind it are told their new
    /// positions. A request that was already offered a unit (and so left
    /// the queue) withdraws the offer instead: the offered lease ends as
    /// `Unclaimed` at once and the unit goes to the next in line.
    ///
    /// # Errors
    /// [`SchedulerError::NotFound`]; [`SchedulerError::NotHolder`] when the
    /// request is someone else's.
    pub fn cancel(&self, tx: &Tx, who: &Caller, id: &RequestId) -> Result<(), SchedulerError> {
        let Some(request) = leases::find_request(tx, id)? else {
            let offer = leases::offer_for_request(tx, id)?.ok_or(SchedulerError::NotFound)?;
            if offer.holder != who.holder {
                return Err(SchedulerError::NotHolder);
            }
            audit::record(
                tx,
                self.now(),
                who,
                "request_cancelled",
                &json!({ "request": id, "offer": offer.id }),
            )?;
            return self.end_lease(tx, &offer.id, EndCause::Unclaimed, true);
        };
        if request.holder != who.holder {
            return Err(SchedulerError::NotHolder);
        }
        let before = QueueSnapshot::load(tx)?;
        self.remove_request(tx, &request)?;
        let after = QueueSnapshot::load(tx)?;
        self.publish_moves(tx, &before, &after)?;
        audit::record(
            tx,
            self.now(),
            who,
            "request_cancelled",
            &json!({ "request": id }),
        )?;
        Ok(())
    }

    /// Who used a unit before: for each unit of `resource` (only `unit`,
    /// when given), its live lease first and then its ended leases, newest
    /// first, `limit` in all. A purpose is shown where the caller may see
    /// the purposes of leases on the resource, the rule `blocked_by` uses.
    ///
    /// # Errors
    /// [`SchedulerError::NotFound`] for a resource or unit the caller
    /// cannot see; [`SchedulerError::Store`] on storage failure.
    pub fn unit_history(
        &self,
        tx: &Tx,
        who: &Caller,
        resource: &ResourceId,
        unit: Option<&UnitId>,
        limit: u32,
    ) -> Result<Vec<UnitHistory>, SchedulerError> {
        let row = inventory_sql::find_visible(tx, who.project.as_ref(), resource)?
            .ok_or(SchedulerError::NotFound)?;
        let resource = inventory_sql::load_resource(tx, row)?;
        let purposes_visible = can_see(who.project.as_ref(), &resource.scope);
        let mut out = Vec::new();
        for u in resource
            .units
            .iter()
            .filter(|u| unit.is_none_or(|wanted| *wanted == u.id))
        {
            let mut rows: Vec<LeaseRow> = leases::live_leases_on(tx, &[u.row])?
                .into_iter()
                .filter(|l| l.state != LeaseState::Offered)
                .rev()
                .collect();
            let room = limit.saturating_sub(u32::try_from(rows.len()).unwrap_or(u32::MAX));
            rows.extend(leases::ended_leases_of(tx, u.row, room)?);
            rows.truncate(limit as usize);
            out.push(UnitHistory {
                unit: u.id.clone(),
                unit_note: u.note.clone(),
                leases: rows
                    .iter()
                    .map(|l| history_lease(who, l, purposes_visible))
                    .collect(),
            });
        }
        if out.is_empty() {
            return Err(SchedulerError::NotFound);
        }
        Ok(out)
    }

    /// Units, holders and queues of the resources in `view`. A holder whose
    /// resource the caller may not see is reported only as
    /// [`Occupancy::HeldInAnotherProject`].
    ///
    /// # Errors
    /// [`SchedulerError::Store`] on storage failure.
    pub fn status(&self, tx: &Tx, who: &Caller, view: View) -> Result<StatusView, SchedulerError> {
        let filter = match view {
            View::All => ScopeFilter::All,
            View::Caller => ScopeFilter::Visible(who.project.as_ref()),
        };
        let queue = QueueSnapshot::load(tx)?;
        let mut lease_resources: HashMap<i64, Resource> = HashMap::new();
        let mut out = Vec::new();
        for resource in inventory_sql::list_resources(tx, filter)? {
            let mut units = Vec::new();
            for unit in &resource.units {
                let live = leases::live_leases_on(tx, &group(tx, unit.row)?)?;
                let occupancy = match live.into_iter().next() {
                    None => Occupancy::Free,
                    Some(lease) => {
                        if let Entry::Vacant(slot) = lease_resources.entry(lease.resource_row) {
                            slot.insert(inventory_sql::load_resource(tx, lease.resource_row)?);
                        }
                        let held_on = &lease_resources[&lease.resource_row];
                        if view == View::All || can_see(who.project.as_ref(), &held_on.scope) {
                            let lease_unit = held_on
                                .units
                                .iter()
                                .find(|u| u.row == lease.unit_row)
                                .ok_or(StoreError::Corrupt("leases.unit_row"))?;
                            let notices = if hand::process_held(&lease)
                                && !matches!(who.holder, HolderRef::AgentSession { .. })
                            {
                                notices::unshown(tx, &lease.holder)?
                                    .into_iter()
                                    .filter(|n| n.lease_id.as_ref() == Some(&lease.id))
                                    .map(|n| n.action)
                                    .collect()
                            } else {
                                Vec::new()
                            };
                            Occupancy::Held(HolderView {
                                notices,
                                holder: lease.holder,
                                lease_id: lease.id,
                                state: lease.state,
                                purpose: lease.purpose,
                                resource: held_on.id.clone(),
                                unit: lease_unit.id.clone(),
                                ends_at: lease.ends_at,
                                cleanup_deadline: lease.cleanup_deadline,
                            })
                        } else {
                            Occupancy::HeldInAnotherProject
                        }
                    }
                };
                units.push(UnitStatus {
                    id: unit.id.clone(),
                    description: unit.description.clone(),
                    unit_note: unit.note.clone(),
                    retiring: unit.retiring,
                    dirty: unit.dirty.clone(),
                    last_health: unit.last_health.clone(),
                    last_health_at: unit.last_health_at,
                    occupancy,
                });
            }
            let entries = queue
                .entries()
                .filter(|e| e.request.resource_row == resource.row)
                .map(|e| QueueEntry {
                    request_id: e.request.id.clone(),
                    holder: e.request.holder.clone(),
                    priority: e.request.priority,
                    purpose: e.request.purpose.clone(),
                    position: e.position,
                    unit: e.unit.clone(),
                    created_at: e.request.created_at,
                })
                .collect();
            out.push(ResourceStatus {
                id: resource.id,
                ty: resource.ty,
                scope: resource.scope,
                description: resource.description,
                tags: resource.tags,
                shadows_user: resource.shadows_user,
                units,
                queue: entries,
            });
        }
        Ok(StatusView { resources: out })
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use super::*;

    #[test]
    fn user_scope_is_visible_to_everyone() {
        assert!(can_see(None, &Scope::User));
        assert!(can_see(
            Some(&ProjectKey(PathBuf::from("/a"))),
            &Scope::User
        ));
    }

    #[test]
    fn project_scope_is_visible_only_to_that_project() {
        let a = ProjectKey(PathBuf::from("/a"));
        let b = ProjectKey(PathBuf::from("/b"));
        assert!(can_see(Some(&a), &Scope::Project(a.clone())));
        assert!(!can_see(Some(&b), &Scope::Project(a.clone())));
        assert!(!can_see(None, &Scope::Project(a)));
    }

    #[test]
    fn invisible_holder_reads_as_another_project() {
        assert_eq!(
            Occupancy::HeldInAnotherProject.to_string(),
            "held by an agent in another project"
        );
    }
}
