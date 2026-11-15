//! Leases held by a process (spec §13.1): `hand` gives a live lease to a
//! running bench process, and `acquire --held-by` grants one straight to
//! it. The holder is a `CliProcess` (pid, start time, boot), so the lease
//! ends when the process does, as any `CliProcess` lease; `handed_by`
//! records who handed it.
//!
//! A process-held lease never expires and is never handed to another
//! holder while its process runs: only a release, an override or the
//! process exiting ends it (see `lifecycle`). It is never interruptible:
//! nobody could answer a yield request. Its notices go to the handing
//! agent session while that session runs, and otherwise stay pending for
//! the user (see `Scheduler::lease_notice`).

use serde::Serialize;
use serde_json::json;

use crate::health;
use crate::model::{Caller, HolderRef, Host, LeaseId, LeaseState};
use crate::scheduler::liveness;
use crate::scheduler::{Lease, Scheduler, SchedulerError, notify};
use crate::store::leases::{self, LeaseRow};
use crate::store::notices::NoticeKind;
use crate::store::{Tx, audit, sessions as host_store};

/// The process a lease was granted to, as a grant names it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct HeldProcess {
    pub pid: u32,
    /// Its command name (`/proc/<pid>/comm`).
    pub command: String,
}

/// The answer to [`Scheduler::hand`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Handed {
    /// The lease as it is now, held by the process.
    pub lease: Lease,
    /// The lease was interruptible, and handing it turned that off.
    pub interruptible_turned_off: bool,
}

/// Why a pid that names no process able to hold a lease is refused.
const NOT_A_PROCESS: &str = "it must name a running process other than pid 1 and the clerk daemon";
/// Why the caller's own Claude Code process is refused.
const OWN_HOST: &str = "it is your own Claude Code process, so the lease would never end while \
                        your session runs; give the pid of the bench";
/// Why a process of another agent session is refused.
const OTHER_SESSION: &str = "it belongs to another agent session, which may stop it at any \
                             time; give the pid of a bench of your own";

/// The holder for running process `pid`: its pid, start time and this
/// boot, so a reused pid is never taken for it.
///
/// # Errors
/// [`SchedulerError::InvalidPid`] for pid 0 or 1, the daemon's own pid, a
/// kernel thread, or a pid that names no running process.
pub fn process_holder(pid: u32) -> Result<HolderRef, SchedulerError> {
    let invalid = SchedulerError::InvalidPid {
        pid,
        why: NOT_A_PROCESS,
    };
    if pid <= 1 || pid == std::process::id() || liveness::is_kernel_thread(pid) {
        return Err(invalid);
    }
    let start_time = liveness::start_time(pid)
        .filter(|start| liveness::process_alive(pid, *start))
        .ok_or(invalid)?;
    Ok(HolderRef::CliProcess {
        pid,
        start_time,
        boot_id: liveness::boot_id(),
    })
}

/// The holder for `who`'s bench, running process `pid`, as
/// [`process_holder`]. An agent session may not give a lease to its own
/// Claude Code process (it would last as long as the session) nor to a
/// process of another running agent session (its host, or one descending
/// from it).
///
/// # Errors
/// [`SchedulerError::InvalidPid`] as [`process_holder`], and for those.
pub(super) fn bench_holder(tx: &Tx, who: &Caller, pid: u32) -> Result<HolderRef, SchedulerError> {
    let holder = process_holder(pid)?;
    let HolderRef::AgentSession { session_id: mine } = &who.holder else {
        return Ok(holder);
    };
    for (session, host) in host_store::hosts(tx)? {
        if !liveness::host_alive(&host) {
            continue;
        }
        if session == *mine && host.pid == pid {
            return Err(SchedulerError::InvalidPid { pid, why: OWN_HOST });
        }
        if session != *mine && health::descends_from(pid, &host) {
            return Err(SchedulerError::InvalidPid {
                pid,
                why: OTHER_SESSION,
            });
        }
    }
    Ok(holder)
}

/// Whether `lease` is held by a process it was handed to.
#[must_use]
pub fn process_held(lease: &LeaseRow) -> bool {
    lease.handed_by.is_some() && matches!(lease.holder, HolderRef::CliProcess { .. })
}

/// The process of a process-held `lease` with its command name; `None`
/// for any other lease.
#[must_use]
pub fn held_process(lease: &LeaseRow) -> Option<HeldProcess> {
    match lease.holder {
        HolderRef::CliProcess { pid, .. } if process_held(lease) => Some(HeldProcess {
            pid,
            command: liveness::command_name(pid).unwrap_or_default(),
        }),
        _ => None,
    }
}

/// The holder of `pid`'s process as a [`Host`], to tell whether it runs and
/// what descends from it.
pub(super) fn as_host(holder: &HolderRef) -> Option<Host> {
    match holder {
        HolderRef::CliProcess {
            pid,
            start_time,
            boot_id,
        } => Some(Host {
            pid: *pid,
            start_time: *start_time,
            boot_id: boot_id.clone(),
        }),
        _ => None,
    }
}

