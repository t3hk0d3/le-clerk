//! `clerk hook watch`: the `Stop` hook, with `asyncRewake`, that wakes an
//! idle session when something needs it.
//!
//! It runs [`WaitLoop`], the steps of an agent's `clerk wait`, and holds
//! the session's one arm, so the agent runs and re-arms nothing. Notices
//! that need the agent are written to stderr and the hook exits 2, which
//! wakes the session. Every other end exits 0 and says nothing: holding
//! nothing, another wait holding the arm, the session moved on (`/clear`),
//! the process gone, the hook's timeout, the daemon gone.
//!
//! It never reports its host as the session's: a watcher left over from
//! before `/clear` must not move the process back to its old session. It
//! starts no daemon, though like `clerk wait` it can revive one that crashed
//! after it connected.
//!
//! `claude -p` runs this hook as a blocking one (a known issue, see
//! `docs/claude-code.md`).

use std::io::Write as _;
use std::process::ExitCode;
use std::time::{Duration, Instant};

use leclerk::client::{Client, PROBE_TIMEOUT};
use leclerk::config::Paths;
use leclerk::engine::WATCH_ARM_PREFIX;
use leclerk::model::{Caller, HolderRef, Host};
use serde_json::{Value, json};

use super::caller;
use super::hook;
use super::wait::{self, Outcome, WaitLoop};

/// How often the watcher checks that the session still holds something.
const WATCH_CHECK: Duration = Duration::from_secs(60);
/// The longest report, in characters.
const MAX_REPORT: usize = 10_000;
/// The first line of every wake: Claude Code presents it as a hook error.
const NOT_AN_ERROR: &str = "Le Clerk notice (not an error):";
/// Ends a report cut to [`MAX_REPORT`].
const CUT_NOTE: &str = "\n\n…cut short; `clerk leases --mine` shows your leases and their usage.";
/// The exit code that wakes the session.
const WAKE: u8 = 2;

/// Run the hook: exit 2 to wake the session, otherwise 0.
pub fn main() -> ExitCode {
    if !hook::agent_detected(|k| std::env::var_os(k)) {
        return ExitCode::SUCCESS;
    }
    run().unwrap_or(ExitCode::SUCCESS)
}

fn run() -> anyhow::Result<ExitCode> {
    let deadline = Instant::now() + hook::BUDGET.saturating_sub(hook::MARGIN);
    let input = hook::read_input(deadline)?;
    let Some(host) = caller::host() else {
        return Ok(ExitCode::SUCCESS);
    };
    let paths = Paths::resolve()?;
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    let result = runtime.block_on(watch(&paths, &input.session_id, host, deadline));
    // A request still in flight is abandoned with the process.
    runtime.shutdown_background();
    result
}

/// Start watching `session_id`; the checks before arming end by `deadline`.
async fn watch(
    paths: &Paths,
    session_id: &str,
    host: Host,
    deadline: Instant,
) -> anyhow::Result<ExitCode> {
    let left = || deadline.saturating_duration_since(Instant::now());
    let client = Client::connect_within(paths, left().min(PROBE_TIMEOUT)).await?;
    let caller = Caller {
        holder: HolderRef::AgentSession {
            session_id: session_id.to_owned(),
        },
        project: None,
        override_reason: None,
    };
    let mine = client
        .call_within("list_my_leases", &caller, json!({}), left())
        .await?;
    if holds_nothing(&mine) {
        return Ok(ExitCode::SUCCESS);
    }
    // The prefix tells the daemon this arm is the session's watcher.
    let arm = format!("{WATCH_ARM_PREFIX}{}", ulid::Ulid::new());
    // Claiming needs the host; it is only ever touched, never moved.
    let claimer = client.clone().with_host(Some(host.clone()));
    let mut steps = WaitLoop::new(&client, &caller, host, session_id, &arm, None, true)?;
    let result = until_done(&client, &claimer, &caller, session_id, &mut steps, mine).await;
    let _ = client.agent_disarm(session_id, &arm).await;
    result
}

