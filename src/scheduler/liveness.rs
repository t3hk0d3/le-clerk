//! Holder liveness: ending everything a holder that went away still has.
//!
//! A `CliProcess` holder is identified by pid, start time (as
//! [`crate::platform::process`] reports it) and boot id, so neither a pid
//! the kernel reused for another process nor a (pid, start time) pair that
//! came up again after a reboot keeps a dead holder's leases alive. [`probe_all`] checks every such
//! holder that has a live lease or a queued request; the engine calls it
//! periodically. `AgentSession` holders end through their liveness streams
//! and the reconnect grace instead ([`crate::scheduler::session`], which
//! reuses [`Scheduler::end_holders`]); `User` holders only through lease
//! expiry.

use std::collections::HashSet;

use serde_json::json;

use crate::model::{EndCause, HolderRef, Host, LeaseId, LeaseState, RequestId};
use crate::platform;
use crate::scheduler::dispatch::QueueSnapshot;
use crate::scheduler::{Scheduler, SchedulerError, clerk_actor};
use crate::store::notices::NoticeKind;
use crate::store::{Tx, audit, leases};

/// The start time of process `pid`, or `None` when there is no such
/// process.
#[must_use]
pub fn start_time(pid: u32) -> Option<u64> {
    platform::process(pid).map(|p| p.start_time)
}

/// Whether process `pid` is a kernel thread; false when it cannot be read.
#[must_use]
pub fn is_kernel_thread(pid: u32) -> bool {
    platform::process(pid).is_some_and(|p| p.kernel_thread)
}

/// The command name of process `pid`, or `None` when it cannot be read.
#[must_use]
pub fn command_name(pid: u32) -> Option<String> {
    platform::process(pid).map(|p| p.command)
}

/// The start time of the current process, used to build a CLI's
/// [`HolderRef::CliProcess`]. `None` when it cannot be read: the caller
/// must not build a `CliProcess` holder then, since any start time it made
/// up would get its leases ended by the next probe.
#[must_use]
pub fn self_start_time() -> Option<u64> {
    platform::self_start_time()
}

/// True when process `pid` exists, is not a zombie, and started at
/// `start_time`. A missing process, or a different start time (the pid was
/// reused), means dead.
#[must_use]
pub fn process_alive(pid: u32, start_time: u64) -> bool {
    platform::process(pid).is_some_and(|p| !p.zombie && p.start_time == start_time)
}

/// This boot's id; `None` when it cannot be read.
#[must_use]
pub fn boot_id() -> Option<String> {
    platform::boot_id()
}

/// False only when `recorded` is a boot other than this one. A missing boot
/// id proves nothing: rows from before boot ids survive on pid and start
/// time alone.
fn on_this_boot(recorded: Option<&str>) -> bool {
    match (recorded, boot_id()) {
        (Some(recorded), Some(current)) => recorded == current,
        _ => true,
    }
}

/// [`process_alive`], and not recorded on another boot.
#[must_use]
pub fn alive_on_boot(pid: u32, start_time: u64, boot: Option<&str>) -> bool {
    on_this_boot(boot) && process_alive(pid, start_time)
}

/// True while `host`'s process runs, as for [`alive_on_boot`].
#[must_use]
pub fn host_alive(host: &Host) -> bool {
    alive_on_boot(host.pid, host.start_time, host.boot_id.as_deref())
}

/// True when `holder` is a `CliProcess` whose process is gone. Other kinds
/// of holder end some other way.
#[must_use]
pub fn process_holder_gone(holder: &HolderRef) -> bool {
    match holder {
        HolderRef::CliProcess {
            pid,
            start_time,
            boot_id,
        } => !alive_on_boot(*pid, *start_time, boot_id.as_deref()),
        _ => false,
    }
}

/// Check every `CliProcess` holder that has a live lease or a queued
/// request, and call [`Scheduler::holder_gone`] for each one whose process
/// is no longer alive. Returns the holders found gone, in the order first
/// seen (leases by row, then requests by row).
///
/// # Errors
/// [`SchedulerError::Store`] on storage failure.
pub fn probe_all(tx: &Tx, sched: &Scheduler) -> Result<Vec<HolderRef>, SchedulerError> {
    let mut seen: HashSet<HolderRef> = HashSet::new();
    let mut holders: Vec<HolderRef> = Vec::new();
    let lease_holders = leases::live_leases(tx)?.into_iter().map(|l| l.holder);
    let request_holders = leases::queued_requests(tx)?.into_iter().map(|r| r.holder);
    for holder in lease_holders.chain(request_holders) {
        if matches!(holder, HolderRef::CliProcess { .. }) && seen.insert(holder.clone()) {
            holders.push(holder);
        }
    }
    let mut gone = Vec::new();
    for holder in holders {
        if !process_holder_gone(&holder) {
            continue;
        }
        tracing::info!(?holder, "holder process is gone; ending its leases");
        sched.holder_gone(tx, &holder)?;
        gone.push(holder);
    }
    Ok(gone)
}

/// What [`Scheduler::end_holders`] took away.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct HolderEnded {
    /// The queued requests dropped.
    pub requests: Vec<RequestId>,
    /// The leases ended.
    pub leases: Vec<LeaseId>,
}

