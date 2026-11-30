//! Results for agent sessions as labelled Markdown, rendered from the same
//! JSON scripts get: every non-empty field present and labelled, without
//! quotes, braces, escapes or nulls; times as local date and time plus how
//! far away; a fixed heading and field order for grants, queued requests,
//! leases and notices; and the next step last (`Next: …`).

use std::fmt::Write;

use serde_json::{Map, Value};

/// Render `value`, the JSON result of agent command `command`, at `now_ms`.
/// An object ends with `Next: …` (its own `next`, or the one
/// [`super::next::note`] gives); a list is one block per item.
#[must_use]
pub fn render(command: &str, value: &Value, now_ms: i64) -> String {
    match value {
        Value::Array(items) => {
            let mut parts: Vec<String> = items
                .iter()
                .enumerate()
                .map(|(i, item)| {
                    let title = title(item).unwrap_or_else(|| format!("item {}", i + 1));
                    format!("## {title}\n{}", body(item, now_ms, &[]))
                })
                .collect();
            if let Some((summary, next)) = super::next::note_list(command, items) {
                parts.push(summary.join("\n"));
                parts.push(format!("Next: {next}"));
            }
            parts.join("\n\n")
        }
        Value::Object(m) => {
            let (summary, next) = match (m.get("summary"), m.get("next")) {
                (Some(Value::Array(s)), Some(Value::String(n))) => (
                    s.iter()
                        .filter_map(Value::as_str)
                        .map(str::to_owned)
                        .collect(),
                    n.clone(),
                ),
                _ => super::next::note(command, value),
            };
            let mut shown = value.clone();
            super::next::hide_ended_times(&mut shown);
            if command == "leases" {
                // Said in the summary ("the clerk is watching for you").
                if let Some(m) = shown.as_object_mut() {
                    m.remove("armed");
                    m.remove("watched");
                }
            }
            let mut out = block(&shown, now_ms);
            let summary: Vec<String> = summary.into_iter().filter(|l| !l.is_empty()).collect();
            if !summary.is_empty() {
                out.push_str("\n\n");
                out.push_str(&summary.join("\n"));
            }
            out.push_str("\n\nNext: ");
            out.push_str(&next);
            out.trim_start_matches('\n').to_owned()
        }
        other => scalar("", other, now_ms),
    }
}

/// One object as a block: its heading (for a hand-tuned layout) and its
/// fields, without summary or next step.
#[must_use]
pub fn block(value: &Value, now_ms: i64) -> String {
    let Value::Object(m) = value else {
        return scalar("", value, now_ms);
    };
    let (heading, used) = heading(m);
    let mut skip: Vec<&str> = vec!["summary", "next"];
    skip.extend(used);
    if heading.is_some() {
        // Fields that only restate the heading or a default.
        skip.extend(restated(m));
    }
    let mut out = String::new();
    if let Some(h) = heading {
        out.push_str(&h);
        out.push('\n');
    }
    out.push_str(&body(value, now_ms, &skip));
    out
}

