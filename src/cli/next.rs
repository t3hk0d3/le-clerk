//! What every command run by an agent session adds to its JSON result:
//! `summary` (what happened, in words, including what to tell the user)
//! and `next` (the step the clerk expects). Errors end their message with
//! the next step instead.

use leclerk::health::{OPEN_BY, PATH_MISSING};
use leclerk::model::{
    DESCRIPTION_MAX_CHARS, NOTE_MAX_CHARS, TAG_MAX_CHARS, TAGS_MAX, USAGE_MAX_BYTES,
};
use serde_json::{Value, json};

use super::views::dirty_explanation;
use super::wait::WOKEN;

/// The next step when nothing more specific applies.
const WHERE_YOU_STAND: &str = "Run `clerk leases --mine` to see where you stand.";

/// Add `summary` and `next` to `value`, the JSON result of `command`
/// (the top-level command name, e.g. `acquire`), when it is an object.
pub fn annotate(command: &str, value: &mut Value) {
    if !value.is_object() {
        return;
    }
    hide_ended_times(value);
    let (summary, next) = note(command, value);
    value["summary"] = json!(summary);
    value["next"] = json!(next);
}

/// Drop `ends_at` and `cleanup_deadline` from an ended lease: the times
/// of a lease that is over contradict `state: ended`.
pub fn hide_ended_times(value: &mut Value) {
    if value["state"] == "ended"
        && value["lease_id"].is_string()
        && let Some(m) = value.as_object_mut()
    {
        m.remove("ends_at");
        m.remove("cleanup_deadline");
    }
}

/// The next step after a validation error that has a limit to name.
fn limit_fix(code: &str) -> Option<String> {
    Some(match code {
        "description_too_long" => format!(
            "Fix the command: keep the description to {DESCRIPTION_MAX_CHARS} characters or \
             fewer, and put the board's state in a note (`--note`)."
        ),
        "note_too_long" => format!(
            "Fix the command: keep the note to {NOTE_MAX_CHARS} characters or fewer, naming only \
             the state you leave the unit in, and run it again."
        ),
        "description_multiline" => {
            "Fix the command: write the description on one line, and put longer text in the \
             usage or a note (`--note`)."
                .to_owned()
        }
        "usage_too_long" => format!(
            "Fix the command: keep the usage to {USAGE_MAX_BYTES} bytes or fewer, and run it \
             again."
        ),
        "too_many_tags" => {
            format!("Fix the command: give at most {TAGS_MAX} tags, and run it again.")
        }
        "invalid_tag" => format!(
            "Fix the command: a tag is 1-{TAG_MAX_CHARS} lowercase letters, digits or '-', and \
             run it again."
        ),
        _ => return None,
    })
}

/// The next step after an error with `code`, for the end of its message.
/// Only the errors about where a lease or request stands send the agent to
/// `clerk leases --mine`; a validation error says the limit and the fix.
#[must_use]
pub fn after_error(code: &str) -> String {
    if let Some(fixed) = limit_fix(code) {
        return fixed;
    }
    match code {
        "usage_error"
        | "invalid_request"
        | "invalid_input"
        | "invalid_argument"
        | "invalid_id"
        | "invalid_settings"
        | "conflicting_tag_edit"
        | "unknown_placeholder"
        | "health_empty"
        | "health_blank_command"
        | "health_check_not_allowed"
        | "settings_type_mismatch"
        | "settings_empty_field"
        | "settings_zero_port"
        | "extend_not_later" => "Fix the command as the message says and run it again.",
        "invalid_pid" => {
            "Fix the command: give the pid of the running bench (for a container, its host pid: \
             `docker inspect -f '{{.State.Pid}}' <name>`), never 1 or the clerk daemon's."
        }
        "duplicate_in_scope" | "already_exists" => {
            "It is registered already: use the existing resource and unit the message names."
        }
        "ambiguous_duplicate" => {
            "Check which of the units the details list is this thing, or ask the user."
        }
        "ambiguous_path" => {
            "Run it again with `--path` set to the /dev/serial/by-path/… link the message names \
             (`ls -l /dev/serial/by-path/` lists them when it names none), or ask the user."
        }
        "override_required" => {
            "Ask the user whether to take it anyway; only with their word, run it again with \
             --override \"<their reason>\"."
        }
        "extend_refused" => {
            "The extension is refused, for the reason given here: finish up and release or \
             confirm the cleanup, or ask the user."
        }
        "device_absent" => "Check the device: tell the user (unplugged?) or fix the unit's --path.",
        "no_units" => "Add a unit to the resource (`clerk unit add`) or ask for another resource.",
        "id_clash"
        | "import_clash"
        | "link_conflict"
        | "not_directly_linked"
        | "scope_not_allowed" => {
            "Change the command as the message says, or ask the user how to go on."
        }
        "busy" => "Try again in a moment.",
        "daemon_unavailable"
        | "daemon_unresponsive"
        | "engine_unavailable"
        | "internal_error"
        | "database_error"
        | "io_error"
        | "json_error"
        | "migration_error"
        | "corrupt_database"
        | "store_too_new"
        | "socket_path_too_long" => {
            "Try again in a moment; if it fails again, tell the user the clerk is not working."
        }
        "protocol_mismatch" => {
            "Tell the user the clerk daemon must be restarted (`clerk daemon restart`)."
        }
        "agent_unidentified" => "Tell the user Claude Code needs updating.",
        "session_not_hosted" => {
            "Tell the user the hooks are not reaching the clerk (plugin installed? daemon up?)."
        }
        "daemon_stopping" => "Tell the user the clerk daemon is stopped.",
        "not_found" => "Run `clerk leases --mine` or `clerk resources` to see where you stand.",
        // Errors about the state of a lease or request.
        "bad_state"
        | "not_holder"
        | "not_yours"
        | "already_held"
        | "extension_used"
        | "retiring"
        | "borrower_not_overrun"
        | "queue_dropped" => WHERE_YOU_STAND,
        _ => "Do what the message says, or tell the user if it does not help.",
    }
    .to_owned()
}