/// The processes holding live leases that agent session `session_id`
/// handed them.
///
/// # Errors
/// As [`leases::live_leases`].
pub(super) fn benches_of(tx: &Tx, session_id: &str) -> Result<Vec<Host>, SchedulerError> {
    let handing = HolderRef::AgentSession {
        session_id: session_id.to_owned(),
    };
    Ok(leases::live_leases(tx)?
        .iter()
        .filter(|l| process_held(l) && l.handed_by.as_ref() == Some(&handing))
        .filter_map(|l| as_host(&l.holder))
        .collect())
}

/// Whether agent session `session_id` runs now: its newest recorded host
/// is a running process.
pub(super) fn session_running(tx: &Tx, session_id: &str) -> Result<bool, SchedulerError> {
    Ok(host_store::current_host(tx, session_id)?.is_some_and(|h| liveness::host_alive(&h)))
}

impl Scheduler {
    /// Who may release, extend, note, confirm or hand on `lease`: its
    /// holder; and for a process-held lease, also the user (any caller
    /// that is not an agent session), the session that handed it, and any
    /// agent session of the lease's project.
    #[must_use]
    pub fn may_manage(who: &Caller, lease: &LeaseRow) -> bool {
        if lease.holder == who.holder {
            return true;
        }
        if !process_held(lease) {
            return false;
        }
        match &who.holder {
            HolderRef::AgentSession { .. } => {
                lease.handed_by.as_ref() == Some(&who.holder)
                    || (who.project.is_some() && who.project == lease.project)
            }
            HolderRef::CliProcess { .. } | HolderRef::User { .. } => true,
        }
    }

    /// Give held lease `id` to running process `pid`: the holder becomes
    /// that process and `handed_by` the caller. An interruptible lease is
    /// turned non-interruptible (a pending yield ask is withdrawn), and the
    /// answer says so. Audited as `lease_handed`. A caller that may not
    /// manage the lease hands it by override, and its holder is told
    /// (`Overridden`) to stop using the unit.
    ///
    /// # Errors
    /// [`SchedulerError::NotFound`]; [`SchedulerError::NotHolder`] when the
    /// caller may not manage the lease ([`Scheduler::may_manage`]) and
    /// gives no override reason; [`SchedulerError::BadState`] unless held;
    /// [`SchedulerError::Borrowed`] for a borrower's lease, which goes back
    /// to its lender on a reclaim whatever its holder does;
    /// [`SchedulerError::InvalidPid`] as [`bench_holder`].
    pub fn hand(
        &self,
        tx: &Tx,
        who: &Caller,
        id: &LeaseId,
        pid: u32,
    ) -> Result<Handed, SchedulerError> {
        let lease = leases::find_lease(tx, id)?.ok_or(SchedulerError::NotFound)?;
        let overriding = who
            .override_reason
            .as_deref()
            .is_some_and(|r| !r.trim().is_empty());
        let displacing = !Self::may_manage(who, &lease);
        if displacing && !overriding {
            return Err(SchedulerError::NotHolder);
        }
        if lease.state != LeaseState::Held {
            return Err(SchedulerError::BadState { state: lease.state });
        }
        if lease.paused_for_lease.is_some() {
            return Err(SchedulerError::Borrowed);
        }
        let holder = bench_holder(tx, who, pid)?;
        let interruptible_turned_off = lease.interruptible;
        if interruptible_turned_off {
            // Closed while its holder is still the one a pending yield ask
            // went to, so the withdrawal reaches it.
            leases::set_interruptible(tx, lease.row, false)?;
            self.interruptible_changed(tx, &lease, false)?;
        }
        if displacing {
            // Told while it is still the holder, so the notice reaches it.
            self.tell_displaced(tx, &lease, pid)?;
        }
        leases::set_handed(tx, lease.row, &holder, &who.holder)?;
        audit::record(
            tx,
            self.now(),
            who,
            "lease_handed",
            &json!({
                "lease": id,
                "from": lease.holder,
                "to": holder,
                "command": liveness::command_name(pid),
                "interruptible_turned_off": interruptible_turned_off,
                "override_reason": who.override_reason,
            }),
        )?;
        Ok(Handed {
            lease: Self::view(tx, id)?,
            interruptible_turned_off,
        })
    }

    /// Tell the holder of `lease`, handed to process `pid` by an override,
    /// to stop using its unit: the lease goes on, but no longer for it.
    fn tell_displaced(&self, tx: &Tx, lease: &LeaseRow, pid: u32) -> Result<(), SchedulerError> {
        let command = liveness::command_name(pid).unwrap_or_default();
        let notice = self.lease_notice(
            tx,
            lease,
            NoticeKind::Overridden,
            format!(
                "Lease {} was handed to process pid {pid} ({command}) by override at the \
                 user's request: stop using the unit now; it is no longer yours. Acquire again \
                 if you still need one.",
                lease.id
            ),
        )?;
        notify(tx, notice, lease.project.as_ref(), None)?;
        Ok(())
    }
}
