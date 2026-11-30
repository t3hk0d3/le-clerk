//! `clerk wait` in an agent session: notices for Claude Code's Monitor
//! tool (`--follow`) or a background command (one batch). Its steps
//! ([`WaitLoop`]) also drive `clerk hook watch`.
//!
//! Each step long-polls the daemon for [`STEP`] (`GET /v1/agent/wait`).
//! Notices come back undelivered; an `offered` one is claimed first
//! (waiting proves the agent is present), and every notice is
//! acknowledged only after its output is flushed, so a wait killed in
//! between leaves them for the next. The wait ends when the session is no
//! longer running in its Claude Code process: the process is gone (checked
//! every step) or runs another session now (`/clear`; the daemon says so).
//! Only one wait per session: a second exits at once. SIGTERM and SIGINT
//! (a background time limit) end a one-batch wait with an empty batch
//! saying to start it again.

use std::io::Write as _;
use std::time::Duration;

use anyhow::Context;
use leclerk::client::{ApiError, Client, DaemonError, RECONNECT_FOR};
use leclerk::model::{Caller, HolderRef, Host};
use leclerk::scheduler::liveness::host_alive;
use serde_json::{Value, json};
use tokio::signal::unix::{Signal, SignalKind, signal};
use tokio::time::Instant;

use super::Ctx;
use super::caller;
use super::lease::WaitArgs;
use super::output::{EXIT_DAEMON, Exit};

/// How long a new wait waits out another wait's arm before giving way:
/// longer than a killed wait's hold (its last step plus the daemon's hold).
const ARM_GRACE: Duration = Duration::from_secs(6);

/// One long-poll step; also how soon a dead host is noticed.
const STEP: Duration = Duration::from_secs(2);

/// How long a step may take, reconnecting included, before the host and
/// `--timeout` are checked again: the long poll, its slack and a margin.
const STEP_BOUND: Duration = Duration::from_secs(8);

/// What `clerk wait` says in a session the Stop hook watches.
const WATCHED: &str = "The clerk's Stop hook watches this session; no `clerk wait` is needed.";

/// The next step after any wait that ended without leaving one armed, in
/// an unwatched session.
const ARM_AGAIN: &str = "While you are queued or hold an interruptible lease, keep one \
     `clerk wait` running with the Bash tool's run_in_background (timeout 7200000); it costs \
     nothing while idle. When it completes, read its output and act on it.";

/// The next step after a wait that ended: to keep one running, unless the
/// session is `watched`, where the clerk wakes the agent.
#[must_use]
pub fn arm_again(watched: bool) -> &'static str {
    if watched { WOKEN } else { ARM_AGAIN }
}

/// What an agent is told instead of arming a wait: `clerk hook watch` does
/// it for them.
pub const WOKEN: &str = "The clerk wakes you when it needs you; carry on or end your turn.";

/// Why a wait ends when its Claude Code process has exited.
const HOST_GONE: &str = "Claude Code process running this session has exited";

/// Why a wait ends when its process has moved to another session.
const MOVED_ON: &str = "this Claude Code process runs another session now";

/// What one step of a [`WaitLoop`] came to.
pub(super) enum Outcome {
    /// Notices that need the agent, not yet acknowledged.
    Notices(Vec<Value>),
    /// Nothing for the agent; `noise` when notices were acknowledged
    /// silently, so what the session holds may have changed.
    Quiet { noise: bool },
    /// Another wait holds the session's arm.
    Armed,
    /// The session is no longer running in its process.
    Ended(&'static str),
    /// SIGTERM or SIGINT.
    Stopped,
    /// `--timeout` has passed.
    TimedOut,
    /// The daemon was stopped on purpose.
    DaemonStopped,
    /// The daemon now speaks another protocol.
    ProtocolMismatch,
}

/// The steps of an agent's wait, for `clerk wait` and `clerk hook watch`.
pub(super) struct WaitLoop<'a> {
    client: &'a Client,
    caller: &'a Caller,
    host: Host,
    session_id: &'a str,
    arm: &'a str,
    deadline: Option<Instant>,
    /// Waking costs a re-read of the conversation: an expiry warning nobody
    /// is waiting behind, or a notice a hook already showed, needs nothing.
    quiet: bool,
    term: Signal,
    int: Signal,
    started: Instant,
    first: bool,
    /// Since when steps go unanswered: the give-up budget outlives a step.
    unreached_since: Option<Instant>,
}