/// `message` ending with the next step for `code` (unchanged when it
/// already does).
#[must_use]
pub fn error_message(code: &str, message: &str) -> String {
    let next = after_error(code);
    let next = next.as_str();
    let message = message.trim_end();
    if message.ends_with(next) {
        return message.to_owned();
    }
    let sep = if message.ends_with(['.', '!', '?']) {
        " "
    } else {
        ". "
    };
    format!("{message}{sep}{next}")
}

/// The summary and next step of a queued request.
fn queued(v: &Value) -> (Vec<String>, String) {
    let mut summary = vec![format!(
        "{} {} at position {} (request {}).",
        if v["existing"] == true {
            "You were already queued for"
        } else {
            "Queued for"
        },
        v["unit"]
            .as_str()
            .map_or_else(|| s(v, "resource"), |u| format!("{}/{u}", s(v, "resource"))),
        v["position"],
        s(v, "request_id")
    )];
    if v["existing"] == true {
        summary.push(
            "It keeps its place, with no second request; a repeat with `--skip-checks` lets it \
             past the health checks, and `clerk cancel` it first to change anything else."
                .to_owned(),
        );
    }
    if let Some(line) = displaced_line(v) {
        summary.push(line);
    }
    if let Some(pid) = v["hand_to"].as_u64() {
        summary.push(format!(
            "The request is yours, not process {pid}'s: once you hold the unit, `clerk hand \
             <lease> --pid {pid}` gives it to the process."
        ));
    }
    summary.push("Exit 6 means queued, not failed: do not acquire again.".to_owned());
    (
        summary,
        format!(
            "The unit is not yours yet. {WOKEN} \
         `clerk cancel {}` drops the request.{}{}",
            s(v, "request_id"),
            unhealthy_hint(v),
            held_by_process_hint(v)
        ),
    )
}

/// What an override did, when the acquire displaced a holder: whose lease
/// ends and that the unit comes to the caller after it.
fn displaced_line(v: &Value) -> Option<String> {
    let d = v.get("displaced").filter(|d| d.is_object())?;
    if d["lease_id"].is_null() {
        return Some(
            "A lease on the same device in another project was overridden at your request: it \
             ends after its cleanup window, then the unit is offered to you."
                .to_owned(),
        );
    }
    Some(format!(
        "Lease {} of {} was overridden at your request: it ends after its cleanup window, then \
         the unit is offered to you.",
        s(d, "lease_id"),
        super::render::holder(&d["holder"])
    ))
}

/// The summary and next step of a `clerk run` left queued, or waiting
/// (`waiting`, with `--wait`): the command has not run.
fn run_queued(v: &Value) -> (Vec<String>, String) {
    let (summary, _) = queued(v);
    let next = if v["waiting"] == true {
        "`clerk run` is waiting for the unit and runs the command once it has it: let it run."
            .to_owned()
    } else {
        format!(
            "The command has not run. Repeat this `clerk run` with --wait (with \
             run_in_background: true, as it can take long): it keeps this request, waits, then \
             runs the command. `clerk cancel {}` drops the request.{}",
            s(v, "request_id"),
            unhealthy_hint(v)
        )
    };
    (summary, next)
}

/// Whether a failed health check whose message satisfies `failed` is
/// among what blocks a queued request.
fn blocked_by_check(v: &Value, failed: impl Fn(&str) -> bool) -> bool {
    v["blocked_by"]["kind"] == "unhealthy"
        && v["blocked_by"]["units"]
            .as_array()
            .is_some_and(|u| u.iter().any(|x| x["message"].as_str().is_some_and(&failed)))
}

/// Whether a process of another agent session holds a blocking unit open.
fn open_by_another_session(v: &Value) -> bool {
    v["blocked_by"]["kind"] == "unhealthy"
        && v["blocked_by"]["units"].as_array().is_some_and(|u| {
            u.iter().any(|x| {
                x["openers"]
                    .as_array()
                    .is_some_and(|o| o.iter().any(|o| o["another_session"] == true))
            })
        })
}

/// For a request a failed health check blocks: how to get past it when the
/// caller's own job is what the check sees (`--override` does not; a repeat
/// with `--skip-checks` upgrades the request in place), or, for a device
/// that is not there, who can.
fn unhealthy_hint(v: &Value) -> &'static str {
    if blocked_by_check(v, |m| m == PATH_MISSING) {
        " The device is absent (path missing), so waiting will not help: tell the user \
         (unplugged?) or fix the unit's --path with `clerk unit update`."
    } else if open_by_another_session(v) {
        " The unit is open by another agent's process (see blocked_by): it is not yours, so do \
         not `--skip-checks` past it, and `--override` does not help. Wait: it is re-checked."
    } else if blocked_by_check(v, |m| m.starts_with(OPEN_BY)) {
        " The unit is open by another process (see blocked_by): if it is yours (a bench or \
         container you started), run the same `clerk acquire` with `--skip-checks`; \
         `--override` does not help. Otherwise wait: it is re-checked."
    } else if v["blocked_by"]["kind"] == "unhealthy" {
        " The unit fails its health check (see blocked_by), which `--override` does not get \
         past: if it is your own running job that holds it, run the same `clerk acquire` with \
         `--skip-checks`; otherwise wait, it is re-checked."
    } else {
        ""
    }
}

