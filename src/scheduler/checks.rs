//! Health checks off the engine thread.
//!
//! A check can take up to `health_timeout`, so it never runs inside a store
//! transaction. Scheduling reads a unit's [`CheckState`] from the
//! [`CheckBook`]; a unit with no fresh result is marked checking and a
//! [`CheckJob`] is queued. The engine hands queued jobs to the [`CheckPool`]
//! once its transaction has ended; the pool's answer comes back as an engine
//! job that records the result and dispatches again.
//!
//! A spec that looks at who holds a device open (`not-open`) answers per
//! requester: its results are kept per [`HealthContext`]; any other spec's
//! one result serves every requester.

use std::collections::HashMap;
use std::io;
use std::sync::Arc;
use std::time::Duration;

use tokio::runtime::Handle;
use tokio::sync::Semaphore;

use crate::health::{self, Checked, HealthContext, HealthResult};
use crate::model::{HealthSpec, ResourceId, UnitId, UnitSettings};
use crate::scheduler::HealthProbe;

/// Most checks running at once in one pool.
pub const CHECK_CONCURRENCY: usize = 4;
/// How long a healthy result stands.
pub const HEALTHY_TTL: Duration = Duration::from_secs(5);
/// Time past its limit that a check gets to answer for itself: a checker
/// that honours its own timeout has stopped its work and said why by then.
const TIMEOUT_GRACE: Duration = Duration::from_millis(250);

/// Names one check of one unit. A result whose ticket is no longer the
/// unit's current one is dropped.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CheckTicket {
    /// The unit's row.
    pub row: i64,
    /// Which check of the unit.
    pub token: u64,
}

/// A check to run.
#[derive(Debug, Clone)]
pub struct CheckJob {
    pub ticket: CheckTicket,
    pub spec: HealthSpec,
    pub resource: ResourceId,
    pub unit: UnitId,
    pub settings: UnitSettings,
    /// Who the check runs for.
    pub context: HealthContext,
}

/// What is known about a unit's health right now.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum CheckState {
    /// No result stands: never checked, expired, or checked against other
    /// settings or another health spec.
    Due,
    /// A check is on its way.
    Checking,
    /// A result that still stands.
    Fresh { healthy: bool },
}

#[derive(Debug, Clone, Copy)]
enum Slot {
    Checking { token: u64 },
    Fresh { healthy: bool, until: i64 },
}

/// A unit's slot, with what it was checked against: a unit whose settings
/// or health spec differ (an update, or a reused row id) is checked afresh.
#[derive(Debug)]
struct Entry {
    settings: UnitSettings,
    spec: HealthSpec,
    slot: Slot,
}

/// The part of `ctx` that `spec`'s result depends on: all of it for a spec
/// that looks at openers, none for any other.
pub(super) fn context_for(spec: &HealthSpec, ctx: &HealthContext) -> HealthContext {
    if health::reads_openers(spec) {
        ctx.clone()
    } else {
        HealthContext::default()
    }
}

/// Check states by unit row and [`context_for`] the requester, in memory
/// only (a restart forgets them, which only costs a check), and the jobs
/// waiting to go to the pool.
#[derive(Debug, Default)]
pub(super) struct CheckBook {
    entries: HashMap<(i64, HealthContext), Entry>,
    next_token: u64,
    queued: Vec<CheckJob>,
}

impl CheckBook {
    pub(super) fn state(
        &self,
        row: i64,
        ctx: &HealthContext,
        settings: &UnitSettings,
        spec: &HealthSpec,
        now: i64,
    ) -> CheckState {
        match self.entries.get(&(row, context_for(spec, ctx))) {
            Some(e) if e.settings == *settings && e.spec == *spec => match e.slot {
                Slot::Checking { .. } => CheckState::Checking,
                Slot::Fresh { healthy, until } if now < until => CheckState::Fresh { healthy },
                Slot::Fresh { .. } => CheckState::Due,
            },
            _ => CheckState::Due,
        }
    }

    /// Whether a check of the unit at `row`, for anyone, is on its way.
    pub(super) fn checking(&self, row: i64) -> bool {
        self.entries
            .iter()
            .any(|((r, _), e)| *r == row && matches!(e.slot, Slot::Checking { .. }))
    }

    /// Mark the unit checking for `ctx` and queue a job for it.
    pub(super) fn begin(
        &mut self,
        row: i64,
        ctx: &HealthContext,
        resource: &ResourceId,
        unit: &UnitId,
        settings: &UnitSettings,
        spec: &HealthSpec,
    ) {
        self.next_token += 1;
        let token = self.next_token;
        let context = context_for(spec, ctx);
        self.entries.insert(
            (row, context.clone()),
            Entry {
                settings: settings.clone(),
                spec: spec.clone(),
                slot: Slot::Checking { token },
            },
        );
        self.queued.push(CheckJob {
            ticket: CheckTicket { row, token },
            spec: spec.clone(),
            resource: resource.clone(),
            unit: unit.clone(),
            settings: settings.clone(),
            context,
        });
    }