/// A `clerk wait` result (a batch: `notices`, `claimed`; or a `--follow`
/// line: `notice`, `claimed`), with its `summary` and `next`: the notice
/// blocks, the claimed leases, the summary, then `Next:`.
#[must_use]
pub fn wait(value: &Value, now_ms: i64) -> String {
    let as_list = |k: &str| match value.get(k) {
        Some(Value::Array(a)) => a.clone(),
        Some(v) if !v.is_null() => vec![v.clone()],
        _ => Vec::new(),
    };
    let mut parts: Vec<String> = Vec::new();
    let claimed = as_list("claimed");
    for n in as_list("notices").into_iter().chain(as_list("notice")) {
        if !spent_offer(&n, &claimed) {
            parts.push(block(&n, now_ms));
        }
    }
    for l in &claimed {
        parts.push(claimed_block(l, now_ms));
    }
    let summary: Vec<&str> = value["summary"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .filter(|l| !l.is_empty())
        .collect();
    if !summary.is_empty() {
        parts.push(summary.join("\n"));
    }
    if let Some(next) = value["next"].as_str() {
        parts.push(format!("Next: {next}"));
    }
    parts.join("\n\n")
}

/// Whether `notice` is an offer of one of the `claimed` leases: the claimed
/// lease says everything the offer did.
#[must_use]
pub fn spent_offer(notice: &Value, claimed: &[Value]) -> bool {
    notice["kind"] == "offered"
        && notice["lease_id"]
            .as_str()
            .is_some_and(|id| claimed.iter().any(|l| l["lease_id"].as_str() == Some(id)))
}

/// A lease a wait claimed: headed `## Claimed: lease <id>`, then its fields.
fn claimed_block(lease: &Value, now_ms: i64) -> String {
    let text = block(lease, now_ms);
    let Some(id) = lease["lease_id"].as_str() else {
        return text;
    };
    match text.split_once('\n') {
        Some((first, rest)) if first.starts_with("## Lease ") => {
            format!("## Claimed: lease {id}\n{rest}")
        }
        _ => format!("## Claimed: lease {id}\n{text}"),
    }
}

/// A `clerk wait --follow` event: the notice's heading and action, its
/// lease or request, deadline and the claimed lease on one line each, then
/// `Next:`. Short, since Monitor cuts long events.
#[must_use]
pub fn follow(value: &Value, now_ms: i64) -> String {
    let n = &value["notice"];
    let s = |v: &Value, k: &str| v.get(k).and_then(Value::as_str).map(str::to_owned);
    let mut lines = vec![format!(
        "## Notice: {}",
        s(n, "kind").unwrap_or_else(|| "notice".to_owned())
    )];
    if let Some(a) = s(n, "action") {
        lines.push(a);
    }
    if let Some(r) = s(n, "resource") {
        let at = s(n, "unit").map_or(r.clone(), |u| format!("{r}/{u}"));
        lines.push(format!("- unit: {at}"));
    }
    for (k, label) in [
        ("lease_id", "lease"),
        ("request_id", "request"),
        ("other_purpose", "other"),
    ] {
        if let Some(v) = s(n, k) {
            lines.push(format!("- {label}: {v}"));
        }
    }
    if let Some(p) = n.get("position").filter(|p| !p.is_null()) {
        lines.push(format!("- position: {p}"));
    }
    if let Some(d) = n.get("deadline").filter(|d| !d.is_null()) {
        lines.push(format!("- deadline: {}", scalar("deadline", d, now_ms)));
    }
    let c = &value["claimed"];
    if let Some(id) = s(c, "lease_id") {
        let ends = c
            .get("ends_at")
            .filter(|e| !e.is_null())
            .map(|e| format!(", until {}", scalar("ends_at", e, now_ms)))
            .unwrap_or_default();
        lines.push(format!("- claimed: {id}{ends}"));
    }
    if let Some(next) = s(value, "next") {
        lines.push(format!("Next: {next}"));
    }
    lines.join("\n")
}

/// An error, for an agent: heading, message (ending with the next step),
/// then its details as labelled fields.
#[must_use]
pub fn error(code: &str, message: &str, details: Option<&Value>, now_ms: i64) -> String {
    let mut out = format!("## Error: {code}\n{message}");
    if let Some(d) = details.filter(|d| !is_empty(d)) {
        let fields = match d {
            Value::Object(_) => body(d, now_ms, &[]),
            other => format!("- details: {}", scalar("", other, now_ms)),
        };
        out.push_str("\n\n");
        out.push_str(&fields);
    }
    out
}

/// The heading of a hand-tuned layout and the fields it already shows.
fn heading(m: &Map<String, Value>) -> (Option<String>, Vec<&'static str>) {
    let s = |k: &str| m.get(k).and_then(Value::as_str);
    let at = |r: Option<&str>, u: Option<&str>| match (r, u) {
        (Some(r), Some(u)) => format!("{r}/{u}"),
        (Some(r), None) => r.to_owned(),
        _ => "?".to_owned(),
    };
    match (
        s("outcome"),
        s("kind"),
        s("action"),
        s("lease_id"),
        s("state"),
    ) {
        (Some("granted"), ..) => (
            Some(format!("## Granted: {}", at(s("resource"), s("unit")))),
            vec!["outcome"],
        ),
        (Some("queued"), ..) => {
            let mut h = match s("resource") {
                Some(_) => format!("## Queued: {}", at(s("resource"), s("unit"))),
                None => format!("## Queued: request {}", s("request_id").unwrap_or("?")),
            };
            if let Some(d) = m.get("displaced").filter(|d| d.is_object()) {
                let from = if d["holder"].is_null() {
                    "another project".to_owned()
                } else {
                    super::render::holder(&d["holder"])
                };
                let _ = write!(h, " (taken from {from})");
            }
            (Some(h), vec!["outcome"])
        }
        (_, Some(kind), Some(_), ..) => (Some(format!("## Notice: {kind}")), vec!["kind"]),
        (None, _, _, Some(id), Some(_)) => (Some(format!("## Lease {id}")), Vec::new()),
        _ => (None, Vec::new()),
    }
}

/// Fields of a hand-tuned layout that say nothing the heading or a default
/// does not: the caller's own holder, `held` state, normal priority, not
/// interruptible.
fn restated(m: &Map<String, Value>) -> Vec<&'static str> {
    let mut out = vec!["holder"];
    if m.get("state").and_then(Value::as_str) == Some("held") {
        out.push("state");
    }
    if m.get("priority").and_then(Value::as_str) == Some("normal") {
        out.push("priority");
    }
    if m.get("interruptible") == Some(&Value::Bool(false)) {
        out.push("interruptible");
    }
    out
}