impl<'a> WaitLoop<'a> {
    /// A wait holding `arm`, ending by `deadline` if there is one.
    pub(super) fn new(
        client: &'a Client,
        caller: &'a Caller,
        host: Host,
        session_id: &'a str,
        arm: &'a str,
        deadline: Option<Instant>,
        quiet: bool,
    ) -> anyhow::Result<Self> {
        Ok(Self {
            client,
            caller,
            host,
            session_id,
            arm,
            deadline,
            quiet,
            term: signal(SignalKind::terminate())?,
            int: signal(SignalKind::interrupt())?,
            started: Instant::now(),
            first: true,
            unreached_since: None,
        })
    }

    /// One step.
    ///
    /// # Errors
    /// The daemon's errors, other than the ends [`Outcome`] names.
    pub(super) async fn next(&mut self) -> anyhow::Result<Outcome> {
        if !host_alive(&self.host) {
            return Ok(Outcome::Ended(HOST_GONE));
        }
        if self.deadline.is_some_and(|d| Instant::now() >= d) {
            return Ok(Outcome::TimedOut);
        }
        // A step, reconnecting included, ends by --timeout, and soon enough
        // to notice the host gone.
        let bound = self.deadline.map_or(Instant::now() + STEP_BOUND, |d| {
            d.min(Instant::now() + STEP_BOUND)
        });
        let wait = self.client.agent_wait(
            self.session_id,
            &self.host,
            STEP.as_secs(),
            self.first,
            self.arm,
            Some(bound),
        );
        let step = tokio::select! {
            got = wait => match got {
                Ok(step) => step,
                Err(e) => return daemon_gone(e),
            },
            _ = self.term.recv() => return Ok(Outcome::Stopped),
            _ = self.int.recv() => return Ok(Outcome::Stopped),
        };
        let was_first = self.first;
        self.first = false;
        if gave_up_waiting(&mut self.unreached_since, step["status"] == "unreached") {
            return daemon_gone(daemon_never_came_back());
        }
        match step["status"].as_str() {
            Some("timeout") => Ok(Outcome::Quiet { noise: false }),
            // Not answered in time (the daemon is away): the checks above
            // run again, and the arm is still to be taken.
            Some("unreached") => {
                self.first = was_first;
                Ok(Outcome::Quiet { noise: false })
            }
            // Another wait holds the arm. It may be a wait that was killed
            // outright and could not give it up: wait that hold out once
            // before giving way.
            Some("armed") if was_first && self.started.elapsed() < ARM_GRACE => {
                tokio::time::sleep(Duration::from_millis(500)).await;
                self.first = true;
                Ok(Outcome::Quiet { noise: false })
            }
            Some("armed") => Ok(Outcome::Armed),
            Some("ended") => Ok(Outcome::Ended(MOVED_ON)),
            Some("notices") => {
                let all = step["notices"].as_array().cloned().unwrap_or_default();
                let notices = self.actionable(all).await?;
                Ok(if notices.is_empty() {
                    Outcome::Quiet { noise: true }
                } else {
                    Outcome::Notices(notices)
                })
            }
            other => anyhow::bail!("the daemon answered the wait with {other:?}"),
        }
    }
}

impl WaitLoop<'_> {
    /// The notices of `all` that need the agent; the others are
    /// acknowledged here and never printed.
    async fn actionable(&self, all: Vec<Value>) -> anyhow::Result<Vec<Value>> {
        let mut keep = Vec::new();
        let mut noise = Vec::new();
        for notice in all {
            if needs_no_action(self.client, self.caller, &notice, self.quiet).await {
                noise.push(notice);
            } else {
                keep.push(notice);
            }
        }
        // A failed acknowledgement only brings them back on the next step.
        let _ = ack(
            self.client,
            self.session_id,
            &noise.iter().collect::<Vec<_>>(),
        )
        .await;
        Ok(keep)
    }
}