/// For a request a process-held lease past its end blocks: it does not
/// end on its own.
fn held_by_process_hint(v: &Value) -> &'static str {
    if v["blocked_by"]["kind"] == "held" && v["blocked_by"]["past_end"] == true {
        " The unit is held by a running process past its end (see blocked_by): it stays until \
         the process exits or the lease is released. Ask the user; only on their word, \
         `--override` takes it."
    } else {
        ""
    }
}

/// A unix-ms time as local date and time plus how far away.
fn time(v: &Value) -> String {
    v.as_i64().map_or_else(
        || "?".to_owned(),
        |at| {
            let now = leclerk::clock::Clock::now_ms(&leclerk::clock::SystemClock);
            format!(
                "{} ({})",
                super::render::date_time(at),
                super::render::when(at, now)
            )
        },
    )
}

fn s(v: &Value, key: &str) -> String {
    v[key].as_str().unwrap_or("?").to_owned()
}

/// Whether a `leases --mine` answer has something an idle agent must hear
/// about: a queued request or an interruptible lease.
fn needs_wait(v: &Value) -> bool {
    v["requests"].as_array().is_some_and(|r| !r.is_empty())
        || v["leases"]
            .as_array()
            .is_some_and(|l| l.iter().any(|x| x["interruptible"] == true))
}

/// What every grant's summary says: what is held, that it was held already
/// on a repeat, a dirty unit and why, and the duplicate requests it ended.
fn granted_summary(v: &Value, lease: &str) -> Vec<String> {
    let mut summary = vec![format!(
        "You {} lease {lease} ({}/{}); read its description and usage before using it.",
        if v["already"] == true {
            "already hold"
        } else {
            "hold"
        },
        s(v, "resource"),
        s(v, "unit")
    )];
    if let Some(reason) = v["dirty"]["reason"].as_str() {
        summary.push(format!(
            "The unit is dirty ({}): check it per its usage before you rely on it.",
            dirty_explanation(reason)
        ));
    }
    if let Some(cancelled) = v["cancelled_requests"].as_array().filter(|c| !c.is_empty()) {
        let ids: Vec<&str> = cancelled.iter().filter_map(Value::as_str).collect();
        summary.push(format!(
            "Your other queued request(s) for this unit are cancelled: {}.",
            ids.join(", ")
        ));
    }
    if let Some(openers) = v["own_openers"].as_array().filter(|o| !o.is_empty()) {
        let named: Vec<String> = openers
            .iter()
            .map(|o| format!("pid {} ({})", o["pid"], s(o, "command")))
            .collect();
        summary.push(format!(
            "The unit is open by your own process: {}; it did not block you.",
            named.join(", ")
        ));
    }
    for warning in v["warnings"].as_array().into_iter().flatten() {
        if let Some(w) = warning.as_str() {
            summary.push(format!("Warning: the device is {w}."));
        }
    }
    if let Some(p) = v.get("held_by").filter(|p| p.is_object()) {
        summary.push(format!(
            "The lease is held by process pid {} ({}): it lasts while that process runs, past \
             its end, and ends when it exits.",
            p["pid"],
            s(p, "command")
        ));
    }
    summary
}

/// A lease of this length or more looks like a bench (spec §14.1).
const BENCH_LEASE_MS: u64 = 2 * 60 * 60 * 1000;

/// The hint that a grant may belong to a bench that outlives the session:
/// the agent's own opener first, else the generic one for a long or
/// interruptible lease. Never for a process-held lease.
fn hand_hint(v: &Value, lease: &str) -> Option<String> {
    if v.get("held_by").is_some_and(Value::is_object) || v["holder"]["kind"] == "cli_process" {
        return None;
    }
    if let Some(opener) = v["own_openers"].as_array().and_then(|o| o.first()) {
        let pid = &opener["pid"];
        return Some(format!(
            "Your process pid {pid} ({}) has it open; if that is a bench that outlives this \
             session, `clerk hand {lease} --pid {pid}`.",
            s(opener, "command")
        ));
    }
    let long = v["duration_ms"]
        .as_u64()
        .is_some_and(|d| d >= BENCH_LEASE_MS);
    (long || v["interruptible"] == true).then(|| {
        format!(
            "If a bench or container uses it past this session, `clerk hand {lease} --pid \
             <pid>` (a container's pid: `docker inspect -f '{{{{.State.Pid}}}}' <name>`)."
        )
    })
}

/// The note of a grant: its summary, and a wait only when the lease can be
/// asked to yield.
fn granted(v: &Value, lease: &str) -> (Vec<String>, String) {
    let summary = granted_summary(v, lease);
    if v.get("held_by").is_some_and(Value::is_object) {
        return (summary, held_by_process_next(lease));
    }
    let wait = if v["interruptible"] == true {
        format!(" {WOKEN}")
    } else {
        String::new()
    };
    let hand = hand_hint(v, lease).map_or_else(String::new, |h| format!(" {h}"));
    (
        summary,
        format!(
            "Use the unit, then `clerk release {lease}` when you are done (`clerk extend \
             {lease} --for <d>` for more time).{wait}{hand}"
        ),
    )
}

/// The next step for a lease a process holds: nothing to wait for.
fn held_by_process_next(lease: &str) -> String {
    format!(
        "Nothing to wait for: the clerk tells you if its end passes while someone waits for the \
         unit. `clerk release {lease}` once the bench is done (`clerk extend {lease} --for <d>` \
         to move its end)."
    )
}

/// The summary and next step of `clerk hand`.
fn handed(v: &Value, lease: &str) -> (Vec<String>, String) {
    let mut summary = vec![format!(
        "Lease {lease} is held by process pid {} now: it lasts while that process runs, past \
         its end, and ends when it exits (the unit dirty, unless it was released first).",
        v["holder"]["pid"]
    )];
    if v["interruptible_turned_off"] == true {
        summary.push(
            "It is no longer interruptible: a process cannot answer a yield request.".to_owned(),
        );
    }
    (summary, held_by_process_next(lease))
}

