//! Leasing commands: `acquire`, `attach`, `cancel`, `release`, `extend`,
//! `run` and `wait`.
//!
//! `acquire` and `attach` show the live view (see `live`) only when stdin
//! is a terminal. Otherwise nothing reads stdin or touches the terminal:
//! `acquire` prints the grant, or the queued request and exits 6 (with
//! `--wait`, it waits for the offer and claims it); `attach` claims an
//! offered lease and prints it, and `cancel` withdraws a queued request.
//!
//! `wait` in an agent session is [`super::wait::agent`].
//!
//! Leases of the user's CLI (no agent session) belong to lease-scoped
//! `User` holders. `attach`, `release`, `extend` and `hand` act as the
//! holder the status view names for the lease, and only when it is such a
//! holder; on a lease handed to a process (`hand`, `acquire --held-by`) the
//! user acts as itself, as it may manage one. A lease of an agent session
//! or of another running clerk is not the user's to touch here
//! (`not_found`, exit 3).

use std::ffi::OsString;
use std::fmt::Write as _;
use std::io::IsTerminal;
use std::os::fd::AsRawFd;
use std::os::unix::process::ExitStatusExt;
use std::process::ExitStatus;
use std::time::Duration;

use clap::{Args, ValueEnum};
use leclerk::client::wire::{NoticeKind, NoticeView};
use leclerk::client::{ApiError, Client};
use leclerk::clock::{Clock, SystemClock};
use leclerk::config::Config;
use leclerk::model::{Caller, HolderRef, LeaseId, NoticeId, RequestId, UnitSettings};
use leclerk::store::notices::{self, NoticeFilter};
use serde_json::{Value, json};
use tokio::signal::unix::{SignalKind, signal};
use tokio::time::Instant;
use ulid::Ulid;

use super::caller::{self, CallerKind};
use super::live::{self, Phase, RawMode, Screen};
use super::output::{EXIT_INTERRUPTED, EXIT_QUEUED, Exit, View};
use super::render::{self, SEP, Style};
use super::views::{brief_text, text};
use super::{Ctx, UsageError};

/// Seconds one notice long-poll waits.
pub const POLL_SECS: u64 = 30;
/// Seconds one long-poll waits for a waiter that also reads the state of
/// what it waits on: how soon it notices that another consumer of its
/// notice stream read the news first.
pub const STATE_POLL_SECS: u64 = 5;
/// The notices about its lease `clerk run` acts on in an agent session: the
/// session's other notices are for its `clerk wait`.
const RUN_ACTS_ON: [notices::NoticeKind; 3] = [
    notices::NoticeKind::Overridden,
    notices::NoticeKind::CleanupWindowStarted,
    notices::NoticeKind::LeaseEnded,
];
/// Pause after a failed notice poll, so a sick daemon is not hammered.
pub const POLL_RETRY: Duration = Duration::from_secs(1);
/// What `clerk extend --cleanup` records as the extension's reason.
const CLEANUP_EXTENSION_REASON: &str = "asked for with clerk extend --cleanup";
/// Longest default purpose of `clerk run`, in characters.
const PURPOSE_MAX: usize = 80;

pub use leclerk::duration::parse_duration;

#[derive(Debug, Clone, Copy, ValueEnum)]
pub enum PriorityArg {
    Low,
    Normal,
    High,
}

impl PriorityArg {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Low => "low",
            Self::Normal => "normal",
            Self::High => "high",
        }
    }
}

/// What every lease request states.
#[derive(Args)]
pub struct LeaseFlags {
    /// How long you expect to use it: <n>s|m|h|d, up to 30 days. Default:
    /// `default_duration` in the config, 1h.
    #[arg(
        long = "for",
        value_name = "DURATION",
        value_parser = parse_duration,
        allow_hyphen_values = true
    )]
    duration: Option<Duration>,
    /// Open the lease to interruption by more urgent requests (agent
    /// sessions only).
    #[arg(long)]
    interruptible: bool,
    /// Queue priority.
    #[arg(long, value_enum, default_value = "normal")]
    priority: PriorityArg,
    /// Why you need it; shown to others who wait.
    #[arg(long)]
    purpose: Option<String>,
}

/// `clerk acquire`.
#[derive(Args)]
pub struct AcquireArgs {
    /// `<resource>` or `<resource>/<unit>`.
    target: String,
    #[command(flatten)]
    lease: LeaseFlags,
    /// Without a terminal: wait until granted, then print the lease.
    #[arg(long, conflicts_with = "no_wait")]
    wait: bool,
    /// Without a terminal: print the queued request and exit 6 (the
    /// default).
    #[arg(long)]
    no_wait: bool,
    /// Grant the unit without running its health checks: you vouch for it,
    /// e.g. your own running job already has it open. A specific unit only
    /// (<resource>/<unit>); never takes it from a lease holder; audited.
    #[arg(long)]
    skip_checks: bool,
    /// Lease it straight to this running process (a bench or container, by
    /// its host pid), which holds it until it exits. Only a grant made at
    /// once goes to the process: a request that queues is yours, and you
    /// `clerk hand` the lease to it once you hold it.
    #[arg(long, value_name = "PID", conflicts_with = "wait")]
    held_by: Option<u32>,
}

/// `clerk extend`.
#[derive(Args)]
pub struct ExtendArgs {
    /// The lease id.
    lease: String,
    /// The new end, from now: <n>s|m|h|d, up to 30 days.
    #[arg(
        long = "for",
        value_name = "DURATION",
        value_parser = parse_duration,
        allow_hyphen_values = true,
        required_unless_present = "cleanup",
        conflicts_with = "cleanup"
    )]
    duration: Option<Duration>,
    /// Ask for the lease's one cleanup extension, while it is in its cleanup
    /// window (takes no --for).
    #[arg(long)]
    cleanup: bool,
}

/// `clerk run`.
#[derive(Args)]
pub struct RunArgs {
    /// `<resource>` or `<resource>/<unit>`.
    target: String,
    #[command(flatten)]
    lease: LeaseFlags,
    /// Agent sessions: wait for a queued target, then run the command.
    /// Without it, a queued target exits 6 and the command does not run.
    #[arg(long)]
    wait: bool,
    /// The command to run, after `--`.
    #[arg(last = true, required = true, value_name = "CMD")]
    command: Vec<OsString>,
}

/// `clerk wait`.
#[derive(Args)]
pub struct WaitArgs {
    /// Return after the first batch of notices (or after 30 s with none).
    #[arg(long)]
    pub once: bool,
    /// Agent sessions: print one Markdown block per notice as it arrives (JSON
    /// lines with --json) and keep running until the session ends (for Claude
    /// Code's Monitor tool).
    #[arg(long)]
    pub follow: bool,
    /// Agent sessions: give up after this long with an empty batch:
    /// <n>s|m|h|d.
    #[arg(long, value_name = "DURATION", value_parser = parse_duration)]
    pub timeout: Option<Duration>,
}

// ---------------------------------------------------------------------------
// Commands
// ---------------------------------------------------------------------------