/// The title of a list item.
fn title(item: &Value) -> Option<String> {
    let s = |k: &str| item.get(k).and_then(Value::as_str);
    s("id")
        .or_else(|| s("lease_id"))
        .or_else(|| s("request_id"))
        .or_else(|| s("unit").filter(|_| item.get("leases").is_some()))
        .map(str::to_owned)
        .or_else(|| {
            s("resource").map(|r| match s("unit") {
                Some(u) => format!("{r}/{u}"),
                None => r.to_owned(),
            })
        })
}

/// The fields of `value` (an object), `skip` left out: one `- key: value`
/// line each, then a `### key` section per multi-line string.
fn body(value: &Value, now_ms: i64, skip: &[&str]) -> String {
    let Value::Object(m) = value else {
        return scalar("", value, now_ms);
    };
    let mut lines = Vec::new();
    let mut sections = Vec::new();
    for (k, v) in m {
        if skip.contains(&k.as_str()) || omitted(k, v) {
            continue;
        }
        if let Value::String(text) = v
            && text.contains('\n')
        {
            sections.push(format!("### {k}\n{}", text.trim_end()));
            continue;
        }
        lines.push(field(k, v, now_ms, 0));
    }
    let mut out = lines.join("\n");
    for s in sections {
        out.push_str("\n\n");
        out.push_str(&s);
    }
    out
}

/// `- key: value` at `indent`, nested values below.
fn field(key: &str, v: &Value, now_ms: i64, indent: usize) -> String {
    let pad = " ".repeat(indent);
    match v {
        // A free unit says so in one word.
        Value::Object(m)
            if key == "occupancy"
                && m.len() == 1
                && m.get("kind").and_then(Value::as_str) == Some("free") =>
        {
            format!("{pad}- occupancy: free")
        }
        Value::Object(m) => {
            let inner: Vec<String> = m
                .iter()
                .filter(|(k, x)| !omitted(k, x))
                .map(|(k, x)| match (key, k.as_str(), x.as_str()) {
                    // A dirty record's reason in words, not its wire name.
                    ("dirty", "reason", Some(reason)) => field(
                        k,
                        &Value::String(super::views::dirty_explanation(reason).to_owned()),
                        now_ms,
                        indent + 2,
                    ),
                    // A note is one line: its text cannot open a heading, a
                    // list item or a field of its own.
                    ("unit_note", "text" | "by", Some(text)) => field(
                        k,
                        &Value::String(super::render::one_line(text)),
                        now_ms,
                        indent + 2,
                    ),
                    _ => field(k, x, now_ms, indent + 2),
                })
                .collect();
            format!("{pad}- {key}:\n{}", inner.join("\n"))
        }
        Value::Array(a) if a.iter().all(|x| !x.is_object() && !x.is_array()) => {
            let items: Vec<String> = a.iter().map(|x| scalar(key, x, now_ms)).collect();
            format!("{pad}- {key}: {}", items.join(", "))
        }
        Value::Array(a) => {
            let blocks: Vec<String> = a
                .iter()
                .filter(|x| !is_empty(x))
                .map(|x| match x {
                    Value::Object(m) => m
                        .iter()
                        .filter(|(k, y)| !omitted(k, y))
                        .map(|(k, y)| field(k, y, now_ms, indent + 2))
                        .collect::<Vec<_>>()
                        .join("\n"),
                    other => format!("{pad}  - {}", scalar(key, other, now_ms)),
                })
                .collect();
            format!("{pad}- {key}:\n{}", blocks.join("\n\n"))
        }
        Value::String(text) if text.contains('\n') => {
            let body: Vec<String> = text.lines().map(|l| format!("{pad}    {l}")).collect();
            format!("{pad}- {key}:\n{}", body.join("\n"))
        }
        other => format!("{pad}- {}: {}", label(key), scalar(key, other, now_ms)),
    }
}