/// Run `clerk wait` for agent session `caller`.
///
/// # Errors
/// `agent_unidentified` without a usable `CLAUDE_PID`; the daemon's errors.
pub async fn agent(ctx: &Ctx, caller: &Caller, args: &WaitArgs) -> anyhow::Result<()> {
    let host = caller::require_host(caller)?.context("an agent session has a host")?;
    let HolderRef::AgentSession { session_id } = &caller.holder else {
        anyhow::bail!("not an agent session");
    };
    let md = Format::of(ctx.out);
    let client = match ctx.waiting_client().await {
        Err(DaemonError::Stopped) => return daemon_stopped(md, args),
        got => got?,
    };
    if session_is_watched(&client, caller, session_id).await {
        return print(md, &watched_reply());
    }
    // This wait's arm token: its steps hold the session's one armed wait.
    let arm = ulid::Ulid::new().to_string();
    let deadline = args.timeout.map(|t| Instant::now() + t);
    let mut steps = WaitLoop::new(&client, caller, host, session_id, &arm, deadline, false)?;
    let result = report(md, args, &mut steps).await;
    // However it ended (a batch, a signal, an error), the wait gives its arm
    // up at once, so a wait started right after arms (a Monitor re-armed on
    // expiry). Best effort: the hold lapses by itself anyway.
    let _ = client.agent_disarm(session_id, &arm).await;
    result
}

/// Whether the daemon knows a Stop hook watches `session_id`. Asked without
/// reporting a host, so it moves nothing. A daemon that does not say, or
/// does not answer, means not watched: the wait goes on as usual.
async fn session_is_watched(client: &Client, caller: &Caller, session_id: &str) -> bool {
    let brief = client
        .clone()
        .with_host(None)
        .call("session_brief", caller, json!({ "session_id": session_id }))
        .await;
    brief.is_ok_and(|b| b["watched"] == true)
}

/// The result of a `clerk wait` in a watched session: nothing armed.
fn watched_reply() -> Value {
    json!({
        "notices": [],
        "claimed": [],
        "watched": true,
        "summary": [WATCHED],
        "next": arm_again(true),
    })
}

/// Run `steps` and print what they bring, until a batch is printed or the
/// wait ends.
async fn report(md: Format, args: &WaitArgs, steps: &mut WaitLoop<'_>) -> anyhow::Result<()> {
    loop {
        match steps.next().await? {
            Outcome::Quiet { .. } => {}
            Outcome::Notices(notices) => {
                if show_notices(steps, args, md, notices).await? {
                    return Ok(());
                }
            }
            Outcome::Armed => return already_armed(md),
            Outcome::Ended(why) => return finish(md, &ended(why)),
            Outcome::Stopped => return finish(md, &stopped()),
            Outcome::TimedOut => {
                return finish(md, &empty(&["No notices arrived before --timeout."]));
            }
            Outcome::DaemonStopped => return daemon_stopped(md, args),
            Outcome::ProtocolMismatch => {
                return finish(
                    md,
                    &gone(
                        "the clerk was upgraded to a version this wait cannot talk to",
                        "Start the wait again (the new `clerk` on PATH speaks the new protocol).",
                    ),
                );
            }
        }
    }
}

/// Print `notices` and acknowledge them. Returns whether the wait is over:
/// a batch wait ends at its first notices, `--follow` goes on.
async fn show_notices(
    steps: &WaitLoop<'_>,
    args: &WaitArgs,
    md: Format,
    notices: Vec<Value>,
) -> anyhow::Result<bool> {
    let (client, caller, session_id) = (steps.client, steps.caller, steps.session_id);
    if args.follow {
        for notice in notices {
            let claimed = claim_if_offered(client, caller, &notice).await;
            let line = follow_line(&notice, claimed);
            print(md, &line)?;
            ack(client, session_id, &[&notice]).await?;
        }
        return Ok(false);
    }
    print(md, &batch(client, caller, &notices, arm_again(false)).await)?;
    let all: Vec<&Value> = notices.iter().collect();
    ack(client, session_id, &all).await?;
    Ok(true)
}