pub async fn acquire(ctx: &Ctx, args: AcquireArgs) -> anyhow::Result<()> {
    let target = target_arg(&args.target)?;
    if args.held_by.is_some() && args.lease.interruptible {
        return Err(UsageError(
            "--held-by and --interruptible do not go together: a process cannot answer a yield \
             request. Drop --interruptible."
                .to_owned(),
        )
        .into());
    }
    // A lease for a process is not this command's to hold: no live view.
    let interactive = std::io::stdin().is_terminal() && args.held_by.is_none();
    // `--wait` holds the request as this process while it waits, so its
    // offer goes to no one else's `clerk wait` and a killed script leaves
    // nothing queued; every lease it ends up holding (granted at once or
    // claimed later) moves to a user holder before it is printed.
    let kind = if interactive || args.wait {
        CallerKind::Interactive
    } else {
        CallerKind::Detached
    };
    let caller = ctx.caller(kind)?;
    caller::require_host(&caller)?;
    if args.wait && caller::is_agent(&caller) {
        return Err(UsageError(
            "acquire --wait blocks the agent: acquire without it. The clerk wakes you when your \
             turn comes."
                .to_owned(),
        )
        .into());
    }
    interruptible_needs_session(&args.lease, &caller)?;
    let (duration, default_label) = lease_duration(ctx, &args.lease)?;
    let mut body = request_args(
        &target,
        duration,
        &args.lease,
        "held from the command line".to_owned(),
        &caller,
    );
    if args.skip_checks {
        // Sent only when set, so a daemon that predates it still serves
        // every other acquire.
        body["skip_checks"] = json!(true);
    }
    if let Some(pid) = args.held_by {
        // Sent only when given, as `skip_checks`.
        body["held_by"] = json!(pid);
    }
    let client = ctx.client().await?;
    if interactive {
        let _raw = RawMode::enable()?;
        let screen = Screen::new(ctx.out.mode());
        let outcome = with_duration(
            client.call("acquire", &caller, body).await?,
            default_label.as_ref(),
        );
        screen.say(&outcome, &outcome_text(&outcome, &args.target));
        let phase = if outcome["outcome"] == "queued" {
            screen.hint("Ctrl+C cancels.");
            Phase::Queued {
                request: id(&outcome, "request_id")?,
            }
        } else {
            screen.hint_held();
            Phase::Held {
                lease: id(&outcome, "lease_id")?,
            }
        };
        return live::run(&client, &caller, &screen, phase).await;
    }
    let outcome = with_duration(
        client.call("acquire", &caller, body).await?,
        default_label.as_ref(),
    );
    if outcome["outcome"] != "queued" {
        // Granted at once to `--wait`'s process holder: hand the lease to
        // a user holder before this process exits, or liveness ends it.
        detach_from_process(&client, &caller, outcome.clone()).await?;
        return ctx.out.emit(&View::new(outcome, granted_text));
    }
    if !args.wait {
        let mut outcome = with_target(outcome, &target);
        if let Some(pid) = args.held_by {
            // Queued for the caller: the process gets it by a later hand.
            outcome["hand_to"] = json!(pid);
        }
        outcome["next"] = Value::String(queued_next(&outcome));
        let shown = args.target.clone();
        ctx.out.emit(&View::new(outcome, move |v| {
            format!("{}\n{}", outcome_text(v, &shown), text(&v["next"]))
        }))?;
        return Err(Exit(EXIT_QUEUED).into());
    }
    let request = id(&outcome, "request_id")?;
    note(|| outcome_text(&outcome, &args.target));
    let lease = await_offer(ctx, &client, &caller, &request).await?;
    let lease = with_duration(
        detach_from_process(&client, &caller, lease).await?,
        default_label.as_ref(),
    );
    ctx.out.emit(&View::new(lease, granted_text))
}

/// The refusal to attach to `lease` (`view`) when a process holds it and
/// the caller is not that process: the view's Ctrl+C would release it under
/// the running bench, and the bench's notices never reach the view.
fn process_held_attach(view: &Value, caller: &Caller, lease: &str) -> Option<ApiError> {
    let holder: HolderRef = serde_json::from_value(view["holder"].clone()).ok()?;
    if !matches!(holder, HolderRef::CliProcess { .. }) || holder == caller.holder {
        return None;
    }
    Some(ApiError {
        code: "bad_state".to_owned(),
        message: format!(
            "Lease {lease} is held by process pid {}, which the live view cannot follow: \
             `clerk status` shows it, `clerk extend {lease} --for <d>` moves its end and \
             `clerk release {lease}` ends it once the bench is done.",
            view["holder"]["pid"]
        ),
        details: None,
    })
}

/// A queued answer, which names only the request, with what was asked for,
/// so that it reads on its own.
fn with_target(mut outcome: Value, target: &Value) -> Value {
    outcome["resource"] = target["resource"].clone();
    if let Some(unit) = target.get("unit") {
        outcome["unit"] = unit.clone();
    }
    outcome
}

/// What to do about a request left queued: how to claim its offer, and how
/// to withdraw it.
fn queued_next(outcome: &Value) -> String {
    let request = text(&outcome["request_id"]);
    let hand = outcome["hand_to"].as_u64().map_or_else(String::new, |pid| {
        format!(" The request is yours: once you hold the unit, `clerk hand <lease> --pid {pid}`.")
    });
    format!(
        "When it is offered (`clerk wait` shows the offer with its lease id), `clerk attach \
         <lease>` claims it; `clerk cancel {request}` withdraws the request.{hand}"
    )
}

/// Hand a lease this process holds to a fresh user holder, so it outlives
/// the process; other holders keep it. Returns the lease as it is now.
async fn detach_from_process(
    client: &Client,
    caller: &Caller,
    lease: Value,
) -> anyhow::Result<Value> {
    if !matches!(caller.holder, HolderRef::CliProcess { .. }) {
        return Ok(lease);
    }
    let holder = HolderRef::User {
        tag: Ulid::new().to_string(),
    };
    let lease_id = id(&lease, "lease_id")?;
    Ok(client
        .call(
            "rehome_holder",
            caller,
            json!({"lease_id": lease_id, "new_holder": holder}),
        )
        .await?)
}

pub async fn attach(ctx: &Ctx, lease: String) -> anyhow::Result<()> {
    let client = ctx.client().await?;
    let caller = lease_caller(ctx, &client, &lease).await?;
    caller::require_host(&caller)?;
    let view = client
        .call("get_lease", &caller, json!({ "lease_id": lease }))
        .await?;
    if view["state"] == "ended" {
        return Err(no_live_lease(&lease).into());
    }
    if let Some(refused) = process_held_attach(&view, &caller, &lease) {
        return Err(refused.into());
    }
    if !std::io::stdin().is_terminal() {
        // An offer waiting to be claimed is claimed now.
        let view = if view["state"] == "offered" {
            claim(&client, &caller, &lease).await?
        } else {
            view
        };
        return ctx
            .out
            .emit(&View::new(without_contended(view), granted_text));
    }
    let _raw = RawMode::enable()?;
    let screen = Screen::new(ctx.out.mode());
    // An offer waiting to be claimed: claim it, and Ctrl+C withdraws it.
    let offered_for = view["request_id"]
        .as_str()
        .filter(|_| view["state"] == "offered");
    let phase = if let Some(request) = offered_for {
        screen.say(
            &view,
            &format!("Offered: lease {lease} is yours to take; claiming it…"),
        );
        Phase::Offered {
            request: request.to_owned(),
            lease,
        }
    } else {
        screen.say(&view, &granted_text(&view));
        screen.hint_held();
        Phase::Held { lease }
    };
    live::run(&client, &caller, &screen, phase).await
}

pub async fn cancel_request(ctx: &Ctx, request: String) -> anyhow::Result<()> {
    let client = ctx.client().await?;
    let caller = request_caller(ctx, &client, &request).await?;
    match cancel(&client, &caller, &request).await {
        Ok(()) => {}
        // The daemon names only the caller's own requests.
        Err(e) if e.code == "not_found" || e.code == "not_holder" => {
            return Err(no_open_request(&request).into());
        }
        Err(e) => return Err(e.into()),
    }
    ctx.out
        .emit(&View::new(json!({ "cancelled": request }), |v| {
            format!(
                "Cancelled: request {} is withdrawn, with any offer it had; nothing is held.",
                text(&v["cancelled"])
            )
        }))
}