/// What each lease needs from its holder now, soonest first: cleanups by
/// their deadlines, then offers, then leases near or past their end.
fn lease_actions(v: &Value) -> Vec<String> {
    let leases = v["leases"].as_array().map_or(&[][..], Vec::as_slice);
    let mut cleaning: Vec<&Value> = leases.iter().filter(|l| l["state"] == "cleaning").collect();
    cleaning.sort_by_key(|l| l["cleanup_deadline"].as_i64());
    let mut offered: Vec<&Value> = leases.iter().filter(|l| l["state"] == "offered").collect();
    offered.sort_by_key(|l| l["claim_deadline"].as_i64());
    let mut ending: Vec<&Value> = leases
        .iter()
        .filter(|l| l["expiring"] == true || l["overdue"] == true)
        .collect();
    ending.sort_by_key(|l| l["ends_at"].as_i64());
    let cleaning = cleaning.into_iter().map(|l| {
        let id = s(l, "lease_id");
        format!(
            "`clerk confirm {id} clean` by {}, or the unit is marked dirty (`clerk extend {id} \
             --cleanup` asks for the one extension).",
            time(&l["cleanup_deadline"])
        )
    });
    let offered = offered.into_iter().map(|l| {
        format!(
            "`clerk claim {}` by {}, or it goes to the next in line.",
            s(l, "lease_id"),
            time(&l["claim_deadline"])
        )
    });
    let ending = ending.into_iter().map(|l| {
        let id = s(l, "lease_id");
        if l["overdue"] == true {
            format!(
                "Lease {id} is past its end and stays yours until someone asks for the unit; \
                 `clerk release {id}` when you are done."
            )
        } else {
            format!(
                "Lease {id} ends {}: if someone is waiting for the unit and you need more time, \
                 `clerk extend {id} --for <d>`; otherwise `clerk release {id}` when you are \
                 done.",
                time(&l["ends_at"])
            )
        }
    });
    cleaning.chain(offered).chain(ending).collect()
}

/// `base`, after what each lease of `v` needs now.
fn after_lease_actions(v: &Value, base: String) -> String {
    let mut parts = lease_actions(v);
    parts.push(base);
    parts.join(" ")
}

/// The note of `leases --mine`: the counts, then what each lease needs now.
fn leases(v: &Value) -> (Vec<String>, String) {
    (
        vec![format!(
            "{} lease(s), {} queued request(s); {}.",
            v["leases"].as_array().map_or(0, Vec::len),
            v["requests"].as_array().map_or(0, Vec::len),
            if v["armed"] == true {
                "the clerk is watching for you"
            } else {
                "the clerk starts watching when this turn ends"
            }
        )],
        after_lease_actions(
            v,
            if needs_wait(v) {
                WOKEN.to_owned()
            } else {
                "No wait is needed for plain leases; release them when you are done.".to_owned()
            },
        ),
    )
}

/// The next step after a `resource` or `unit` subcommand.
fn inventory_next(command: &str, v: &Value) -> String {
    match command {
        "resource create" => format!(
            "The resource has no units yet, so it cannot be acquired: add one with `clerk unit \
             add {} <unit> --path <p>` (a device), `--host <h> --port <n>` (a service) or \
             `--key <k>` (generic); `clerk types` lists the settings.",
            v["resource"]["id"].as_str().unwrap_or("<resource>")
        ),
        "resource delete" | "unit remove" => {
            "It is gone: remove its ids from your notes (the project's docs or your memory)."
                .to_owned()
        }
        "unit retire" => retired_next(v),
        _ => "Record the resource and unit ids in the project's docs or your memory; \
              `clerk acquire <resource> --for <d> --purpose <text>` before using one."
            .to_owned(),
    }
}

/// The next step after `unit retire`: the unit went now, or goes after its
/// lease.
fn retired_next(v: &Value) -> String {
    let id = format!(
        "{}/{}",
        s(&v["retired"], "resource"),
        s(&v["retired"], "unit")
    );
    if v["retired"]["removed"] == false {
        format!(
            "Unit {id} is in use, so it goes after its lease ends and is never granted again; \
             remove its id from your notes once it is gone."
        )
    } else {
        format!("Unit {id} was removed now: remove its id from your notes.")
    }
}

/// `1 unit`, `2 units`.
fn count(n: usize, noun: &str) -> String {
    format!("{n} {noun}{}", if n == 1 { "" } else { "s" })
}

/// What to do when nothing is registered.
const REGISTER: &str = "Register one with `clerk resource create <id> --type \
                        device|service|generic` (see `clerk types`), then `clerk unit add`.";

/// The note of `status`: counts of resources, units and queued requests.
fn status(v: &Value) -> (Vec<String>, String) {
    let resources = v["resources"].as_array().map_or(&[][..], Vec::as_slice);
    if resources.is_empty() {
        return (
            vec!["No resources registered.".to_owned()],
            REGISTER.to_owned(),
        );
    }
    let units: Vec<&Value> = resources
        .iter()
        .flat_map(|r| r["units"].as_array().into_iter().flatten())
        .collect();
    let free = units
        .iter()
        .filter(|u| u["occupancy"]["kind"] == "free")
        .count();
    let queued: usize = resources
        .iter()
        .map(|r| r["queue"].as_array().map_or(0, Vec::len))
        .sum();
    (
        vec![format!(
            "{}, {}: {free} free, {} held, {} queued.",
            count(resources.len(), "resource"),
            count(units.len(), "unit"),
            units.len() - free,
            count(queued, "request"),
        )],
        "Take a free unit with `clerk acquire <resource> --for <d> --purpose <text>`; `clerk \
         leases --mine` shows where you stand."
            .to_owned(),
    )
}

