//! Agent-session hosts and liveness.
//!
//! An `AgentSession` holder is the Claude Code session
//! (`CLAUDE_CODE_SESSION_ID`). Every agent call and hook also reports its
//! **host**, the Claude Code process (`CLAUDE_PID`, with its start time so
//! a reused pid is never mistaken for it). A session may have several hosts
//! (resumed in a second terminal). A process runs one session at a time:
//! when a hook reports another session from it ([`Sessions::report`]), it
//! leaves the sessions it ran before (`/clear`, `/resume` of another
//! conversation); other calls never switch it ([`Sessions::touch`]).
//!
//! A session is alive while it has a host whose process runs. When it stops
//! being alive (unhosted, or its process gone as [`Sessions::probe`] finds),
//! the reconnect grace starts; a report of the same session from any
//! process within it re-hosts the session and cancels the grace (`--continue`
//! and `--resume` keep the session id). When the grace runs out the
//! session's leases end with cause `holder_gone` and its requests are
//! dropped ([`Sessions::expire`]). `SessionEnd` ends a session at once, but
//! only from its current host ([`Sessions::end`]).
//!
//! ```text
//! on report(s, h):  (hooks) for t != s with h in hosts[t]: remove h;
//!                   if hosts[t] empty: grace[t] = now + grace
//!                   add h to hosts[s]; cancel grace[s]
//! on touch(s, h):   (calls) no h: not hosted; if h in hosts[t] for some
//!                   t != s and not in hosts[s]: nothing, h runs t; else as
//!                   report without the removal
//! on probe:         remove dead hosts; a session left empty: grace starts;
//!                   every AgentSession with live leases, no host and no
//!                   grace: grace starts (sweep_hostless)
//! on end(s, h):     remove h; if hosts[s] empty: end now (no grace)
//! on tick(now):     for s with grace[s] <= now: end_holder(AgentSession(s)); forget s
//! on daemon start:  hosts loaded from the store; every AgentSession with live
//!                   leases or requests and no running host: grace[s] = boot + grace
//! ```
//!
//! Hosts are kept in the store (`agent_hosts`), so a daemon restart keeps
//! a running agent's leases without waiting for it to call again.
//!
//! Work that writes the store goes through [`Sessions::transact`]: it runs
//! on a copy of the record, which replaces the record only once the store
//! transaction has committed, so a failed commit leaves memory and store
//! in agreement.

use std::collections::HashMap;
use std::time::Duration;

use serde_json::json;

use crate::model::{Caller, EndCause, HolderRef, Host};
use crate::scheduler::liveness::{HolderEnded, host_alive};
use crate::scheduler::{Scheduler, SchedulerError, clerk_actor};
use crate::store::{Store, StoreError, Tx, audit, leases, notices, sessions as host_store};

/// What [`Sessions::report`] did besides recording the host.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Reported {
    /// The sessions the reporting process ran before and left, which have
    /// no host left and whose grace started.
    pub unhosted: Vec<String>,
}

/// Whether the process behind a call runs the calling session
/// ([`Sessions::touch`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Hosting {
    /// The process is one of the session's hosts.
    Hosted,
    /// The call named no process.
    NotHosted,
    /// The process runs this other session now.
    HostRunsOther(String),
}

/// One agent session as the liveness record knows it.
#[derive(Debug, Clone, Default)]
struct Session {
    /// The processes running it (usually one; two when it is resumed in a
    /// second terminal).
    hosts: Vec<Host>,
    /// When the grace runs out, unix ms; set only while it has no host.
    grace_until: Option<i64>,
    /// A `clerk hook watch` has armed for it: in memory only, re-learned at
    /// the watcher's next step after a daemon restart, and gone with the
    /// session's last host.
    watched: bool,
}