pub async fn release(
    ctx: &Ctx,
    lease: String,
    cleanup: bool,
    note: Option<String>,
) -> anyhow::Result<()> {
    let client = ctx.client().await?;
    let caller = lease_caller(ctx, &client, &lease).await?;
    if cleanup {
        let mut args = json!({ "lease_id": lease });
        if let Some(note) = &note {
            args["note"] = json!(note);
        }
        let view = client.call("release", &caller, args).await?;
        return ctx.out.emit(&View::new(view, |v| {
            format!(
                "Released: lease {} is in its cleanup window; `clerk confirm {} clean` ends it.",
                text(&v["lease_id"]),
                text(&v["lease_id"])
            )
        }));
    }
    let view = finish(&client, &caller, &lease, note.as_deref()).await?;
    ctx.out.emit(&View::new(view, |v| {
        format!(
            "Released: lease {} has ended and its cleanup is confirmed.",
            text(&v["lease_id"])
        )
    }))
}

/// `clerk hand <lease> --pid <pid>`.
pub async fn hand(ctx: &Ctx, lease: String, pid: u32) -> anyhow::Result<()> {
    let client = ctx.client().await?;
    let caller = lease_caller(ctx, &client, &lease).await?;
    let view = client
        .call("hand", &caller, json!({ "lease_id": lease, "pid": pid }))
        .await?;
    ctx.out.emit(&View::new(view, handed_text))
}

/// The answer to `clerk hand`, in words.
fn handed_text(v: &Value) -> String {
    let mut t = format!(
        "Handed: lease {} is held by process pid {} now; it lasts while that process runs, and \
         ends when it exits.",
        text(&v["lease_id"]),
        v["holder"]["pid"]
    );
    if v["interruptible_turned_off"] == true {
        t.push_str(" It is no longer interruptible: a process cannot answer a yield request.");
    }
    t
}

pub async fn extend(ctx: &Ctx, args: ExtendArgs) -> anyhow::Result<()> {
    let client = ctx.client().await?;
    let caller = lease_caller(ctx, &client, &args.lease).await?;
    let Some(duration) = args.duration else {
        return extend_cleanup(ctx, &client, &caller, &args.lease).await;
    };
    let ends_at = SystemClock.now_ms().saturating_add(millis(duration));
    let view = client
        .call(
            "extend",
            &caller,
            json!({ "lease_id": args.lease, "ends_at": ends_at }),
        )
        .await?;
    ctx.out.emit(&View::new(view, |v| {
        let ends = v["ends_at"].as_i64().map_or_else(
            || "-".to_owned(),
            |at| render::when(at, SystemClock.now_ms()),
        );
        format!("Extended: lease {} now ends {ends}.", text(&v["lease_id"]))
    }))
}

/// `clerk extend <lease> --cleanup`: the lease's one cleanup extension. A
/// second one is an extension refused, whichever reason the daemon gives.
async fn extend_cleanup(
    ctx: &Ctx,
    client: &Client,
    caller: &Caller,
    lease: &str,
) -> anyhow::Result<()> {
    let args = json!({ "lease_id": lease, "reason": CLEANUP_EXTENSION_REASON });
    let view = match client.call("request_cleanup_extension", caller, args).await {
        Ok(view) => view,
        Err(e) if e.code == "extension_used" => {
            return Err(ApiError {
                code: "extend_refused".to_owned(),
                message: format!(
                    "Lease {lease} has used its cleanup extension: only one is allowed."
                ),
                details: None,
            }
            .into());
        }
        Err(e) => return Err(e.into()),
    };
    ctx.out.emit(&View::new(view, |v| {
        let ends = v["cleanup_deadline"].as_i64().map_or_else(
            || "-".to_owned(),
            |at| render::when(at, SystemClock.now_ms()),
        );
        format!(
            "Extended: the cleanup window of lease {} now ends {ends}.",
            text(&v["lease_id"])
        )
    }))
}

pub async fn run(ctx: &Ctx, args: RunArgs) -> anyhow::Result<()> {
    let target = target_arg(&args.target)?;
    let caller = ctx.caller(CallerKind::Run)?;
    caller::require_host(&caller)?;
    interruptible_needs_session(&args.lease, &caller)?;
    let purpose = purpose_of(&args.command);
    let (duration, default_label) = lease_duration(ctx, &args.lease)?;
    let body = request_args(&target, duration, &args.lease, purpose, &caller);
    let client = ctx.client().await?;
    let agent = caller::is_agent(&caller);
    let outcome = with_duration(
        client.call("acquire", &caller, body).await?,
        default_label.as_ref(),
    );
    let lease = match outcome["outcome"].as_str() {
        Some("granted") => outcome,
        Some("queued") if agent => {
            let mut queued = with_target(outcome, &target);
            if args.wait {
                queued["waiting"] = json!(true);
            }
            let request = id(&queued, "request_id")?;
            let shown = args.target.clone();
            ctx.out
                .emit(&View::new(queued, move |v| outcome_text(v, &shown)))?;
            if !args.wait {
                return Err(Exit(EXIT_QUEUED).into());
            }
            with_duration(
                await_offer(ctx, &client, &caller, &request).await?,
                default_label.as_ref(),
            )
        }
        Some("queued") => {
            note(|| outcome_text(&outcome, &args.target));
            with_duration(
                await_offer(ctx, &client, &caller, &id(&outcome, "request_id")?).await?,
                default_label.as_ref(),
            )
        }
        _ => anyhow::bail!("the daemon answered the acquire with {outcome}"),
    };
    if agent {
        ctx.out.emit(&View::new(lease.clone(), granted_text))?;
    } else {
        note(|| granted_text(&lease));
    }
    // The grace after SIGTERM is the lease's cleanup window.
    let grace = Config::load(&ctx.paths).unwrap_or_default().cleanup_window;
    let code = supervise(
        &client,
        &caller,
        &lease,
        &args.command,
        Duration::from_secs(grace),
    )
    .await?;
    if agent {
        ctx.out.child_exit(code)?;
    }
    match code {
        0 => Ok(()),
        code => Err(Exit(code).into()),
    }
}

pub async fn wait(ctx: &Ctx, args: WaitArgs) -> anyhow::Result<()> {
    let caller = ctx.caller(CallerKind::Detached)?;
    if caller::is_agent(&caller) {
        return super::wait::agent(ctx, &caller, &args).await;
    }
    let client = ctx.waiting_client().await?;
    loop {
        let batch = next_batch(&client, &caller).await?;
        if args.once {
            let value = serde_json::to_value(&batch)?;
            let shown = batch.clone();
            ctx.out.emit(&View::new(value, move |_| {
                if shown.is_empty() {
                    "No notices arrived.".to_owned()
                } else {
                    shown.iter().map(notice_text).collect::<Vec<_>>().join("\n")
                }
            }))?;
            acknowledge_printed(&client, &caller, &batch).await;
            return Ok(());
        }
        for n in batch.clone() {
            let value = serde_json::to_value(&n)?;
            ctx.out.emit(&View::new(value, move |_| notice_text(&n)))?;
        }
        acknowledge_printed(&client, &caller, &batch).await;
    }
}

/// Acknowledge the notices of `batch`, each as the holder it was for: the
/// user's `clerk wait` reads the notices of several holders.
async fn acknowledge_printed(client: &Client, caller: &Caller, batch: &[NoticeView]) {
    for n in batch {
        match serde_json::from_value(n.holder.clone()) {
            Ok(holder) => {
                let owner = Caller {
                    holder,
                    ..caller.clone()
                };
                acknowledge(client, &owner, std::slice::from_ref(&n.id)).await;
            }
            Err(e) => tracing::debug!(error = %e, "a notice of an unknown holder stays pending"),
        }
    }
}

// ---------------------------------------------------------------------------
// Shared steps
// ---------------------------------------------------------------------------