/// The summary and next step of a list result (`resources`, `queue`), shown
/// after its blocks in Markdown. `None` for commands whose lists end no
/// further.
#[must_use]
pub fn note_list(command: &str, items: &[Value]) -> Option<(Vec<String>, String)> {
    match command {
        "resources" | "resource list" if items.is_empty() => Some((
            vec!["No resources registered.".to_owned()],
            REGISTER.to_owned(),
        )),
        "resources" | "resource list" => Some((
            vec![format!("{} registered.", count(items.len(), "resource"))],
            "Read a resource's units and usage with `clerk resource show <id>`; take a unit \
             with `clerk acquire <id> --for <d> --purpose <text>`."
                .to_owned(),
        )),
        "history" => {
            let shown: usize = items
                .iter()
                .map(|u| u["leases"].as_array().map_or(0, Vec::len))
                .sum();
            Some((
                vec![format!(
                    "{} across {}, newest first; a unit's note says the state its last holder \
                     left it in.",
                    count(shown, "lease"),
                    count(items.len(), "unit")
                )],
                "`clerk acquire <resource> --for <d> --purpose <text>` takes a unit; \
                 `--limit <n>` shows more of the past."
                    .to_owned(),
            ))
        }
        "queue" => {
            let summary: Vec<String> = items
                .iter()
                .map(|r| {
                    format!(
                        "{} queued for {}.",
                        count(r["queue"].as_array().map_or(0, Vec::len), "request"),
                        s(r, "resource")
                    )
                })
                .collect();
            let resource = items
                .first()
                .map_or_else(|| "<resource>".to_owned(), |r| s(r, "resource"));
            let any = items
                .iter()
                .any(|r| r["queue"].as_array().is_some_and(|q| !q.is_empty()));
            let next = if any {
                "Requests are served in this order. `clerk cancel <request id>` withdraws your \
                 own; `clerk leases --mine` shows where you stand."
                    .to_owned()
            } else {
                format!(
                    "Nobody waits: `clerk acquire {resource} --for <d> --purpose <text>` asks \
                     for a unit."
                )
            };
            Some((summary, next))
        }
        _ => None,
    }
}