/// The result of a batch wait over `notices`: offers claimed on the way
/// are reported as claimed leases, not as the offers they answered. `tail`
/// ends its next step.
pub(super) async fn batch(
    client: &Client,
    caller: &Caller,
    notices: &[Value],
    tail: &str,
) -> Value {
    let mut claimed = Vec::new();
    let mut summary = Vec::new();
    let mut shown = Vec::new();
    for notice in notices {
        match claim_if_offered(client, caller, notice).await {
            Some(Ok(lease)) => {
                // Claimed: the offer's deadline and "claim it" text are
                // spent; the claimed lease says the rest.
                shown.push(json!({
                    "kind": notice["kind"],
                    "lease_id": notice["lease_id"],
                    "resource": notice["resource"],
                    "unit": notice["unit"],
                }));
                claimed.push(lease);
                continue;
            }
            Some(Err(e)) => summary.push(format!(
                "Could not claim lease {}: {e}.",
                notice["lease_id"].as_str().unwrap_or("?")
            )),
            None => {}
        }
        summary.push(action_of(notice));
        shown.push(notice.clone());
    }
    let next = batch_next(&claimed, notices.len() - claimed.len(), tail);
    json!({
        "notices": shown,
        "claimed": claimed,
        "summary": summary,
        "next": next,
    })
}

/// The `next` of a batch that claimed `claimed` offers and has `others`
/// notices to act on besides, ending with `tail`.
fn batch_next(claimed: &[Value], others: usize, tail: &str) -> String {
    if claimed.is_empty() {
        return format!("Act on each notice as it says. {tail}")
            .trim_end()
            .to_owned();
    }
    let ids: Vec<&str> = claimed
        .iter()
        .map(|l| l["lease_id"].as_str().unwrap_or("?"))
        .collect();
    let release = match ids.as_slice() {
        [one] => format!("`clerk release {one}`"),
        _ => "`clerk release <lease>` for each".to_owned(),
    };
    let mut next = format!(
        "It is yours (claimed): {}. Read its description and usage with `clerk leases --mine`, \
         use it, then {release}.",
        ids.join(", ")
    );
    if others > 0 {
        next.push_str(" Act on each other notice as it says.");
    }
    next.push(' ');
    next.push_str(tail);
    next.trim_end().to_owned()
}

/// Track `unreached` steps since `since`; whether they went on for
/// [`RECONNECT_FOR`], the budget a reconnect has by itself.
fn gave_up_waiting(since: &mut Option<Instant>, unreached: bool) -> bool {
    if !unreached {
        *since = None;
        return false;
    }
    since.get_or_insert_with(Instant::now).elapsed() >= RECONNECT_FOR
}

/// The error of a daemon that did not come back in time.
fn daemon_never_came_back() -> ApiError {
    ApiError {
        code: "daemon_unavailable".to_owned(),
        message: "the clerk daemon did not come back; retry, or check the daemon log".to_owned(),
        details: None,
    }
}

/// This wait found another one armed and took nothing.
fn already_armed(md: Format) -> anyhow::Result<()> {
    print(
        md,
        &json!({
            "notices": [],
            "claimed": [],
            "armed": true,
            "summary": ["A clerk wait is already armed for this session; this one took nothing."],
            "next": "Nothing: the armed wait reports the notices.",
        }),
    )
}

/// Whether `notice` needs nothing from the agent, so it must not end a
/// wait (waking an agent re-reads its whole conversation): a queue move, a
/// lease that ended cleanly, or the cleanup notice of a lease already over.
async fn needs_no_action(client: &Client, caller: &Caller, notice: &Value, quiet: bool) -> bool {
    // An offer still has to be claimed, even one the agent has seen.
    if quiet && notice["shown"] == true && notice["kind"] != "offered" {
        return true;
    }
    match notice["kind"].as_str() {
        Some("position_changed") => true,
        Some("lease_ended") => notice["dirty"].is_null(),
        Some("cleanup_window_started") => {
            let Some(lease) = notice["lease_id"].as_str() else {
                return false;
            };
            client
                .call("get_lease", caller, json!({ "lease_id": lease }))
                .await
                .is_ok_and(|l| l["state"] == "ended")
        }
        Some("expiry_warning") if quiet => {
            let Some(lease) = notice["lease_id"].as_str() else {
                return false;
            };
            client
                .call("get_lease", caller, json!({ "lease_id": lease }))
                .await
                .is_ok_and(|l| uncontended(&l))
        }
        _ => false,
    }
}