/// Claim the offered `lease`. When the caller already holds it (a `clerk
/// wait` in the same agent session claims its offers too), its current
/// state is the answer.
///
/// Debug builds only: `CLERK_TEST_CLAIM_DELAY_MS` delays the claim, so
/// tests can press Ctrl+C while an offer is pending. Release builds never
/// read it.
pub async fn claim(client: &Client, caller: &Caller, lease: &str) -> Result<Value, ApiError> {
    #[cfg(debug_assertions)]
    if let Some(ms) = std::env::var("CLERK_TEST_CLAIM_DELAY_MS")
        .ok()
        .and_then(|v| v.parse().ok())
    {
        tokio::time::sleep(Duration::from_millis(ms)).await;
    }
    let args = json!({ "lease_id": lease });
    match client.call_riding("claim", caller, args.clone()).await {
        Ok(view) => Ok(view),
        Err(e) => match client.call_riding("get_lease", caller, args).await {
            Ok(view) if matches!(view["state"].as_str(), Some("held" | "paused")) => {
                Ok(without_contended(view))
            }
            _ => Err(e),
        },
    }
}

/// Withdraw `request`; if it was already offered a unit, the offer.
pub async fn cancel(client: &Client, caller: &Caller, request: &str) -> Result<(), ApiError> {
    client
        .call("cancel", caller, json!({ "request_id": request }))
        .await
        .map(drop)
}

/// End `lease` with its cleanup confirmed: release it when held (an offered
/// lease is declined, a paused one forfeited), then confirm the cleanup.
/// Returns the ended lease.
///
/// # Errors
/// `not_found` for an ended lease; the daemon's errors.
pub async fn finish(
    client: &Client,
    caller: &Caller,
    lease: &str,
    note: Option<&str>,
) -> Result<Value, ApiError> {
    let args = json!({ "lease_id": lease });
    // The note goes with the release; a lease already in cleanup has none
    // to send it with, so it goes with the confirm.
    let with_note = |mut args: Value| {
        if let Some(note) = note {
            args["note"] = json!(note);
        }
        args
    };
    let mut noted = false;
    let mut view = match client.call("get_lease", caller, args.clone()).await {
        Ok(view) => view,
        // Another holder's lease is not shown to the caller; releasing it
        // says whose kind it is (`not_yours`).
        Err(e) if e.code == "not_found" => {
            match client
                .call("release", caller, with_note(args.clone()))
                .await
            {
                Err(not_yours) if not_yours.code == "not_yours" => return Err(not_yours),
                Err(_) => return Err(e),
                // It was the caller's after all (a race): carry on from the
                // release.
                Ok(released) if released["state"] != "cleaning" => return Ok(released),
                Ok(released) => {
                    noted = true;
                    released
                }
            }
        }
        Err(e) => return Err(e),
    };
    match view["state"].as_str() {
        Some("ended") => return Err(no_live_lease(lease)),
        Some("held" | "paused" | "offered") => {
            view = client
                .call("release", caller, with_note(args.clone()))
                .await?;
            noted = true;
        }
        _ => {}
    }
    if view["state"] != "cleaning" {
        return Ok(without_contended(view));
    }
    client
        .call(
            "confirm",
            caller,
            if noted {
                json!({ "lease_id": lease, "how": "clean" })
            } else {
                with_note(json!({ "lease_id": lease, "how": "clean" }))
            },
        )
        .await?;
    client
        .call("get_lease", caller, args)
        .await
        .map(without_contended)
}

/// `view` without `contended`: only `get_lease`'s own answer carries it.
pub fn without_contended(mut view: Value) -> Value {
    if let Value::Object(fields) = &mut view {
        fields.remove("contended");
    }
    view
}

/// The error for a notice that dropped the caller's request (exit 4).
pub fn dropped(n: &NoticeView) -> ApiError {
    ApiError {
        code: "queue_dropped".to_owned(),
        message: n.action.clone(),
        details: None,
    }
}

/// Mark `ids` of `caller`'s notices delivered. Best effort: a notice that
/// stays pending only comes back, and every waiter handles a repeat.
pub async fn acknowledge(client: &Client, caller: &Caller, ids: &[NoticeId]) {
    if ids.is_empty() {
        return;
    }
    if let Err(e) = client.ack_notices(caller, ids).await {
        tracing::debug!(error = %e, "notices not acknowledged; they will come back");
    }
}

/// Acknowledge `handled`, then long-poll for the next notices `filter`
/// matches. One future, so a waiter's `select!` stays live while the daemon
/// answers the acknowledgement.
///
/// # Errors
/// As [`Client::wait_notices_matching`].
pub async fn ack_then_wait(
    client: &Client,
    caller: &Caller,
    filter: &NoticeFilter,
    secs: u64,
    handled: Vec<NoticeId>,
) -> Result<Vec<NoticeView>, ApiError> {
    acknowledge(client, caller, &handled).await;
    client
        .wait_notices_matching(caller, Some(filter), secs)
        .await
}

/// Where `request` stands, whoever moved it there.
pub(super) enum RequestState {
    Waiting,
    Offered(String),
    Held(Value),
    Gone,
}

/// Where `request` stands now. `Waiting` when that cannot be told: the
/// notice poll reports a daemon in trouble.
pub(super) async fn request_state(client: &Client, caller: &Caller, request: &str) -> RequestState {
    let mine = match client.call("list_my_leases", caller, json!({})).await {
        Ok(mine) => mine,
        Err(e) => {
            tracing::debug!(error = %e, "cannot read the request's state");
            return RequestState::Waiting;
        }
    };
    let (Some(leases), Some(requests)) = (mine["leases"].as_array(), mine["requests"].as_array())
    else {
        return RequestState::Waiting;
    };
    if let Some(lease) = leases.iter().find(|l| l["request_id"] == request) {
        return match lease["state"].as_str() {
            Some("offered") => RequestState::Offered(text(&lease["lease_id"])),
            Some("held" | "paused") => RequestState::Held(lease.clone()),
            _ => RequestState::Gone,
        };
    }
    if requests.iter().any(|r| r["request_id"] == request) {
        RequestState::Waiting
    } else {
        RequestState::Gone
    }
}

/// The error for a `request` found gone, its drop read by another consumer
/// of the notices (exit 4).
pub(super) fn request_gone(request: &str) -> ApiError {
    ApiError {
        code: "queue_dropped".to_owned(),
        message: format!("Request {request} is no longer queued and holds no lease."),
        details: None,
    }
}