/// The summary lines and next step for `command`'s result `v`.
pub fn note(command: &str, v: &Value) -> (Vec<String>, String) {
    let lease = s(v, "lease_id");
    match command {
        "acquire" | "claim" | "attach" if v["outcome"] == "queued" => queued(v),
        "run" if v["outcome"] == "queued" => run_queued(v),
        "run" => (
            granted_summary(v, &lease),
            "`clerk run` is running your command now and gives the lease back when it exits; \
             its last line reports the command's status (`- child_exit: N`)."
                .to_owned(),
        ),
        "acquire" | "claim" | "attach" | "reclaim" => granted(v, &lease),
        "hand" => handed(v, &lease),
        "release" if v["state"] == "cleaning" => (
            vec![format!("Lease {lease} is in its cleanup window.")],
            format!("Clean the unit up, then `clerk confirm {lease} clean`."),
        ),
        "confirm" if v["already"] == true => (
            vec![format!(
                "Lease {lease} had already ended with its cleanup confirmed; nothing changed."
            )],
            "Nothing more for this lease.".to_owned(),
        ),
        "release" | "confirm" if v["state"] == "ended" => (
            vec![format!(
                "Lease {lease} has ended with its cleanup confirmed; the unit is free for others."
            )],
            "Nothing more for this lease (no `clerk confirm` needed).".to_owned(),
        ),
        "confirm" => (
            vec![format!("Lease {lease} is {}.", s(v, "state"))],
            format!("Your unit comes back when the borrower is done. {WOKEN}"),
        ),
        "extend" if v["state"] == "cleaning" => (
            vec![format!(
                "The cleanup window of lease {lease} now ends {}; that was its one extension.",
                time(&v["cleanup_deadline"])
            )],
            format!("Clean the unit up, then `clerk confirm {lease} clean`."),
        ),
        "extend" => (
            vec![format!("Lease {lease} now ends {}.", time(&v["ends_at"]))],
            format!(
                "`clerk release {lease}` when you are done. No need to extend again unless the \
                 clerk tells you someone is waiting."
            ),
        ),
        "interruptible" => (
            vec![format!(
                "Lease {lease} is {}interruptible.",
                if v["interruptible"] == true {
                    ""
                } else {
                    "not "
                }
            )],
            WOKEN.to_owned(),
        ),
        "yield" => (
            vec![format!("You refused to yield lease {lease}.")],
            format!("`clerk release {lease}` when you are done."),
        ),
        "cancel" => (
            vec![format!(
                "Request {} is withdrawn.",
                v["request_id"]
                    .as_str()
                    .or(v["cancelled"].as_str())
                    .unwrap_or("?")
            )],
            "Nothing more for this request.".to_owned(),
        ),
        "types" => (
            vec!["The types are device, service and generic.".to_owned()],
            "Register with `clerk resource create <id> --type <type>`, then `clerk unit add` \
             with settings of that type."
                .to_owned(),
        ),
        c if c.starts_with("resource") || c.starts_with("unit") => {
            (Vec::new(), inventory_next(c, v))
        }
        "status" => status(v),
        "leases" => leases(v),
        "daemon" if v["running"] == false => (
            vec!["The clerk daemon is stopped.".to_owned()],
            "Nothing: the daemon stays stopped until the next clerk command.".to_owned(),
        ),
        _ => (Vec::new(), WHERE_YOU_STAND.to_owned()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn error_message_ends_with_the_next_step_once() {
        let m = error_message("not_found", "no such lease");
        assert!(m.ends_with("to see where you stand."), "{m}");
        assert_eq!(error_message("not_found", &m), m);
    }

    #[test]
    fn an_ended_release_says_cleanup_is_confirmed_and_nothing_is_left_to_do() {
        let mut v = json!({"lease_id": "L1", "state": "ended", "cleanup_deadline": 5});
        annotate("release", &mut v);
        assert!(
            v["summary"][0]
                .as_str()
                .unwrap()
                .contains("cleanup confirmed"),
            "{v}"
        );
        assert!(
            v["next"].as_str().unwrap().contains("no `clerk confirm`"),
            "{v}"
        );
    }

    /// Research finding 4: summaries show times, not epoch milliseconds.
    #[test]
    fn an_extend_summary_shows_a_date_and_time() {
        let mut v = json!({"lease_id": "L1", "ends_at": 1_800_000_000_000_i64});
        annotate("extend", &mut v);
        let line = v["summary"][0].as_str().unwrap();
        assert!(!line.contains("1800000000000"), "{line}");
        assert!(line.contains(':') && line.contains('('), "{line}");
    }

    /// Research finding 6: each error's next step fits the error.
    #[test]
    fn validation_errors_say_to_fix_the_command() {
        for code in [
            "description_too_long",
            "description_multiline",
            "usage_too_long",
            "unknown_placeholder",
            "too_many_tags",
            "conflicting_tag_edit",
            "settings_type_mismatch",
            "settings_empty_field",
            "settings_zero_port",
            "health_empty",
            "health_blank_command",
            "health_check_not_allowed",
            "extend_not_later",
        ] {
            assert!(after_error(code).starts_with("Fix the command"), "{code}");
        }
    }

    mod cli_errors {
        use super::*;

        #[test]
        fn a_description_too_long_says_the_limit_and_to_put_state_in_a_note() {
            let next = after_error("description_too_long");
            assert!(next.contains("200 characters"), "{next}");
            assert!(
                next.contains("put the board's state in a note (`--note`)"),
                "{next}"
            );
            assert!(!next.contains("leases --mine"), "{next}");
        }

        #[test]
        fn other_validation_errors_say_their_limit() {
            assert!(after_error("note_too_long").contains("500 characters"));
            assert!(after_error("usage_too_long").contains("4096 bytes"));
            assert!(after_error("too_many_tags").contains("16 tags"));
            assert!(after_error("invalid_tag").contains("1-32"));
        }

        #[test]
        fn a_usage_error_says_to_fix_the_command_without_the_lease_list() {
            let next = after_error("usage_error");
            assert!(next.starts_with("Fix the command"), "{next}");
            assert!(!next.contains("leases --mine"), "{next}");
        }

        #[test]
        fn state_errors_say_where_you_stand() {
            for code in [
                "not_found",
                "bad_state",
                "not_holder",
                "not_yours",
                "already_held",
            ] {
                let next = after_error(code);
                assert!(next.contains("clerk leases --mine"), "{code}: {next}");
            }
        }

        #[test]
        fn no_other_error_sends_the_agent_to_the_lease_list() {
            for code in [
                "usage_error",
                "invalid_id",
                "description_too_long",
                "device_absent",
                "override_required",
                "daemon_unavailable",
                "already_exists",
                "something_new",
            ] {
                let next = after_error(code);
                assert!(!next.contains("leases --mine"), "{code}: {next}");
            }
        }
    }

    #[test]
    fn duplicate_and_override_errors_get_their_own_next_step() {
        assert!(after_error("duplicate_in_scope").contains("existing"));
        assert!(after_error("ambiguous_duplicate").contains("ask the user"));
        assert!(after_error("ambiguous_path").contains("/dev/serial/by-path/"));
        assert!(after_error("override_required").contains("--override"));
        assert!(after_error("extend_refused").contains("release"));
        assert!(after_error("device_absent").contains("tell the user"));
    }

    #[test]
    fn a_bad_pid_says_to_give_the_benchs_pid() {
        let next = after_error("invalid_pid");
        assert!(next.starts_with("Fix the command"), "{next}");
        assert!(next.contains("docker inspect"), "{next}");
    }

    #[test]
    fn a_request_behind_a_process_past_its_end_says_to_ask_the_user() {
        let mut v = json!({"outcome": "queued", "request_id": "R1", "resource": "r",
                           "position": 1,
                           "blocked_by": {"kind": "held", "unit": "u", "past_end": true,
                                          "holder": {"kind": "cli_process", "pid": 7}}});
        annotate("acquire", &mut v);
        let next = v["next"].as_str().unwrap();
        assert!(
            next.contains("held by a running process past its end"),
            "{next}"
        );
        assert!(next.contains("Ask the user"), "{next}");
    }

    #[test]
    fn a_request_behind_a_plain_holder_has_no_process_hint() {
        let mut v = json!({"outcome": "queued", "request_id": "R1", "resource": "r",
                           "position": 1,
                           "blocked_by": {"kind": "held", "unit": "u",
                                          "holder": {"kind": "cli_process", "pid": 7}}});
        annotate("acquire", &mut v);
        assert!(!v["next"].as_str().unwrap().contains("past its end"), "{v}");
    }

    #[test]
    fn a_plain_grant_asks_for_no_wait() {
        let mut v = json!({"outcome": "granted", "lease_id": "L1", "resource": "r", "unit": "u",
                           "interruptible": false});
        annotate("acquire", &mut v);
        assert!(!v["next"].as_str().unwrap().contains("clerk wait"), "{v}");
    }

    #[test]
    fn an_interruptible_grant_says_the_clerk_wakes_the_agent() {
        let mut v = json!({"outcome": "granted", "lease_id": "L1", "resource": "r", "unit": "u",
                           "interruptible": true});
        annotate("acquire", &mut v);
        let next = v["next"].as_str().unwrap();
        assert!(next.contains("wakes you"), "{v}");
        assert!(!next.contains("run_in_background"), "{v}");
    }

    #[test]
    fn a_queued_acquire_says_to_carry_on_and_asks_for_no_wait() {
        let mut v = json!({"outcome": "queued", "request_id": "R1", "resource": "r"});
        annotate("acquire", &mut v);
        let next = v["next"].as_str().unwrap();
        assert!(next.contains("carry on or end your turn"), "{v}");
        assert!(!next.contains("clerk wait"), "{v}");
    }

    fn grant_next(extra: &Value) -> String {
        let mut v = json!({"outcome": "granted", "lease_id": "L1", "resource": "r", "unit": "u",
                           "interruptible": false, "duration_ms": 600_000});
        for (k, x) in extra.as_object().unwrap() {
            v[k] = x.clone();
        }
        annotate("acquire", &mut v);
        v["next"].as_str().unwrap().to_owned()
    }

    #[test]
    fn a_grant_of_two_hours_has_the_generic_hand_hint() {
        let next = grant_next(&json!({"duration_ms": 7_200_000}));
        assert!(next.contains("`clerk hand L1 --pid <pid>`"), "{next}");
        assert!(
            next.contains("docker inspect -f '{{.State.Pid}}' <name>"),
            "{next}"
        );
    }

    #[test]
    fn a_grant_just_under_two_hours_has_no_hand_hint() {
        assert!(!grant_next(&json!({"duration_ms": 7_199_999})).contains("clerk hand"));
    }

    #[test]
    fn an_interruptible_grant_has_the_generic_hand_hint() {
        assert!(
            grant_next(&json!({"interruptible": true})).contains("`clerk hand L1 --pid <pid>`")
        );
    }

    #[test]
    fn a_grant_with_an_own_opener_names_its_pid_and_command_only() {
        let next = grant_next(&json!({
            "duration_ms": 7_200_000,
            "own_openers": [{"pid": 42, "command": "minicom", "own": true},
                            {"pid": 43, "command": "cat", "own": true}]}));
        assert!(
            next.contains("Your process pid 42 (minicom) has it open"),
            "{next}"
        );
        assert!(next.contains("`clerk hand L1 --pid 42`"), "{next}");
        assert!(!next.contains("docker inspect"), "{next}");
        assert_eq!(next.matches("clerk hand").count(), 1, "{next}");
    }

    #[test]
    fn a_process_held_grant_has_no_hand_hint() {
        let next = grant_next(&json!({"duration_ms": 7_200_000, "interruptible": true,
                                     "held_by": {"pid": 7, "command": "bench"}}));
        assert!(!next.contains("clerk hand L1"), "{next}");
    }

    #[test]
    fn a_claimed_lease_of_a_process_holder_has_no_hand_hint() {
        let next = grant_next(&json!({"duration_ms": 7_200_000,
                                     "holder": {"kind": "cli_process", "pid": 7}}));
        assert!(!next.contains("clerk hand"), "{next}");
    }

    #[test]
    fn a_grant_of_an_abandoned_unit_says_so() {
        let mut v = json!({"outcome": "granted", "lease_id": "L1", "resource": "r", "unit": "u",
                           "dirty": {"reason": "abandoned"}});
        annotate("acquire", &mut v);
        assert!(v["summary"].to_string().contains("abandoned"), "{v}");
    }

    /// `leases --mine` answer holding `leases`, no requests, no wait armed.
    fn mine(leases: &Value) -> Value {
        json!({"leases": leases, "requests": [], "armed": false})
    }

    #[test]
    fn leases_next_starts_with_the_soonest_cleanup_then_offers_then_expiries() {
        let (_, next) = note(
            "leases",
            &mine(&json!([
                {"lease_id": "L1", "state": "held", "expiring": true,
                 "ends_at": 1_800_000_000_000_i64},
                {"lease_id": "L2", "state": "offered", "claim_deadline": 1_800_000_000_000_i64},
                {"lease_id": "L3", "state": "cleaning", "cleanup_deadline": 1_800_000_500_000_i64},
                {"lease_id": "L4", "state": "cleaning", "cleanup_deadline": 1_800_000_000_000_i64},
            ])),
        );
        assert!(next.starts_with("`clerk confirm L4 clean` by "), "{next}");
        let at = |s: &str| next.find(s).unwrap_or_else(|| panic!("{s}: {next}"));
        assert!(
            at("`clerk confirm L3 clean`") < at("`clerk claim L2`"),
            "{next}"
        );
        assert!(
            at("`clerk claim L2`") < at("`clerk extend L1 --for <d>`"),
            "{next}"
        );
    }

    #[test]
    fn leases_next_says_an_overdue_lease_stays_until_someone_asks() {
        let (_, next) = note(
            "leases",
            &mine(&json!([{"lease_id": "L1", "state": "held", "overdue": true,
                          "ends_at": 1_i64}])),
        );
        assert!(next.contains("past its end"), "{next}");
        assert!(next.contains("until someone"), "{next}");
        assert!(!next.contains("clerk extend"), "{next}");
        assert!(next.contains("`clerk release L1`"), "{next}");
    }

    #[test]
    fn leases_next_extends_an_expiring_lease_only_if_someone_is_waiting() {
        let (_, next) = note(
            "leases",
            &mine(
                &json!([{"lease_id": "L1", "state": "held", "expiring": true,
                          "ends_at": 1_800_000_000_000_i64}]),
            ),
        );
        assert!(
            next.contains("if someone is waiting for the unit"),
            "{next}"
        );
        assert!(next.contains("`clerk extend L1 --for <d>`"), "{next}");
    }

    #[test]
    fn leases_next_has_no_action_for_a_plain_held_lease() {
        let (_, next) = note(
            "leases",
            &mine(&json!([{"lease_id": "L1", "state": "held", "ends_at": 1_i64}])),
        );
        assert!(next.starts_with("No wait is needed"), "{next}");
    }

    #[test]
    fn a_repeated_confirm_says_nothing_changed() {
        let mut v = json!({"lease_id": "L1", "state": "ended", "already": true});
        annotate("confirm", &mut v);
        assert!(v["summary"].to_string().contains("already"), "{v}");
    }

    #[test]
    fn a_repeated_claim_says_it_was_already_held() {
        let mut v = json!({"lease_id": "L1", "resource": "r", "unit": "u", "state": "held",
                           "already": true});
        annotate("claim", &mut v);
        assert!(v["summary"].to_string().contains("already"), "{v}");
    }

    #[test]
    fn a_grant_says_which_duplicates_it_cancelled() {
        let mut v = json!({"outcome": "granted", "lease_id": "L1", "resource": "r", "unit": "u",
                           "cancelled_requests": ["R1"]});
        annotate("acquire", &mut v);
        assert!(v["summary"].to_string().contains("R1"), "{v}");
    }

    #[test]
    fn a_cleanup_extension_names_the_new_deadline_and_the_confirm() {
        let mut v = json!({"lease_id": "L1", "state": "cleaning",
                           "cleanup_deadline": 1_800_000_000_000_i64});
        annotate("extend", &mut v);
        assert!(v["summary"].to_string().contains("cleanup"), "{v}");
        assert!(
            v["next"]
                .as_str()
                .unwrap()
                .contains("`clerk confirm L1 clean`"),
            "{v}"
        );
    }

    #[test]
    fn annotate_leaves_lists_alone() {
        let mut v = json!([1, 2]);
        annotate("resources", &mut v);
        assert_eq!(v, json!([1, 2]));
    }

    #[test]
    fn leases_says_whether_the_clerk_is_watching() {
        let (summary, _) = note(
            "leases",
            &json!({"leases": [], "requests": [], "armed": true}),
        );
        assert!(
            summary[0].contains("the clerk is watching for you"),
            "{summary:?}"
        );
        let (summary, _) = note("leases", &mine(&json!([])));
        assert!(
            summary[0].contains("the clerk starts watching when this turn ends"),
            "{summary:?}"
        );
        assert!(!summary[0].contains("armed"), "{summary:?}");
    }

    #[test]
    fn resource_create_says_to_add_units() {
        let (_, next) = note("resource create", &json!({"resource": {"id": "boards"}}));
        assert!(next.contains("clerk unit add boards"), "{next}");
        assert!(!next.contains("clerk acquire"), "{next}");
    }

    #[test]
    fn deleting_or_removing_says_to_drop_the_ids_from_notes() {
        for (command, v) in [
            (
                "resource delete",
                json!({"deleted": {"resource": "boards"}}),
            ),
            (
                "unit remove",
                json!({"removed": {"resource": "boards", "unit": "b1"}}),
            ),
        ] {
            let (_, next) = note(command, &v);
            assert!(next.contains("notes"), "{command}: {next}");
            assert!(!next.contains("clerk acquire"), "{command}: {next}");
        }
    }

    #[test]
    fn retiring_says_whether_the_unit_went_now_or_after_the_lease() {
        let retired = |removed: bool| json!({"retired": {"resource": "boards", "unit": "b1", "removed": removed}});
        let (_, now) = note("unit retire", &retired(true));
        assert!(now.contains("removed now"), "{now}");
        let (_, later) = note("unit retire", &retired(false));
        assert!(later.contains("after its lease"), "{later}");
    }

    #[test]
    fn an_empty_resource_list_says_none_are_registered() {
        let (summary, next) = note_list("resources", &[]).unwrap();
        assert_eq!(summary, ["No resources registered."]);
        assert!(next.contains("clerk resource create"), "{next}");
    }

    #[test]
    fn a_resource_list_is_counted() {
        let items = [json!({"id": "a"}), json!({"id": "b"})];
        let (summary, _) = note_list("resources", &items).unwrap();
        assert_eq!(summary, ["2 resources registered."]);
    }

    #[test]
    fn status_counts_resources_units_and_the_queue() {
        let v = json!({"resources": [
            {"id": "a", "units": [{"occupancy": {"kind": "free"}},
                                  {"occupancy": {"kind": "held"}}],
             "queue": [{"request_id": "r1"}]},
        ]});
        let (summary, _) = note("status", &v);
        assert_eq!(
            summary,
            ["1 resource, 2 units: 1 free, 1 held, 1 request queued."]
        );
    }

    #[test]
    fn an_empty_status_says_none_are_registered() {
        let (summary, next) = note("status", &json!({"resources": []}));
        assert_eq!(summary, ["No resources registered."]);
        assert!(next.contains("clerk resource create"), "{next}");
    }

    #[test]
    fn a_queue_is_counted_and_next_says_how_to_ask() {
        let items = [json!({"resource": "board", "queue": []})];
        let (summary, next) = note_list("queue", &items).unwrap();
        assert_eq!(summary, ["0 requests queued for board."]);
        assert!(next.contains("clerk acquire board"), "{next}");
    }

    #[test]
    fn annotate_drops_the_end_times_of_an_ended_lease() {
        let mut v = json!({"lease_id": "L1", "state": "ended", "ends_at": 5,
                           "cleanup_deadline": 6});
        annotate("release", &mut v);
        assert!(
            v.get("ends_at").is_none() && v.get("cleanup_deadline").is_none(),
            "{v}"
        );
    }

    #[test]
    fn annotate_keeps_the_end_of_a_live_lease() {
        let mut v = json!({"lease_id": "L1", "state": "held", "ends_at": 5});
        annotate("extend", &mut v);
        assert_eq!(v["ends_at"], 5);
    }
}