/// The text a notice tells its holder.
fn action_of(notice: &Value) -> String {
    notice["action"].as_str().unwrap_or_default().to_owned()
}

/// Claim `notice`'s lease when it is an offer: `Some` with the lease or the
/// reason it failed; `None` for any other notice.
async fn claim_if_offered(
    client: &Client,
    caller: &Caller,
    notice: &Value,
) -> Option<Result<Value, String>> {
    if notice["kind"] != "offered" {
        return None;
    }
    let lease = notice["lease_id"].as_str()?;
    // Already held by this session (claimed by an earlier wait that died
    // before acknowledging, or by hand) counts as claimed.
    Some(
        super::lease::claim(client, caller, lease)
            .await
            .map_err(|e| e.message),
    )
}

/// The fields of a notice an agent acts on; the rest (its id, holder,
/// creation time) only lengthen a Monitor event, which Monitor cuts short.
fn compact_notice(notice: &Value) -> Value {
    let mut out = serde_json::Map::new();
    for k in [
        "kind",
        "action",
        "resource",
        "unit",
        "lease_id",
        "request_id",
        "deadline",
        "position",
        "other_purpose",
    ] {
        if let Some(v) = notice.get(k).filter(|v| !v.is_null()) {
            out.insert(k.to_owned(), v.clone());
        }
    }
    Value::Object(out)
}

/// One `--follow` line for `notice`: short, since Monitor cuts long events
/// (the claimed lease's description and usage are in `clerk leases --mine`).
fn follow_line(notice: &Value, claimed: Option<Result<Value, String>>) -> Value {
    let mut line = json!({ "notice": compact_notice(notice) });
    let next = match claimed {
        Some(Ok(lease)) => {
            // Claimed: the offer's deadline, request and "claim it" text are
            // spent.
            line["notice"] = json!({
                "kind": notice["kind"],
                "resource": notice["resource"],
                "unit": notice["unit"],
            });
            let id = lease["lease_id"].as_str().unwrap_or("?").to_owned();
            line["claimed"] = json!({
                "lease_id": id,
                "resource": lease["resource"],
                "unit": lease["unit"],
                "ends_at": lease["ends_at"],
            });
            format!(
                "It is yours (claimed). Read its description and usage with `clerk leases --mine`, \
                 use it, then `clerk release {id}`."
            )
        }
        Some(Err(e)) => format!(
            "Could not claim the offered lease ({e}); run `clerk leases --mine` to see where you \
             stand."
        ),
        None => "Act on the notice as it says.".to_owned(),
    };
    line["next"] = json!(next);
    line
}

/// A wait that ended with nothing to report.
fn empty(summary: &[&str]) -> Value {
    json!({ "notices": [], "claimed": [], "summary": summary, "next": arm_again(false) })
}

/// The session is no longer running in this process.
fn ended(why: &str) -> Value {
    json!({
        "notices": [],
        "claimed": [],
        "summary": [format!("The wait ended: {why}.")],
        "next": "Nothing for this session; a new session arms its own wait.",
    })
}

/// The outcome of the daemon's error `e`: an end of the wait when the
/// daemon went away for good, stopped or replaced by one speaking another
/// protocol (a restart is ridden out inside the client).
fn daemon_gone(e: ApiError) -> anyhow::Result<Outcome> {
    match e.code.as_str() {
        "daemon_stopping" => Ok(Outcome::DaemonStopped),
        "protocol_mismatch" => Ok(Outcome::ProtocolMismatch),
        _ => Err(e.into()),
    }
}

/// End a wait whose daemon was stopped. A `--follow` wait also exits
/// [`EXIT_DAEMON`]: nothing will report to it any more.
fn daemon_stopped(md: Format, args: &WaitArgs) -> anyhow::Result<()> {
    finish(
        md,
        &gone(
            "the clerk daemon was stopped",
            "Tell the user the clerk daemon is stopped; arm a wait again once it runs.",
        ),
    )?;
    if args.follow {
        return Err(Exit(EXIT_DAEMON).into());
    }
    Ok(())
}