/// Wait for `request`'s offer and claim it; returns the held lease. Only
/// notices about the request are read (the holder's others stay pending);
/// those that are not the offer are shown on stderr, and each is
/// acknowledged once handled. Another consumer of an agent session's
/// notices (its `clerk wait`) may read the offer or the drop first, so every
/// poll also looks at the request itself. SIGINT, SIGTERM or SIGHUP cancels
/// the request, and so does a failed wait, so a detached holder never leaves
/// a request queued behind it. A stopped daemon takes no cancel: see
/// [`request_after_stop`] for what becomes of the request.
async fn await_offer(
    ctx: &Ctx,
    client: &Client,
    caller: &Caller,
    request: &str,
) -> anyhow::Result<Value> {
    let mut interrupt = signal(SignalKind::interrupt())?;
    let mut terminate = signal(SignalKind::terminate())?;
    let mut hangup = signal(SignalKind::hangup())?;
    let only_ours = filter(&[], &[request]);
    let mut handled = Vec::new();
    loop {
        let waited = tokio::select! {
            batch = ack_then_wait(client, caller, &only_ours, STATE_POLL_SECS, std::mem::take(&mut handled)) => batch,
            _ = interrupt.recv() => {
                cancel(client, caller, request).await?;
                return Err(Exit(EXIT_INTERRUPTED).into());
            }
            _ = terminate.recv() => {
                cancel(client, caller, request).await?;
                return Err(Exit(128 + 15).into());
            }
            _ = hangup.recv() => {
                cancel(client, caller, request).await?;
                return Err(Exit(128 + 1).into());
            }
        };
        let batch = match waited {
            Ok(batch) => batch,
            Err(e) if e.code == "daemon_stopping" => {
                note(|| request_after_stop(&caller.holder, request));
                return Err(e.into());
            }
            Err(e) => {
                cancel_after_failure(ctx, caller, request).await;
                return Err(e.into());
            }
        };
        // The whole batch is shown; the last word on the request decides.
        let mut offer = None;
        let mut gone = None;
        for n in &batch {
            match (n.kind, &n.lease_id) {
                (NoticeKind::Offered, Some(lease)) => {
                    offer = Some(lease.as_str().to_owned());
                    gone = None;
                }
                (NoticeKind::QueueDropped, _) => {
                    note(|| notice_text(n));
                    gone = Some(dropped(n));
                    offer = None;
                }
                _ => note(|| notice_text(n)),
            }
        }
        handled = batch.iter().map(|n| n.id.clone()).collect();
        if let Some(e) = gone {
            acknowledge(client, caller, &handled).await;
            return Err(e.into());
        }
        if let Some(lease) = offer {
            let view = claim(client, caller, &lease).await?;
            acknowledge(client, caller, &handled).await;
            return Ok(view);
        }
        let state = request_state(client, caller, request).await;
        if !matches!(state, RequestState::Waiting) {
            acknowledge(client, caller, &handled).await;
        }
        match state {
            RequestState::Waiting => {}
            RequestState::Held(view) => return Ok(view),
            RequestState::Offered(lease) => return Ok(claim(client, caller, &lease).await?),
            RequestState::Gone => {
                return Err(request_gone(request).into());
            }
        }
    }
}

/// What becomes of `holder`'s `request` when the daemon is stopped: a
/// process's ends at the next start, once the process is gone (liveness); a
/// session's or a user's stays queued, and can still be offered.
pub fn request_after_stop(holder: &HolderRef, request: &str) -> String {
    if matches!(holder, HolderRef::CliProcess { .. }) {
        format!("Request {request} ends with the daemon, which was stopped.")
    } else {
        format!(
            "The clerk daemon was stopped; request {request} stays queued and may be offered \
             after it starts again. Once it runs, `clerk cancel {request}` withdraws it."
        )
    }
}

/// Cancel `request` after its wait failed, through a fresh connection (the
/// daemon is started again if it went away). Best effort: the original
/// failure is what the command reports.
async fn cancel_after_failure(ctx: &Ctx, caller: &Caller, request: &str) {
    let cancelled = match ctx.client().await {
        Ok(client) => cancel(&client, caller, request)
            .await
            .map_err(|e| e.to_string()),
        Err(e) => Err(e.to_string()),
    };
    match cancelled {
        Ok(()) => note(|| format!("Request {request} is cancelled, as waiting for it failed.")),
        Err(e) => {
            note(|| format!("Request {request} may still be queued; cancelling it failed ({e})."));
        }
    }
}

/// A notice filter naming `leases` and `requests` (ids that do not parse
/// are left out; they come from the daemon, so there are none).
pub fn filter(leases: &[&str], requests: &[&str]) -> NoticeFilter {
    NoticeFilter {
        leases: leases
            .iter()
            .filter_map(|l| LeaseId::parse(l).ok())
            .collect(),
        requests: requests
            .iter()
            .filter_map(|r| RequestId::parse(r).ok())
            .collect(),
        kinds: None,
    }
}

/// What `clerk run` watches to learn that its lease is over.
struct LeaseWatch<'a> {
    client: &'a Client,
    caller: &'a Caller,
    lease: &'a str,
    filter: NoticeFilter,
    /// An agent session's `clerk wait` shares the notices, and may read and
    /// acknowledge the end of the lease first: the lease itself is read too.
    shared: bool,
}

impl<'a> LeaseWatch<'a> {
    fn new(client: &'a Client, caller: &'a Caller, lease: &'a str) -> Self {
        let mut filter = filter(&[lease], &[]);
        let shared = caller::is_agent(caller);
        if shared {
            filter.kinds = Some(RUN_ACTS_ON.to_vec());
        }
        Self {
            client,
            caller,
            lease,
            filter,
            shared,
        }
    }

    /// Acknowledge `handled`, then the next notices and, in a shared stream
    /// with no `stop_at` known yet, when the lease itself says to stop. One
    /// future, so a stalled daemon cannot hold up the caller's `select!`.
    async fn next(
        &self,
        handled: Vec<NoticeId>,
        stop_at: Option<Instant>,
    ) -> (Result<Vec<NoticeView>, ApiError>, Option<Instant>) {
        let secs = if self.shared {
            STATE_POLL_SECS
        } else {
            POLL_SECS
        };
        let batch = ack_then_wait(self.client, self.caller, &self.filter, secs, handled).await;
        let over = if self.shared && stop_at.is_none() && batch.is_ok() {
            lease_stop_time(self.client, self.caller, self.lease).await
        } else {
            None
        };
        (batch, over)
    }
}

/// The longest `clerk run` waits after SIGTERM before it sends SIGKILL.
const KILL_GRACE_MAX: Duration = Duration::from_secs(30);

/// What `supervise` knows of its command's lease while it runs.
#[derive(Default)]
struct Progress {
    /// When the lease's end calls for SIGTERM.
    stop_at: Option<Instant>,
    /// When SIGKILL follows SIGTERM; set once SIGTERM was sent.
    kill_at: Option<Instant>,
    stopped: bool,
    /// The last batch handled: the poll in flight acknowledges it first, but
    /// the command may end before that poll gets to.
    unacknowledged: Vec<NoticeId>,
    /// Off once the daemon was stopped: polling on would only reconnect.
    polling: bool,
}

impl Progress {
    /// Print `batch` and take the earliest stop time it, or the lease's own
    /// state (`over`), gives.
    fn learn(&mut self, batch: &[NoticeView], over: Option<Instant>) {
        for n in batch {
            note(|| notice_text(n));
            if let Some(at) = stop_time(n) {
                self.stop_at = Some(self.stop_at.map_or(at, |s| s.min(at)));
            }
        }
        if let Some(at) = over {
            self.stop_at = Some(self.stop_at.map_or(at, |s| s.min(at)));
        }
        self.unacknowledged = batch.iter().map(|n| n.id.clone()).collect();
    }
}

/// Start `command` for `lease_id`; `None` when it cannot run, after the
/// lease was given back.
async fn spawn_command(
    client: &Client,
    caller: &Caller,
    lease: &Value,
    lease_id: &str,
    command: &[OsString],
) -> anyhow::Result<Option<tokio::process::Child>> {
    let (program, rest) = command
        .split_first()
        .ok_or_else(|| UsageError("clerk run needs a command after --".to_owned()))?;
    match tokio::process::Command::new(program)
        .args(rest)
        .env("CLERK_LEASE_ID", lease_id)
        .env("CLERK_RESOURCE", text(&lease["resource"]))
        .env("CLERK_UNIT", text(&lease["unit"]))
        .envs(unit_env(&lease["settings"]))
        .spawn()
    {
        Ok(child) => Ok(Some(child)),
        Err(e) => {
            note(|| {
                format!(
                    "Cannot run {}: {e}. The lease is given back.",
                    program.to_string_lossy()
                )
            });
            finish(client, caller, lease_id, None).await?;
            Ok(None)
        }
    }
}