/// The liveness record of every agent session the engine has seen.
#[derive(Debug, Clone)]
pub struct Sessions {
    grace_ms: i64,
    known: HashMap<String, Session>,
    /// The leases each process's last ended session released
    /// ([`Sessions::end`]), for the next session's brief: each as
    /// `{lease_id, resource, unit, purpose}`.
    released: HashMap<Host, Vec<serde_json::Value>>,
}

impl Sessions {
    /// An empty record with a reconnect grace of `reconnect_grace`.
    #[must_use]
    pub fn new(reconnect_grace: Duration) -> Self {
        Self {
            grace_ms: i64::try_from(reconnect_grace.as_millis()).unwrap_or(i64::MAX),
            known: HashMap::new(),
            released: HashMap::new(),
        }
    }

    /// Run `f` on a copy of this record inside a transaction of `store`;
    /// the copy replaces the record only once the transaction committed.
    /// On any error (from `f`, or the commit) the record is unchanged.
    ///
    /// # Errors
    /// `f`'s error, or the store's.
    pub fn transact<T, E: From<StoreError>>(
        &mut self,
        store: &mut Store,
        f: impl FnOnce(&Tx<'_>, &mut Sessions) -> Result<T, E>,
    ) -> Result<T, E> {
        let mut draft = self.clone();
        let value = store.tx(|tx| f(tx, &mut draft))?;
        *self = draft;
        Ok(value)
    }

    /// A hook reported that `host` runs `session_id` now, at `now_ms`:
    /// `host` is one of its hosts (any grace is cancelled), and `host` no
    /// longer runs any other session (a process runs one session at a
    /// time: `/clear`, `/resume`). Only hooks report this way; every other
    /// call goes through [`Sessions::touch`], which never switches a
    /// process to another session.
    ///
    /// # Errors
    /// [`StoreError`] on storage failure.
    pub fn report(
        &mut self,
        tx: &Tx,
        session_id: &str,
        host: Host,
        now_ms: i64,
    ) -> Result<Reported, StoreError> {
        self.adopt_boot_id(tx, &host)?;
        let mut left: Vec<String> = self
            .known
            .iter()
            .filter(|(id, s)| id.as_str() != session_id && s.hosts.contains(&host))
            .map(|(id, _)| id.clone())
            .collect();
        left.sort();
        let mut unhosted = Vec::new();
        for id in left {
            if self.drop_host(tx, &id, &host, now_ms)? {
                unhosted.push(id);
            }
        }
        self.add(tx, session_id, host, now_ms)?;
        Ok(Reported { unhosted })
    }

    /// A call of `session_id` (a CLI command, a notice wait) came from
    /// `host` at `now_ms`; what that says about its hosting. It never takes
    /// a process back from the session it runs now (a call left over from
    /// before `/clear` must not undo it): [`Hosting::HostRunsOther`],
    /// changing nothing, when `host` runs another session and not this
    /// one. Otherwise `host` is recorded as one of the session's hosts (a
    /// call may be the first of a resumed session). A call that names no
    /// process is [`Hosting::NotHosted`], whatever hosts the session has.
    ///
    /// # Errors
    /// [`StoreError`] on storage failure.
    pub fn touch(
        &mut self,
        tx: &Tx,
        session_id: &str,
        host: Option<Host>,
        now_ms: i64,
    ) -> Result<Hosting, StoreError> {
        let Some(host) = host else {
            return Ok(Hosting::NotHosted);
        };
        self.adopt_boot_id(tx, &host)?;
        if self.hosts_of(session_id).contains(&host) {
            return Ok(Hosting::Hosted);
        }
        let other = self
            .known
            .iter()
            .filter(|(id, s)| id.as_str() != session_id && s.hosts.contains(&host))
            .map(|(id, _)| id)
            .min();
        if let Some(other) = other {
            return Ok(Hosting::HostRunsOther(other.clone()));
        }
        self.add(tx, session_id, host, now_ms)?;
        Ok(Hosting::Hosted)
    }

    /// `host` reports its boot id: every record of the same process from
    /// before boot ids takes it, so the two are one host from now on.
    fn adopt_boot_id(&mut self, tx: &Tx, host: &Host) -> Result<(), StoreError> {
        if host.boot_id.is_none() {
            return Ok(());
        }
        for (id, session) in &mut self.known {
            for known in &mut session.hosts {
                if known.boot_id.is_none()
                    && known.pid == host.pid
                    && known.start_time == host.start_time
                {
                    known.boot_id.clone_from(&host.boot_id);
                    host_store::set_boot_id(tx, id, host)?;
                }
            }
        }
        Ok(())
    }

    /// Add `host` to `session_id`'s hosts and cancel its grace.
    fn add(
        &mut self,
        tx: &Tx,
        session_id: &str,
        host: Host,
        now_ms: i64,
    ) -> Result<(), StoreError> {
        let session = self.known.entry(session_id.to_owned()).or_default();
        session.grace_until = None;
        if !session.hosts.contains(&host) {
            host_store::add_host(tx, session_id, &host, now_ms)?;
            session.hosts.push(host);
        }
        Ok(())
    }

    /// Remove `host` from `session_id`'s hosts; when none is left the grace
    /// starts at `now_ms` and `true` is returned.
    fn drop_host(
        &mut self,
        tx: &Tx,
        session_id: &str,
        host: &Host,
        now_ms: i64,
    ) -> Result<bool, StoreError> {
        let session = self.known.entry(session_id.to_owned()).or_default();
        session.hosts.retain(|h| h != host);
        host_store::remove_host(tx, session_id, host)?;
        if session.hosts.is_empty() {
            // Its watcher ran in the process that is gone or moved on.
            session.watched = false;
        }
        if session.hosts.is_empty() && session.grace_until.is_none() {
            session.grace_until = Some(now_ms.saturating_add(self.grace_ms));
            return Ok(true);
        }
        Ok(false)
    }

    /// Drop every host whose process is gone at `now_ms`. Returns the
    /// sessions left with no host, whose grace started.
    ///
    /// # Errors
    /// [`StoreError`] on storage failure.
    pub fn probe(&mut self, tx: &Tx, now_ms: i64) -> Result<Vec<String>, StoreError> {
        let mut dead: Vec<(String, Host)> = self
            .known
            .iter()
            .flat_map(|(id, s)| s.hosts.iter().map(move |h| (id.clone(), h.clone())))
            .filter(|(_, h)| !host_alive(h))
            .collect();
        dead.sort_by(|a, b| a.0.cmp(&b.0));
        let mut gone = Vec::new();
        for (id, host) in dead {
            if self.drop_host(tx, &id, &host, now_ms)? {
                tracing::info!(session = %id, "agent session's host processes are gone");
                gone.push(id);
            }
        }
        Ok(gone)
    }

    /// Every `AgentSession` holder with a live lease and neither a host nor
    /// a running grace gets the grace from `now_ms`, so no lease outlives
    /// its holder unnoticed. Returns the sessions graced.
    ///
    /// # Errors
    /// [`StoreError`] on storage failure.
    pub fn sweep_hostless(&mut self, tx: &Tx, now_ms: i64) -> Result<Vec<String>, StoreError> {
        let until = now_ms.saturating_add(self.grace_ms);
        let mut graced = Vec::new();
        for lease in leases::live_leases(tx)? {
            let HolderRef::AgentSession { session_id } = lease.holder else {
                continue;
            };
            let session = self.known.entry(session_id.clone()).or_default();
            if session.hosts.is_empty() && session.grace_until.is_none() {
                session.grace_until = Some(until);
                graced.push(session_id);
            }
        }
        Ok(graced)
    }

    /// True while `session_id` has a host (whose process ran at the last
    /// report or probe).
    #[must_use]
    pub fn is_alive(&self, session_id: &str) -> bool {
        !self.hosts_of(session_id).is_empty()
    }

    /// A watcher (`clerk hook watch`) armed for `session_id`: it is watched
    /// until the session ends or loses its process. Nothing for a session
    /// not known.
    pub fn set_watched(&mut self, session_id: &str) {
        if let Some(session) = self.known.get_mut(session_id) {
            session.watched = true;
        }
    }

    /// Whether a watcher armed for `session_id` and the session has not
    /// ended since.
    #[must_use]
    pub fn is_watched(&self, session_id: &str) -> bool {
        self.known.get(session_id).is_some_and(|s| s.watched)
    }

    /// The processes running `session_id`.
    #[must_use]
    pub fn hosts_of(&self, session_id: &str) -> Vec<Host> {
        self.known
            .get(session_id)
            .map(|s| s.hosts.clone())
            .unwrap_or_default()
    }

    /// The process that most recently started running `session_id`, if any.
    #[must_use]
    pub fn host_of(&self, session_id: &str) -> Option<Host> {
        self.known
            .get(session_id)
            .and_then(|s| s.hosts.last().cloned())
    }

    /// When `session_id`'s grace runs out, if one is running.
    #[must_use]
    pub fn grace_ends(&self, session_id: &str) -> Option<i64> {
        self.known.get(session_id).and_then(|s| s.grace_until)
    }

    /// The earliest running grace's end, for the engine's timer.
    #[must_use]
    pub fn next_expiry(&self) -> Option<i64> {
        self.known.values().filter_map(|s| s.grace_until).min()
    }

    /// Daemon start at `now_ms`: hosts still running are loaded from the
    /// store (the others forgotten), and every `AgentSession` holder with a
    /// live lease or a queued request and no running host gets the grace
    /// from now. Returns the sessions graced.
    ///
    /// # Errors
    /// [`StoreError`] on storage failure.
    pub fn boot(&mut self, tx: &Tx, now_ms: i64) -> Result<Vec<String>, StoreError> {
        for (id, host) in host_store::hosts(tx)? {
            if host_alive(&host) {
                self.known.entry(id).or_default().hosts.push(host);
            } else {
                host_store::remove_host(tx, &id, &host)?;
            }
        }
        let until = now_ms.saturating_add(self.grace_ms);
        let mut graced = Vec::new();
        for id in agent_holders(tx)? {
            let session = self.known.entry(id.clone()).or_default();
            if session.hosts.is_empty() && session.grace_until.is_none() {
                session.grace_until = Some(until);
                graced.push(id);
            }
        }
        Ok(graced)
    }

    /// End every session whose grace ran out by `now_ms`: its leases end
    /// (`holder_gone`) and its requests are dropped, and the next waiters
    /// are dispatched. The session is forgotten. Returns the sessions
    /// ended.
    ///
    /// # Errors
    /// [`SchedulerError::Store`] on storage failure.
    pub fn expire(
        &mut self,
        tx: &Tx,
        sched: &Scheduler,
        now_ms: i64,
    ) -> Result<Vec<String>, SchedulerError> {
        let mut due: Vec<String> = self
            .known
            .iter()
            .filter(|(_, s)| s.grace_until.is_some_and(|at| at <= now_ms))
            .map(|(id, _)| id.clone())
            .collect();
        due.sort();
        for id in &due {
            tracing::info!(session = %id, "agent session's grace is over");
            end_session(tx, sched, id, "holder_gone", &json!({}))?;
            self.forget(tx, id)?;
        }
        Ok(due)
    }

    /// `SessionEnd` of `session_id` with `reason`, from `host`. `host`
    /// stops running the session; when no other process runs it, its leases
    /// and requests end now, without grace, and it is forgotten. `None`
    /// (nothing ended) when another process still runs it, or `host` is not
    /// one of its hosts while it has some.
    ///
    /// # Errors
    /// [`SchedulerError::Store`] on storage failure.
    pub fn end(
        &mut self,
        tx: &Tx,
        sched: &Scheduler,
        session_id: &str,
        host: Option<Host>,
        reason: &str,
    ) -> Result<Option<HolderEnded>, SchedulerError> {
        if let Some(host) = &host {
            self.adopt_boot_id(tx, host)?;
        }
        let hosts = self.hosts_of(session_id);
        if !hosts.is_empty() {
            let Some(host) = host.as_ref().filter(|h| hosts.contains(h)) else {
                return Ok(None);
            };
            if hosts.len() > 1 {
                if let Some(session) = self.known.get_mut(session_id) {
                    session.hosts.retain(|h| h != host);
                }
                host_store::remove_host(tx, session_id, host)?;
                return Ok(None);
            }
        }
        let ended = end_session(
            tx,
            sched,
            session_id,
            "session_ended",
            &json!({ "session": session_id, "reason": reason }),
        )?;
        let holder = HolderRef::AgentSession {
            session_id: session_id.to_owned(),
        };
        // The conversation is over: nothing is left to tell it, and a watcher
        // still running must not wake the next one with it.
        notices::discard_pending(tx, &holder, sched.now())?;
        self.forget(tx, session_id)?;
        if let Some(host) = host
            && !ended.leases.is_empty()
        {
            let who = Caller {
                holder,
                project: None,
                override_reason: None,
            };
            let named = ended
                .leases
                .iter()
                .map(|id| match sched.get_lease(tx, &who, id) {
                    Ok(l) => json!({
                        "lease_id": id,
                        "resource": l.resource,
                        "unit": l.unit,
                        "purpose": l.purpose,
                    }),
                    Err(_) => json!({ "lease_id": id }),
                })
                .collect();
            self.released.insert(host, named);
        }
        Ok(Some(ended))
    }

    /// The leases the last session `host` ended released, once: the next
    /// session's brief says so (`/clear`).
    pub fn take_released(&mut self, host: &Host) -> Vec<serde_json::Value> {
        self.released.remove(host).unwrap_or_default()
    }

    /// Drop everything known about `session_id`.
    fn forget(&mut self, tx: &Tx, session_id: &str) -> Result<(), StoreError> {
        self.known.remove(session_id);
        host_store::forget(tx, session_id)
    }
}

/// The session ids of every `AgentSession` holder with a live lease or a
/// queued request, without duplicates.
fn agent_holders(tx: &Tx) -> Result<Vec<String>, StoreError> {
    let lease_holders = leases::live_leases(tx)?.into_iter().map(|l| l.holder);
    let request_holders = leases::queued_requests(tx)?.into_iter().map(|r| r.holder);
    let mut ids: Vec<String> = Vec::new();
    for holder in lease_holders.chain(request_holders) {
        if let HolderRef::AgentSession { session_id } = holder
            && !ids.contains(&session_id)
        {
            ids.push(session_id);
        }
    }
    Ok(ids)
}

/// End `session_id`'s leases and requests as [`Scheduler::holder_gone`]
/// does, auditing `action` with `extra` merged into the details; nothing is
/// audited when it has neither.
fn end_session(
    tx: &Tx,
    sched: &Scheduler,
    session_id: &str,
    action: &str,
    extra: &serde_json::Value,
) -> Result<HolderEnded, SchedulerError> {
    let holder = HolderRef::AgentSession {
        session_id: session_id.to_owned(),
    };
    let has_lease = leases::live_leases(tx)?.iter().any(|l| l.holder == holder);
    let has_request = leases::queued_requests(tx)?
        .iter()
        .any(|r| r.holder == holder);
    if !has_lease && !has_request {
        return Ok(HolderEnded::default());
    }
    let ended = sched.end_holders(tx, &|h| *h == holder, EndCause::HolderGone, false)?;
    let mut details = json!({
        "holder": holder,
        "requests_dropped": ended.requests,
        "leases_ended": ended.leases,
    });
    if let (Some(d), Some(e)) = (details.as_object_mut(), extra.as_object()) {
        d.extend(e.clone());
    }
    audit::record(tx, sched.now(), &clerk_actor(), action, &details)?;
    sched.dispatch(tx)?;
    Ok(ended)
}