/// The daemon went away for good (`why`); `next` says what to do.
fn gone(why: &str, next: &str) -> Value {
    json!({
        "notices": [],
        "claimed": [],
        "summary": [format!("The wait ended: {why}.")],
        "next": next,
    })
}

/// SIGTERM or SIGINT (a background command's time limit).
fn stopped() -> Value {
    empty(&["The wait was stopped (time limit or signal)."])
}

/// End the wait with `value`: printed, for a `--follow` wait too (Monitor
/// shows the line, and the agent knows to arm again or not).
fn finish(md: Format, value: &Value) -> anyhow::Result<()> {
    print(md, value)
}

/// How a wait prints its results.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Format {
    Json,
    Markdown,
    /// The person view (`CLERK_AGENT_FORMAT=human`).
    Human,
}

impl Format {
    fn of(out: super::output::Output) -> Self {
        if out.is_markdown() {
            Self::Markdown
        } else if out.mode() == super::output::Mode::Human {
            Self::Human
        } else {
            Self::Json
        }
    }
}

/// Print `value` (a wait result) and flush: one JSON line, Markdown or the
/// person view, each followed by a blank line.
fn print(format: Format, value: &Value) -> anyhow::Result<()> {
    let mut stdout = std::io::stdout().lock();
    let now = leclerk::clock::Clock::now_ms(&leclerk::clock::SystemClock);
    match format {
        Format::Json => writeln!(stdout, "{value}")?,
        Format::Markdown if value.get("notice").is_some() => {
            writeln!(stdout, "{}\n", super::md::follow(value, now))?;
        }
        Format::Markdown => writeln!(stdout, "{}\n", super::md::wait(value, now))?,
        Format::Human => writeln!(stdout, "{}\n", human(value))?,
    }
    stdout.flush()?;
    Ok(())
}

/// A wait result in the person view: each notice as `[kind] action`, each
/// claimed lease as a grant, then the summary and the next step.
fn human(value: &Value) -> String {
    let list = |k: &str| match value.get(k) {
        Some(Value::Array(a)) => a.clone(),
        Some(v) if !v.is_null() => vec![v.clone()],
        _ => Vec::new(),
    };
    let mut parts: Vec<String> = Vec::new();
    let claimed = list("claimed");
    for n in list("notices").into_iter().chain(list("notice")) {
        if super::md::spent_offer(&n, &claimed) {
            continue;
        }
        parts.push(format!(
            "[{}] {}",
            n["kind"].as_str().unwrap_or("notice"),
            n["action"].as_str().unwrap_or_default()
        ));
    }
    for l in claimed {
        parts.push(super::lease::granted_text(&l));
    }
    for line in value["summary"].as_array().into_iter().flatten() {
        if let Some(t) = line.as_str().filter(|t| !t.is_empty()) {
            parts.push(t.to_owned());
        }
    }
    if let Some(next) = value["next"].as_str() {
        parts.push(next.to_owned());
    }
    parts.join("\n")
}

/// Acknowledge `notices` (printed and flushed).
pub(super) async fn ack(client: &Client, session: &str, notices: &[&Value]) -> anyhow::Result<()> {
    let ids: Vec<String> = notices
        .iter()
        .filter_map(|n| n["id"].as_str().map(str::to_owned))
        .collect();
    if !ids.is_empty() {
        client.agent_ack(session, &ids).await?;
    }
    Ok(())
}

/// Whether the `get_lease` answer `lease` says nobody waits for its unit. An
/// older daemon does not say, which counts as someone waiting.
fn uncontended(lease: &Value) -> bool {
    lease["contended"] == false
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_lease_nobody_waits_for_is_uncontended() {
        assert!(uncontended(&json!({"contended": false})));
    }

    #[test]
    fn a_lease_someone_waits_for_is_not() {
        assert!(!uncontended(&json!({"contended": true})));
    }

    #[test]
    fn an_answer_without_the_field_is_not() {
        assert!(!uncontended(&json!({"state": "held"})));
    }
}