/// Send `sig` to the command `pid`, which `clerk run` has not reaped yet
/// (`child.wait()` has not returned while its loop runs). It shares our
/// process group, so only the command itself is signalled.
fn send_signal(pid: Option<libc::pid_t>, sig: libc::c_int) {
    if let Some(pid) = pid {
        // SAFETY: kill(2) on our own child, which has not been reaped.
        unsafe {
            libc::kill(pid, sig);
        }
    }
}

/// Run `command` while holding `lease`, then give the lease back: cleanup
/// confirmed on exit 0, else ended at once with the unit dirty. SIGTERM
/// goes on to the command, and SIGINT too unless the terminal already
/// delivered it (Ctrl+C); an override, an expiry or an
/// administrator's release sends it SIGTERM at the lease's deadline, and
/// SIGKILL `kill_grace` (at most 30 s) later if it is still running.
/// Returns the command's exit code (128 + signal when killed).
async fn supervise(
    client: &Client,
    caller: &Caller,
    lease: &Value,
    command: &[OsString],
    kill_grace: Duration,
) -> anyhow::Result<u8> {
    let lease_id = id(lease, "lease_id")?;
    let Some(mut child) = spawn_command(client, caller, lease, &lease_id, command).await? else {
        return Ok(127);
    };
    let pid = child.id().and_then(|p| libc::pid_t::try_from(p).ok());
    let kill_grace = kill_grace.min(KILL_GRACE_MAX);
    let mut interrupt = signal(SignalKind::interrupt())?;
    let mut terminate = signal(SignalKind::terminate())?;
    let watch = LeaseWatch::new(client, caller, &lease_id);
    let wait = |handled, stop_at| watch.next(handled, stop_at);
    let mut notices = Box::pin(wait(Vec::new(), None));
    let mut progress = Progress {
        polling: true,
        ..Progress::default()
    };
    let status = loop {
        let (stop_at, kill_at) = (progress.stop_at, progress.kill_at);
        let deadline = async move {
            match stop_at {
                Some(at) => tokio::time::sleep_until(at).await,
                None => std::future::pending().await,
            }
        };
        let kill = async move {
            match kill_at {
                Some(at) => tokio::time::sleep_until(at).await,
                None => std::future::pending().await,
            }
        };
        tokio::select! {
            status = child.wait() => break status?,
            (batch, over) = &mut notices, if progress.polling => {
                match batch {
                    Ok(batch) => {
                        progress.learn(&batch, over);
                        notices = Box::pin(wait(progress.unacknowledged.clone(), progress.stop_at));
                    }
                    Err(e) if e.code == "daemon_stopping" => {
                        note(|| {
                            "The clerk daemon was stopped: the command keeps running, without \
                             notices about its lease."
                                .to_owned()
                        });
                        progress.polling = false;
                    }
                    Err(e) => {
                        tracing::warn!(error = %e, "cannot read notices; retrying");
                        tokio::time::sleep(POLL_RETRY).await;
                        notices = Box::pin(wait(Vec::new(), progress.stop_at));
                    }
                }
            }
            () = deadline, if !progress.stopped => {
                note(|| "The lease is over: stopping the command (SIGTERM).".to_owned());
                send_signal(pid, libc::SIGTERM);
                progress.stopped = true;
                progress.kill_at = Some(Instant::now() + kill_grace);
            }
            () = kill, if progress.kill_at.is_some() => {
                note(|| {
                    format!(
                        "The command is still running {}s after SIGTERM: killing it (SIGKILL).",
                        kill_grace.as_secs()
                    )
                });
                send_signal(pid, libc::SIGKILL);
                progress.kill_at = None;
            }
            // A Ctrl+C on the terminal already reached the command, which
            // shares our foreground process group; pass on only the rest.
            _ = interrupt.recv() => if !terminal_delivers_sigint() {
                note(|| "Passing SIGINT on to the command.".to_owned());
                send_signal(pid, libc::SIGINT);
            },
            _ = terminate.recv() => send_signal(pid, libc::SIGTERM),
        }
    };
    let code = exit_code(status);
    acknowledge(client, caller, &progress.unacknowledged).await;
    give_back(client, caller, &lease_id, code).await;
    Ok(code)
}

/// The `CLERK_UNIT_*` variables of a grant's `settings`. Settings of a kind
/// this clerk does not know give none: the lease is already held, and the
/// command may not need them.
fn unit_env(settings: &Value) -> Vec<(String, String)> {
    match serde_json::from_value::<UnitSettings>(settings.clone()) {
        Ok(settings) => settings.env_vars(),
        Err(e) => {
            note(|| format!("This clerk cannot read the unit's settings ({e}): no CLERK_UNIT_*."));
            Vec::new()
        }
    }
}

/// Give `lease_id` back after its command exited with `code`: cleanup
/// confirmed on exit 0, else ended at once with the unit dirty.
async fn give_back(client: &Client, caller: &Caller, lease_id: &str, code: u8) {
    let given_back = if code == 0 {
        finish(client, caller, lease_id, None).await.map(drop)
    } else {
        client
            .call(
                "release",
                caller,
                json!({ "lease_id": lease_id, "failed": true }),
            )
            .await
            .map(drop)
    };
    if let Err(e) = given_back {
        // An override or an administrator may have ended it already.
        tracing::debug!(error = %e, "lease not given back");
    }
}

/// True when our controlling terminal's foreground process group is ours
/// (whatever stdin is): a SIGINT then came from Ctrl+C, which the terminal
/// sent to the whole group, the command included. Without a controlling
/// terminal, false: the SIGINT came from elsewhere and is passed on.
fn terminal_delivers_sigint() -> bool {
    let Ok(tty) = std::fs::File::open("/dev/tty") else {
        return false;
    };
    // SAFETY: tcgetpgrp(2) on a descriptor `tty` keeps open for the call,
    // and getpgrp(2), only read process state.
    unsafe { libc::tcgetpgrp(tty.as_raw_fd()) == libc::getpgrp() }
}

/// When a notice about the running command's lease means the command must
/// stop: an override, an expiry (cleanup window) or the lease's end.
fn stop_time(n: &NoticeView) -> Option<Instant> {
    match n.kind {
        NoticeKind::Overridden | NoticeKind::CleanupWindowStarted | NoticeKind::LeaseEnded => {
            Some(instant_of(n.deadline))
        }
        _ => None,
    }
}

/// When the running command must stop, going by `lease` itself: at the end
/// of its cleanup window, or now if it ended. `None` while it lasts, or when
/// that cannot be told (the notice poll reports a daemon in trouble).
async fn lease_stop_time(client: &Client, caller: &Caller, lease: &str) -> Option<Instant> {
    let view = match client
        .call("get_lease", caller, json!({ "lease_id": lease }))
        .await
    {
        Ok(view) => view,
        Err(e) => {
            tracing::debug!(error = %e, "cannot read the lease's state");
            return None;
        }
    };
    match view["state"].as_str() {
        Some("ended") => Some(Instant::now()),
        Some("cleaning") => Some(instant_of(view["cleanup_deadline"].as_i64())),
        _ => None,
    }
}

/// The instant of `deadline` (unix ms); now when there is none or it passed.
fn instant_of(deadline: Option<i64>) -> Instant {
    let left = deadline.map_or(0, |d| d.saturating_sub(SystemClock.now_ms()).max(0));
    Instant::now() + Duration::from_millis(u64::try_from(left).unwrap_or(0))
}

fn exit_code(status: ExitStatus) -> u8 {
    let code = status
        .code()
        .or_else(|| status.signal().map(|s| 128 + s))
        .unwrap_or(1);
    u8::try_from(code).unwrap_or(1)
}