impl Scheduler {
    /// `holder` went away: drop its queued requests (a holder asked to
    /// yield for one is told the ask is withdrawn, and waiters behind are
    /// told their new positions), then end each of its live leases with
    /// cause `HolderGone` and cleanup unconfirmed, through
    /// [`Scheduler::end_lease`]. A held or cleaning lease's unit is marked
    /// dirty (`holder_gone`); a paused lease forfeits its claim, so its
    /// borrower keeps the unit; a borrower's unit returns to the paused
    /// holder. One `holder_gone` audit entry lists what was dropped and
    /// ended, and the call ends with a dispatch. All in `tx`.
    ///
    /// # Errors
    /// [`SchedulerError::Store`] on storage failure.
    pub fn holder_gone(&self, tx: &Tx, holder: &HolderRef) -> Result<(), SchedulerError> {
        let ended = self.end_holders(tx, &|h| h == holder, EndCause::HolderGone, false)?;
        audit::record(
            tx,
            self.now(),
            &clerk_actor(),
            "holder_gone",
            &json!({
                "holder": holder,
                "requests_dropped": ended.requests,
                "leases_ended": ended.leases,
            }),
        )?;
        self.dispatch(tx)
    }

    /// End everything of every holder `matches` accepts: drop its queued
    /// requests through `remove_request` (so a holder asked to yield for one
    /// is told the ask is withdrawn; waiters behind are told their new
    /// positions), then end each of its live leases with `cause` and cleanup
    /// unconfirmed, through [`Scheduler::end_lease`]. With `tell`, each
    /// dropped request's holder gets `QueueDropped` (a holder that is gone
    /// cannot read it). The caller audits and dispatches.
    ///
    /// # Errors
    /// [`SchedulerError::Store`] on storage failure.
    pub fn end_holders(
        &self,
        tx: &Tx,
        matches: &dyn Fn(&HolderRef) -> bool,
        cause: EndCause,
        tell: bool,
    ) -> Result<HolderEnded, SchedulerError> {
        // Requests go first, so no dispatch below offers the holder a unit.
        let requests: Vec<_> = leases::queued_requests(tx)?
            .into_iter()
            .filter(|r| matches(&r.holder))
            .collect();
        let dropped = if tell {
            self.drop_requests(tx, &requests, NoticeKind::QueueDropped, &|resource| {
                format!(
                    "An administrator removed you from the queue for {resource}; acquire again \
                     if you still need it."
                )
            })?
        } else {
            let before = QueueSnapshot::load(tx)?;
            for request in &requests {
                self.remove_request(tx, request)?;
            }
            let after = QueueSnapshot::load(tx)?;
            self.publish_moves(tx, &before, &after)?;
            requests.into_iter().map(|r| r.id).collect()
        };
        let live: Vec<_> = leases::live_leases(tx)?
            .into_iter()
            .filter(|l| matches(&l.holder))
            .map(|l| l.id)
            .collect();
        let mut ended = Vec::new();
        for id in live {
            // Re-read: ending one lease dispatches, which may change another.
            let still_live =
                leases::find_lease(tx, &id)?.is_some_and(|l| l.state != LeaseState::Ended);
            if still_live {
                self.end_lease(tx, &id, cause, false)?;
                ended.push(id);
            }
        }
        Ok(HolderEnded {
            requests: dropped,
            leases: ended,
        })
    }
}

#[cfg(test)]
mod tests {
    use std::process::{Child, Command};
    use std::thread;
    use std::time::{Duration, Instant};

    use super::*;

    /// Polls `f` until it gives `Some`, for up to five seconds.
    fn eventually<T>(mut f: impl FnMut() -> Option<T>) -> T {
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            if let Some(v) = f() {
                return v;
            }
            assert!(Instant::now() < deadline, "condition never held");
            thread::sleep(Duration::from_millis(10));
        }
    }

    /// A child, killed and reaped when dropped.
    struct Kid(Child);

    impl Drop for Kid {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }

    mod process_alive {
        use super::*;

        mod on_a_live_process_with_its_start_time {
            use super::*;

            #[test]
            fn is_true() {
                let kid = Kid(Command::new("sleep").arg("30").spawn().unwrap());
                let pid = kid.0.id();
                assert!(process_alive(pid, start_time(pid).unwrap()));
            }
        }

        mod on_a_reused_pid {
            use super::*;

            /// The pid now names a process that started at another time
            /// than the one recorded.
            #[test]
            fn is_false() {
                let kid = Kid(Command::new("sleep").arg("30").spawn().unwrap());
                let pid = kid.0.id();
                let recorded = start_time(pid).unwrap() + 1;
                assert!(!process_alive(pid, recorded));
            }
        }

        mod on_a_zombie {
            use super::*;

            #[test]
            fn is_false() {
                let kid = Kid(Command::new("true").spawn().unwrap());
                let pid = kid.0.id();
                // Not waited for: once it exits it stays a zombie until reaped.
                let zombie = eventually(|| platform::process(pid).filter(|p| p.zombie));
                assert!(!process_alive(pid, zombie.start_time));
            }
        }

        mod on_a_reaped_pid {
            use super::*;

            #[test]
            fn is_false() {
                let mut child = Command::new("true").spawn().unwrap();
                let pid = child.id();
                let recorded = start_time(pid).unwrap();
                child.wait().unwrap();
                assert!(!process_alive(pid, recorded));
            }
        }
    }
}
