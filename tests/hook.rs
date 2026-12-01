//! `clerk hook session-start|stop|pre-tool-use|session-end`: the real
//! binary is run with Claude Code's documented hook input on stdin and
//! `CLAUDE_PID` in its environment, against no daemon, a wedged or slow
//! fake daemon.

mod common;

use std::fs;
use std::io::Write;
use std::os::unix::net::UnixListener;
use std::path::Path;
use std::process::{Child, Command, Output, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use axum::Router;
use axum::routing::{get, post};
use leclerk::config::Paths;
use serde_json::{Value, json};
use tempfile::TempDir;

use common::{Env, PATIENCE, SESSION_VAR};

/// Claude Code's budget for session-start, stop and pre-tool-use hooks.
const BUDGET: Duration = Duration::from_secs(2);
/// Claude Code's budget for session-end hooks.
const END_BUDGET: Duration = Duration::from_millis(1500);
/// The variable Claude Code sets for hook commands.
const CLAUDE_PID: &str = "CLAUDE_PID";
/// Every hook event, with its budget.
const EVENTS: [(&str, Duration); 4] = [
    ("session-start", BUDGET),
    ("watch", BUDGET),
    ("pre-tool-use", BUDGET),
    ("session-end", END_BUDGET),
];

// ---------------------------------------------------------------------------
// Running a hook
// ---------------------------------------------------------------------------

/// Run `clerk hook <event>` with `CLERK_HOME=home`, `input` on stdin and
/// `CLAUDE_PID` set to `claude_pid` (unset when `None`); its output and wall
/// time.
fn run_hook(home: &Path, event: &str, input: &str, claude_pid: Option<u32>) -> (Output, Duration) {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_clerk"));
    cmd.args(["hook", event])
        .env("CLERK_HOME", home)
        .env_remove(SESSION_VAR)
        .env_remove(CLAUDE_PID)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    if let Some(pid) = claude_pid {
        cmd.env(CLAUDE_PID, pid.to_string());
    }
    let started = Instant::now();
    let mut child = cmd.spawn().unwrap();
    let mut stdin = child.stdin.take().unwrap();
    let input = input.to_owned();
    // A hook that stops reading early must not fail the test.
    let writer = thread::spawn(move || {
        let _ = stdin.write_all(input.as_bytes());
    });
    let output = wait_output(child);
    let took = started.elapsed();
    let _ = writer.join();
    (output, took)
}

/// Wait for `child`, killing it after [`PATIENCE`].
fn wait_output(mut child: Child) -> Output {
    let until = Instant::now() + PATIENCE;
    while child.try_wait().unwrap().is_none() {
        if Instant::now() > until {
            let _ = child.kill();
            break;
        }
        thread::sleep(Duration::from_millis(5));
    }
    child.wait_with_output().unwrap()
}

/// The documented hook input of `event` for `session` with `extra` fields.
fn input(event: &str, session: &str, extra: &Value) -> String {
    let name = match event {
        "session-start" => "SessionStart",
        "stop" | "watch" => "Stop",
        "pre-tool-use" => "PreToolUse",
        _ => "SessionEnd",
    };
    let mut doc = json!({
        "session_id": session,
        "transcript_path": "/tmp/transcript.jsonl",
        "cwd": "/tmp",
        "permission_mode": "default",
        "hook_event_name": name,
    });
    for (k, v) in extra.as_object().unwrap() {
        doc[k] = v.clone();
    }
    doc.to_string()
}

/// A typical input for `event`.
fn typical(event: &str, session: &str) -> String {
    let extra = match event {
        "session-start" => json!({"source": "resume"}),
        "stop" | "watch" => json!({"stop_hook_active": false, "last_assistant_message": "done",
                         "background_tasks": [], "session_crons": []}),
        "pre-tool-use" => json!({"tool_name": "Bash", "tool_input": {"command": "ls"},
                                 "tool_use_id": "toolu_1"}),
        _ => json!({"reason": "other"}),
    };
    input(event, session, &extra)
}

/// The clerk paths of `home`.
fn paths_in(home: &Path) -> Paths {
    let home = home.to_path_buf();
    Paths::from_lookup(move |k| (k == "CLERK_HOME").then(|| home.clone().into_os_string())).unwrap()
}

/// No daemon was started in `home`: its lock file was never created.
fn assert_no_daemon(home: &Path) {
    let paths = paths_in(home);
    assert!(!paths.lock.exists(), "{} exists", paths.lock.display());
}

fn assert_silent_within(out: &Output, took: Duration, budget: Duration, what: &str) {
    assert!(out.status.success(), "{what}: {out:?}");
    assert!(out.stdout.is_empty(), "{what}: stdout {out:?}");
    assert!(took < budget, "{what}: took {took:?}, budget {budget:?}");
}

// ---------------------------------------------------------------------------
// Fake daemons
// ---------------------------------------------------------------------------

/// A home whose socket accepts connections but never answers.
struct Wedged {
    home: TempDir,
    _listener: UnixListener,
}

impl Wedged {
    fn new() -> Self {
        let home = TempDir::new().unwrap();
        let run = home.path().join("run");
        fs::create_dir_all(&run).unwrap();
        let listener = UnixListener::bind(paths_in(home.path()).socket).unwrap();
        Self {
            home,
            _listener: listener,
        }
    }
}

/// A home whose daemon answers `/v1/version` at once but never answers an
/// RPC.
struct Slow {
    home: TempDir,
    _runtime: tokio::runtime::Runtime,
}

impl Slow {
    fn new() -> Self {
        let home = TempDir::new().unwrap();
        let run = home.path().join("run");
        fs::create_dir_all(&run).unwrap();
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .enable_all()
            .build()
            .unwrap();
        let socket = paths_in(home.path()).socket;
        runtime.block_on(async {
            let listener = tokio::net::UnixListener::bind(socket).unwrap();
            let app = Router::new()
                .route(
                    "/v1/version",
                    get(|| async {
                        axum::Json(json!({"version": leclerk::VERSION,
                                          "protocol": leclerk::PROTOCOL, "pid": 1}))
                    }),
                )
                .route(
                    "/v1/rpc/{method}",
                    post(|| async {
                        tokio::time::sleep(Duration::from_secs(3600)).await;
                        ""
                    }),
                );
            tokio::spawn(async move { axum::serve(listener, app).await });
        });
        Self {
            home,
            _runtime: runtime,
        }
    }
}

// ---------------------------------------------------------------------------
// The real daemon, an agent session and its host
// ---------------------------------------------------------------------------

/// A process standing for a Claude Code process; killed when dropped.
struct Host(Child);

impl Host {
    fn spawn() -> Self {
        Self(Command::new("sleep").arg("300").spawn().unwrap())
    }

    fn pid(&self) -> u32 {
        self.0.id()
    }
}

impl Drop for Host {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// Run `clerk <args>` as agent session `session` hosted by `host`, in a
/// project directory of `env`; its JSON output and exit code.
fn agent(env: &Env, session: &str, host: &Host, args: &[&str]) -> (Value, Option<i32>) {
    let out = env
        .cmd()
        .arg("--json")
        .args(args)
        .env(SESSION_VAR, session)
        .env(CLAUDE_PID, host.pid().to_string())
        .current_dir(env.dir("p"))
        .output()
        .unwrap();
    let body = serde_json::from_slice(&out.stdout).unwrap_or(Value::Null);
    (body, out.status.code())
}

/// `board` with one unit, registered by the user.
fn seed(env: &Env) {
    env.ok(&["resource", "create", "board", "--type", "generic"]);
    env.ok(&["unit", "add", "board", "u1", "--key", "k1"]);
}

/// `session` hosted by `host` holds `board/u1`; the lease id.
fn holds(env: &Env, session: &str, host: &Host) -> String {
    let (body, code) = agent(env, session, host, &["acquire", "board", "--for", "10m"]);
    assert_eq!(code, Some(0), "{body}");
    body["lease_id"].as_str().unwrap().to_owned()
}

/// The live leases, as the user sees them.
fn live_leases(env: &Env) -> usize {
    env.ok(&["leases"]).as_array().map_or(0, Vec::len)
}

/// The hook's `additionalContext`.
fn context_of(out: &Output) -> String {
    let v: Value = serde_json::from_slice(&out.stdout).unwrap_or_else(|e| panic!("{e}: {out:?}"));
    v["hookSpecificOutput"]["additionalContext"]
        .as_str()
        .unwrap_or_else(|| panic!("no additionalContext: {v}"))
        .to_owned()
}

/// This test process as the hook's Claude Code process.
#[allow(clippy::unnecessary_wraps)] // run_hook takes an optional pid
fn me() -> Option<u32> {
    Some(std::process::id())
}

// ---------------------------------------------------------------------------
// cli::hook
// ---------------------------------------------------------------------------

mod cli {
    use super::*;

    mod hook {
        use super::*;

        mod any_hook {
            use super::*;

            mod on_no_daemon_unresponsive_daemon_malformed_input_or_slow_daemon {
                use super::*;

                #[test]
                fn exits_0_with_no_output_within_its_budget_never_starts_a_daemon_no_daemon() {
                    let home = TempDir::new().unwrap();
                    for (event, budget) in EVENTS {
                        let (out, took) = run_hook(home.path(), event, &typical(event, "s1"), me());
                        assert_silent_within(&out, took, budget, event);
                    }
                    assert!(!paths_in(home.path()).socket.exists());
                    assert_no_daemon(home.path());
                }

                #[test]
                fn exits_0_with_no_output_within_its_budget_never_starts_a_daemon_wedged() {
                    let wedged = Wedged::new();
                    for (event, budget) in EVENTS {
                        let (out, took) =
                            run_hook(wedged.home.path(), event, &typical(event, "s1"), me());
                        assert_silent_within(&out, took, budget, event);
                    }
                    assert_no_daemon(wedged.home.path());
                }

                #[test]
                fn exits_0_with_no_output_within_its_budget_never_starts_a_daemon_slow() {
                    let slow = Slow::new();
                    for (event, budget) in EVENTS {
                        let (out, took) =
                            run_hook(slow.home.path(), event, &typical(event, "s1"), me());
                        assert_silent_within(&out, took, budget, event);
                    }
                    assert_no_daemon(slow.home.path());
                }
            }
        }

        mod on_no_agent_variables {
            use super::*;

            #[test]
            fn exits_0_at_once_with_no_output_without_asking_the_daemon() {
                let slow = Slow::new();
                for (event, _) in EVENTS {
                    let (out, took) =
                        run_hook(slow.home.path(), event, &typical(event, "s1"), None);
                    assert_silent_within(&out, took, Duration::from_millis(500), event);
                }
            }
        }

        /// A missed `/clear` is healed by the next hook, whichever it is.
        mod any_session_rpc {
            use super::*;

            const REPORTING: [&str; 2] = ["pre-tool-use", "session-start"];

            mod on_a_session_whose_process_was_listed_under_the_pre_clear_session {
                use super::*;

                /// A clerk home with a short grace and `board/u1`.
                fn graced() -> Env {
                    let env = Env::new();
                    let config = env.home().join("config");
                    fs::create_dir_all(&config).unwrap();
                    fs::write(config.join("config.toml"), "reconnect_grace = 1\n").unwrap();
                    seed(&env);
                    env
                }

                fn until_no_leases(env: &Env, what: &str) {
                    let until = Instant::now() + PATIENCE;
                    while live_leases(env) != 0 {
                        assert!(Instant::now() < until, "{what}: a lease never ended");
                        thread::sleep(Duration::from_millis(100));
                    }
                }

                #[test]
                fn moves_the_host_to_the_reported_session() {
                    for event in REPORTING {
                        let env = graced();
                        let host = Host::spawn();
                        holds(&env, "old", &host);
                        run_hook(env.home(), event, &typical(event, "new"), Some(host.pid()));
                        // The old session lost its only host, though the
                        // process still runs: its grace runs out.
                        until_no_leases(&env, event);
                    }
                }

                #[test]
                fn the_next_acquire_is_granted_and_hosted() {
                    for event in REPORTING {
                        let env = graced();
                        let host = Host::spawn();
                        let (body, code) = agent(&env, "old", &host, &["leases", "--mine"]);
                        assert_eq!(code, Some(0), "{body}");
                        run_hook(env.home(), event, &typical(event, "new"), Some(host.pid()));
                        holds(&env, "new", &host);
                        assert_eq!(live_leases(&env), 1, "{event}");
                        drop(host);
                        until_no_leases(&env, event);
                    }
                }
            }
        }

        mod session_start {
            use super::*;

            fn start(env: &Env, session: &str, source: &str, host: &Host) -> Output {
                let doc = input("session-start", session, &json!({ "source": source }));
                run_hook(env.home(), "session-start", &doc, Some(host.pid())).0
            }

            mod on_clear_after_the_previous_session_released_leases {
                use super::*;

                #[test]
                fn the_brief_names_what_was_released() {
                    let env = Env::new();
                    seed(&env);
                    let host = Host::spawn();
                    let lease = holds(&env, "s1", &host);
                    let end = input("session-end", "s1", &json!({ "reason": "clear" }));
                    run_hook(env.home(), "session-end", &end, Some(host.pid()));
                    let context = context_of(&start(&env, "s2", "clear", &host));
                    assert!(context.contains(&lease), "{context}");
                    assert!(context.contains("released"), "{context}");
                }

                #[test]
                fn the_brief_lists_the_resource_unit_and_purpose_of_each() {
                    let env = Env::new();
                    seed(&env);
                    let host = Host::spawn();
                    let (body, code) = agent(
                        &env,
                        "s1",
                        &host,
                        &[
                            "acquire",
                            "board",
                            "--for",
                            "10m",
                            "--purpose",
                            "flash the OTA build",
                        ],
                    );
                    assert_eq!(code, Some(0), "{body}");
                    let end = input("session-end", "s1", &json!({ "reason": "clear" }));
                    run_hook(env.home(), "session-end", &end, Some(host.pid()));
                    let context = context_of(&start(&env, "s2", "clear", &host));
                    assert!(context.contains("board/u1"), "{context}");
                    assert!(context.contains("flash the OTA build"), "{context}");
                }
            }

            mod on_resume_while_holding {
                use super::*;

                #[test]
                fn the_brief_lists_the_lease_and_asks_for_no_wait() {
                    let env = Env::new();
                    seed(&env);
                    let old = Host::spawn();
                    let lease = holds(&env, "s1", &old);
                    drop(old);
                    let new = Host::spawn();
                    let context = context_of(&start(&env, "s1", "resume", &new));
                    assert!(context.contains(&lease), "{context}");
                    assert!(
                        !context.contains("No clerk wait"),
                        "a plain lease needs none: {context}"
                    );
                    assert!(context.contains("clerk skill"), "{context}");
                }

                #[test]
                fn re_hosts_the_session_so_its_lease_survives_the_grace() {
                    let env = Env::new();
                    std::fs::create_dir_all(env.home().join("config")).unwrap();
                    std::fs::write(
                        env.home().join("config/config.toml"),
                        "reconnect_grace = 2\n",
                    )
                    .unwrap();
                    seed(&env);
                    let old = Host::spawn();
                    holds(&env, "s1", &old);
                    drop(old);
                    let new = Host::spawn();
                    start(&env, "s1", "resume", &new);
                    thread::sleep(Duration::from_secs(5));
                    assert_eq!(live_leases(&env), 1);
                }
            }

            /// Final review: a lease handed to a bench is the bench's, not
            /// the agent's to release.
            mod on_resume_after_handing_a_lease_to_a_bench {
                use super::*;

                fn brief(env: &Env) -> (String, String, u32) {
                    seed(env);
                    let old = Host::spawn();
                    let lease = holds(env, "s1", &old);
                    let bench = Host::spawn();
                    let (body, code) = agent(
                        env,
                        "s1",
                        &old,
                        &["hand", &lease, "--pid", &bench.pid().to_string()],
                    );
                    assert_eq!(code, Some(0), "{body}");
                    let pid = bench.pid();
                    let new = Host::spawn();
                    let context = context_of(&start(env, "s1", "resume", &new));
                    drop(bench);
                    (context, lease, pid)
                }

                #[test]
                fn the_brief_says_the_bench_holds_it() {
                    let env = Env::new();
                    let (context, lease, pid) = brief(&env);
                    assert!(
                        context.contains(&format!(
                            "Lease {lease} on board/u1 is held by your bench (pid {pid}, sleep)"
                        )),
                        "{context}"
                    );
                }

                #[test]
                fn the_brief_says_to_release_it_only_when_the_bench_is_done() {
                    let env = Env::new();
                    let (context, _, _) = brief(&env);
                    assert!(
                        context.contains("release it only when the bench is done"),
                        "{context}"
                    );
                }

                #[test]
                fn the_brief_does_not_say_the_agent_holds_it() {
                    let env = Env::new();
                    let (context, _, _) = brief(&env);
                    assert!(!context.contains("You hold lease"), "{context}");
                }
            }

            mod on_resume_while_queued {
                use super::*;

                #[test]
                fn the_brief_says_the_clerk_wakes_the_agent_and_asks_for_no_wait() {
                    let env = Env::new();
                    seed(&env);
                    let (holder, old) = (Host::spawn(), Host::spawn());
                    holds(&env, "s1", &holder);
                    let (body, code) =
                        agent(&env, "s2", &old, &["acquire", "board", "--for", "9m"]);
                    assert_eq!(code, Some(6), "{body}");
                    let context = context_of(&start(&env, "s2", "resume", &old));
                    assert!(context.contains("wakes you"), "{context}");
                    assert!(!context.contains("run_in_background"), "{context}");
                }
            }

            mod on_startup_or_holding_nothing {
                use super::*;

                #[test]
                fn prints_nothing() {
                    let env = Env::new();
                    seed(&env);
                    let host = Host::spawn();
                    assert_eq!(start(&env, "s1", "startup", &host).stdout, b"");
                    assert_eq!(start(&env, "s1", "compact", &host).stdout, b"");
                }
            }
        }

        mod stop {
            use super::*;

            #[test]
            fn no_longer_exists_and_exits_0_silently() {
                let env = Env::new();
                seed(&env);
                let host = Host::spawn();
                let (body, code) = agent(
                    &env,
                    "s1",
                    &host,
                    &["acquire", "board", "--for", "10m", "--interruptible"],
                );
                assert_eq!(code, Some(0), "{body}");
                let (out, took) =
                    run_hook(env.home(), "stop", &typical("stop", "s1"), Some(host.pid()));
                assert_silent_within(&out, took, BUDGET, "stop");
                assert!(out.stderr.is_empty(), "{out:?}");
            }
        }

        mod pre_tool_use {
            use super::*;

            fn pre_tool_use(env: &Env, session: &str, host: &Host) -> Output {
                let doc = typical("pre-tool-use", session);
                run_hook(env.home(), "pre-tool-use", &doc, Some(host.pid())).0
            }

            /// `s1` holds `board/u1` with a plain lease, which `s2` overrides.
            fn overridden(env: &Env, host: &Host, other: &Host) {
                seed(env);
                holds(env, "s1", host);
                let args = ["acquire", "board", "--for", "10m", "--override", "asked"];
                let (body, code) = agent(env, "s2", other, &args);
                assert_eq!(code, Some(6), "{body}");
            }

            mod on_a_lease_released_with_nothing_else_going_on {
                use super::*;

                #[test]
                fn prints_nothing() {
                    let env = Env::new();
                    seed(&env);
                    let host = Host::spawn();
                    let lease = holds(&env, "s1", &host);
                    let (body, code) = agent(&env, "s1", &host, &["release", &lease]);
                    assert_eq!(code, Some(0), "{body}");
                    assert_eq!(pre_tool_use(&env, "s1", &host).stdout, b"");
                }
            }

            mod on_a_live_notice_to_a_plain_holder {
                use super::*;

                fn shown() -> String {
                    let env = Env::new();
                    let (host, other) = (Host::spawn(), Host::spawn());
                    overridden(&env, &host, &other);
                    context_of(&pre_tool_use(&env, "s1", &host))
                }

                #[test]
                fn shows_it() {
                    assert!(shown().contains("overridden"));
                }

                #[test]
                fn does_not_ask_for_a_wait() {
                    let context = shown();
                    assert!(!context.contains("arm a clerk wait"), "{context}");
                }
            }

            mod on_a_live_notice_to_a_session_with_a_queued_request {
                use super::*;

                #[test]
                fn does_not_ask_for_a_wait() {
                    let env = Env::new();
                    let (host, other) = (Host::spawn(), Host::spawn());
                    overridden(&env, &host, &other);
                    env.ok(&["resource", "create", "rig", "--type", "generic"]);
                    env.ok(&["unit", "add", "rig", "r1", "--key", "k2"]);
                    let (body, code) =
                        agent(&env, "s2", &other, &["acquire", "rig", "--for", "9m"]);
                    assert_eq!(code, Some(0), "{body}");
                    let (body, code) = agent(&env, "s1", &host, &["acquire", "rig", "--for", "9m"]);
                    assert_eq!(code, Some(6), "{body}");
                    let context = context_of(&pre_tool_use(&env, "s1", &host));
                    assert!(!context.contains("clerk wait"), "{context}");
                }
            }
        }

        mod watch {
            use super::*;

            /// The first line of every wake.
            const NOT_AN_ERROR: &str = "Le Clerk notice (not an error):";

            /// A running `clerk hook watch`; killed when dropped.
            struct Watch(Option<Child>);

            impl Watch {
                fn start(env: &Env, session: &str, host: &Host, active: bool) -> Self {
                    let doc = input("watch", session, &json!({ "stop_hook_active": active }));
                    Self::with_input(env, &doc, host)
                }

                fn with_input(env: &Env, doc: &str, host: &Host) -> Self {
                    Self::with_vars(env, doc, host, &[])
                }

                fn with_vars(env: &Env, doc: &str, host: &Host, vars: &[(&str, &str)]) -> Self {
                    let mut child = Command::new(env!("CARGO_BIN_EXE_clerk"))
                        .args(["hook", "watch"])
                        .envs(vars.iter().copied())
                        .env("CLERK_HOME", env.home())
                        .env_remove(SESSION_VAR)
                        .env(CLAUDE_PID, host.pid().to_string())
                        .stdin(Stdio::piped())
                        .stdout(Stdio::piped())
                        .stderr(Stdio::piped())
                        .spawn()
                        .unwrap();
                    let mut stdin = child.stdin.take().unwrap();
                    stdin.write_all(doc.as_bytes()).unwrap();
                    drop(stdin);
                    Self(Some(child))
                }

                fn running(&mut self) -> bool {
                    self.0.as_mut().unwrap().try_wait().unwrap().is_none()
                }

                fn pid(&self) -> u32 {
                    self.0.as_ref().unwrap().id()
                }

                /// Its output once it exits, which must be within [`PATIENCE`].
                fn finish(mut self) -> Output {
                    let mut child = self.0.take().unwrap();
                    let until = Instant::now() + PATIENCE;
                    while child.try_wait().unwrap().is_none() {
                        if Instant::now() > until {
                            let _ = child.kill();
                            panic!("the watcher did not exit: {:?}", child.wait_with_output());
                        }
                        thread::sleep(Duration::from_millis(20));
                    }
                    let out = child.wait_with_output().unwrap();
                    assert!(out.stdout.is_empty(), "stdout: {out:?}");
                    out
                }
            }

            impl Drop for Watch {
                fn drop(&mut self) {
                    if let Some(child) = &mut self.0 {
                        let _ = child.kill();
                        let _ = child.wait();
                    }
                }
            }

            fn armed(env: &Env, session: &str, host: &Host) -> bool {
                agent(env, session, host, &["leases", "--mine"]).0["armed"] == true
            }

            fn until_armed(env: &Env, session: &str, host: &Host) {
                let until = Instant::now() + PATIENCE;
                while !armed(env, session, host) {
                    assert!(Instant::now() < until, "never armed");
                    thread::sleep(Duration::from_millis(50));
                }
            }

            fn assert_quiet(out: &Output) {
                assert_eq!(out.status.code(), Some(0), "{out:?}");
                assert!(out.stderr.is_empty(), "{out:?}");
            }

            /// The wake's text, after checking it is one.
            fn wake(out: &Output) -> String {
                assert_eq!(out.status.code(), Some(2), "{out:?}");
                let text = String::from_utf8(out.stderr.clone()).unwrap();
                assert!(text.starts_with(NOT_AN_ERROR), "{text}");
                text
            }

            fn pre_tool_use(env: &Env, session: &str, host: &Host) -> Output {
                let doc = typical("pre-tool-use", session);
                run_hook(env.home(), "pre-tool-use", &doc, Some(host.pid())).0
            }

            /// `s2` overrides `s1`'s lease on `board/u1`.
            fn override_it(env: &Env, other: &Host) {
                let args = ["acquire", "board", "--for", "10m", "--override", "asked"];
                let (body, code) = agent(env, "s2", other, &args);
                assert_eq!(code, Some(6), "{body}");
            }

            /// `rig/r1`, registered by the user.
            fn seed_rig(env: &Env) {
                env.ok(&["resource", "create", "rig", "--type", "generic"]);
                env.ok(&["unit", "add", "rig", "r1", "--key", "k2"]);
            }

            /// `s2` is queued behind `s1`'s lease on `board/u1`, which is
            /// released: `s2` has an offer. `s1`'s host and the request id.
            fn offered_to_s2(env: &Env, other: &Host) -> (Host, String) {
                let host = Host::spawn();
                let lease = holds(env, "s1", &host);
                let (body, code) = agent(env, "s2", other, &["acquire", "board", "--for", "9m"]);
                assert_eq!(code, Some(6), "{body}");
                let (done, code) = agent(env, "s1", &host, &["release", &lease]);
                assert_eq!(code, Some(0), "{done}");
                (host, body["request_id"].as_str().unwrap().to_owned())
            }

            #[test]
            fn on_malformed_input_exits_0_silently() {
                let env = Env::new();
                let host = Host::spawn();
                assert_quiet(&Watch::with_input(&env, "not json", &host).finish());
            }

            mod on_a_session_holding_nothing_and_queued_for_nothing {
                use super::*;

                #[test]
                fn exits_0_without_arming() {
                    let env = Env::new();
                    seed(&env);
                    let host = Host::spawn();
                    assert_quiet(&Watch::start(&env, "s1", &host, false).finish());
                    assert!(!armed(&env, "s1", &host));
                }
            }

            mod on_stop_hook_active_while_holding_a_lease {
                use super::*;

                #[test]
                fn arms_and_keeps_running() {
                    let env = Env::new();
                    seed(&env);
                    let host = Host::spawn();
                    holds(&env, "s1", &host);
                    let mut watch = Watch::start(&env, "s1", &host, true);
                    until_armed(&env, "s1", &host);
                    thread::sleep(Duration::from_secs(3));
                    assert!(watch.running());
                }
            }

            mod on_another_wait_holding_the_arm {
                use super::*;

                #[test]
                fn exits_0_and_the_holder_keeps_running() {
                    let env = Env::new();
                    seed(&env);
                    let host = Host::spawn();
                    holds(&env, "s1", &host);
                    let mut first = Watch::start(&env, "s1", &host, false);
                    until_armed(&env, "s1", &host);
                    assert_quiet(&Watch::start(&env, "s1", &host, false).finish());
                    assert!(first.running());
                }
            }

            mod on_an_actionable_notice {
                use super::*;

                fn woken() -> (Env, Host, Output) {
                    let env = Env::new();
                    seed(&env);
                    let (host, other) = (Host::spawn(), Host::spawn());
                    holds(&env, "s1", &host);
                    let watch = Watch::start(&env, "s1", &host, false);
                    until_armed(&env, "s1", &host);
                    override_it(&env, &other);
                    let out = watch.finish();
                    (env, host, out)
                }

                #[test]
                fn exits_2_with_the_notice_after_the_not_an_error_line() {
                    let (_env, _host, out) = woken();
                    assert!(wake(&out).contains("overridden"), "{out:?}");
                }

                #[test]
                fn does_not_ask_the_agent_to_re_arm() {
                    let (_env, _host, out) = woken();
                    assert!(!wake(&out).contains("run_in_background"), "{out:?}");
                }

                #[test]
                fn acknowledges_the_notice() {
                    let (env, host, _out) = woken();
                    assert_eq!(pre_tool_use(&env, "s1", &host).stdout, b"");
                }
            }

            mod on_an_offer {
                use super::*;

                fn woken(usage: &str) -> (Env, Host, Output) {
                    let env = Env::new();
                    env.ok(&[
                        "resource", "create", "board", "--type", "generic", "--usage", usage,
                    ]);
                    env.ok(&["unit", "add", "board", "u1", "--key", "k1"]);
                    let other = Host::spawn();
                    let _ = offered_to_s2(&env, &other);
                    let out = Watch::start(&env, "s2", &other, false).finish();
                    (env, other, out)
                }

                #[test]
                fn claims_the_lease() {
                    let (env, other, _out) = woken("Flash with idf.");
                    let (mine, _) = agent(&env, "s2", &other, &["leases", "--mine"]);
                    assert_eq!(mine["leases"][0]["state"], "held", "{mine}");
                }

                #[test]
                fn stderr_has_the_lease_and_its_usage() {
                    let (env, other, out) = woken("Flash with idf.");
                    let (mine, _) = agent(&env, "s2", &other, &["leases", "--mine"]);
                    let text = wake(&out);
                    assert!(
                        text.contains(mine["leases"][0]["lease_id"].as_str().unwrap()),
                        "{text}"
                    );
                    assert!(text.contains("Flash with idf."), "{text}");
                }

                mod over_10000_characters {
                    use super::*;

                    /// Three offers at once, each with the longest usage.
                    fn huge() -> (Env, Host, Output) {
                        let env = Env::new();
                        let (host, other) = (Host::spawn(), Host::spawn());
                        let usage = "word ".repeat(800);
                        let mut leases = Vec::new();
                        for name in ["a", "b", "c"] {
                            env.ok(&[
                                "resource", "create", name, "--type", "generic", "--usage", &usage,
                            ]);
                            env.ok(&["unit", "add", name, "u", "--key", name]);
                            let (body, code) =
                                agent(&env, "s1", &host, &["acquire", name, "--for", "9m"]);
                            assert_eq!(code, Some(0), "{body}");
                            leases.push(body["lease_id"].as_str().unwrap().to_owned());
                            let (body, code) =
                                agent(&env, "s2", &other, &["acquire", name, "--for", "9m"]);
                            assert_eq!(code, Some(6), "{body}");
                        }
                        for lease in &leases {
                            let (done, code) = agent(&env, "s1", &host, &["release", lease]);
                            assert_eq!(code, Some(0), "{done}");
                        }
                        let out = Watch::start(&env, "s2", &other, false).finish();
                        (env, other, out)
                    }

                    #[test]
                    fn stderr_is_at_most_10000_characters_and_names_leases_mine() {
                        let (_env, _other, out) = huge();
                        let text = wake(&out);
                        assert!(text.chars().count() <= 10_000, "{}", text.len());
                        assert!(text.contains("clerk leases --mine"), "{text}");
                    }

                    #[test]
                    fn every_notice_is_acknowledged() {
                        let (env, other, _out) = huge();
                        assert_eq!(pre_tool_use(&env, "s2", &other).stdout, b"");
                    }
                }
            }

            mod on_an_offer_that_lapsed {
                use super::*;

                #[test]
                fn exits_2_saying_the_request_was_dropped() {
                    let env = Env::new();
                    let config = env.home().join("config");
                    fs::create_dir_all(&config).unwrap();
                    fs::write(config.join("config.toml"), "claim_window = 1\n").unwrap();
                    seed(&env);
                    seed_rig(&env);
                    let other = Host::spawn();
                    let (body, code) =
                        agent(&env, "s2", &other, &["acquire", "rig", "--for", "9m"]);
                    assert_eq!(code, Some(0), "{body}");
                    let _ = offered_to_s2(&env, &other);
                    // The offer lapses before the watcher starts.
                    thread::sleep(Duration::from_secs(4));
                    let text = wake(&Watch::start(&env, "s2", &other, false).finish());
                    assert!(text.contains("lapsed"), "{text}");
                }
            }

            mod on_only_notices_that_need_no_action {
                use super::*;

                #[test]
                fn keeps_running_without_waking() {
                    let env = Env::new();
                    seed(&env);
                    seed_rig(&env);
                    let host = Host::spawn();
                    let lease = holds(&env, "s1", &host);
                    let (body, code) = agent(&env, "s1", &host, &["acquire", "rig", "--for", "9m"]);
                    assert_eq!(code, Some(0), "{body}");
                    let mut watch = Watch::start(&env, "s1", &host, false);
                    until_armed(&env, "s1", &host);
                    let (done, code) = agent(&env, "s1", &host, &["release", &lease]);
                    assert_eq!(code, Some(0), "{done}");
                    thread::sleep(Duration::from_secs(4));
                    assert!(watch.running());
                }
            }

            mod on_the_sessions_last_lease_ending {
                use super::*;

                #[test]
                fn exits_0_without_waking() {
                    let env = Env::new();
                    seed(&env);
                    let host = Host::spawn();
                    let lease = holds(&env, "s1", &host);
                    let watch = Watch::start(&env, "s1", &host, false);
                    until_armed(&env, "s1", &host);
                    let (done, code) = agent(&env, "s1", &host, &["release", &lease]);
                    assert_eq!(code, Some(0), "{done}");
                    assert_quiet(&watch.finish());
                }
            }

            mod on_the_host_process_exiting {
                use super::*;

                #[test]
                fn exits_0() {
                    let env = Env::new();
                    seed(&env);
                    let host = Host::spawn();
                    holds(&env, "s1", &host);
                    let watch = Watch::start(&env, "s1", &host, false);
                    until_armed(&env, "s1", &host);
                    drop(host);
                    assert_quiet(&watch.finish());
                }
            }

            mod on_the_session_moving_on {
                use super::*;

                fn moved() -> (Env, Host, Output) {
                    let env = Env::new();
                    let config = env.home().join("config");
                    fs::create_dir_all(&config).unwrap();
                    fs::write(config.join("config.toml"), "reconnect_grace = 1\n").unwrap();
                    seed(&env);
                    seed_rig(&env);
                    let host = Host::spawn();
                    holds(&env, "old", &host);
                    let watch = Watch::start(&env, "old", &host, false);
                    until_armed(&env, "old", &host);
                    let doc = input("session-start", "new", &json!({ "source": "clear" }));
                    run_hook(env.home(), "session-start", &doc, Some(host.pid()));
                    let out = watch.finish();
                    (env, host, out)
                }

                #[test]
                fn exits_0_without_waking() {
                    let (_env, _host, out) = moved();
                    assert_quiet(&out);
                }

                #[test]
                fn the_new_session_keeps_the_host() {
                    let (env, host, _out) = moved();
                    let (body, code) =
                        agent(&env, "new", &host, &["acquire", "rig", "--for", "9m"]);
                    assert_eq!(code, Some(0), "{body}");
                    thread::sleep(Duration::from_secs(4));
                    let (mine, _) = agent(&env, "new", &host, &["leases", "--mine"]);
                    assert_eq!(mine["leases"].as_array().unwrap().len(), 1, "{mine}");
                }
            }

            mod on_session_end_for_clear {
                use super::*;

                #[test]
                fn exits_0_without_waking() {
                    let env = Env::new();
                    seed(&env);
                    let host = Host::spawn();
                    holds(&env, "old", &host);
                    let watch = Watch::start(&env, "old", &host, false);
                    until_armed(&env, "old", &host);
                    let end = input("session-end", "old", &json!({ "reason": "clear" }));
                    run_hook(env.home(), "session-end", &end, Some(host.pid()));
                    let start = input("session-start", "new", &json!({ "source": "clear" }));
                    run_hook(env.home(), "session-start", &start, Some(host.pid()));
                    assert_quiet(&watch.finish());
                }
            }

            mod on_a_watched_session_running_clerk_wait {
                use super::*;

                const NO_WAIT_NEEDED: &str =
                    "The clerk's Stop hook watches this session; no `clerk wait` is needed.";

                #[test]
                fn exits_0_at_once_saying_no_clerk_wait_is_needed() {
                    let env = Env::new();
                    seed(&env);
                    let host = Host::spawn();
                    holds(&env, "s1", &host);
                    let mut watch = Watch::start(&env, "s1", &host, false);
                    until_armed(&env, "s1", &host);
                    let started = Instant::now();
                    let (body, code) = agent(&env, "s1", &host, &["wait"]);
                    assert_eq!(code, Some(0), "{body}");
                    assert!(started.elapsed() < Duration::from_secs(4), "{body}");
                    assert_eq!(body["summary"][0], NO_WAIT_NEEDED, "{body}");
                    assert!(watch.running());
                }

                #[test]
                fn arms_nothing_and_leaves_the_watcher_its_arm() {
                    let env = Env::new();
                    seed(&env);
                    let host = Host::spawn();
                    holds(&env, "s1", &host);
                    let mut watch = Watch::start(&env, "s1", &host, false);
                    until_armed(&env, "s1", &host);
                    let (body, _) = agent(&env, "s1", &host, &["wait", "--follow"]);
                    assert!(body.get("armed").is_none(), "{body}");
                    assert!(armed(&env, "s1", &host));
                    assert!(watch.running());
                }

                #[test]
                fn says_the_clerk_wakes_the_agent() {
                    let env = Env::new();
                    seed(&env);
                    let host = Host::spawn();
                    holds(&env, "s1", &host);
                    let _watch = Watch::start(&env, "s1", &host, false);
                    until_armed(&env, "s1", &host);
                    let (body, _) = agent(&env, "s1", &host, &["wait"]);
                    let next = body["next"].as_str().unwrap();
                    assert!(next.contains("wakes you"), "{body}");
                    assert!(!next.contains("keep one"), "{body}");
                }
            }

            mod on_a_watcher_turned_away_by_a_running_clerk_wait {
                use super::*;

                const NO_WAIT_NEEDED: &str =
                    "The clerk's Stop hook watches this session; no `clerk wait` is needed.";

                #[test]
                fn the_next_clerk_wait_says_no_wait_is_needed() {
                    let env = Env::new();
                    seed(&env);
                    let host = Host::spawn();
                    holds(&env, "s1", &host);
                    let mut plain = Command::new(env!("CARGO_BIN_EXE_clerk"))
                        .args(["--json", "wait"])
                        .env("CLERK_HOME", env.home())
                        .env(SESSION_VAR, "s1")
                        .env(CLAUDE_PID, host.pid().to_string())
                        .current_dir(env.dir("p"))
                        .stdout(Stdio::null())
                        .spawn()
                        .unwrap();
                    until_armed(&env, "s1", &host);
                    let watch = Watch::start(&env, "s1", &host, false);
                    assert_quiet(&watch.finish());
                    let (body, code) = agent(&env, "s1", &host, &["wait", "--timeout", "1s"]);
                    let _ = plain.kill();
                    let _ = plain.wait();
                    assert_eq!(code, Some(0), "{body}");
                    assert_eq!(body["summary"][0], NO_WAIT_NEEDED, "{body}");
                }
            }

            mod on_an_unwatched_session_running_clerk_wait {
                use super::*;

                #[test]
                fn waits_and_tells_the_agent_to_keep_one_running() {
                    let env = Env::new();
                    seed(&env);
                    let host = Host::spawn();
                    holds(&env, "s1", &host);
                    let (body, code) = agent(&env, "s1", &host, &["wait", "--timeout", "1s"]);
                    assert_eq!(code, Some(0), "{body}");
                    assert_eq!(
                        body["summary"][0], "No notices arrived before --timeout.",
                        "{body}"
                    );
                    assert!(
                        body["next"].as_str().unwrap().contains("keep one"),
                        "{body}"
                    );
                }
            }

            mod on_leases_mine {
                use super::*;

                fn watched(env: &Env, session: &str, host: &Host) -> Value {
                    agent(env, session, host, &["leases", "--mine"]).0["watched"].clone()
                }

                #[test]
                fn reports_watched_true_while_a_watcher_is_armed() {
                    let env = Env::new();
                    seed(&env);
                    let host = Host::spawn();
                    holds(&env, "s1", &host);
                    let _watch = Watch::start(&env, "s1", &host, false);
                    until_armed(&env, "s1", &host);
                    assert_eq!(watched(&env, "s1", &host), json!(true));
                }

                #[test]
                fn reports_watched_false_without_a_watcher() {
                    let env = Env::new();
                    seed(&env);
                    let host = Host::spawn();
                    holds(&env, "s1", &host);
                    assert_eq!(watched(&env, "s1", &host), json!(false));
                }

                #[test]
                fn the_new_session_after_clear_is_not_watched() {
                    let env = Env::new();
                    seed(&env);
                    let host = Host::spawn();
                    holds(&env, "old", &host);
                    let watch = Watch::start(&env, "old", &host, false);
                    until_armed(&env, "old", &host);
                    let end = input("session-end", "old", &json!({ "reason": "clear" }));
                    run_hook(env.home(), "session-end", &end, Some(host.pid()));
                    let start = input("session-start", "new", &json!({ "source": "clear" }));
                    run_hook(env.home(), "session-start", &start, Some(host.pid()));
                    drop(watch);
                    holds(&env, "new", &host);
                    assert_eq!(watched(&env, "new", &host), json!(false));
                }
            }

            mod on_an_expiry_warning {
                use super::*;

                #[test]
                fn uncontended_is_acknowledged_without_waking() {
                    let env = Env::new();
                    seed(&env);
                    let host = Host::spawn();
                    let (body, code) =
                        agent(&env, "s1", &host, &["acquire", "board", "--for", "5s"]);
                    assert_eq!(code, Some(0), "{body}");
                    let mut watch = Watch::start(&env, "s1", &host, false);
                    until_armed(&env, "s1", &host);
                    thread::sleep(Duration::from_secs(8));
                    assert!(watch.running());
                }

                #[test]
                fn contended_wakes() {
                    let env = Env::new();
                    seed(&env);
                    let (host, other) = (Host::spawn(), Host::spawn());
                    let (body, code) =
                        agent(&env, "s1", &host, &["acquire", "board", "--for", "5s"]);
                    assert_eq!(code, Some(0), "{body}");
                    let (body, code) =
                        agent(&env, "s2", &other, &["acquire", "board", "--for", "9m"]);
                    assert_eq!(code, Some(6), "{body}");
                    let text = wake(&Watch::start(&env, "s1", &host, false).finish());
                    assert!(text.contains("expiry_warning"), "{text}");
                }

                #[test]
                fn clerk_wait_still_prints_an_uncontended_one() {
                    let env = Env::new();
                    seed(&env);
                    let host = Host::spawn();
                    let (body, code) =
                        agent(&env, "s1", &host, &["acquire", "board", "--for", "5s"]);
                    assert_eq!(code, Some(0), "{body}");
                    let (body, code) = agent(&env, "s1", &host, &["wait", "--timeout", "9s"]);
                    assert_eq!(code, Some(0), "{body}");
                    assert_eq!(body["notices"][0]["kind"], "expiry_warning", "{body}");
                }
            }

            mod on_a_notice_a_hook_already_showed {
                use super::*;

                #[test]
                fn does_not_wake_for_it_again() {
                    let env = Env::new();
                    seed(&env);
                    seed_rig(&env);
                    let (host, other) = (Host::spawn(), Host::spawn());
                    holds(&env, "s1", &host);
                    let (body, code) = agent(&env, "s1", &host, &["acquire", "rig", "--for", "9m"]);
                    assert_eq!(code, Some(0), "{body}");
                    override_it(&env, &other);
                    assert!(context_of(&pre_tool_use(&env, "s1", &host)).contains("overridden"));
                    let mut watch = Watch::start(&env, "s1", &host, false);
                    thread::sleep(Duration::from_secs(4));
                    assert!(watch.running());
                }

                #[test]
                fn still_claims_and_wakes_for_an_offer() {
                    let env = Env::new();
                    seed(&env);
                    let other = Host::spawn();
                    let _ = offered_to_s2(&env, &other);
                    assert!(context_of(&pre_tool_use(&env, "s2", &other)).contains("offered"));
                    wake(&Watch::start(&env, "s2", &other, false).finish());
                    let (mine, _) = agent(&env, "s2", &other, &["leases", "--mine"]);
                    assert_eq!(mine["leases"][0]["state"], "held", "{mine}");
                }
            }

            mod on_the_daemon_dying_during_a_claim {
                use super::*;

                #[test]
                fn still_claims_and_wakes() {
                    let env = Env::new();
                    seed(&env);
                    let other = Host::spawn();
                    let _ = offered_to_s2(&env, &other);
                    let pid = env.ok(&["daemon", "status"])["pid"].to_string();
                    let doc = input("watch", "s2", &json!({ "stop_hook_active": false }));
                    let watch = Watch::with_vars(
                        &env,
                        &doc,
                        &other,
                        &[("CLERK_TEST_CLAIM_DELAY_MS", "2000")],
                    );
                    thread::sleep(Duration::from_secs(1));
                    let killed = Command::new("kill").args(["-9", &pid]).status().unwrap();
                    assert!(killed.success());
                    wake(&watch.finish());
                    let (mine, _) = agent(&env, "s2", &other, &["leases", "--mine"]);
                    assert_eq!(mine["leases"][0]["state"], "held", "{mine}");
                }
            }

            mod on_sigterm {
                use super::*;

                #[test]
                fn gives_up_its_arm_and_exits_0() {
                    let env = Env::new();
                    seed(&env);
                    let host = Host::spawn();
                    holds(&env, "s1", &host);
                    let watch = Watch::start(&env, "s1", &host, false);
                    until_armed(&env, "s1", &host);
                    let status = Command::new("kill")
                        .args(["-TERM", &watch.pid().to_string()])
                        .status()
                        .unwrap();
                    assert!(status.success());
                    assert_quiet(&watch.finish());
                    assert!(!armed(&env, "s1", &host));
                }
            }

            mod on_a_daemon_restart {
                use super::*;

                #[test]
                fn keeps_waiting_and_still_wakes() {
                    let env = Env::new();
                    seed(&env);
                    let (host, other) = (Host::spawn(), Host::spawn());
                    holds(&env, "s1", &host);
                    let mut watch = Watch::start(&env, "s1", &host, false);
                    until_armed(&env, "s1", &host);
                    env.ok(&["daemon", "restart"]);
                    until_armed(&env, "s1", &host);
                    assert!(watch.running());
                    override_it(&env, &other);
                    assert!(wake(&watch.finish()).contains("overridden"));
                }
            }

            mod on_a_deliberate_daemon_stop {
                use super::*;

                #[test]
                fn exits_0_without_waking() {
                    let env = Env::new();
                    seed(&env);
                    let host = Host::spawn();
                    holds(&env, "s1", &host);
                    let watch = Watch::start(&env, "s1", &host, false);
                    until_armed(&env, "s1", &host);
                    env.ok(&["daemon", "stop"]);
                    assert_quiet(&watch.finish());
                }
            }
        }

        mod get_lease {
            use super::*;

            fn contended(env: &Env, lease: &str) -> Value {
                let caller = leclerk::model::Caller {
                    holder: leclerk::model::HolderRef::AgentSession {
                        session_id: "s1".to_owned(),
                    },
                    project: None,
                    override_reason: None,
                };
                let args = json!({ "lease_id": lease });
                env.rpc("get_lease", &caller, args).unwrap()["contended"].clone()
            }

            #[test]
            fn on_someone_queued_answers_contended_true() {
                let env = Env::new();
                seed(&env);
                let (host, other) = (Host::spawn(), Host::spawn());
                let lease = holds(&env, "s1", &host);
                let (body, code) = agent(&env, "s2", &other, &["acquire", "board", "--for", "9m"]);
                assert_eq!(code, Some(6), "{body}");
                assert_eq!(contended(&env, &lease), json!(true));
            }

            #[test]
            fn on_nobody_queued_answers_contended_false() {
                let env = Env::new();
                seed(&env);
                let host = Host::spawn();
                let lease = holds(&env, "s1", &host);
                assert_eq!(contended(&env, &lease), json!(false));
            }
        }

        mod session_end {
            use super::*;

            fn end(env: &Env, session: &str, host: &Host, reason: &str) {
                let doc = input("session-end", session, &json!({ "reason": reason }));
                let (out, took) = run_hook(env.home(), "session-end", &doc, Some(host.pid()));
                assert_silent_within(&out, took, END_BUDGET, reason);
            }

            #[test]
            fn on_any_reason_from_the_host_the_lease_ends_at_once() {
                let env = Env::new();
                seed(&env);
                let host = Host::spawn();
                holds(&env, "s1", &host);
                end(&env, "s1", &host, "clear");
                assert_eq!(live_leases(&env), 0);
            }

            #[test]
            fn from_a_process_that_is_not_the_host_nothing_changes() {
                let env = Env::new();
                seed(&env);
                let host = Host::spawn();
                let other = Host::spawn();
                holds(&env, "s1", &host);
                end(&env, "s1", &other, "prompt_input_exit");
                assert_eq!(live_leases(&env), 1);
            }
        }
    }
}