/// The next notices for the caller: an agent session's own, or, for the
/// user, those of every live user-holder lease or request (each lease made
/// by the user's CLI has its own holder). Waits up to [`POLL_SECS`].
async fn next_batch(client: &Client, caller: &Caller) -> anyhow::Result<Vec<NoticeView>> {
    if caller::is_agent(caller) {
        return Ok(client.wait_notices(caller, POLL_SECS).await?);
    }
    let deadline = Instant::now() + Duration::from_secs(POLL_SECS);
    loop {
        let holders = user_holders(client, caller).await?;
        let owner = |holder: &HolderRef| Caller {
            holder: holder.clone(),
            ..caller.clone()
        };
        if let [only] = holders.as_slice() {
            let left = deadline.saturating_duration_since(Instant::now());
            return Ok(client
                .wait_notices(&owner(only), left.as_secs().max(1))
                .await?);
        }
        let mut batch = Vec::new();
        for holder in &holders {
            batch.extend(client.wait_notices(&owner(holder), 0).await?);
        }
        if !batch.is_empty() || Instant::now() >= deadline {
            return Ok(batch);
        }
        tokio::time::sleep(POLL_RETRY).await;
    }
}

/// Every `User` holder with a live lease or a queued request.
async fn user_holders(client: &Client, caller: &Caller) -> anyhow::Result<Vec<HolderRef>> {
    let status = client
        .call("status", caller, json!({ "view": "all" }))
        .await?;
    let mut holders = Vec::new();
    for r in status["resources"].as_array().into_iter().flatten() {
        let units = r["units"].as_array().into_iter().flatten();
        let held = units.map(|u| &u["occupancy"]["holder"]);
        let queued = r["queue"]
            .as_array()
            .into_iter()
            .flatten()
            .map(|q| &q["holder"]);
        for h in held.chain(queued) {
            if let Ok(holder @ HolderRef::User { .. }) = serde_json::from_value(h.clone())
                && !holders.contains(&holder)
            {
                holders.push(holder);
            }
        }
    }
    Ok(holders)
}

/// Who acts on `lease`: an agent session acts as itself (the daemon checks
/// it may manage the lease); the user acts as the lease's `User` holder,
/// or as itself on a process-held lease, as the daemon names it for live
/// leases of those kinds only.
///
/// # Errors
/// `not_found` when the user has no live lease of that id.
pub async fn lease_caller(ctx: &Ctx, client: &Client, lease: &str) -> anyhow::Result<Caller> {
    let caller = ctx.caller(CallerKind::Detached)?;
    if caller::is_agent(&caller) {
        return Ok(caller);
    }
    let answer = match client
        .call("lease_holder", &caller, json!({ "lease_id": lease }))
        .await
    {
        Ok(answer) => answer,
        Err(e) if e.code == "not_found" => return Err(no_live_lease(lease).into()),
        Err(e) => return Err(e.into()),
    };
    let holder: HolderRef = serde_json::from_value(answer["holder"].clone())?;
    Ok(Caller { holder, ..caller })
}

/// Who acts on `request`: an agent session acts as itself; the user acts
/// as the request's `User` holder, which the daemon names while the request
/// is queued or its offer pending.
///
/// # Errors
/// `not_found` when the user has no such open request.
async fn request_caller(ctx: &Ctx, client: &Client, request: &str) -> anyhow::Result<Caller> {
    let caller = ctx.caller(CallerKind::Detached)?;
    if caller::is_agent(&caller) {
        return Ok(caller);
    }
    let answer = match client
        .call("request_holder", &caller, json!({ "request_id": request }))
        .await
    {
        Ok(answer) => answer,
        Err(e) if e.code == "not_found" => return Err(no_open_request(request).into()),
        Err(e) => return Err(e.into()),
    };
    let holder: HolderRef = serde_json::from_value(answer["holder"].clone())?;
    Ok(Caller { holder, ..caller })
}

fn no_open_request(request: &str) -> ApiError {
    ApiError {
        code: "not_found".to_owned(),
        message: format!(
            "No open request {request} of yours: it is unknown, was granted, claimed or \
             dropped, or belongs to an agent session or another running clerk. `clerk leases` \
             lists the queued ones."
        ),
        details: None,
    }
}

fn no_live_lease(lease: &str) -> ApiError {
    ApiError {
        code: "not_found".to_owned(),
        message: format!(
            "No live lease {lease} of yours: it is unknown, has ended, or belongs to an agent \
             session or another running clerk. `clerk leases` lists the live ones."
        ),
        details: None,
    }
}

/// Only an agent session's leases can be interrupted: a lease held from the
/// command line is never asked to yield.
///
/// # Errors
/// [`UsageError`] for `--interruptible` without an agent session.
fn interruptible_needs_session(flags: &LeaseFlags, caller: &Caller) -> Result<(), UsageError> {
    if flags.interruptible && !caller::is_agent(caller) {
        return Err(UsageError(format!(
            "--interruptible needs an agent session ({} is not set): leases held from the \
             command line are never interrupted. Drop --interruptible.",
            caller::SESSION_VAR
        )));
    }
    Ok(())
}

/// How long to ask for: `--for`, or the config's `default_duration`. The
/// second value is the label the answer carries when the default was used
/// (`1h (default)`).
///
/// # Errors
/// [`leclerk::config::ConfigError`] when the config file is unusable.
fn lease_duration(ctx: &Ctx, flags: &LeaseFlags) -> anyhow::Result<(Duration, Option<String>)> {
    if let Some(duration) = flags.duration {
        return Ok((duration, None));
    }
    let secs = Config::load(&ctx.paths)?.default_duration;
    Ok((
        Duration::from_secs(secs),
        Some(format!("{} (default)", exact_span(secs))),
    ))
}

/// `secs` in the largest unit that divides it: `1h`, `90m`, `45s`.
fn exact_span(secs: u64) -> String {
    for (unit, per) in [('d', 86_400), ('h', 3600), ('m', 60)] {
        if secs.is_multiple_of(per) {
            return format!("{}{unit}", secs / per);
        }
    }
    format!("{secs}s")
}

/// `answer` with the `duration` it was asked for when that was the default.
fn with_duration(mut answer: Value, label: Option<&String>) -> Value {
    if let (Some(label), Some(m)) = (label, answer.as_object_mut()) {
        m.insert("duration".to_owned(), json!(label));
    }
    answer
}

/// `{"resource": r}` or `{"resource": r, "unit": u}` from `r` or `r/u`.
fn target_arg(target: &str) -> Result<Value, UsageError> {
    match target.split_once('/') {
        None if !target.is_empty() => Ok(json!({ "resource": target })),
        Some((r, u)) if !r.is_empty() && !u.is_empty() && !u.contains('/') => {
            Ok(json!({ "resource": r, "unit": u }))
        }
        _ => Err(UsageError(format!(
            "{target:?} is not a target: use <resource> or <resource>/<unit>"
        ))),
    }
}

/// The `acquire` arguments; the override reason is the caller's.
fn request_args(
    target: &Value,
    duration: Duration,
    flags: &LeaseFlags,
    purpose: String,
    caller: &Caller,
) -> Value {
    json!({
        "target": target,
        "duration_ms": millis(duration),
        "interruptible": flags.interruptible,
        "priority": flags.priority.as_str(),
        "purpose": flags.purpose.clone().unwrap_or(purpose),
        "override_reason": caller.override_reason,
    })
}

/// `clerk run <cmd…>`, cut to [`PURPOSE_MAX`] characters.
fn purpose_of(command: &[OsString]) -> String {
    let words: Vec<String> = command
        .iter()
        .map(|w| w.to_string_lossy().into_owned())
        .collect();
    super::output::truncate(&format!("clerk run {}", words.join(" ")), PURPOSE_MAX)
}

fn millis(d: Duration) -> i64 {
    i64::try_from(d.as_millis()).unwrap_or(i64::MAX)
}