    /// Keep an unhealthy result for `ctx` until `until`, whatever the
    /// unit's slot held.
    pub(super) fn keep_unhealthy(
        &mut self,
        row: i64,
        ctx: &HealthContext,
        settings: &UnitSettings,
        spec: &HealthSpec,
        until: i64,
    ) {
        self.entries.insert(
            (row, context_for(spec, ctx)),
            Entry {
                settings: settings.clone(),
                spec: spec.clone(),
                slot: Slot::Fresh {
                    healthy: false,
                    until,
                },
            },
        );
    }

    /// Settle the check `ticket` names, keeping its result until the time
    /// `until` picks for it. False when the ticket is out of date.
    pub(super) fn settle(
        &mut self,
        ticket: CheckTicket,
        healthy: bool,
        until: impl FnOnce(bool) -> i64,
    ) -> bool {
        // Tokens are unique across the book, so at most one entry matches.
        let entry = self.entries.iter_mut().find(|((row, _), e)| {
            *row == ticket.row
                && matches!(e.slot, Slot::Checking { token } if token == ticket.token)
        });
        match entry {
            Some((_, e)) => {
                e.slot = Slot::Fresh {
                    healthy,
                    until: until(healthy),
                };
                true
            }
            None => false,
        }
    }

    /// Forget the unit's results and checks, for everyone.
    pub(super) fn forget(&mut self, row: i64) {
        self.entries.retain(|(r, _), _| *r != row);
    }

    /// Forget the unit's result for `ctx` only.
    pub(super) fn forget_for(&mut self, row: i64, ctx: &HealthContext, spec: &HealthSpec) {
        self.entries.remove(&(row, context_for(spec, ctx)));
    }

    pub(super) fn take_jobs(&mut self) -> Vec<CheckJob> {
        std::mem::take(&mut self.queued)
    }
}

type Done = dyn Fn(CheckTicket, Checked) + Send + Sync;

/// Runs checks on blocking threads, at most [`CHECK_CONCURRENCY`] at once.
pub struct CheckPool {
    runtime: Handle,
    permits: Arc<Semaphore>,
    probe: Arc<dyn HealthProbe>,
    timeout: Duration,
    done: Arc<Done>,
}

impl CheckPool {
    /// A pool running checks with `probe`, each bounded by `timeout`, and
    /// answering through `done`.
    ///
    /// # Errors
    /// [`io::Error`] when the runtime the checks use cannot be started.
    pub fn new(
        probe: Arc<dyn HealthProbe>,
        timeout: Duration,
        done: impl Fn(CheckTicket, Checked) + Send + Sync + 'static,
    ) -> io::Result<Self> {
        Ok(Self {
            runtime: health::runtime()?,
            permits: Arc::new(Semaphore::new(CHECK_CONCURRENCY)),
            probe,
            timeout,
            done: Arc::new(done),
        })
    }

    /// Run `job` and report its result; returns at once. A check that has
    /// not answered within `timeout` (per check in its spec) is reported
    /// unhealthy, `timed out`. Its thread keeps its permit until it really
    /// ends, so hung checks never exceed the bound.
    pub fn run(&self, job: CheckJob) {
        let permits = self.permits.clone();
        let probe = self.probe.clone();
        let done = self.done.clone();
        let checks = u32::try_from(job.spec.checks.len().max(1)).unwrap_or(u32::MAX);
        let limit = self.timeout.saturating_mul(checks) + TIMEOUT_GRACE;
        self.runtime.spawn(async move {
            let ticket = job.ticket;
            let Ok(permit) = permits.acquire_owned().await else {
                // The semaphore is never closed.
                return done(ticket, failed("not checked"));
            };
            let work = tokio::task::spawn_blocking(move || {
                let _permit = permit;
                probe.check_for(
                    &job.spec,
                    &job.resource,
                    &job.unit,
                    &job.settings,
                    &job.context,
                )
            });
            let checked = match tokio::time::timeout(limit, work).await {
                Ok(Ok(checked)) => checked,
                Ok(Err(_)) => failed("check failed unexpectedly"),
                Err(_) => failed("timed out"),
            };
            done(ticket, checked);
        });
    }
}

/// A check that failed for everyone, saying `why`.
fn failed(why: &str) -> Checked {
    Checked::same(HealthResult::Unhealthy(why.to_owned()))
}