/// A scalar as text: times as local date and time plus how far, durations
/// as a span.
fn scalar(key: &str, v: &Value, now_ms: i64) -> String {
    match v {
        Value::String(s) if key == "state" && s == "cleaning" => "in cleanup".to_owned(),
        // A history lease's holder, in words.
        Value::String(s) if key == "holder" => super::views::history_holder_words(s).to_owned(),
        Value::String(s) => s.clone(),
        Value::Number(n) if is_time(key) => n.as_i64().map_or_else(
            || n.to_string(),
            |at| {
                format!(
                    "{} ({})",
                    super::render::date_time(at),
                    super::render::when(at, now_ms)
                )
            },
        ),
        Value::Number(n) if is_duration(key) => n
            .as_u64()
            .map_or_else(|| n.to_string(), |ms| super::render::span(ms / 1000)),
        other => other.to_string(),
    }
}

/// A field's label: a duration loses its `_ms` (its value says the unit).
fn label(key: &str) -> &str {
    match key {
        "retiring" => "being retired",
        "shadows_user" => "hides the user resource of the same id",
        _ if is_duration(key) => key.strip_suffix("_ms").unwrap_or(key),
        _ => key,
    }
}

/// A field not worth a line: empty, or a flag that is off and says nothing
/// by being off (`retiring`, `shadows_user`).
fn omitted(key: &str, v: &Value) -> bool {
    is_empty(v) || (matches!(key, "retiring" | "shadows_user") && *v == Value::Bool(false))
}

/// Null, an empty string, list or object.
fn is_empty(v: &Value) -> bool {
    match v {
        Value::Null => true,
        Value::String(s) => s.is_empty(),
        Value::Array(a) => a.is_empty(),
        Value::Object(m) => m.is_empty(),
        _ => false,
    }
}

/// A field holding a unix-ms time.
fn is_time(key: &str) -> bool {
    key == "at" || key.ends_with("_at") || key == "deadline" || key.ends_with("_deadline")
}