/// The string field `key` of a daemon answer.
fn id(v: &Value, key: &str) -> anyhow::Result<String> {
    v[key]
        .as_str()
        .map(str::to_owned)
        .ok_or_else(|| anyhow::anyhow!("the daemon's answer has no {key}: {v}"))
}

/// A line on stderr, for progress that is not the command's output; styled
/// for stderr.
fn note(text: impl FnOnce() -> String) {
    let line = render::on_stderr(|| render::finish(&text(), Style::current()));
    eprintln!("{line}");
}

// ---------------------------------------------------------------------------
// Human rendering
// ---------------------------------------------------------------------------

/// An acquire answer on `target`: the grant with its brief, or the queue
/// position and what blocks the request.
fn outcome_text(v: &Value, target: &str) -> String {
    match v["outcome"].as_str() {
        Some("queued") => {
            let style = Style::current();
            let mut t = format!(
                "Queued: position {} on {}{SEP}{}",
                v["position"],
                style.id(target),
                text(&v["request_id"])
            );
            if let Some(line) = blocked_text(&v["blocked_by"], style) {
                let _ = write!(t, "\n  {line}");
            }
            if let Some(ms) = v["estimated_wait_ms"].as_i64() {
                let now = SystemClock.now_ms();
                let _ = write!(t, "\n  Expected turn: {}.", render::when(now + ms, now));
            }
            if let Some(d) = v.get("displaced").filter(|d| d.is_object()) {
                if d["lease_id"].is_null() {
                    t.push_str(
                        "\n  Taken from a lease in another project: it is overridden and ends \
                         after its cleanup window.",
                    );
                } else {
                    let _ = write!(
                        t,
                        "\n  Taken from {}: lease {} is overridden and ends after its cleanup \
                         window.",
                        render::holder(&d["holder"]),
                        text(&d["lease_id"])
                    );
                }
            }
            t
        }
        Some("reclaiming") => format!(
            "Reclaiming: your lent unit comes back to lease {}.",
            text(&v["lease_id"])
        ),
        _ => granted_text(v),
    }
}

/// A unit held by a running process past its lease's end: it does not end
/// on its own.
fn held_past_end_text(b: &Value, now: i64) -> String {
    format!(
        "{} is held by a running process (pid {}, {}{}), past its end since {}: it stays until \
         the process exits or the lease is released; ask the user, or --override.",
        text(&b["unit"]),
        b["holder"]["pid"],
        text(&b["command"]),
        b["purpose"]
            .as_str()
            .filter(|p| !p.is_empty())
            .map_or_else(String::new, |p| format!(", {}", render::quoted(p))),
        b["ends_at"]
            .as_i64()
            .map_or_else(|| "?".to_owned(), |at| render::when(at, now))
    )
}

/// What keeps a queued request from a unit, in one sentence.
fn blocked_text(b: &Value, style: Style) -> Option<String> {
    let now = SystemClock.now_ms();
    let ends = |b: &Value| {
        b["ends_at"]
            .as_i64()
            .map(|at| format!(", ends {}", render::when(at, now)))
            .unwrap_or_default()
    };
    let purpose = |b: &Value| {
        b["purpose"]
            .as_str()
            .filter(|p| !p.is_empty())
            .map(|p| format!(" for {}", render::quoted(p)))
            .unwrap_or_default()
    };
    match b["kind"].as_str()? {
        "unhealthy" => {
            let units: Vec<&Value> = b["units"].as_array()?.iter().collect();
            let recheck = render::span(b["recheck_ms"].as_u64().unwrap_or(30_000) / 1000);
            let names: Vec<String> = units.iter().map(|u| text(&u["unit"])).collect();
            Some(match units.as_slice() {
                [one] => format!(
                    "{} is free but {}; it is re-checked every {recheck}.",
                    names.join(", "),
                    style.warn(&format!("unhealthy ({})", text(&one["message"])))
                ),
                _ => format!(
                    "{} are free but {}; they are re-checked every {recheck}.",
                    names.join(", "),
                    style.warn(&format!(
                        "unhealthy ({})",
                        units
                            .iter()
                            .map(|u| format!("{}: {}", text(&u["unit"]), text(&u["message"])))
                            .collect::<Vec<_>>()
                            .join("; ")
                    ))
                ),
            })
        }
        "checking" => {
            let names: Vec<String> = b["units"].as_array()?.iter().map(text).collect();
            Some(format!(
                "{} free and being health-checked; you are offered a unit as soon as a check \
                 passes.",
                match names.as_slice() {
                    [one] => format!("{one} is"),
                    _ => format!("{} are", names.join(", ")),
                }
            ))
        }
        "held" if b["past_end"] == true => Some(held_past_end_text(b, now)),
        "held" => {
            let first = format!(
                "{} is held by {}{}{}.",
                text(&b["unit"]),
                render::holder(&b["holder"]),
                purpose(b),
                ends(b)
            );
            let Some(also) = b["also_held"].as_array().filter(|a| !a.is_empty()) else {
                return Some(first);
            };
            // Any unit of a pool will do, and all are held.
            let order: Vec<String> = std::iter::once(b)
                .chain(also)
                .map(|u| match u["ends_at"].as_i64() {
                    Some(at) => format!("{} {}", text(&u["unit"]), render::when(at, now)),
                    None => text(&u["unit"]),
                })
                .collect();
            Some(format!(
                "all {} units held; soonest free: {}.\n  {first}",
                order.len(),
                order.join(", then ")
            ))
        }
        "linked" => Some(match b["held_resource"].as_str() {
            Some(r) => format!(
                "{} is busy: the same device is held as {}/{} by {}{}{}.",
                text(&b["unit"]),
                style.id(r),
                text(&b["held_unit"]),
                render::holder(&b["holder"]),
                purpose(b),
                ends(b)
            ),
            None => format!(
                "{} is busy: the same device is held in another project{}.",
                text(&b["unit"]),
                ends(b)
            ),
        }),
        _ => None,
    }
}

/// A grant or held lease, with its brief.
pub fn granted_text(v: &Value) -> String {
    let style = Style::current();
    let mut t = format!(
        "Granted: {}/{}",
        style.id(&text(&v["resource"])),
        text(&v["unit"])
    );
    if let Some(at) = v["ends_at"].as_i64() {
        let _ = write!(
            t,
            " until {} ({})",
            render::clock(at),
            render::when(at, SystemClock.now_ms())
        );
    }
    if let Some(duration) = v["duration"].as_str() {
        let _ = write!(t, " for {duration}");
    }
    let _ = write!(t, "{SEP}{}\n{}", text(&v["lease_id"]), brief_text(v));
    for warning in v["warnings"].as_array().into_iter().flatten() {
        let _ = write!(t, "\nwarning: {}", text(warning));
    }
    t
}

/// One notice: its kind, then what to do.
pub fn notice_text(n: &NoticeView) -> String {
    let kind = serde_json::to_value(n.kind)
        .ok()
        .and_then(|k| k.as_str().map(str::to_owned))
        .unwrap_or_default();
    format!("[{kind}] {}", n.action)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_unit_being_checked_reads_as_free_and_being_checked() {
        let style = Style {
            color: false,
            unicode: false,
        };
        let shown = blocked_text(&json!({"kind": "checking", "units": ["main"]}), style).unwrap();
        assert!(
            shown.starts_with("main is free and being health-checked; "),
            "{shown}"
        );
    }

    #[test]
    fn targets_are_a_resource_or_a_unit() {
        assert_eq!(target_arg("b").unwrap(), json!({"resource": "b"}));
        assert_eq!(
            target_arg("b/u").unwrap(),
            json!({"resource": "b", "unit": "u"})
        );
        for bad in ["", "/u", "b/", "b/u/v"] {
            assert!(target_arg(bad).is_err(), "{bad}");
        }
    }
}