/// Run `steps` until the session is woken or the watcher has no more to do.
async fn until_done(
    client: &Client,
    claimer: &Client,
    caller: &Caller,
    session_id: &str,
    steps: &mut WaitLoop<'_>,
    mut mine: Value,
) -> anyhow::Result<ExitCode> {
    let mut checked = Instant::now();
    loop {
        match steps.next().await? {
            Outcome::Notices(notices) => {
                let batch = wait::batch(claimer, caller, &notices, "").await;
                wake(&report(&batch))?;
                let all: Vec<&Value> = notices.iter().collect();
                // The report is out, so wake whatever happens: a notice left
                // unacknowledged is only reported again.
                let _ = wait::ack(client, session_id, &all).await;
                return Ok(ExitCode::from(WAKE));
            }
            Outcome::Quiet { noise } => {
                if noise || checked.elapsed() >= WATCH_CHECK {
                    checked = Instant::now();
                    // A failed check changes nothing: the next one retries.
                    if let Ok(now) = client.call("list_my_leases", caller, json!({})).await {
                        mine = now;
                    }
                    if holds_nothing(&mine) {
                        return Ok(ExitCode::SUCCESS);
                    }
                }
            }
            Outcome::ProtocolMismatch => {
                return match mismatch_report(&mine) {
                    Some(text) => wake(&text).map(|()| ExitCode::from(WAKE)),
                    None => Ok(ExitCode::SUCCESS),
                };
            }
            Outcome::Armed
            | Outcome::Ended(_)
            | Outcome::Stopped
            | Outcome::TimedOut
            | Outcome::DaemonStopped => return Ok(ExitCode::SUCCESS),
        }
    }
}

/// Whether the `list_my_leases` answer `mine` has no lease and no request.
fn holds_nothing(mine: &Value) -> bool {
    ["leases", "requests"]
        .iter()
        .all(|k| mine[k].as_array().is_none_or(Vec::is_empty))
}

/// The wake text after the daemon was replaced by one this watcher cannot
/// talk to; `None` when nothing the session has is waiting to be told
/// anything (a plain lease), which is not worth a wake.
fn mismatch_report(mine: &Value) -> Option<String> {
    let queued = mine["requests"].as_array().is_some_and(|r| !r.is_empty());
    let interruptible = mine["leases"]
        .as_array()
        .is_some_and(|l| l.iter().any(|x| x["interruptible"] == true));
    (queued || interruptible).then(|| {
        format!(
            "{NOT_AN_ERROR}\n\nThe clerk was upgraded. Nothing to do: watching resumes by \
             itself when this turn ends."
        )
    })
}

/// The wake text of a batch, cut to [`MAX_REPORT`].
fn report(batch: &Value) -> String {
    let now = leclerk::clock::Clock::now_ms(&leclerk::clock::SystemClock);
    cut(&format!(
        "{NOT_AN_ERROR}\n\n{}",
        super::md::wait(batch, now)
    ))
}

/// `text`, at most [`MAX_REPORT`] characters.
fn cut(text: &str) -> String {
    if text.chars().count() <= MAX_REPORT {
        return text.to_owned();
    }
    let keep = MAX_REPORT - CUT_NOTE.chars().count();
    let mut out: String = text.chars().take(keep).collect();
    out.push_str(CUT_NOTE);
    out
}

/// Write `text` to stderr for Claude Code to show the agent.
fn wake(text: &str) -> anyhow::Result<()> {
    let mut stderr = std::io::stderr().lock();
    write!(stderr, "{text}")?;
    stderr.flush()?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_mismatch_wakes_a_queued_session() {
        let text = mismatch_report(&json!({"leases": [], "requests": [{"request_id": "r"}]}));
        let text = text.expect("a wake");
        assert!(text.starts_with(NOT_AN_ERROR), "{text}");
        assert!(text.contains("upgraded"), "{text}");
    }

    #[test]
    fn a_mismatch_wakes_an_interruptible_holder() {
        let mine = json!({"leases": [{"interruptible": true}], "requests": []});
        assert!(mismatch_report(&mine).is_some());
    }

    #[test]
    fn a_mismatch_does_not_wake_a_plain_holder() {
        let mine = json!({"leases": [{"interruptible": false}], "requests": []});
        assert!(mismatch_report(&mine).is_none());
    }

    #[test]
    fn a_report_says_why_a_claim_failed() {
        let batch = json!({"notices": [], "claimed": [], "next": "Act.",
                           "summary": ["Could not claim lease L1: gone."]});
        let text = report(&batch);
        assert!(text.contains("Could not claim lease L1: gone."), "{text}");
    }

    #[test]
    fn a_short_report_is_left_alone() {
        assert_eq!(cut("short"), "short");
    }

    #[test]
    fn a_long_report_ends_with_the_note_at_the_cap() {
        let text = cut(&"é".repeat(MAX_REPORT + 1));
        assert_eq!(text.chars().count(), MAX_REPORT);
        assert!(text.ends_with(CUT_NOTE));
    }
}