/// A field holding a length of time in ms.
fn is_duration(key: &str) -> bool {
    key.ends_with("_ms")
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    const NOW: i64 = 1_800_000_000_000;

    /// Every leaf value of `v` (strings, numbers, booleans), except times
    /// and durations, which are reformatted.
    fn leaves(v: &Value, key: &str, out: &mut Vec<String>) {
        match v {
            Value::Object(m) => {
                for (k, x) in m {
                    leaves(x, k, out);
                }
            }
            Value::Array(a) => {
                for x in a {
                    leaves(x, key, out);
                }
            }
            Value::Null => {}
            Value::String(s) if s.is_empty() => {}
            Value::Number(_) if is_time(key) || is_duration(key) => {}
            Value::String(s) => out.push(s.clone()),
            other => out.push(other.to_string()),
        }
    }

    fn grant() -> Value {
        json!({
            "outcome": "granted", "lease_id": "lse_01ABC", "resource": "c6-boards",
            "unit": "c6-a", "ends_at": NOW + 20 * 60_000,
            "settings": {"type": "device", "path": "/dev/serial/by-id/usb-Espressif-if00"},
            "resource_description": "ESP32-C6 dev boards on the USB hub",
            "unit_description": "left port, blue sticker",
            "resource_tags": ["esp32c6", "devboard"],
            "usage": "Flash: `idf.py -p /dev/x flash`.\nGotcha: hold BOOT.\nClean: erase-flash.",
            "dirty": null
        })
    }

    #[test]
    fn a_flat_object_is_one_labelled_line_per_non_empty_field_in_order() {
        let md = render(
            "x",
            &json!({"b": "two", "a": 1, "n": null, "e": "", "l": [], "o": {}}),
            NOW,
        );
        // The JSON's order, which is by key (serde_json's map).
        assert!(md.contains("- a: 1\n- b: two"), "{md}");
        for gone in ["- n:", "- e:", "- l:", "- o:"] {
            assert!(!md.contains(gone), "{md}");
        }
    }

    #[test]
    fn nested_objects_indent_and_scalar_lists_join() {
        let md = render(
            "x",
            &json!({"s": {"path": "/p", "type": "device"}, "tags": ["a", "b"]}),
            NOW,
        );
        assert!(md.contains("- s:\n  - path: /p\n  - type: device"), "{md}");
        assert!(md.contains("- tags: a, b"), "{md}");
    }

    #[test]
    fn lists_of_objects_are_one_block_per_item() {
        let md = render(
            "x",
            &json!({"leases": [{"lease_id": "L1"}, {"lease_id": "L2"}]}),
            NOW,
        );
        assert!(
            md.contains("- leases:\n  - lease_id: L1\n\n  - lease_id: L2"),
            "{md}"
        );
    }

    #[test]
    fn a_multi_line_string_is_a_section_verbatim() {
        let md = render("x", &json!({"usage": "line one\n  line `two`"}), NOW);
        assert!(md.contains("### usage\nline one\n  line `two`"), "{md}");
    }

    #[test]
    fn times_show_local_date_and_time_and_how_far() {
        let md = render("x", &json!({"ends_at": NOW + 20 * 60_000}), NOW);
        assert!(md.contains("- ends_at: "), "{md}");
        assert!(md.contains("(in 20m)"), "{md}");
        assert!(!md.contains(&(NOW + 20 * 60_000).to_string()), "{md}");
    }

    #[test]
    fn a_grant_has_its_heading_every_value_and_next_last() {
        let g = grant();
        let md = render("acquire", &g, NOW);
        assert!(md.starts_with("## Granted: c6-boards/c6-a\n"), "{md}");
        assert!(
            md.trim_end().lines().last().unwrap().starts_with("Next: "),
            "{md}"
        );
        let mut want = Vec::new();
        leaves(&g, "", &mut want);
        for leaf in want.iter().filter(|l| *l != "granted") {
            for line in leaf.lines() {
                assert!(md.contains(line), "missing {line:?} in\n{md}");
            }
        }
    }

    /// A grant as an agent gets it today: every lease field, with the
    /// summary and next the agent JSON carries.
    fn full_grant() -> Value {
        let mut g = grant();
        for (k, v) in [
            ("claim_deadline", Value::Null),
            ("cleanup_deadline", Value::Null),
            ("created_at", json!(NOW)),
            ("duration_ms", json!(1_200_000)),
            ("end_cause", Value::Null),
            (
                "holder",
                json!({"kind": "agent_session", "session_id": "a34b0631-6339-456d-bbb0-6652509d1387"}),
            ),
            ("interruptible", json!(false)),
            ("override_reason", Value::Null),
            ("paused_remaining_ms", Value::Null),
            ("priority", json!("normal")),
            ("purpose", json!("flash and test the OTA path")),
            ("request_id", Value::Null),
            ("state", json!("held")),
        ] {
            g[k] = v;
        }
        super::super::next::annotate("acquire", &mut g);
        g
    }

    #[test]
    fn a_grant_is_at_most_80_percent_of_its_json() {
        let g = full_grant();
        let md = render("acquire", &g, NOW);
        let json = g.to_string().len();
        assert!(md.len() * 10 <= json * 8, "{} vs {json}:\n{md}", md.len());
    }

    #[test]
    fn queued_has_its_heading_and_every_value() {
        let q = json!({"outcome": "queued", "request_id": "req_1", "resource": "c6-boards",
                       "unit": "c6-a", "position": 2, "estimated_wait_ms": 600_000,
                       "blocked_by": {"kind": "held", "unit": "c6-a", "purpose": "soak"}});
        let md = render("acquire", &q, NOW);
        assert!(md.starts_with("## Queued: c6-boards/c6-a\n"), "{md}");
        let mut want = Vec::new();
        leaves(&q, "", &mut want);
        for leaf in want.iter().filter(|l| *l != "queued") {
            assert!(md.contains(leaf.as_str()), "missing {leaf:?} in\n{md}");
        }
        assert!(md.contains("10m"), "{md}");
    }

    #[test]
    fn a_notice_has_its_heading_and_every_value() {
        let n = json!({"id": "ntc_1", "kind": "expiry_warning", "lease_id": "lse_1",
                       "resource": "b", "unit": "u1", "deadline": NOW + 60_000,
                       "action": "Extend or release before the end.", "created_at": NOW});
        let md = render("wait", &n, NOW);
        assert!(md.starts_with("## Notice: expiry_warning\n"), "{md}");
        let mut want = Vec::new();
        leaves(&n, "", &mut want);
        for leaf in want.iter().filter(|l| *l != "expiry_warning") {
            assert!(md.contains(leaf.as_str()), "missing {leaf:?} in\n{md}");
        }
    }

    #[test]
    fn a_list_is_one_block_per_item_without_next() {
        let md = render("log", &json!([{"id": "a"}, {"id": "b"}]), NOW);
        assert!(md.contains("## a\n") && md.contains("## b\n"), "{md}");
        assert!(!md.contains("Next:"), "{md}");
    }

    #[test]
    fn an_error_shows_its_details() {
        let md = error(
            "extend_refused",
            "a higher-priority request is waiting.",
            Some(&json!({"waiting_purpose": "urgent", "due_at": NOW + 60_000})),
            NOW,
        );
        assert!(md.contains("- waiting_purpose: urgent"), "{md}");
        assert!(md.contains("(in 1m)"), "{md}");
    }

    #[test]
    fn a_time_under_at_is_a_date_and_time() {
        let md = render(
            "x",
            &json!({"dirty": {"at": NOW - 120_000, "reason": "holder_gone"}}),
            NOW,
        );
        assert!(md.contains("(2m ago)"), "{md}");
    }

    #[test]
    fn an_error_has_its_code_heading_and_message() {
        let md = error(
            "not_found",
            "no such lease. Run `clerk leases --mine`.",
            None,
            NOW,
        );
        assert_eq!(
            md,
            "## Error: not_found\nno such lease. Run `clerk leases --mine`."
        );
    }

    #[test]
    fn a_resource_list_ends_with_its_summary_and_next() {
        let md = render("resources", &json!([{"id": "a"}, {"id": "b"}]), NOW);
        assert!(md.contains("## a\n") && md.contains("## b\n"), "{md}");
        assert!(md.contains("\n\n2 resources registered."), "{md}");
        assert!(
            md.trim_end().lines().last().unwrap().starts_with("Next: "),
            "{md}"
        );
    }

    #[test]
    fn an_empty_resource_list_says_none_are_registered() {
        let md = render("resources", &json!([]), NOW);
        assert!(md.starts_with("No resources registered."), "{md}");
        assert!(
            md.contains("Next: Register one with `clerk resource create"),
            "{md}"
        );
    }

    #[test]
    fn a_cleaning_lease_is_in_cleanup() {
        let md = render("x", &json!({"lease_id": "L1", "state": "cleaning"}), NOW);
        assert!(md.contains("- state: in cleanup"), "{md}");
        assert!(!md.contains("cleaning"), "{md}");
    }

    #[test]
    fn the_armed_flag_is_said_in_the_summary_not_as_a_field() {
        let v = json!({"leases": [], "requests": [], "armed": false});
        let md = render("leases", &v, NOW);
        assert!(!md.contains("armed"), "{md}");
        assert!(md.contains("the clerk starts watching"), "{md}");
    }

    #[test]
    fn the_watched_flag_is_not_a_field() {
        let v = json!({"leases": [], "requests": [], "armed": true, "watched": true});
        let md = render("leases", &v, NOW);
        assert!(!md.contains("watched"), "{md}");
    }

    #[test]
    fn a_free_occupancy_is_one_word() {
        let md = render(
            "x",
            &json!({"id": "u1", "occupancy": {"kind": "free"}}),
            NOW,
        );
        assert!(md.contains("- occupancy: free"), "{md}");
    }

    #[test]
    fn a_dirty_reason_is_in_words() {
        let md = render(
            "x",
            &json!({"dirty": {"at": NOW, "reason": "holder_gone"}}),
            NOW,
        );
        assert!(md.contains("the last holder went away"), "{md}");
        assert!(!md.contains("holder_gone"), "{md}");
    }

    #[test]
    fn an_ended_lease_shows_no_end_or_cleanup_time() {
        let v = json!({"lease_id": "L1", "state": "ended", "ends_at": NOW + 60_000,
                       "cleanup_deadline": NOW + 120_000});
        let md = render("release", &v, NOW);
        assert!(
            !md.contains("ends_at") && !md.contains("cleanup_deadline"),
            "{md}"
        );
    }
}
