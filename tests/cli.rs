mod common;

use std::fs;
use std::io::Write;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::UnixListener;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::{Duration, Instant};

use assert_cmd::Command;
use fs4::fs_std::FileExt;
use leclerk::client::{ApiError, Client};
use leclerk::config::Paths;
use leclerk::model::{Caller, HolderRef};
use leclerk::scope::ProjectResolver;
use serde_json::{Value, json};

use common::{AgentHosts, TestEnv};

/// Upper bound for one command; generous so a loaded machine never flakes.
const PATIENCE: Duration = Duration::from_secs(30);
/// The variable that marks an agent session.
const SESSION_VAR: &str = "CLAUDE_CODE_SESSION_ID";
const CLAUDE_PID: &str = "CLAUDE_PID";

// ---------------------------------------------------------------------------
// Harness
// ---------------------------------------------------------------------------

/// A private clerk home. Dropping it stops the daemon its commands started.
struct Env {
    env: TestEnv,
    hosts: AgentHosts,
}

impl Env {
    fn new() -> Self {
        Self {
            env: TestEnv::new(),
            hosts: AgentHosts::default(),
        }
    }

    fn home(&self) -> &Path {
        self.env.home()
    }

    fn paths(&self) -> Paths {
        let home = self.home().to_path_buf();
        Paths::from_lookup(move |k| (k == "CLERK_HOME").then(|| home.clone().into_os_string()))
            .unwrap()
    }

    /// A clerk command run by the user: no agent session, stdin closed.
    fn cmd(&self) -> Command {
        let mut cmd = self.env.cmd();
        cmd.env_remove(SESSION_VAR)
            .env_remove(CLAUDE_PID)
            .timeout(PATIENCE);
        cmd
    }

    /// A clerk command run by agent session `session` in `cwd`, hosted by
    /// this test process (alive for the whole test).
    fn agent(&self, session: &str, cwd: &Path) -> Command {
        let mut cmd = self.cmd();
        cmd.arg("--json")
            .env(SESSION_VAR, session)
            .env(CLAUDE_PID, std::process::id().to_string())
            .current_dir(cwd);
        cmd
    }

    /// As [`Env::agent`], without `--json`: the agent's default Markdown.
    fn agent_md(&self, session: &str, cwd: &Path) -> Command {
        let mut cmd = self.cmd();
        cmd.env(SESSION_VAR, session)
            .env(CLAUDE_PID, std::process::id().to_string())
            .current_dir(cwd);
        cmd
    }

    /// A clerk command run by agent session `session` in `cwd` without
    /// `CLAUDE_PID` (Claude Code older than 2.1.214).
    fn agent_without_pid(&self, session: &str, cwd: &Path) -> Command {
        let mut cmd = self.cmd();
        cmd.arg("--json").env(SESSION_VAR, session).current_dir(cwd);
        cmd
    }

    /// The pid of a process of its own running agent session `session`,
    /// for a test in which this test process runs another session.
    fn own_host(&self, session: &str, cwd: &Path) -> u32 {
        self.hosts.of(&agent_caller(session, cwd)).unwrap().pid
    }

    /// Run `args` as the user; assert success and parse stdout as JSON.
    fn ok(&self, args: &[&str]) -> Value {
        json_of(self.cmd().args(args))
    }

    /// A fresh directory below the home, standing for a project.
    fn dir(&self, name: &str) -> PathBuf {
        let dir = self.home().join("projects").join(name);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// True once a daemon has served this home.
    fn daemon_started(&self) -> bool {
        self.paths().socket.exists() || self.paths().db.exists()
    }

    /// Run the shell snippet `sh` under `script`, so clerk's stdin and
    /// stdout are a terminal. `$CLERK` names the clerk binary. Returns
    /// what the terminal showed.
    fn tty(&self, sh: &str) -> String {
        let out = Command::new("script")
            .args(["-qec", sh, "/dev/null"])
            .env("CLERK", env!("CARGO_BIN_EXE_clerk"))
            .env("CLERK_HOME", self.home())
            .env("NO_COLOR", "1")
            .env_remove(SESSION_VAR)
            .env_remove(CLAUDE_PID)
            .timeout(PATIENCE)
            .output()
            .unwrap();
        String::from_utf8_lossy(&out.stdout).replace("\r\n", "\n")
    }

    /// Call the daemon directly, for set-up the CLI cannot do yet.
    fn rpc(&self, method: &str, caller: &Caller, args: Value) -> Result<Value, ApiError> {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        runtime.block_on(async {
            let client = Client::connect(&self.paths())
                .await
                .expect("daemon runs")
                .with_host(self.hosts.of(caller));
            client.call(method, caller, args).await
        })
    }
}

impl Drop for Env {
    fn drop(&mut self) {
        let _ = std::process::Command::new(env!("CARGO_BIN_EXE_clerk"))
            .args(["daemon", "stop"])
            .env("CLERK_HOME", self.home())
            .env_remove(SESSION_VAR)
            .env_remove(CLAUDE_PID)
            .stdin(Stdio::null())
            .output();
    }
}

/// Run `cmd`, assert it succeeded and parse its stdout as one JSON value.
fn json_of(cmd: &mut Command) -> Value {
    let out = cmd.output().unwrap();
    assert!(out.status.success(), "{out:?}");
    serde_json::from_slice(&out.stdout).unwrap_or_else(|e| panic!("{e}: {out:?}"))
}

/// Run `cmd`, assert its exit code and parse stdout as a JSON error.
fn error_of(cmd: &mut Command, code: i32) -> Value {
    let out = cmd.output().unwrap();
    assert_eq!(out.status.code(), Some(code), "{out:?}");
    let body: Value =
        serde_json::from_slice(&out.stdout).unwrap_or_else(|e| panic!("{e}: {out:?}"));
    body["error"].clone()
}

fn user(tag: &str) -> Caller {
    Caller {
        holder: HolderRef::User { tag: tag.into() },
        project: None,
        override_reason: None,
    }
}

fn agent_caller(session: &str, cwd: &Path) -> Caller {
    Caller {
        holder: HolderRef::AgentSession {
            session_id: session.into(),
        },
        project: Some(ProjectResolver::resolve(cwd).unwrap()),
        override_reason: None,
    }
}

fn acquire(env: &Env, caller: &Caller, resource: &str) -> Value {
    env.rpc(
        "acquire",
        caller,
        json!({"target": {"resource": resource}, "duration_ms": 600_000, "purpose": "flash it"}),
    )
    .unwrap()
}

/// A user-scope generic resource `id` with one unit `u1` keyed `key`.
fn seed(env: &Env, id: &str, key: &str) {
    env.ok(&[
        "resource",
        "create",
        id,
        "--type",
        "generic",
        "--description",
        "A test board",
        "--tag",
        "esp32,thread",
    ]);
    env.ok(&[
        "unit",
        "add",
        id,
        "u1",
        "--key",
        key,
        "--description",
        "The left one",
    ]);
}

/// The fields of a resource that do not depend on when it was made.
fn stable(resource: &Value) -> Value {
    let mut r = resource.clone();
    r.as_object_mut().unwrap().remove("created_at");
    for unit in r["units"].as_array_mut().unwrap() {
        unit.as_object_mut().unwrap().remove("created_at");
    }
    r
}

fn canonical(dir: &Path) -> String {
    dir.canonicalize().unwrap().to_string_lossy().into_owned()
}

/// Hold the daemon lock and a socket nobody serves, as a wedged daemon
/// would.
fn wedge(paths: &Paths) -> (fs::File, UnixListener) {
    fs::create_dir_all(paths.socket.parent().unwrap()).unwrap();
    let mut lock = fs::File::create(&paths.lock).unwrap();
    assert!(FileExt::try_lock_exclusive(&lock).unwrap());
    lock.write_all(format!("{}\n", std::process::id()).as_bytes())
        .unwrap();
    let listener = UnixListener::bind(&paths.socket).unwrap();
    (lock, listener)
}

/// A `CLERK_HOME` below `env` that cannot be written to.
fn unwritable_home(env: &Env) -> PathBuf {
    let home = env.home().join("readonly");
    fs::create_dir_all(&home).unwrap();
    fs::set_permissions(&home, fs::Permissions::from_mode(0o555)).unwrap();
    home
}

fn restore(home: &Path) {
    fs::set_permissions(home, fs::Permissions::from_mode(0o755)).unwrap();
}

/// Project resources in alpha (`sess-a`) and beta (`sess-b`), each with
/// one unit `u`. Returns the two project directories.
fn two_projects(env: &Env, alpha_id: &str, beta_id: &str) -> (PathBuf, PathBuf) {
    let (a, b) = (env.dir("alpha"), env.dir("beta"));
    for (session, dir, id, key) in [
        ("sess-a", &a, alpha_id, "k-a"),
        ("sess-b", &b, beta_id, "k-b"),
    ] {
        json_of(env.agent(session, dir).args([
            "resource", "create", id, "--type", "generic", "--scope", "project",
        ]));
        json_of(
            env.agent(session, dir)
                .args(["unit", "add", id, "u", "--key", key]),
        );
    }
    (a, b)
}

/// Project alpha's resource `probe` with unit `u`, made by agent session
/// `sess-a`; returns alpha's `--scope` value, `project:<path>`.
fn alpha_probe(env: &Env) -> String {
    let dir = env.dir("alpha");
    json_of(env.agent("sess-a", &dir).args([
        "resource", "create", "probe", "--type", "generic", "--scope", "project",
    ]));
    json_of(
        env.agent("sess-a", &dir)
            .args(["unit", "add", "probe", "u", "--key", "k-a"]),
    );
    format!("project:{}", canonical(&dir))
}

/// The values of `key` in a JSON array, as strings.
fn strings(list: &Value, key: &str) -> Vec<String> {
    list.as_array()
        .unwrap()
        .iter()
        .map(|item| item[key].as_str().unwrap().to_owned())
        .collect()
}

/// A process keeping `path` open that does not descend from this test
/// process, so that no agent session of these tests (whose `CLAUDE_PID` is
/// this process) counts it as its own: a shell starts it in the background
/// and exits, and it is re-parented. Killed on drop.
struct Orphan(u32);

impl Orphan {
    fn open(path: &Path) -> Self {
        Self::open_in(path, None)
    }

    /// As [`Orphan::open`], started by agent session `session`: its
    /// environment names it, as a bench an agent backgrounds with `&`
    /// inherits it. `None` leaves the variable unset.
    fn open_in(path: &Path, session: Option<&str>) -> Self {
        let mut sh = std::process::Command::new("sh");
        match session {
            Some(id) => sh.env(SESSION_VAR, id),
            None => sh.env_remove(SESSION_VAR),
        };
        let out = sh
            .arg("-c")
            .arg("exec 3<\"$1\"; sleep 300 >/dev/null 2>&1 & echo $!")
            .arg("sh")
            .arg(path)
            .output()
            .unwrap();
        let pid: u32 = String::from_utf8(out.stdout)
            .unwrap()
            .trim()
            .parse()
            .unwrap();
        let deadline = Instant::now() + PATIENCE;
        while fs::read_to_string(format!("/proc/{pid}/comm")).is_ok_and(|c| c.trim() != "sleep") {
            assert!(Instant::now() < deadline, "the opener never ran sleep");
            std::thread::sleep(Duration::from_millis(10));
        }
        Self(pid)
    }
}

impl Drop for Orphan {
    fn drop(&mut self) {
        // SAFETY: `kill` has no memory-safety preconditions.
        unsafe {
            libc::kill(libc::pid_t::try_from(self.0).unwrap(), libc::SIGKILL);
        }
    }
}

// ---------------------------------------------------------------------------
// Behaviour
// ---------------------------------------------------------------------------

mod cli {
    use super::*;

    mod output {
        use super::*;

        mod on_stdout_tty {
            use super::*;

            #[test]
            fn prints_human_text() {
                let env = Env::new();
                seed(&env, "board", "k1");
                let shown = env.tty("\"$CLERK\" resources");
                assert!(shown.contains("board"), "{shown}");
                assert!(shown.contains("A test board"), "{shown}");
                assert!(
                    serde_json::from_str::<Value>(shown.trim()).is_err(),
                    "{shown}"
                );
            }
        }

        mod on_json_flag {
            use super::*;

            #[test]
            fn emits_json_on_a_tty() {
                let env = Env::new();
                seed(&env, "board", "k1");
                let shown = env.tty("\"$CLERK\" resources --json");
                let body: Value = serde_json::from_str(shown.trim()).unwrap();
                assert_eq!(body[0]["id"], "board");
            }
        }

        mod on_non_tty {
            use super::*;

            #[test]
            fn emits_json_only_on_stdout() {
                let env = Env::new();
                seed(&env, "board", "k1");
                let body = env.ok(&["resources"]);
                assert_eq!(body[0]["id"], "board");
            }

            #[test]
            fn logs_never_reach_stdout() {
                let env = Env::new();
                let home = unwritable_home(&env);
                let out = env
                    .cmd()
                    .env("CLERK_HOME", &home)
                    .arg("status")
                    .output()
                    .unwrap();
                restore(&home);
                let body: Value = serde_json::from_slice(&out.stdout).unwrap();
                assert_eq!(body["error"]["code"], "daemon_unavailable");
                let stderr = String::from_utf8_lossy(&out.stderr);
                assert!(stderr.contains("cannot start the clerk daemon"), "{stderr}");
            }
        }
    }

    mod usage_errors {
        use super::*;

        /// The MCP server was removed (agents use the CLI).
        #[test]
        fn mcp_is_not_a_command() {
            let env = Env::new();
            let error = error_of(env.cmd().arg("mcp"), 2);
            assert_eq!(error["code"], "usage_error", "{error}");
        }

        mod on_unknown_flag_without_a_tty {
            use super::*;

            #[test]
            fn prints_a_json_error_and_exits_2() {
                let env = Env::new();
                let error = error_of(env.cmd().args(["status", "--bogus"]), 2);
                assert_eq!(error["code"], "usage_error");
                assert!(
                    error["message"].as_str().unwrap().contains("--bogus"),
                    "{error}"
                );
            }
        }

        mod on_missing_value_with_json_flag_on_a_tty {
            use super::*;

            #[test]
            fn prints_a_json_error() {
                let env = Env::new();
                let shown = env.tty("\"$CLERK\" --json log --action; echo \"exit=$?\"");
                let (json_text, exit) = shown.trim().rsplit_once('\n').unwrap();
                let body: Value = serde_json::from_str(json_text.trim()).unwrap();
                assert_eq!(body["error"]["code"], "usage_error");
                assert_eq!(exit, "exit=2");
            }
        }

        mod on_unknown_flag_on_a_tty {
            use super::*;

            #[test]
            fn prints_clap_text() {
                let env = Env::new();
                let shown = env.tty("\"$CLERK\" status --bogus");
                assert!(shown.contains("unexpected argument '--bogus'"), "{shown}");
                assert!(serde_json::from_str::<Value>(shown.trim()).is_err());
            }
        }

        mod on_help {
            use super::*;

            #[test]
            fn prints_help_text_even_without_a_tty() {
                let env = Env::new();
                let out = env.cmd().args(["status", "--help"]).output().unwrap();
                assert_eq!(out.status.code(), Some(0), "{out:?}");
                assert!(String::from_utf8_lossy(&out.stdout).contains("Usage: clerk status"));
            }

            #[test]
            fn wait_help_describes_markdown_blocks_and_json_lines_only_with_json() {
                let env = Env::new();
                let out = env.cmd().args(["wait", "--help"]).output().unwrap();
                let text = String::from_utf8_lossy(&out.stdout).replace('\n', " ");
                let text = text.split_whitespace().collect::<Vec<_>>().join(" ");
                assert!(text.contains("Markdown block per notice"), "{text}");
                assert!(text.contains("JSON lines with --json"), "{text}");
                assert!(!text.contains("print one JSON line per notice"), "{text}");
            }
        }
    }

    mod inventory {
        use super::*;

        mod resource_create {
            use super::*;

            mod on_flags {
                use super::*;

                #[test]
                fn sends_every_flag_to_create_resource() {
                    let env = Env::new();
                    let body = env.ok(&[
                        "resource",
                        "create",
                        "probe",
                        "--type",
                        "device",
                        "--description",
                        "A debug probe",
                        "--usage",
                        "Flash with {unit.path}",
                        "--tag",
                        "swd,arm",
                        "--tag",
                        "probe",
                        "--health",
                        "exists,accessible",
                        "--health-command",
                        "true",
                    ]);
                    let r = &body["resource"];
                    assert_eq!(r["id"], "probe");
                    assert_eq!(r["type"], "device");
                    assert_eq!(r["description"], "A debug probe");
                    assert_eq!(r["usage"], "Flash with {unit.path}");
                    assert_eq!(r["tags"], json!(["arm", "probe", "swd"]));
                    assert_eq!(
                        r["health"],
                        json!([{"builtin": "exists"}, {"builtin": "accessible"}, {"custom": "true"}])
                    );
                }

                #[test]
                fn defaults_to_user_scope() {
                    let env = Env::new();
                    let body = env.ok(&["resource", "create", "probe", "--type", "generic"]);
                    assert_eq!(body["resource"]["scope"], "user");
                }

                #[test]
                fn leaves_health_at_the_type_default_without_health_flags() {
                    let env = Env::new();
                    let body = env.ok(&["resource", "create", "probe", "--type", "generic"]);
                    assert_eq!(body["resource"]["health"], Value::Null);
                }
            }

            mod on_agent_session_without_scope {
                use super::*;

                #[test]
                fn defaults_to_the_sessions_project() {
                    let env = Env::new();
                    let dir = env.dir("alpha");
                    let body = json_of(
                        env.agent("sess-1", &dir)
                            .args(["resource", "create", "probe", "--type", "generic"]),
                    );
                    assert_eq!(
                        body["resource"]["scope"],
                        json!({"project": canonical(&dir)})
                    );
                }
            }

            mod on_user_without_scope_inside_a_project {
                use super::*;

                #[test]
                fn defaults_to_user_scope() {
                    let env = Env::new();
                    let dir = env.dir("alpha");
                    let body = json_of(
                        env.cmd()
                            .current_dir(&dir)
                            .args(["resource", "create", "probe", "--type", "generic"]),
                    );
                    assert_eq!(body["resource"]["scope"], "user");
                }
            }

            mod on_scope_project {
                use super::*;

                #[test]
                fn uses_the_callers_project() {
                    let env = Env::new();
                    let dir = env.dir("alpha");
                    let body = json_of(env.cmd().current_dir(&dir).args([
                        "resource", "create", "probe", "--type", "generic", "--scope", "project",
                    ]));
                    assert_eq!(
                        body["resource"]["scope"],
                        json!({"project": canonical(&dir)})
                    );
                }
            }

            mod on_scope_project_without_project {
                use super::*;

                #[test]
                fn exits_2_without_daemon_call() {
                    let env = Env::new();
                    let base = env.dir("base");
                    // The working directory is gone by the time clerk runs.
                    let out = Command::new("sh")
                        .current_dir(&base)
                        .env("CLERK", env!("CARGO_BIN_EXE_clerk"))
                        .env("CLERK_HOME", env.home())
                        .env_remove(SESSION_VAR)
                        .env_remove(CLAUDE_PID)
                        .args([
                            "-c",
                            "mkdir gone && cd gone && rmdir ../gone && exec \"$CLERK\" resource \
                             create probe --type generic --scope project",
                        ])
                        .timeout(PATIENCE)
                        .output()
                        .unwrap();
                    assert_eq!(out.status.code(), Some(2), "{out:?}");
                    let body: Value = serde_json::from_slice(&out.stdout).unwrap();
                    assert!(
                        body["error"]["message"]
                            .as_str()
                            .unwrap()
                            .contains("project"),
                        "{body}"
                    );
                    assert!(!env.daemon_started());
                }
            }

            mod on_usage_file {
                use super::*;

                #[test]
                fn sends_the_file_contents() {
                    let env = Env::new();
                    let file = env.home().join("usage.md");
                    fs::write(&file, "# Probe\n\nUse {unit.identity_key}.\n").unwrap();
                    let body = env.ok(&[
                        "resource",
                        "create",
                        "probe",
                        "--type",
                        "generic",
                        "--usage-file",
                        file.to_str().unwrap(),
                    ]);
                    assert_eq!(
                        body["resource"]["usage"],
                        "# Probe\n\nUse {unit.identity_key}.\n"
                    );
                }
            }
        }

        mod on_duplicate_in_scope {
            use super::*;

            #[test]
            fn exits_4_with_error_json() {
                let env = Env::new();
                seed(&env, "board", "k1");
                let error = error_of(
                    env.cmd()
                        .args(["unit", "add", "board", "u2", "--key", "k1"]),
                    4,
                );
                assert_eq!(error["code"], "duplicate_in_scope");
                assert_eq!(error["details"]["unit"], "u1");
            }

            /// An unplugged board: another board on its old node is not it.
            #[test]
            fn an_unplugged_device_does_not_match_its_old_node() {
                let env = Env::new();
                let dir = env.dir("dev");
                let (node, link) = (dir.join("node"), dir.join("by-id"));
                std::fs::write(&node, "").unwrap();
                std::os::unix::fs::symlink(&node, &link).unwrap();
                json_of(
                    env.cmd()
                        .args(["resource", "create", "board", "--type", "device"]),
                );
                json_of(env.cmd().args([
                    "unit",
                    "add",
                    "board",
                    "u1",
                    "--path",
                    link.to_str().unwrap(),
                ]));
                // Unplugged: its by-id link is gone; another board gets the node.
                std::fs::remove_file(&link).unwrap();
                let body = json_of(env.cmd().args([
                    "unit",
                    "add",
                    "board",
                    "u2",
                    "--path",
                    node.to_str().unwrap(),
                ]));
                assert_eq!(body["unit"]["id"], "u2", "{body}");
            }

            /// An unplugged unit still matches a new unit with its own path.
            #[test]
            fn an_unplugged_device_still_matches_its_own_path() {
                let env = Env::new();
                let dir = env.dir("dev");
                let link = dir.join("by-id");
                json_of(
                    env.cmd()
                        .args(["resource", "create", "board", "--type", "device"]),
                );
                json_of(env.cmd().args([
                    "unit",
                    "add",
                    "board",
                    "u1",
                    "--path",
                    link.to_str().unwrap(),
                ]));
                let error = error_of(
                    env.cmd().args([
                        "unit",
                        "add",
                        "board",
                        "u2",
                        "--path",
                        link.to_str().unwrap(),
                    ]),
                    4,
                );
                assert_eq!(error["code"], "duplicate_in_scope");
            }

            /// A board replugged elsewhere: its registered path now leads to
            /// another node, and its old node is not it any more.
            #[test]
            fn a_moved_device_does_not_match_its_old_node() {
                let env = Env::new();
                let dir = env.dir("dev");
                let (old, new, link) = (dir.join("old"), dir.join("new"), dir.join("by-id"));
                std::fs::write(&old, "").unwrap();
                std::fs::write(&new, "").unwrap();
                std::os::unix::fs::symlink(&old, &link).unwrap();
                json_of(
                    env.cmd()
                        .args(["resource", "create", "board", "--type", "device"]),
                );
                json_of(env.cmd().args([
                    "unit",
                    "add",
                    "board",
                    "u1",
                    "--path",
                    link.to_str().unwrap(),
                ]));
                std::fs::remove_file(&link).unwrap();
                std::os::unix::fs::symlink(&new, &link).unwrap();
                let body = json_of(env.cmd().args([
                    "unit",
                    "add",
                    "board",
                    "u2",
                    "--path",
                    old.to_str().unwrap(),
                ]));
                assert_eq!(body["unit"]["id"], "u2", "{body}");
            }
        }

        mod on_similar_in_other_project {
            use super::*;

            #[test]
            fn prints_warning_with_promotion_id() {
                let env = Env::new();
                let (a, b) = (env.dir("alpha"), env.dir("beta"));
                for (dir, id) in [(&a, "a-board"), (&b, "b-board")] {
                    json_of(env.cmd().current_dir(dir).args([
                        "resource", "create", id, "--type", "generic", "--scope", "project",
                    ]));
                }
                json_of(
                    env.cmd()
                        .current_dir(&a)
                        .args(["unit", "add", "a-board", "u", "--key", "k1"]),
                );
                let body = json_of(
                    env.cmd()
                        .current_dir(&b)
                        .args(["unit", "add", "b-board", "u", "--key", "k1"]),
                );
                let warning = &body["warnings"][0];
                assert_eq!(warning["kind"], "similar_in_other_project");
                assert_eq!(warning["project"], canonical(&a));
                assert_ne!(warning["promotion_id"].as_str().unwrap(), "");
            }
        }

        mod on_unknown_resource {
            use super::*;

            #[test]
            fn exits_3() {
                let env = Env::new();
                let error = error_of(env.cmd().args(["resource", "show", "ghost"]), 3);
                assert_eq!(error["code"], "not_found");
            }
        }

        mod on_invalid_value {
            use super::*;

            #[test]
            fn exits_2_with_the_daemons_code() {
                let env = Env::new();
                let error = error_of(
                    env.cmd().args([
                        "resource", "create", "probe", "--type", "generic", "--tag", "ESP32",
                    ]),
                    2,
                );
                assert_eq!(error["code"], "invalid_tag");
                assert_eq!(error["details"], json!({"tag": "ESP32"}));
            }
        }

        mod resource_update {
            use super::*;

            mod on_scope_flag {
                use super::*;

                #[test]
                fn changes_another_projects_resource() {
                    let env = Env::new();
                    let scope = alpha_probe(&env);
                    env.ok(&[
                        "resource",
                        "update",
                        "probe",
                        "--scope",
                        &scope,
                        "--description",
                        "moved",
                    ]);
                    let body = env.ok(&["resource", "show", "probe", "--scope", &scope]);
                    assert_eq!(body["description"], "moved");
                }

                #[test]
                fn agent_session_is_refused_exit_4() {
                    let env = Env::new();
                    let scope = alpha_probe(&env);
                    let dir = env.dir("alpha");
                    let error = error_of(
                        env.agent("sess-a", &dir).args([
                            "resource",
                            "update",
                            "probe",
                            "--scope",
                            &scope,
                            "--description",
                            "x",
                        ]),
                        4,
                    );
                    assert_eq!(error["code"], "scope_not_allowed");
                }
            }

            mod on_add_and_remove_tags {
                use super::*;

                #[test]
                fn applies_both_edits() {
                    let env = Env::new();
                    seed(&env, "board", "k1");
                    let body = env.ok(&[
                        "resource",
                        "update",
                        "board",
                        "--add-tag",
                        "zigbee,devboard",
                        "--remove-tag",
                        "thread",
                    ]);
                    assert_eq!(body["tags"], json!(["devboard", "esp32", "zigbee"]));
                }
            }
        }

        mod resource_delete {
            use super::*;

            mod on_scope_flag {
                use super::*;

                #[test]
                fn deletes_another_projects_resource() {
                    let env = Env::new();
                    let scope = alpha_probe(&env);
                    env.ok(&["unit", "remove", "probe", "u", "--scope", &scope]);
                    env.ok(&["resource", "delete", "probe", "--scope", &scope]);
                    error_of(
                        env.cmd()
                            .args(["resource", "show", "probe", "--scope", &scope]),
                        3,
                    );
                }
            }

            #[test]
            fn removes_the_resource() {
                let env = Env::new();
                env.ok(&["resource", "create", "probe", "--type", "generic"]);
                env.ok(&["resource", "delete", "probe"]);
                error_of(env.cmd().args(["resource", "show", "probe"]), 3);
            }
        }

        mod resource_list {
            use super::*;

            #[test]
            fn lists_only_resources_carrying_every_tag() {
                let env = Env::new();
                seed(&env, "board", "k1");
                env.ok(&[
                    "resource", "create", "other", "--type", "generic", "--tag", "esp32",
                ]);
                let body = env.ok(&["resource", "list", "--tag", "esp32", "--tag", "thread"]);
                let ids: Vec<&str> = body
                    .as_array()
                    .unwrap()
                    .iter()
                    .map(|r| r["id"].as_str().unwrap())
                    .collect();
                assert_eq!(ids, ["board"]);
            }
        }

        mod resource_show {
            use super::*;

            mod on_scope_flag {
                use super::*;

                #[test]
                fn shows_another_projects_resource() {
                    let env = Env::new();
                    let scope = alpha_probe(&env);
                    let body = env.ok(&["resource", "show", "probe", "--scope", &scope]);
                    assert_eq!(body["units"][0]["id"], "u", "{body}");
                }

                #[test]
                fn without_it_another_projects_resource_is_not_found() {
                    let env = Env::new();
                    alpha_probe(&env);
                    let error = error_of(env.cmd().args(["resource", "show", "probe"]), 3);
                    assert_eq!(error["code"], "not_found");
                }

                #[test]
                fn bad_scope_exits_2_without_daemon_call() {
                    let env = Env::new();
                    let error = error_of(
                        env.cmd()
                            .args(["resource", "show", "probe", "--scope", "everywhere"]),
                        2,
                    );
                    assert_eq!(error["code"], "usage_error");
                    assert!(!env.daemon_started());
                }
            }

            #[test]
            fn prints_the_raw_usage_template() {
                let env = Env::new();
                env.ok(&[
                    "resource",
                    "create",
                    "probe",
                    "--type",
                    "generic",
                    "--usage",
                    "Use key {unit.identity_key} carefully",
                ]);
                env.ok(&["unit", "add", "probe", "u1", "--key", "k9"]);
                let shown = env.tty("\"$CLERK\" resource show probe");
                assert!(
                    shown.contains("Use key {unit.identity_key} carefully"),
                    "{shown}"
                );
            }
        }

        mod unit_add {
            use super::*;

            mod on_scope_flag {
                use super::*;

                #[test]
                fn adds_to_another_projects_resource() {
                    let env = Env::new();
                    let scope = alpha_probe(&env);
                    env.ok(&[
                        "unit", "add", "probe", "u2", "--key", "k-2", "--scope", &scope,
                    ]);
                    let body = env.ok(&["resource", "show", "probe", "--scope", &scope]);
                    assert_eq!(strings(&body["units"], "id"), ["u", "u2"]);
                }
            }

            mod on_service_flags {
                use super::*;

                #[test]
                fn sends_service_settings() {
                    let env = Env::new();
                    env.ok(&["resource", "create", "api", "--type", "service"]);
                    let body = env.ok(&[
                        "unit",
                        "add",
                        "api",
                        "dev",
                        "--host",
                        "127.0.0.1",
                        "--port",
                        "18081",
                        "--listen",
                        "--scheme",
                        "http",
                        "--service-id",
                        "api-dev",
                        "--description",
                        "Dev server",
                    ]);
                    assert_eq!(
                        body["unit"]["settings"],
                        json!({"type": "service", "mode": "listen", "scheme": "http",
                               "host": "127.0.0.1", "port": 18081, "service_id": "api-dev"})
                    );
                    assert_eq!(body["unit"]["description"], "Dev server");
                }
            }

            mod on_device_flags {
                use super::*;

                #[test]
                fn sends_device_settings() {
                    let env = Env::new();
                    env.ok(&["resource", "create", "tty", "--type", "device"]);
                    let body =
                        env.ok(&["unit", "add", "tty", "u1", "--path", "/dev/null-clerk-test"]);
                    assert_eq!(
                        body["unit"]["settings"],
                        json!({"type": "device", "path": "/dev/null-clerk-test"})
                    );
                }
            }

            mod on_settings_of_two_kinds {
                use super::*;

                #[test]
                fn exits_2_without_daemon_call() {
                    let env = Env::new();
                    let error = error_of(
                        env.cmd()
                            .args(["unit", "add", "r", "u", "--path", "/dev/x", "--key", "k"]),
                        2,
                    );
                    assert_eq!(error["code"], "usage_error");
                    assert!(!env.daemon_started());
                }
            }
        }

        mod unit_update {
            use super::*;

            mod on_scope_flag {
                use super::*;

                #[test]
                fn changes_another_projects_unit() {
                    let env = Env::new();
                    let scope = alpha_probe(&env);
                    env.ok(&[
                        "unit", "update", "probe", "u", "--key", "k-new", "--scope", &scope,
                    ]);
                    let body = env.ok(&["resource", "show", "probe", "--scope", &scope]);
                    assert_eq!(body["units"][0]["settings"]["identity_key"], "k-new");
                }
            }

            mod on_one_setting {
                use super::*;

                #[test]
                fn keeps_the_other_settings() {
                    let env = Env::new();
                    env.ok(&["resource", "create", "api", "--type", "service"]);
                    env.ok(&[
                        "unit",
                        "add",
                        "api",
                        "dev",
                        "--host",
                        "127.0.0.1",
                        "--port",
                        "18081",
                        "--scheme",
                        "http",
                    ]);
                    let body = env.ok(&["unit", "update", "api", "dev", "--port", "18082"]);
                    assert_eq!(
                        body["unit"]["settings"],
                        json!({"type": "service", "mode": "connect", "scheme": "http",
                               "host": "127.0.0.1", "port": 18082, "service_id": null})
                    );
                }
            }
        }

        mod unit_remove {
            use super::*;

            mod on_scope_flag {
                use super::*;

                #[test]
                fn removes_another_projects_unit() {
                    let env = Env::new();
                    let scope = alpha_probe(&env);
                    env.ok(&["unit", "remove", "probe", "u", "--scope", &scope]);
                    let body = env.ok(&["resource", "show", "probe", "--scope", &scope]);
                    assert_eq!(body["units"], json!([]));
                }
            }

            #[test]
            fn removes_the_unit() {
                let env = Env::new();
                seed(&env, "board", "k1");
                env.ok(&["unit", "remove", "board", "u1"]);
                let body = env.ok(&["resource", "show", "board"]);
                assert_eq!(body["units"], json!([]));
            }
        }

        mod unit_retire {
            use super::*;

            mod on_scope_flag {
                use super::*;

                #[test]
                fn retires_another_projects_unit() {
                    let env = Env::new();
                    let scope = alpha_probe(&env);
                    env.ok(&["unit", "retire", "probe", "u", "--scope", &scope]);
                    let body = env.ok(&["resource", "show", "probe", "--scope", &scope]);
                    assert_eq!(body["units"], json!([]));
                }
            }

            #[test]
            fn marks_a_held_unit_retiring() {
                let env = Env::new();
                seed(&env, "board", "k1");
                acquire(&env, &user("holder"), "board");
                env.ok(&["unit", "retire", "board", "u1"]);
                let body = env.ok(&["resource", "show", "board"]);
                assert_eq!(body["units"][0]["retiring"], true);
            }
        }
    }

    mod yaml_input {
        use super::*;

        mod on_a_document_with_the_commands_fields {
            use super::*;

            #[test]
            fn sends_the_same_call_as_the_equivalent_flags() {
                let flags = Env::new();
                let by_flags = flags.ok(&[
                    "resource",
                    "create",
                    "probe",
                    "--type",
                    "device",
                    "--description",
                    "A debug probe",
                    "--usage",
                    "Flash it",
                    "--tag",
                    "swd,arm",
                    "--health",
                    "exists",
                ]);
                let yaml = Env::new();
                let file = yaml.home().join("probe.yaml");
                fs::write(
                    &file,
                    "type: device\ndescription: A debug probe\nusage: Flash it\n\
                     tags: [swd, arm]\nhealth: [{builtin: exists}]\n",
                )
                .unwrap();
                let by_yaml =
                    yaml.ok(&["resource", "create", "probe", "-f", file.to_str().unwrap()]);
                assert_eq!(stable(&by_yaml["resource"]), stable(&by_flags["resource"]));
            }

            #[test]
            fn delivers_a_multi_line_usage_block_byte_for_byte() {
                let env = Env::new();
                let file = env.home().join("probe.yaml");
                fs::write(
                    &file,
                    "type: generic\nusage: |\n  # Probe\n\n    indented: ${PORT}\n  last line\n",
                )
                .unwrap();
                let body = env.ok(&["resource", "create", "probe", "-f", file.to_str().unwrap()]);
                assert_eq!(
                    body["resource"]["usage"],
                    "# Probe\n\n  indented: ${PORT}\nlast line\n"
                );
            }

            #[test]
            fn adds_a_unit_like_the_equivalent_flags() {
                let env = Env::new();
                env.ok(&["resource", "create", "api", "--type", "service"]);
                let file = env.home().join("unit.yaml");
                fs::write(
                    &file,
                    "host: 127.0.0.1\nport: 18081\nmode: listen\ndescription: Dev server\n",
                )
                .unwrap();
                let body = env.ok(&["unit", "add", "api", "dev", "-f", file.to_str().unwrap()]);
                assert_eq!(
                    body["unit"]["settings"],
                    json!({"type": "service", "mode": "listen", "scheme": null,
                           "host": "127.0.0.1", "port": 18081, "service_id": null})
                );
                assert_eq!(body["unit"]["description"], "Dev server");
            }
        }

        mod on_heredoc_usage_block {
            use super::*;

            #[test]
            fn matches_flag_equivalent() {
                let usage = "Connect:\n  ssh {unit.identity_key}\n";
                let flags = Env::new();
                let by_flags = flags.ok(&[
                    "resource", "create", "box", "--type", "generic", "--usage", usage,
                ]);
                let yaml = Env::new();
                let by_yaml = json_of(
                    yaml.cmd()
                        .args(["resource", "create", "box", "-f", "-"])
                        .write_stdin(
                            "type: generic\nusage: |\n  Connect:\n    ssh {unit.identity_key}\n",
                        ),
                );
                assert_eq!(by_yaml["resource"]["usage"], usage);
                assert_eq!(stable(&by_yaml["resource"]), stable(&by_flags["resource"]));
            }
        }

        mod on_no_file_flag_with_stdin_a_pipe_that_never_closes {
            use super::*;

            #[test]
            fn never_reads_stdin() {
                let env = Env::new();
                let mut child = std::process::Command::new(env!("CARGO_BIN_EXE_clerk"))
                    .args(["resource", "create", "probe", "--type", "generic"])
                    .env("CLERK_HOME", env.home())
                    .env_remove(SESSION_VAR)
                    .env_remove(CLAUDE_PID)
                    .stdin(Stdio::piped())
                    .stdout(Stdio::piped())
                    .spawn()
                    .unwrap();
                let _open_stdin = child.stdin.take();
                let status = wait_within(&mut child, Duration::from_secs(10));
                assert_eq!(status.and_then(|s| s.code()), Some(0));
            }
        }

        mod on_update_with_a_subset_of_keys {
            use super::*;

            #[test]
            fn changes_only_those_fields() {
                let env = Env::new();
                seed(&env, "board", "k1");
                env.ok(&["resource", "update", "board", "--usage", "Keep me"]);
                let file = env.home().join("patch.yaml");
                fs::write(&file, "description: A new text\n").unwrap();
                let body = env.ok(&["resource", "update", "board", "-f", file.to_str().unwrap()]);
                assert_eq!(body["description"], "A new text");
                assert_eq!(body["usage"], "Keep me");
                assert_eq!(body["tags"], json!(["esp32", "thread"]));
            }
        }

        mod on_flag_and_key_both_set {
            use super::*;

            #[test]
            fn exits_2_naming_field() {
                let env = Env::new();
                let error = error_of(
                    env.cmd()
                        .args([
                            "resource",
                            "create",
                            "probe",
                            "--description",
                            "x",
                            "-f",
                            "-",
                        ])
                        .write_stdin("type: generic\ndescription: from the file\n"),
                    2,
                );
                assert!(
                    error["message"].as_str().unwrap().contains("description"),
                    "{error}"
                );
                assert!(!env.daemon_started());
            }
        }

        mod on_unknown_key {
            use super::*;

            #[test]
            fn exits_2_naming_the_key() {
                let env = Env::new();
                let error = error_of(
                    env.cmd()
                        .args(["resource", "create", "probe", "-f", "-"])
                        .write_stdin("type: generic\ncolour: red\n"),
                    2,
                );
                assert!(
                    error["message"].as_str().unwrap().contains("colour"),
                    "{error}"
                );
                assert!(!env.daemon_started());
            }
        }

        mod on_malformed_yaml {
            use super::*;

            fn rejects(doc: &str) -> String {
                let env = Env::new();
                let error = error_of(
                    env.cmd()
                        .args(["resource", "create", "probe", "-f", "-"])
                        .write_stdin(doc.to_owned()),
                    2,
                );
                assert!(!env.daemon_started());
                error["message"].as_str().unwrap().to_owned()
            }

            #[test]
            fn exits_2_with_line_and_column() {
                let message = rejects("type: generic\nusage: a: b\n");
                assert!(message.contains("line 2, column"), "{message}");
            }

            #[test]
            fn exits_2_on_a_document_that_is_not_a_mapping() {
                let message = rejects("- type\n- generic\n");
                assert!(message.contains("line 1, column 1"), "{message}");
            }

            #[test]
            fn exits_2_on_more_than_one_document() {
                let message = rejects("type: generic\n---\ntype: device\n");
                assert!(message.contains("line 3, column 1"), "{message}");
            }
        }

        mod on_input_over_64_kib {
            use super::*;

            #[test]
            fn exits_2_without_daemon_call() {
                let env = Env::new();
                let doc = format!("type: generic\nusage: \"{}\"\n", "x".repeat(70 * 1024));
                let error = error_of(
                    env.cmd()
                        .args(["resource", "create", "probe", "-f", "-"])
                        .write_stdin(doc),
                    2,
                );
                assert!(
                    error["message"].as_str().unwrap().contains("64 KiB"),
                    "{error}"
                );
                assert!(!env.daemon_started());
            }
        }

        mod on_numeric_tag {
            use super::*;

            #[test]
            fn exits_2_asking_to_quote() {
                let env = Env::new();
                let error = error_of(
                    env.cmd()
                        .args(["resource", "create", "probe", "-f", "-"])
                        .write_stdin("type: generic\ntags: [esp32, 2024, no]\n"),
                    2,
                );
                let message = error["message"].as_str().unwrap();
                assert!(message.contains("2024"), "{message}");
                assert!(message.contains("quoted"), "{message}");
                assert!(!env.daemon_started());
            }
        }

        mod on_missing_file {
            use super::*;

            #[test]
            fn exits_2_naming_the_path() {
                let env = Env::new();
                let missing = env.home().join("nope.yaml");
                let error = error_of(
                    env.cmd().args([
                        "resource",
                        "create",
                        "probe",
                        "-f",
                        missing.to_str().unwrap(),
                    ]),
                    2,
                );
                assert!(
                    error["message"]
                        .as_str()
                        .unwrap()
                        .contains(missing.to_str().unwrap()),
                    "{error}"
                );
            }
        }
    }

    mod caller {
        use super::*;

        /// The actor of the newest `resource_created` audit entry.
        fn creator(env: &Env) -> Value {
            let body = env.ok(&["log", "--action", "resource_created", "--limit", "1"]);
            body[0]["actor"].clone()
        }

        mod on_session_id_set {
            use super::*;

            #[test]
            fn holder_is_the_agent_session() {
                let env = Env::new();
                let dir = env.dir("alpha");
                json_of(
                    env.agent("sess-1", &dir)
                        .args(["resource", "create", "probe", "--type", "generic"]),
                );
                assert_eq!(
                    creator(&env),
                    json!({"kind": "agent_session", "session_id": "sess-1"})
                );
            }

            #[test]
            fn project_comes_from_the_working_directory() {
                let env = Env::new();
                let dir = env.dir("alpha");
                let body = json_of(env.agent("sess-1", &dir).args([
                    "resource", "create", "probe", "--type", "generic", "--scope", "project",
                ]));
                assert_eq!(
                    body["resource"]["scope"],
                    json!({"project": canonical(&dir)})
                );
            }
        }

        mod on_session_id_without_claude_pid {
            use super::*;

            #[test]
            fn acquire_fails_with_agent_unidentified_naming_2_1_214() {
                let env = Env::new();
                seed(&env, "board", "k1");
                let dir = env.dir("alpha");
                let error = error_of(
                    env.agent_without_pid("sess-1", &dir)
                        .args(["acquire", "board", "--for", "10m"]),
                    2,
                );
                assert_eq!(error["code"], "agent_unidentified", "{error}");
                assert!(
                    error["message"].as_str().unwrap().contains("2.1.214"),
                    "{error}"
                );
                assert_eq!(env.ok(&["leases"]).as_array().map(Vec::len), Some(0));
            }

            #[test]
            fn read_only_commands_run_as_the_agent() {
                let env = Env::new();
                let dir = env.dir("alpha");
                json_of(
                    env.agent_without_pid("sess-1", &dir)
                        .args(["leases", "--mine"]),
                );
            }
        }

        mod on_claude_pid_whose_process_is_gone {
            use super::*;

            #[test]
            fn acquire_fails_with_agent_unidentified() {
                let env = Env::new();
                seed(&env, "board", "k1");
                let dir = env.dir("alpha");
                let mut gone = std::process::Command::new("true").spawn().unwrap();
                let pid = gone.id();
                gone.wait().unwrap();
                let error = error_of(
                    env.agent_without_pid("sess-1", &dir)
                        .env(CLAUDE_PID, pid.to_string())
                        .args(["acquire", "board", "--for", "10m"]),
                    2,
                );
                assert_eq!(error["code"], "agent_unidentified", "{error}");
            }
        }

        mod on_claude_pid_set {
            use super::*;

            /// Review Focus 1: a killed Claude Code frees its board after
            /// the grace.
            #[test]
            fn the_lease_ends_after_the_grace_once_its_host_dies() {
                let env = Env::new();
                let config = env.home().join("config");
                fs::create_dir_all(&config).unwrap();
                fs::write(config.join("config.toml"), "reconnect_grace = 1\n").unwrap();
                seed(&env, "board", "k1");
                let dir = env.dir("alpha");
                let mut host = std::process::Command::new("sleep")
                    .arg("300")
                    .spawn()
                    .unwrap();
                json_of(
                    env.agent_without_pid("sess-1", &dir)
                        .env(CLAUDE_PID, host.id().to_string())
                        .args(["acquire", "board", "--for", "10m"]),
                );
                assert_eq!(env.ok(&["leases"]).as_array().map(Vec::len), Some(1));
                host.kill().unwrap();
                host.wait().unwrap();
                let until = Instant::now() + Duration::from_secs(10);
                while env.ok(&["leases"]).as_array().map(Vec::len) != Some(0) {
                    assert!(Instant::now() < until, "the lease never ended");
                    std::thread::sleep(Duration::from_millis(200));
                }
            }
        }

        /// SK-H2: `/clear` while the daemon was down, so no hook said so.
        mod on_a_lost_clear {
            use super::*;

            /// A process standing for Claude Code; killed when dropped.
            struct Host(std::process::Child);

            impl Host {
                fn spawn() -> Self {
                    Self(
                        std::process::Command::new("sleep")
                            .arg("300")
                            .spawn()
                            .unwrap(),
                    )
                }

                fn pid(&self) -> String {
                    self.0.id().to_string()
                }

                fn kill(&mut self) {
                    let _ = self.0.kill();
                    let _ = self.0.wait();
                }
            }

            impl Drop for Host {
                fn drop(&mut self) {
                    self.kill();
                }
            }

            fn hosted(env: &Env, session: &str, host: &Host, dir: &Path) -> Command {
                let mut cmd = env.agent_without_pid(session, dir);
                cmd.env(CLAUDE_PID, host.pid());
                cmd
            }

            /// `old` on `host` holds `board/u1`, and `board` has a free
            /// `u2`.
            fn old_holds(env: &Env, host: &Host, dir: &Path) {
                let config = env.home().join("config");
                fs::create_dir_all(&config).unwrap();
                fs::write(config.join("config.toml"), "reconnect_grace = 3\n").unwrap();
                seed(env, "board", "k1");
                env.ok(&["unit", "add", "board", "u2", "--key", "k2"]);
                json_of(hosted(env, "old", host, dir).args(["acquire", "board", "--for", "1h"]));
            }

            fn pre_tool_use(env: &Env, session: &str, host: &Host) {
                let input = json!({
                    "session_id": session,
                    "hook_event_name": "PreToolUse",
                    "tool_name": "Bash",
                    "tool_input": {"command": "ls"},
                    "tool_use_id": "toolu_1",
                });
                env.cmd()
                    .args(["hook", "pre-tool-use"])
                    .env(CLAUDE_PID, host.pid())
                    .write_stdin(input.to_string())
                    .assert()
                    .success();
            }

            #[test]
            fn the_new_sessions_lease_ends_within_grace_after_its_process_dies() {
                let env = Env::new();
                let dir = env.dir("alpha");
                let mut host = Host::spawn();
                old_holds(&env, &host, &dir);
                env.ok(&["daemon", "stop"]);
                env.ok(&["daemon", "restart"]);
                pre_tool_use(&env, "new", &host);
                let lease = json_of(
                    hosted(&env, "new", &host, &dir).args(["acquire", "board", "--for", "1h"]),
                );
                assert_eq!(lease["outcome"], "granted", "{lease}");
                host.kill();
                let until = Instant::now() + PATIENCE;
                while env.ok(&["leases"]).as_array().map(Vec::len) != Some(0) {
                    assert!(Instant::now() < until, "a lease never ended");
                    std::thread::sleep(Duration::from_millis(200));
                }
            }

            #[test]
            fn without_any_hook_the_new_session_is_refused_session_not_hosted() {
                let env = Env::new();
                let dir = env.dir("alpha");
                let host = Host::spawn();
                old_holds(&env, &host, &dir);
                let error = error_of(
                    hosted(&env, "new", &host, &dir).args(["acquire", "board", "--for", "1h"]),
                    4,
                );
                assert_eq!(error["code"], "session_not_hosted", "{error}");
                let message = error["message"].as_str().unwrap();
                assert!(
                    message.contains("hooks are not reaching the clerk"),
                    "{error}"
                );
                assert!(message.contains("plugin installed"), "{error}");
                assert!(message.contains("daemon up"), "{error}");
                assert_eq!(env.ok(&["leases"]).as_array().map(Vec::len), Some(1));
            }
        }

        mod on_cli_without_session_id {
            use super::*;

            #[test]
            fn holder_is_this_cli_process() {
                let env = Env::new();
                env.ok(&["resource", "create", "probe", "--type", "generic"]);
                let actor = creator(&env);
                assert_eq!(actor["kind"], "cli_process");
                assert!(actor["pid"].as_u64().is_some(), "{actor}");
                assert!(actor["start_time"].as_u64().is_some(), "{actor}");
            }
        }

        /// A git repository below the home.
        fn git_repo(env: &Env) -> PathBuf {
            let dir = env.dir("repo");
            let out = std::process::Command::new("git")
                .args(["init", "-q"])
                .current_dir(&dir)
                .output()
                .unwrap();
            assert!(out.status.success(), "{out:?}");
            dir
        }

        mod on_git_failing_inside_a_git_repo {
            use super::*;

            #[test]
            fn exits_1_with_git_failed() {
                let env = Env::new();
                let dir = git_repo(&env);
                let error = error_of(
                    env.agent("sess-1", &dir)
                        .env("PATH", env.home().join("no-bin"))
                        .args(["resource", "list"]),
                    1,
                );
                assert_eq!(error["code"], "git_failed", "{error}");
            }
        }

        mod on_git_missing_outside_any_git_repo {
            use super::*;

            #[test]
            fn uses_the_working_directory() {
                let env = Env::new();
                let dir = env.dir("alpha");
                let body = json_of(
                    env.agent("sess-1", &dir)
                        .env("PATH", env.home().join("no-bin"))
                        .args([
                            "resource", "create", "probe", "--type", "generic", "--scope",
                            "project",
                        ]),
                );
                assert_eq!(
                    body["resource"]["scope"],
                    json!({"project": canonical(&dir)})
                );
            }
        }

        mod on_cwd_with_spaces_and_unicode {
            use super::*;

            #[test]
            fn resolves_project() {
                let env = Env::new();
                let dir = env.dir("my project ä 名");
                let body = json_of(env.cmd().current_dir(&dir).args([
                    "resource", "create", "probe", "--type", "generic", "--scope", "project",
                ]));
                assert_eq!(
                    body["resource"]["scope"],
                    json!({"project": canonical(&dir)})
                );
                let listed = json_of(
                    env.cmd()
                        .current_dir(&dir)
                        .args(["resource", "show", "probe"]),
                );
                assert_eq!(listed["id"], "probe");
            }
        }

        mod on_empty_override_reason {
            use super::*;

            #[test]
            fn exits_2() {
                let env = Env::new();
                let error = error_of(env.cmd().args(["status", "--override", "  "]), 2);
                assert_eq!(error["code"], "usage_error");
                assert!(!env.daemon_started());
            }
        }
    }

    mod daemon_unavailable {
        use super::*;

        mod on_unwritable_state_dir {
            use super::*;

            #[test]
            fn exits_5_within_6s() {
                let env = Env::new();
                let home = unwritable_home(&env);
                let started = Instant::now();
                let out = env
                    .cmd()
                    .env("CLERK_HOME", &home)
                    .arg("status")
                    .output()
                    .unwrap();
                let took = started.elapsed();
                restore(&home);
                assert_eq!(out.status.code(), Some(5), "{out:?}");
                assert!(took < Duration::from_secs(6), "{took:?}");
                let body: Value = serde_json::from_slice(&out.stdout).unwrap();
                let message = body["error"]["message"].as_str().unwrap();
                assert!(message.starts_with("the clerk daemon"), "{message}");
            }
        }

        mod on_unresponsive_daemon {
            use super::*;

            #[test]
            fn exits_5_naming_pid() {
                let env = Env::new();
                let _wedged = wedge(&env.paths());
                let error = error_of(env.cmd().arg("status"), 5);
                assert_eq!(error["code"], "daemon_unresponsive");
                let message = error["message"].as_str().unwrap();
                assert!(
                    message.contains(&format!("pid {}", std::process::id())),
                    "{message}"
                );
            }
        }

        mod on_another_version_with_the_same_protocol {
            use super::*;

            #[test]
            fn works() {
                let env = Env::new();
                env.cmd()
                    .env("CLERK_TEST_DAEMON_VERSION", "0.0.0-other")
                    .arg("status")
                    .assert()
                    .success();
            }
        }

        mod on_protocol_mismatch {
            use super::*;

            #[test]
            fn exits_5_saying_daemon_restart() {
                let env = Env::new();
                let error = error_of(
                    env.cmd()
                        .env("CLERK_TEST_DAEMON_PROTOCOL", "1")
                        .arg("status"),
                    5,
                );
                assert_eq!(error["code"], "protocol_mismatch");
                let message = error["message"].as_str().unwrap();
                assert!(message.contains("clerk daemon restart"), "{message}");
            }
        }
    }

    mod daemon_status {
        use super::*;

        mod on_a_socket_path_over_the_limit {
            use super::*;

            #[test]
            fn prints_the_reason_with_running_false_and_exits_0() {
                let env = Env::new();
                let long = env.home().join("a".repeat(120));
                let out = env
                    .cmd()
                    .env("CLERK_HOME", &long)
                    .args(["daemon", "status"])
                    .output()
                    .unwrap();
                assert_eq!(out.status.code(), Some(0), "{out:?}");
                let body: Value = serde_json::from_slice(&out.stdout).unwrap();
                assert_eq!(body["running"], false);
                let reason = body["reason"].as_str().unwrap();
                assert!(reason.contains("107-byte limit"), "{reason}");
            }
        }
    }

    mod error_output {
        use super::*;

        fn bad_usage(cmd: &mut Command) -> &mut Command {
            cmd.args([
                "resource",
                "create",
                "probe",
                "--type",
                "generic",
                "--usage",
                "Open {unit.path}",
            ])
        }

        mod on_unknown_placeholder {
            use super::*;

            #[test]
            fn json_details_carry_valid_keys() {
                let env = Env::new();
                let error = error_of(bad_usage(&mut env.cmd()), 2);
                assert_eq!(error["code"], "unknown_placeholder");
                assert_eq!(error["details"]["placeholder"], "unit.path");
                assert!(
                    error["details"]["valid"]
                        .as_array()
                        .unwrap()
                        .contains(&json!("unit.identity_key")),
                    "{error}"
                );
            }

            #[test]
            fn human_prints_one_key_value_line_per_detail() {
                let env = Env::new();
                let shown = env.tty(
                    "\"$CLERK\" resource create probe --type generic --usage 'Open {unit.path}'",
                );
                assert!(shown.contains("\n  placeholder: unit.path\n"), "{shown}");
                assert!(shown.contains("\n  valid: "), "{shown}");
                assert!(shown.contains("unit.identity_key"), "{shown}");
            }
        }

        mod on_error_without_details {
            use super::*;

            #[test]
            fn json_has_no_details_key() {
                let env = Env::new();
                seed(&env, "board", "k1");
                let error = error_of(
                    env.cmd()
                        .args(["resource", "create", "board", "--type", "generic"]),
                    4,
                );
                assert!(error.get("details").is_none(), "{error}");
            }
        }
    }

    mod status {
        use super::*;

        #[test]
        fn shows_descriptions_and_tags() {
            let env = Env::new();
            seed(&env, "board", "k1");
            let body = env.ok(&["status"]);
            let r = &body["resources"][0];
            assert_eq!(r["description"], "A test board");
            assert_eq!(r["tags"], json!(["esp32", "thread"]));
            assert_eq!(r["units"][0]["description"], "The left one");
        }

        #[test]
        fn human_wraps_descriptions_to_the_terminal_width() {
            let env = Env::new();
            let long = format!("Board {}", "x".repeat(150));
            env.ok(&[
                "resource",
                "create",
                "board",
                "--type",
                "generic",
                "--description",
                &long,
            ]);
            let shown = env.tty("stty cols 60 rows 20; \"$CLERK\" status");
            assert_eq!(shown.matches('x').count(), 150, "{shown}");
            for line in shown.lines() {
                assert!(line.chars().count() <= 60, "{line:?} in {shown}");
            }
        }

        mod on_holder_in_an_invisible_project {
            use super::*;

            #[test]
            fn shows_held_by_an_agent_in_another_project() {
                let env = Env::new();
                let (a, b) = (env.dir("alpha"), env.dir("beta"));
                seed(&env, "shared", "k1");
                json_of(env.agent("sess-a", &a).args([
                    "resource", "create", "a-board", "--type", "generic", "--scope", "project",
                ]));
                json_of(
                    env.agent("sess-a", &a)
                        .args(["unit", "add", "a-board", "u", "--key", "k1"]),
                );
                acquire(&env, &agent_caller("sess-a", &a), "a-board");
                let shown = env.tty(&format!(
                    "cd '{}' && {SESSION_VAR}=sess-b NO_COLOR=1 \"$CLERK\" status",
                    b.display()
                ));
                assert!(
                    shown.contains("held by agent in another project"),
                    "{shown}"
                );
            }
        }

        mod on_agent_session {
            use super::*;

            #[test]
            fn omits_other_projects_resources() {
                let env = Env::new();
                let (a, b) = (env.dir("alpha"), env.dir("beta"));
                json_of(env.agent("sess-a", &a).args([
                    "resource", "create", "a-board", "--type", "generic", "--scope", "project",
                ]));
                let body = json_of(env.agent("sess-b", &b).arg("status"));
                assert_eq!(body["resources"], json!([]));
            }
        }

        mod on_user {
            use super::*;

            #[test]
            fn shows_every_projects_resources() {
                let env = Env::new();
                let a = env.dir("alpha");
                json_of(env.agent("sess-a", &a).args([
                    "resource", "create", "a-board", "--type", "generic", "--scope", "project",
                ]));
                let body = env.ok(&["status"]);
                assert_eq!(body["resources"][0]["id"], "a-board");
            }
        }
    }

    mod resources {
        use super::*;

        #[test]
        fn human_list_shows_tags() {
            let env = Env::new();
            seed(&env, "board", "k1");
            let shown = env.tty("NO_COLOR=1 \"$CLERK\" resources --tag esp32");
            assert!(shown.contains("tags: esp32 thread"), "{shown}");
        }

        mod on_agent_session {
            use super::*;

            #[test]
            fn omits_other_projects_resources() {
                let env = Env::new();
                let (_, b) = two_projects(&env, "a-board", "b-board");
                let body = json_of(env.agent("sess-b", &b).arg("resources"));
                assert_eq!(strings(&body, "id"), ["b-board"]);
            }
        }
    }

    mod resources_with_a_resource_id {
        use super::*;

        #[test]
        fn shows_that_resource_as_resource_show_does() {
            let env = Env::new();
            seed(&env, "board", "k1");
            let shown = env.ok(&["resource", "show", "board"]);
            assert_eq!(env.ok(&["resources", "board"]), shown);
        }

        #[test]
        fn with_a_unit_shows_only_that_unit() {
            let env = Env::new();
            seed(&env, "board", "k1");
            let shown = env.ok(&["resource", "show", "board/u1"]);
            assert_eq!(env.ok(&["resources", "board/u1"]), shown);
        }

        #[test]
        fn an_unknown_resource_is_not_found() {
            let env = Env::new();
            let error = error_of(env.cmd().args(["resources", "nope"]), 3);
            assert_eq!(error["code"], "not_found");
        }

        mod with_tag_and_no_id {
            use super::*;

            #[test]
            fn lists_as_before() {
                let env = Env::new();
                seed(&env, "board", "k1");
                let body = env.ok(&["resources", "--tag", "esp32"]);
                assert_eq!(strings(&body, "id"), ["board"]);
            }
        }

        mod with_an_id_and_a_tag {
            use super::*;

            #[test]
            fn is_a_usage_error() {
                let env = Env::new();
                seed(&env, "board", "k1");
                let error = error_of(env.cmd().args(["resources", "board", "--tag", "esp32"]), 2);
                assert_eq!(error["code"], "usage_error");
            }
        }
    }

    mod show {
        use super::*;

        #[test]
        fn a_resource_is_resource_show() {
            let env = Env::new();
            seed(&env, "board", "k1");
            let shown = env.ok(&["resource", "show", "board"]);
            assert_eq!(env.ok(&["show", "board"]), shown);
        }

        #[test]
        fn a_unit_is_resource_show_of_that_unit() {
            let env = Env::new();
            seed(&env, "board", "k1");
            let shown = env.ok(&["resource", "show", "board/u1"]);
            assert_eq!(env.ok(&["show", "board/u1"]), shown);
        }

        #[test]
        fn an_unknown_unit_fails_as_resource_show_does() {
            let env = Env::new();
            seed(&env, "board", "k1");
            let theirs = error_of(env.cmd().args(["resource", "show", "board/zz"]), 3);
            let ours = error_of(env.cmd().args(["show", "board/zz"]), 3);
            assert_eq!(ours, theirs);
        }

        #[test]
        fn takes_the_scope_flag() {
            let env = Env::new();
            let scope = alpha_probe(&env);
            let body = env.ok(&["show", "probe", "--scope", &scope]);
            assert_eq!(body["units"][0]["id"], "u", "{body}");
        }
    }

    mod unit_commands_with_scope_in_an_agent_session {
        use super::*;

        fn refused(args: &[&str]) {
            let env = Env::new();
            let dir = env.dir("alpha");
            seed(&env, "board", "k1");
            let error = error_of(env.agent("sess-1", &dir).args(args), 2);
            assert_eq!(error["code"], "usage_error", "{error}");
            let message = error["message"].as_str().unwrap();
            assert!(message.contains("its resource's scope"), "{message}");
            assert!(message.contains("drop --scope"), "{message}");
            assert!(!message.contains("ask the user"), "{message}");
            let next = error["next"].as_str().unwrap_or_default();
            assert!(!next.contains("ask the user"), "{next}");
        }

        #[test]
        fn add_says_a_unit_takes_its_resources_scope() {
            refused(&[
                "unit", "add", "board", "u2", "--key", "k2", "--scope", "user",
            ]);
        }

        #[test]
        fn update_says_a_unit_takes_its_resources_scope() {
            refused(&[
                "unit",
                "update",
                "board",
                "u1",
                "--description",
                "x",
                "--scope",
                "user",
            ]);
        }

        #[test]
        fn remove_says_a_unit_takes_its_resources_scope() {
            refused(&["unit", "remove", "board", "u1", "--scope", "user"]);
        }

        #[test]
        fn retire_says_a_unit_takes_its_resources_scope() {
            refused(&["unit", "retire", "board/u1", "--scope", "user"]);
        }

        #[test]
        fn a_person_may_still_name_a_scope() {
            let env = Env::new();
            seed(&env, "board", "k1");
            env.ok(&[
                "unit", "add", "board", "u2", "--key", "k2", "--scope", "user",
            ]);
        }
    }

    mod lease_answers_other_than_get_lease {
        use super::*;

        fn held(env: &Env, dir: &Path) -> String {
            seed(env, "board", "k1");
            lease_of(&json_of(
                env.agent("sess-1", dir)
                    .args(["acquire", "board", "--for", "10m"]),
            ))
        }

        fn lease_of(body: &Value) -> String {
            body["lease_id"].as_str().unwrap().to_owned()
        }

        #[test]
        fn release_has_no_contended_field() {
            let env = Env::new();
            let dir = env.dir("alpha");
            let lease = held(&env, &dir);
            let body = json_of(env.agent("sess-1", &dir).args(["release", &lease]));
            assert_eq!(body["state"], "ended", "{body}");
            assert!(body.get("contended").is_none(), "{body}");
        }

        #[test]
        fn confirm_has_no_contended_field() {
            let env = Env::new();
            let dir = env.dir("alpha");
            let lease = held(&env, &dir);
            json_of(
                env.agent("sess-1", &dir)
                    .args(["release", &lease, "--cleanup"]),
            );
            let body = json_of(env.agent("sess-1", &dir).args(["confirm", &lease, "clean"]));
            assert!(body.get("contended").is_none(), "{body}");
        }

        #[test]
        fn attach_has_no_contended_field() {
            let env = Env::new();
            let dir = env.dir("alpha");
            let lease = held(&env, &dir);
            let body = json_of(env.agent("sess-1", &dir).args(["attach", &lease]));
            assert!(body.get("contended").is_none(), "{body}");
        }

        #[test]
        fn get_lease_still_has_it() {
            let env = Env::new();
            let dir = env.dir("alpha");
            let lease = held(&env, &dir);
            let body = env
                .rpc(
                    "get_lease",
                    &agent_caller("sess-1", &dir),
                    json!({ "lease_id": lease }),
                )
                .unwrap();
            assert_eq!(body["contended"], false, "{body}");
        }
    }

    mod views {
        use super::*;

        mod on_stdin_pipe_never_closed {
            use super::*;

            #[test]
            fn exits_without_reading_stdin() {
                let env = Env::new();
                let mut child = std::process::Command::new(env!("CARGO_BIN_EXE_clerk"))
                    .arg("status")
                    .env("CLERK_HOME", env.home())
                    .env_remove(SESSION_VAR)
                    .env_remove(CLAUDE_PID)
                    .stdin(Stdio::piped())
                    .stdout(Stdio::piped())
                    .spawn()
                    .unwrap();
                let _open_stdin = child.stdin.take();
                let status = wait_within(&mut child, Duration::from_secs(5));
                assert_eq!(status.and_then(|s| s.code()), Some(0));
            }
        }
    }

    mod leases {
        use super::*;

        mod without_mine {
            use super::*;

            #[test]
            fn lists_every_lease_from_the_status_view() {
                let env = Env::new();
                let a = env.dir("alpha");
                seed(&env, "board", "k1");
                json_of(env.agent("sess-a", &a).args([
                    "resource", "create", "a-board", "--type", "generic", "--scope", "project",
                ]));
                json_of(
                    env.agent("sess-a", &a)
                        .args(["unit", "add", "a-board", "u", "--key", "k2"]),
                );
                let mine = acquire(&env, &user("me"), "board");
                let theirs = acquire(&env, &agent_caller("sess-a", &a), "a-board");
                let body = env.ok(&["leases"]);
                let mut ids: Vec<&str> = body
                    .as_array()
                    .unwrap()
                    .iter()
                    .map(|l| l["occupancy"]["lease_id"].as_str().unwrap())
                    .collect();
                ids.sort_unstable();
                let mut want = [
                    mine["lease_id"].as_str().unwrap(),
                    theirs["lease_id"].as_str().unwrap(),
                ];
                want.sort_unstable();
                assert_eq!(ids, want);
            }
        }

        mod on_mine {
            use super::*;

            #[test]
            fn prints_each_lease_with_its_brief() {
                let env = Env::new();
                let a = env.dir("alpha");
                env.ok(&[
                    "resource",
                    "create",
                    "board",
                    "--type",
                    "generic",
                    "--description",
                    "A test board",
                    "--usage",
                    "Talk to {unit.identity_key}",
                    "--tag",
                    "esp32",
                ]);
                env.ok(&[
                    "unit",
                    "add",
                    "board",
                    "u1",
                    "--key",
                    "k1",
                    "--description",
                    "Left",
                ]);
                acquire(&env, &agent_caller("sess-a", &a), "board");
                acquire(&env, &user("other"), "board");
                let body = json_of(env.agent("sess-a", &a).args(["leases", "--mine"]));
                let leases = body["leases"].as_array().unwrap();
                assert_eq!(leases.len(), 1, "{body}");
                assert_eq!(leases[0]["resource_description"], "A test board");
                assert_eq!(leases[0]["unit_description"], "Left");
                assert_eq!(leases[0]["usage"], "Talk to k1");
                assert_eq!(leases[0]["resource_tags"], json!(["esp32"]));
            }
        }

        mod on_agent_session {
            use super::*;

            #[test]
            fn omits_other_projects_leases() {
                let env = Env::new();
                let (a, b) = two_projects(&env, "a-board", "b-board");
                acquire(&env, &agent_caller("sess-a", &a), "a-board");
                acquire(&env, &agent_caller("sess-b", &b), "b-board");
                let body = json_of(env.agent("sess-b", &b).arg("leases"));
                assert_eq!(strings(&body, "resource"), ["b-board"]);
            }
        }

        mod on_mine_without_session_id {
            use super::*;

            #[test]
            fn exits_2_explaining_it_needs_an_agent_session() {
                let env = Env::new();
                let error = error_of(env.cmd().args(["leases", "--mine"]), 2);
                assert!(
                    error["message"].as_str().unwrap().contains("agent session"),
                    "{error}"
                );
            }
        }
    }

    mod queue {
        use super::*;

        #[test]
        fn lists_the_queued_requests() {
            let env = Env::new();
            seed(&env, "board", "k1");
            acquire(&env, &user("first"), "board");
            let queued = acquire(&env, &user("second"), "board");
            let body = env.ok(&["queue", "board"]);
            assert_eq!(body[0]["queue"][0]["request_id"], queued["request_id"]);
            assert_eq!(
                body[0]["queue"][0]["holder"],
                json!({"kind": "user", "tag": "second"})
            );
        }

        mod on_agent_session {
            use super::*;

            #[test]
            fn shows_only_its_own_projects_resource_of_that_id() {
                let env = Env::new();
                let (a, b) = two_projects(&env, "board", "board");
                for (session, dir) in [("sess-a", &a), ("sess-b", &b)] {
                    acquire(&env, &agent_caller(session, dir), "board");
                    acquire(&env, &agent_caller(&format!("{session}-2"), dir), "board");
                }
                let body = json_of(env.agent("sess-b", &b).args(["queue", "board"]));
                let scopes: Vec<&Value> = body
                    .as_array()
                    .unwrap()
                    .iter()
                    .map(|q| &q["scope"])
                    .collect();
                assert_eq!(scopes, [&json!({"project": canonical(&b)})]);
                assert_eq!(
                    body[0]["queue"][0]["holder"],
                    json!({"kind": "agent_session", "session_id": "sess-b-2"})
                );
            }
        }

        mod on_unknown_resource {
            use super::*;

            #[test]
            fn exits_3() {
                let env = Env::new();
                let error = error_of(env.cmd().args(["queue", "ghost"]), 3);
                assert_eq!(error["code"], "not_found");
            }
        }
    }

    mod log {
        use super::*;

        #[test]
        fn filters_by_action() {
            let env = Env::new();
            seed(&env, "board", "k1");
            let body = env.ok(&["log", "--action", "unit_added"]);
            let actions: Vec<&str> = body
                .as_array()
                .unwrap()
                .iter()
                .map(|e| e["action"].as_str().unwrap())
                .collect();
            assert_eq!(actions, ["unit_added"]);
        }

        #[test]
        fn since_a_span_keeps_newer_entries() {
            let env = Env::new();
            seed(&env, "board", "k1");
            assert_ne!(env.ok(&["log", "--since", "1h"]), json!([]));
        }

        mod on_since_rfc3339 {
            use super::*;

            #[test]
            fn keeps_entries_after_it() {
                let env = Env::new();
                seed(&env, "board", "k1");
                let body = env.ok(&["log", "--since", "2000-01-01T00:00:00Z"]);
                assert_ne!(body, json!([]));
            }

            #[test]
            fn drops_entries_before_it() {
                let env = Env::new();
                seed(&env, "board", "k1");
                let body = env.ok(&["log", "--since", "2999-01-01T00:00:00+02:00"]);
                assert_eq!(body, json!([]));
            }
        }

        mod on_since_bare_number {
            use super::*;

            #[test]
            fn exits_2_naming_the_accepted_forms() {
                let env = Env::new();
                let error = error_of(env.cmd().args(["log", "--since", "5"]), 2);
                assert_eq!(error["code"], "usage_error");
                let message = error["message"].as_str().unwrap();
                assert!(message.contains("<n>s|m|h|d"), "{message}");
                assert!(message.contains("RFC 3339"), "{message}");
                assert!(!env.daemon_started());
            }
        }

        mod on_since_followed_by_an_option {
            use super::*;

            #[test]
            fn exits_2_without_daemon_call() {
                let env = Env::new();
                let error = error_of(env.cmd().args(["log", "--since", "--actor", "user:x"]), 2);
                assert_eq!(error["code"], "usage_error");
                assert!(!env.daemon_started());
            }

            #[test]
            fn says_since_needs_a_value() {
                let env = Env::new();
                let error = error_of(env.cmd().args(["log", "--since", "--json"]), 2);
                let message = error["message"].as_str().unwrap();
                assert!(message.contains("--since needs a value"), "{message}");
            }
        }

        mod on_since_negative {
            use super::*;

            #[test]
            fn exits_2_naming_the_accepted_forms() {
                let env = Env::new();
                let error = error_of(env.cmd().args(["log", "--since", "-5m"]), 2);
                assert_eq!(error["code"], "usage_error");
                let message = error["message"].as_str().unwrap();
                assert!(message.contains("RFC 3339"), "{message}");
            }
        }

        mod on_agent_session_without_override {
            use super::*;

            #[test]
            fn exits_4_and_prints_nothing_from_other_projects() {
                let env = Env::new();
                promotion(&env);
                let gamma = env.dir("gamma");
                let out = env.agent("sess-c", &gamma).arg("log").output().unwrap();
                assert_eq!(out.status.code(), Some(4), "{out:?}");
                let stdout = String::from_utf8_lossy(&out.stdout);
                assert!(!stdout.contains("a-board"), "{stdout}");
                assert!(!stdout.contains("alpha"), "{stdout}");
                let body: Value = serde_json::from_slice(&out.stdout).unwrap();
                assert_eq!(body["error"]["code"], "override_required");
            }
        }

        mod on_agent_session_with_override {
            use super::*;

            #[test]
            fn lists_the_log() {
                let env = Env::new();
                promotion(&env);
                let gamma = env.dir("gamma");
                let body = json_of(env.agent("sess-c", &gamma).args([
                    "log",
                    "--action",
                    "resource_created",
                    "--override",
                    "the user asked for the log",
                ]));
                assert_eq!(body.as_array().unwrap().len(), 2, "{body}");
            }
        }
    }

    /// Two projects registering the same key: beta's unit raises a
    /// promotion of alpha's resource.
    fn promotion(env: &Env) -> String {
        let (a, b) = (env.dir("alpha"), env.dir("beta"));
        for (dir, id) in [(&a, "a-board"), (&b, "b-board")] {
            json_of(env.cmd().current_dir(dir).args([
                "resource", "create", id, "--type", "generic", "--scope", "project",
            ]));
            json_of(
                env.cmd()
                    .current_dir(dir)
                    .args(["unit", "add", id, "u", "--key", "k1"]),
            );
        }
        let body = env.ok(&["promotions"]);
        body[0]["id"].as_str().unwrap().to_owned()
    }

    mod promotions {
        use super::*;

        #[test]
        fn lists_pending_promotions() {
            let env = Env::new();
            promotion(&env);
            let body = env.ok(&["promotions"]);
            assert_eq!(body[0]["resource"], "a-board");
        }

        mod on_terminal {
            use super::*;

            #[test]
            fn shows_the_resource_description() {
                let env = Env::new();
                promotion(&env);
                json_of(env.cmd().current_dir(env.dir("alpha")).args([
                    "resource",
                    "update",
                    "a-board",
                    "--description",
                    "The alpha devkit",
                ]));
                let shown = env.tty("\"$CLERK\" promotions");
                assert!(shown.contains("\n  The alpha devkit\n"), "{shown}");
            }
        }

        mod on_agent_session_without_override {
            use super::*;

            #[test]
            fn exits_4_and_prints_nothing_from_other_projects() {
                let env = Env::new();
                promotion(&env);
                let gamma = env.dir("gamma");
                let out = env
                    .agent("sess-c", &gamma)
                    .arg("promotions")
                    .output()
                    .unwrap();
                assert_eq!(out.status.code(), Some(4), "{out:?}");
                let stdout = String::from_utf8_lossy(&out.stdout);
                assert!(!stdout.contains("a-board"), "{stdout}");
                assert!(!stdout.contains("beta"), "{stdout}");
                let body: Value = serde_json::from_slice(&out.stdout).unwrap();
                assert_eq!(body["error"]["code"], "override_required");
            }
        }

        mod on_agent_session_with_override {
            use super::*;

            #[test]
            fn lists_pending_promotions() {
                let env = Env::new();
                promotion(&env);
                let gamma = env.dir("gamma");
                let body = json_of(env.agent("sess-c", &gamma).args([
                    "promotions",
                    "--override",
                    "the user asked what to approve",
                ]));
                assert_eq!(body[0]["resource"], "a-board");
            }
        }
    }

    mod approve {
        use super::*;

        mod on_agent_without_override_reason {
            use super::*;

            #[test]
            fn exits_4() {
                let env = Env::new();
                let dir = env.dir("alpha");
                let error = error_of(env.agent("sess-a", &dir).args(["approve", "prom_x"]), 4);
                assert_eq!(error["code"], "override_required");
                assert!(!env.daemon_started());
            }
        }

        mod on_agent_with_override_reason {
            use super::*;

            #[test]
            fn approves_and_records_the_reason() {
                let env = Env::new();
                let id = promotion(&env);
                let dir = env.dir("gamma");
                json_of(env.agent("sess-a", &dir).args([
                    "approve",
                    &id,
                    "--override",
                    "the user asked to share it",
                ]));
                let entry = &env.ok(&["log", "--limit", "1"])[0];
                assert_eq!(entry["override_reason"], "the user asked to share it");
            }
        }

        mod on_user {
            use super::*;

            #[test]
            fn promotes_the_resource_to_user_scope() {
                let env = Env::new();
                let id = promotion(&env);
                let body = env.ok(&["approve", &id, "--as", "board"]);
                assert_eq!(body["id"], "board");
                assert_eq!(body["scope"], "user");
            }
        }
    }

    // -----------------------------------------------------------------------
    // Leasing
    // -----------------------------------------------------------------------

    /// The board from [`seed`], with a usage template naming the unit's key.
    fn seed_with_usage(env: &Env) {
        seed(env, "board", "k1");
        env.ok(&[
            "resource",
            "update",
            "board",
            "--usage",
            "Flash with key {unit.identity_key}",
        ]);
    }

    /// User `who` holds board's unit; returns the lease id.
    fn hold(env: &Env, who: &str) -> String {
        let grant = acquire(env, &user(who), "board");
        assert_eq!(grant["outcome"], "granted", "{grant}");
        grant["lease_id"].as_str().unwrap().to_owned()
    }

    /// User `who` releases `lease` and confirms its cleanup.
    fn free(env: &Env, who: &str, lease: &str) {
        env.rpc("release", &user(who), json!({ "lease_id": lease }))
            .unwrap();
        env.rpc("confirm", &user(who), json!({ "lease_id": lease }))
            .unwrap();
    }

    /// Poll until a request is queued for board, so that whatever happens
    /// next happens to a request that is waiting.
    fn wait_until_queued(env: &Env) {
        let deadline = Instant::now() + PATIENCE;
        while env.ok(&["queue", "board"])[0]["queue"] == json!([]) {
            assert!(Instant::now() < deadline, "never queued");
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    /// Run `check` every 100 ms for `window`: it must hold throughout. The
    /// daemon probes CLI processes every 2 s, so a 3 s window covers a probe
    /// of a holder that is gone, which a single look after a pause could
    /// miss.
    fn holds_throughout(window: Duration, mut check: impl FnMut()) {
        let until = Instant::now() + window;
        loop {
            check();
            if Instant::now() >= until {
                return;
            }
            std::thread::sleep(Duration::from_millis(100));
        }
    }

    /// Board's first unit in the status view.
    fn unit_status(env: &Env) -> Value {
        env.ok(&["status"])["resources"][0]["units"][0].clone()
    }

    /// Audit entries of `action`, newest first.
    fn audit(env: &Env, action: &str) -> Vec<Value> {
        env.ok(&["log", "--action", action])
            .as_array()
            .unwrap()
            .clone()
    }

    /// The lease id of a grant or lease view.
    fn lease_of(body: &Value) -> String {
        body["lease_id"].as_str().unwrap().to_owned()
    }

    /// A background clerk in a process group of its own. Dropping it kills
    /// the group, so the commands `clerk run` started go too, even when an
    /// assertion fails first.
    struct Bg(std::process::Child);

    impl std::ops::Deref for Bg {
        type Target = std::process::Child;
        fn deref(&self) -> &Self::Target {
            &self.0
        }
    }

    impl std::ops::DerefMut for Bg {
        fn deref_mut(&mut self) -> &mut Self::Target {
            &mut self.0
        }
    }

    impl Drop for Bg {
        fn drop(&mut self) {
            if let Ok(pid) = libc::pid_t::try_from(self.0.id()) {
                // SAFETY: kill(2) on the process group this test created.
                unsafe {
                    libc::kill(-pid, libc::SIGKILL);
                }
            }
            let _ = self.0.wait();
        }
    }

    /// clerk `args` in the background as the user (or agent `session`):
    /// stdin a pipe that stays open, stdout and stderr piped.
    fn spawn(env: &Env, args: &[&str], session: Option<&str>) -> Bg {
        use std::os::unix::process::CommandExt;
        let mut cmd = std::process::Command::new(env!("CARGO_BIN_EXE_clerk"));
        cmd.process_group(0);
        cmd.args(args)
            .env("CLERK", env!("CARGO_BIN_EXE_clerk"))
            .env("CLERK_HOME", env.home())
            .env_remove(SESSION_VAR)
            .env_remove(CLAUDE_PID)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        if let Some(session) = session {
            cmd.arg("--json")
                .env(SESSION_VAR, session)
                .env(CLAUDE_PID, std::process::id().to_string());
        }
        Bg(cmd.spawn().unwrap())
    }

    /// The lines `child` prints on stdout, as they come.
    fn lines(child: &mut std::process::Child) -> std::sync::mpsc::Receiver<String> {
        use std::io::BufRead;
        let stdout = child.stdout.take().unwrap();
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            for line in std::io::BufReader::new(stdout).lines() {
                let Ok(line) = line else { break };
                if tx.send(line).is_err() {
                    break;
                }
            }
        });
        rx
    }

    /// Everything `child` printed on stdout, once it exited.
    fn stdout_of(child: &mut std::process::Child) -> String {
        let mut text = String::new();
        std::io::Read::read_to_string(&mut child.stdout.take().unwrap(), &mut text).unwrap();
        text
    }

    /// Everything `child` printed on stderr, once it exited.
    fn stderr_of(child: &mut std::process::Child) -> String {
        let mut text = String::new();
        std::io::Read::read_to_string(&mut child.stderr.take().unwrap(), &mut text).unwrap();
        text
    }

    /// True when nothing answers on `env`'s socket and its daemon lock is
    /// free.
    fn no_daemon(env: &Env) -> bool {
        let paths = env.paths();
        let lock_free = fs::File::open(&paths.lock)
            .map_or(true, |f| FileExt::try_lock_exclusive(&f).unwrap_or(false));
        lock_free && std::os::unix::net::UnixStream::connect(&paths.socket).is_err()
    }

    /// Exit code of `child`, which must end within [`PATIENCE`].
    fn code_of(child: &mut std::process::Child) -> i32 {
        let status = wait_within(child, PATIENCE).expect("clerk ended in time");
        status
            .code()
            .unwrap_or_else(|| panic!("killed by a signal: {status:?}"))
    }

    fn now_ms() -> i64 {
        use leclerk::clock::Clock;
        leclerk::clock::SystemClock.now_ms()
    }

    /// Board unit `u2` keyed `k2`, beside [`seed`]'s `u1`.
    fn add_u2(env: &Env) {
        env.ok(&["unit", "add", "board", "u2", "--key", "k2"]);
    }

    /// Agent `session` (in `dir`) acquires board/u2; returns the lease id.
    fn agent_holds_u2(env: &Env, session: &str, dir: &Path) -> String {
        lease_of(&json_of(
            env.agent(session, dir)
                .args(["acquire", "board/u2", "--for", "10m"]),
        ))
    }

    /// True when agent `session`'s pending notices name `lease`.
    fn session_has_notice_for(env: &Env, session: &str, _dir: &Path, lease: &str) -> bool {
        pending_of(env, session)
            .iter()
            .any(|n| n["lease_id"] == lease)
    }

    /// The pending notices of agent session `session`, taken now (agent
    /// sessions cannot run `clerk wait`).
    fn pending_of(env: &Env, session: &str) -> Vec<Value> {
        let holder = Caller {
            holder: HolderRef::AgentSession {
                session_id: session.to_owned(),
            },
            project: None,
            override_reason: None,
        };
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let notices = runtime.block_on(async {
            let client = Client::connect(&env.paths()).await.expect("daemon runs");
            client.wait_notices(&holder, 0).await.unwrap()
        });
        notices
            .iter()
            .map(|n| serde_json::to_value(n).unwrap())
            .collect()
    }

    /// A lent user lease: an interruptible lease `paused` that yielded to a
    /// higher-priority user lease `borrower`, both made by the user's CLI.
    /// Returns (paused, borrower).
    fn lent(env: &Env) -> (String, String) {
        seed(env, "board", "k1");
        // The CLI opens leases to interruption only for agent sessions, so
        // the user-holder lease is made directly.
        let owner = user("owner");
        let paused = lease_of(
            &env.rpc(
                "acquire",
                &owner,
                json!({"target": {"resource": "board"}, "duration_ms": 600_000,
                       "interruptible": true, "purpose": "lend it"}),
            )
            .unwrap(),
        );
        let mut borrower = spawn(
            env,
            &[
                "acquire",
                "board",
                "--for",
                "5m",
                "--priority",
                "high",
                "--wait",
            ],
            None,
        );
        let deadline = Instant::now() + PATIENCE;
        while env
            .rpc(
                "confirm",
                &owner,
                json!({"lease_id": paused, "how": "yielded"}),
            )
            .is_err()
        {
            assert!(Instant::now() < deadline, "never asked to yield");
            std::thread::sleep(Duration::from_millis(50));
        }
        assert_eq!(code_of(&mut borrower), 0);
        let body: Value = serde_json::from_str(&stdout_of(&mut borrower)).unwrap();
        (paused, lease_of(&body))
    }

    /// The user's CLI queues a detached request for board behind user
    /// `x`'s lease; returns (x's lease, the request id).
    fn queue_detached(env: &Env) -> (String, String) {
        seed(env, "board", "k1");
        let theirs = hold(env, "x");
        let out = env
            .cmd()
            .args(["acquire", "board", "--for", "10m"])
            .output()
            .unwrap();
        assert_eq!(out.status.code(), Some(6), "{out:?}");
        let body: Value = serde_json::from_slice(&out.stdout).unwrap();
        (theirs, body["request_id"].as_str().unwrap().to_owned())
    }

    /// [`queue_detached`], then x gives its lease back so the request is
    /// offered the unit; returns (the request id, the offered lease id).
    fn offer_detached(env: &Env) -> (String, String) {
        let (theirs, request) = queue_detached(env);
        free(env, "x", &theirs);
        let occupancy = unit_status(env)["occupancy"].clone();
        assert_eq!(occupancy["state"], "offered", "{occupancy}");
        (request, lease_of(&occupancy))
    }

    mod acquire {
        use super::*;

        mod on_stdin_not_tty {
            use super::*;

            mod on_queued {
                use super::*;

                #[test]
                fn json_names_the_request_and_how_to_claim_or_cancel() {
                    let env = Env::new();
                    seed(&env, "board", "k1");
                    hold(&env, "x");
                    let out = env
                        .cmd()
                        .args(["acquire", "board", "--for", "10m"])
                        .output()
                        .unwrap();
                    assert_eq!(out.status.code(), Some(6), "{out:?}");
                    let body: Value = serde_json::from_slice(&out.stdout).unwrap();
                    let request = body["request_id"].as_str().unwrap();
                    let next = body["next"].as_str().unwrap();
                    assert!(next.contains("clerk attach"), "{next}");
                    assert!(next.contains(&format!("clerk cancel {request}")), "{next}");
                }

                #[test]
                fn human_text_names_the_request_and_how_to_claim_or_cancel() {
                    let env = Env::new();
                    seed(&env, "board", "k1");
                    hold(&env, "x");
                    let shown = env.tty(r#""$CLERK" acquire board --for 10m < /dev/null"#);
                    let request = env.ok(&["queue", "board"])[0]["queue"][0]["request_id"]
                        .as_str()
                        .unwrap()
                        .to_owned();
                    assert!(shown.contains(&request), "{shown}");
                    assert!(shown.contains("clerk attach"), "{shown}");
                    assert!(
                        shown.contains(&format!("clerk cancel {request}")),
                        "{shown}"
                    );
                }
            }

            #[test]
            fn prints_queued_and_exits_6_without_reading_stdin() {
                let env = Env::new();
                seed(&env, "board", "k1");
                hold(&env, "x");
                let mut child = spawn(&env, &["acquire", "board", "--for", "10m"], None);
                let _open_stdin = child.stdin.take();
                assert_eq!(code_of(&mut child), 6);
                let body: Value = serde_json::from_str(&stdout_of(&mut child)).unwrap();
                assert_eq!(body["outcome"], "queued");
                assert_eq!(body["position"], 1);
            }

            #[test]
            fn prints_granted_and_exits_0_without_reading_stdin() {
                let env = Env::new();
                seed(&env, "board", "k1");
                let mut child = spawn(&env, &["acquire", "board", "--for", "10m"], None);
                let _open_stdin = child.stdin.take();
                assert_eq!(code_of(&mut child), 0);
                let body: Value = serde_json::from_str(&stdout_of(&mut child)).unwrap();
                assert_eq!(body["outcome"], "granted");
                assert_eq!(body["unit"], "u1");
            }

            #[test]
            fn lease_held_by_a_fresh_user_holder() {
                let env = Env::new();
                seed(&env, "board", "k1");
                env.ok(&["acquire", "board", "--for", "10m"]);
                let occupancy = unit_status(&env)["occupancy"].clone();
                assert_eq!(occupancy["holder"]["kind"], "user", "{occupancy}");
            }
        }

        mod on_wait_flag {
            use super::*;

            mod on_free_unit {
                use super::*;

                #[test]
                fn lease_survives_the_process() {
                    let env = Env::new();
                    seed(&env, "board", "k1");
                    let out = env
                        .cmd()
                        // assert_cmd gives the command an empty, closed stdin.
                        .args(["--json", "acquire", "board", "--for", "10m", "--wait"])
                        .output()
                        .unwrap();
                    assert!(out.status.success(), "{out:?}");
                    let body: Value = serde_json::from_slice(&out.stdout).unwrap();
                    let lease = lease_of(&body);
                    // Across the daemon's liveness probes of CLI processes.
                    holds_throughout(Duration::from_secs(3), || {
                        let leases = env.ok(&["leases"]);
                        let listed = leases
                            .as_array()
                            .unwrap()
                            .iter()
                            .map(|l| l["occupancy"].clone())
                            .find(|o| o["lease_id"] == lease.as_str())
                            .unwrap_or_else(|| panic!("{lease} not listed: {leases}"));
                        assert_eq!(listed["holder"]["kind"], "user", "{listed}");
                        assert_eq!(unit_status(&env)["dirty"], Value::Null);
                    });
                }
            }

            mod on_queued_then_granted {
                use super::*;

                #[test]
                fn lease_survives_the_process() {
                    let env = Env::new();
                    seed(&env, "board", "k1");
                    let theirs = hold(&env, "x");
                    let mut child =
                        spawn(&env, &["acquire", "board", "--for", "10m", "--wait"], None);
                    wait_until_queued(&env);
                    free(&env, "x", &theirs);
                    assert_eq!(code_of(&mut child), 0);
                    let body: Value = serde_json::from_str(&stdout_of(&mut child)).unwrap();
                    let lease = lease_of(&body);
                    holds_throughout(Duration::from_secs(3), || {
                        let occupancy = unit_status(&env)["occupancy"].clone();
                        assert_eq!(occupancy["lease_id"], lease.as_str(), "{occupancy}");
                        assert_eq!(occupancy["state"], "held", "{occupancy}");
                        assert_eq!(unit_status(&env)["dirty"], Value::Null);
                    });
                }
            }

            mod on_concurrent_user_wait {
                use super::*;

                #[test]
                fn still_gets_its_grant() {
                    let env = Env::new();
                    seed(&env, "board", "k1");
                    // An agent holds the unit, so the only user holder
                    // `clerk wait` could follow is the waiting request's.
                    let dir = env.dir("alpha");
                    let theirs = lease_of(&json_of(
                        env.agent("sess-1", &dir)
                            .args(["acquire", "board", "--for", "10m"]),
                    ));
                    let mut child =
                        spawn(&env, &["acquire", "board", "--for", "10m", "--wait"], None);
                    let deadline = Instant::now() + PATIENCE;
                    while env.ok(&["queue", "board"])[0]["queue"] == json!([]) {
                        assert!(Instant::now() < deadline, "never queued");
                        std::thread::sleep(Duration::from_millis(50));
                    }
                    let _waiter = spawn(&env, &["wait"], None);
                    std::thread::sleep(Duration::from_millis(1500));
                    json_of(env.agent("sess-1", &dir).args(["release", &theirs]));
                    assert_eq!(code_of(&mut child), 0);
                    let body: Value = serde_json::from_str(&stdout_of(&mut child)).unwrap();
                    assert_eq!(body["state"], "held", "{body}");
                }
            }

            mod on_grant {
                use super::*;

                #[test]
                fn lease_moves_to_a_user_holder() {
                    let env = Env::new();
                    seed(&env, "board", "k1");
                    let theirs = hold(&env, "x");
                    let mut child =
                        spawn(&env, &["acquire", "board", "--for", "10m", "--wait"], None);
                    wait_until_queued(&env);
                    free(&env, "x", &theirs);
                    assert_eq!(code_of(&mut child), 0);
                    let occupancy = unit_status(&env)["occupancy"].clone();
                    assert_eq!(occupancy["holder"]["kind"], "user", "{occupancy}");
                    assert_eq!(occupancy["state"], "held", "{occupancy}");
                }
            }

            mod while_waiting {
                use super::*;

                #[test]
                fn request_is_held_by_this_cli_process() {
                    let env = Env::new();
                    seed(&env, "board", "k1");
                    hold(&env, "x");
                    let child = spawn(&env, &["acquire", "board", "--for", "10m", "--wait"], None);
                    let deadline = Instant::now() + PATIENCE;
                    let queue = loop {
                        let queue = env.ok(&["queue", "board"])[0]["queue"].clone();
                        if queue != json!([]) {
                            break queue;
                        }
                        assert!(Instant::now() < deadline, "never queued");
                        std::thread::sleep(Duration::from_millis(50));
                    };
                    assert_eq!(queue[0]["holder"]["kind"], "cli_process", "{queue}");
                    assert_eq!(queue[0]["holder"]["pid"], child.id(), "{queue}");
                }
            }

            mod on_daemon_stopped_mid_wait {
                use super::*;

                #[test]
                fn exits_5_without_a_cancel_call_or_a_daemon() {
                    let env = Env::new();
                    seed(&env, "board", "k1");
                    hold(&env, "x");
                    let mut child =
                        spawn(&env, &["acquire", "board", "--for", "10m", "--wait"], None);
                    let deadline = Instant::now() + PATIENCE;
                    while env.ok(&["queue", "board"])[0]["queue"] == json!([]) {
                        assert!(Instant::now() < deadline, "never queued");
                        std::thread::sleep(Duration::from_millis(50));
                    }
                    env.cmd().args(["daemon", "stop"]).assert().success();
                    assert_eq!(code_of(&mut child), 5);
                    let said = stderr_of(&mut child);
                    assert!(!said.contains("cancel"), "{said}");
                    assert!(no_daemon(&env), "a daemon runs after the stop");
                }
            }

            #[test]
            fn blocks_until_granted_then_prints_and_exits_0() {
                let env = Env::new();
                seed(&env, "board", "k1");
                let theirs = hold(&env, "x");
                let mut child = spawn(&env, &["acquire", "board", "--for", "10m", "--wait"], None);
                let _open_stdin = child.stdin.take();
                wait_until_queued(&env);
                assert!(child.try_wait().unwrap().is_none(), "returned while queued");
                free(&env, "x", &theirs);
                assert_eq!(code_of(&mut child), 0);
                let body: Value = serde_json::from_str(&stdout_of(&mut child)).unwrap();
                assert_eq!(body["state"], "held", "{body}");
                assert_ne!(lease_of(&body), theirs);
            }
        }

        mod on_interruptible_without_session {
            use super::*;

            #[test]
            fn exits_2_without_daemon_call() {
                let env = Env::new();
                let error = error_of(
                    env.cmd()
                        .args(["acquire", "board", "--for", "10m", "--interruptible"]),
                    2,
                );
                assert_eq!(error["code"], "usage_error");
                let message = error["message"].as_str().unwrap();
                assert!(message.contains("--interruptible"), "{message}");
                assert!(!env.daemon_started());
            }

            #[test]
            fn run_exits_2_without_daemon_call() {
                let env = Env::new();
                let error = error_of(
                    env.cmd().args([
                        "run",
                        "board",
                        "--for",
                        "10m",
                        "--interruptible",
                        "--",
                        "true",
                    ]),
                    2,
                );
                assert_eq!(error["code"], "usage_error");
                assert!(!env.daemon_started());
            }
        }

        mod on_interruptible_in_agent_session {
            use super::*;

            #[test]
            fn opens_the_lease_to_interruption() {
                let env = Env::new();
                seed(&env, "board", "k1");
                let dir = env.dir("alpha");
                let grant = json_of(env.agent("sess-1", &dir).args([
                    "acquire",
                    "board",
                    "--for",
                    "10m",
                    "--interruptible",
                ]));
                let lease = json_of(
                    env.agent("sess-1", &dir)
                        .args(["attach", &lease_of(&grant)]),
                );
                assert_eq!(lease["interruptible"], true, "{lease}");
            }
        }

        mod on_invalid_for {
            use super::*;

            #[test]
            fn exits_2_for_each_of_0_neg_abc_100000d() {
                let env = Env::new();
                for bad in ["0", "-5m", "abc", "100000d"] {
                    let error = error_of(env.cmd().args(["acquire", "board", "--for", bad]), 2);
                    assert_eq!(error["code"], "usage_error", "{bad}");
                    let message = error["message"].as_str().unwrap();
                    assert!(message.contains("<n>s|m|h|d"), "{bad}: {message}");
                }
                assert!(!env.daemon_started());
            }
        }

        mod on_no_units {
            use super::*;

            #[test]
            fn exits_4_code_no_units() {
                let env = Env::new();
                env.ok(&["resource", "create", "empty", "--type", "generic"]);
                let error = error_of(env.cmd().args(["acquire", "empty", "--for", "10m"]), 4);
                assert_eq!(error["code"], "no_units");
                assert!(
                    error["message"].as_str().unwrap().contains("add"),
                    "{error}"
                );
            }
        }

        mod on_grant {
            use super::*;

            #[test]
            fn prints_brief() {
                let env = Env::new();
                seed_with_usage(&env);
                let body = env.ok(&["acquire", "board", "--for", "10m"]);
                assert_eq!(body["resource_description"], "A test board");
                assert_eq!(body["unit_description"], "The left one");
                assert_eq!(body["resource_tags"], json!(["esp32", "thread"]));
                assert_eq!(body["usage"], "Flash with key k1");
            }
        }

        mod on_session_env {
            use super::*;

            #[test]
            fn lease_owned_by_agent_session() {
                let env = Env::new();
                seed(&env, "board", "k1");
                let dir = env.dir("alpha");
                json_of(
                    env.agent("sess-1", &dir)
                        .args(["acquire", "board", "--for", "10m"]),
                );
                assert_eq!(
                    unit_status(&env)["occupancy"]["holder"],
                    json!({"kind": "agent_session", "session_id": "sess-1"})
                );
            }
        }
    }

    mod acquire_override {
        use super::*;

        mod on_empty_reason {
            use super::*;

            #[test]
            fn refused_exit_2() {
                let env = Env::new();
                let dir = env.dir("alpha");
                let error = error_of(
                    env.agent("sess-1", &dir).args([
                        "acquire",
                        "board",
                        "--for",
                        "10m",
                        "--override",
                        "",
                    ]),
                    2,
                );
                assert_eq!(error["code"], "usage_error");
                assert!(!env.daemon_started());
            }
        }
    }

    mod attach {
        use super::*;

        mod on_lent_lease {
            use super::*;

            #[test]
            fn prints_its_brief() {
                let env = Env::new();
                let (paused, _) = lent(&env);
                let body = env.ok(&["attach", &paused]);
                assert_eq!(lease_of(&body), paused);
                assert_eq!(body["state"], "paused");
            }
        }

        #[test]
        fn prints_the_brief_from_get_lease() {
            let env = Env::new();
            seed_with_usage(&env);
            let lease = lease_of(&env.ok(&["acquire", "board", "--for", "10m"]));
            let body = env.ok(&["attach", &lease]);
            assert_eq!(lease_of(&body), lease);
            assert_eq!(body["resource_description"], "A test board");
            assert_eq!(body["unit_description"], "The left one");
            assert_eq!(body["resource_tags"], json!(["esp32", "thread"]));
            assert_eq!(body["usage"], "Flash with key k1");
        }

        mod on_offered_lease_without_tty {
            use super::*;

            #[test]
            fn claims_it_and_prints_the_grant() {
                let env = Env::new();
                let (_, lease) = offer_detached(&env);
                let body = env.ok(&["attach", &lease]);
                assert_eq!(lease_of(&body), lease);
                assert_eq!(body["state"], "held", "{body}");
                assert_eq!(body["resource_description"], "A test board");
            }

            #[test]
            fn lease_is_held_afterwards() {
                let env = Env::new();
                let (_, lease) = offer_detached(&env);
                env.ok(&["attach", &lease]);
                let occupancy = unit_status(&env)["occupancy"].clone();
                assert_eq!(lease_of(&occupancy), lease);
                assert_eq!(occupancy["state"], "held", "{occupancy}");
            }
        }

        mod on_ended_lease {
            use super::*;

            #[test]
            fn exits_3() {
                let env = Env::new();
                seed(&env, "board", "k1");
                let lease = lease_of(&env.ok(&["acquire", "board", "--for", "10m"]));
                env.ok(&["release", &lease]);
                let error = error_of(env.cmd().args(["attach", &lease]), 3);
                assert_eq!(error["code"], "not_found");
            }
        }

        mod on_unknown_lease {
            use super::*;

            #[test]
            fn exits_3() {
                let env = Env::new();
                seed(&env, "board", "k1");
                let ghost = leclerk::model::LeaseId::new();
                let error = error_of(env.cmd().args(["attach", ghost.as_str()]), 3);
                assert_eq!(error["code"], "not_found");
            }
        }

        mod on_someone_elses_lease {
            use super::*;

            #[test]
            fn exits_3_and_nothing_changes() {
                let env = Env::new();
                seed(&env, "board", "k1");
                let dir = env.dir("alpha");
                let lease = lease_of(&json_of(
                    env.agent("sess-1", &dir)
                        .args(["acquire", "board", "--for", "10m"]),
                ));
                let before = unit_status(&env);
                let error = error_of(env.cmd().args(["attach", &lease]), 3);
                assert_eq!(error["code"], "not_found");
                assert_eq!(unit_status(&env), before);
            }
        }
    }

    mod cancel {
        use super::*;

        mod on_queued_request {
            use super::*;

            #[test]
            fn withdraws_it_and_exits_0() {
                let env = Env::new();
                let (_, request) = queue_detached(&env);
                let body = env.ok(&["cancel", &request]);
                assert_eq!(body["cancelled"], request.as_str());
                assert_eq!(env.ok(&["queue", "board"])[0]["queue"], json!([]));
            }
        }

        mod on_pending_offer {
            use super::*;

            #[test]
            fn withdraws_the_offer_unclaimed() {
                let env = Env::new();
                let (request, lease) = offer_detached(&env);
                env.ok(&["cancel", &request]);
                let ended = &audit(&env, "lease_ended")[0]["detail"];
                assert_eq!(ended["lease"], lease.as_str());
                assert_eq!(ended["cause"], "unclaimed", "{ended}");
            }

            #[test]
            fn leaves_the_unit_free() {
                let env = Env::new();
                let (request, _) = offer_detached(&env);
                env.ok(&["cancel", &request]);
                assert_eq!(unit_status(&env)["occupancy"]["kind"], "free");
            }
        }

        mod on_unknown_request {
            use super::*;

            #[test]
            fn exits_3() {
                let env = Env::new();
                seed(&env, "board", "k1");
                let ghost = leclerk::model::RequestId::new();
                let error = error_of(env.cmd().args(["cancel", ghost.as_str()]), 3);
                assert_eq!(error["code"], "not_found");
            }
        }

        mod on_agent_sessions_request {
            use super::*;

            #[test]
            fn exits_3_and_nothing_changes() {
                let env = Env::new();
                seed(&env, "board", "k1");
                hold(&env, "x");
                let dir = env.dir("alpha");
                let out = env
                    .agent("sess-1", &dir)
                    .args(["acquire", "board", "--for", "10m"])
                    .output()
                    .unwrap();
                assert_eq!(out.status.code(), Some(6), "{out:?}");
                let body: Value = serde_json::from_slice(&out.stdout).unwrap();
                let request = body["request_id"].as_str().unwrap();
                let error = error_of(env.cmd().args(["cancel", request]), 3);
                assert_eq!(error["code"], "not_found");
                assert_eq!(
                    env.ok(&["queue", "board"])[0]["queue"][0]["request_id"],
                    request
                );
            }
        }

        mod on_agent_session {
            use super::*;

            #[test]
            fn withdraws_its_own_request() {
                let env = Env::new();
                seed(&env, "board", "k1");
                hold(&env, "x");
                let dir = env.dir("alpha");
                let out = env
                    .agent("sess-1", &dir)
                    .args(["acquire", "board", "--for", "10m"])
                    .output()
                    .unwrap();
                let body: Value = serde_json::from_slice(&out.stdout).unwrap();
                let request = body["request_id"].as_str().unwrap();
                json_of(env.agent("sess-1", &dir).args(["cancel", request]));
                assert_eq!(env.ok(&["queue", "board"])[0]["queue"], json!([]));
            }
        }
    }

    mod release {
        use super::*;

        mod on_lent_lease {
            use super::*;

            #[test]
            fn ends_it() {
                let env = Env::new();
                let (paused, _) = lent(&env);
                let body = env.ok(&["release", &paused]);
                assert_eq!(body["state"], "ended", "{body}");
            }
        }

        #[test]
        fn starts_cleanup_and_confirms_clean() {
            let env = Env::new();
            seed(&env, "board", "k1");
            let lease = lease_of(&env.ok(&["acquire", "board", "--for", "10m"]));
            let body = env.ok(&["release", &lease]);
            assert_eq!(body["state"], "ended", "{body}");
            assert_eq!(body["end_cause"], "released");
            let ended = &audit(&env, "lease_ended")[0]["detail"];
            assert_eq!(ended["lease"], lease.as_str());
            assert_eq!(ended["cleanup_confirmed"], true);
            assert_eq!(unit_status(&env)["dirty"], Value::Null);
        }
    }

    mod extend {
        use super::*;

        mod on_borrowers_lease {
            use super::*;

            #[test]
            fn moves_its_end() {
                let env = Env::new();
                let (_, borrower) = lent(&env);
                let before = now_ms();
                let body = env.ok(&["extend", &borrower, "--for", "1h"]);
                assert!(
                    body["ends_at"].as_i64().unwrap() >= before + 3_600_000,
                    "{body}"
                );
            }
        }

        #[test]
        fn new_end_is_now_plus_duration() {
            let env = Env::new();
            seed(&env, "board", "k1");
            let lease = lease_of(&env.ok(&["acquire", "board", "--for", "10m"]));
            let before = now_ms();
            let body = env.ok(&["extend", &lease, "--for", "1h"]);
            let after = now_ms();
            let ends = body["ends_at"].as_i64().unwrap();
            assert!(
                (before + 3_600_000..=after + 3_600_000).contains(&ends),
                "{before} {ends} {after}"
            );
        }

        mod as_an_agent {
            use super::*;

            #[test]
            fn next_adds_no_need_to_extend_again() {
                let env = Env::new();
                seed(&env, "board", "k1");
                let dir = env.dir("alpha");
                let lease = lease_of(&json_of(
                    env.agent("sess-1", &dir)
                        .args(["acquire", "board", "--for", "10m"]),
                ));
                let body = json_of(
                    env.agent("sess-1", &dir)
                        .args(["extend", &lease, "--for", "1h"]),
                );
                let next = body["next"].as_str().unwrap();
                assert!(next.contains("clerk release"), "{next}");
                assert!(
                    next.contains(
                        "No need to extend again unless the clerk tells you someone is waiting."
                    ),
                    "{next}"
                );
            }
        }

        mod on_higher_priority_waiter {
            use super::*;

            #[test]
            fn exits_4_showing_the_waiting_purpose() {
                let env = Env::new();
                seed(&env, "board", "k1");
                let lease = lease_of(&env.ok(&["acquire", "board", "--for", "10m"]));
                env.rpc(
                    "acquire",
                    &user("w"),
                    json!({
                        "target": {"resource": "board"},
                        "duration_ms": 60_000,
                        "priority": "high",
                        "purpose": "urgent flash",
                    }),
                )
                .unwrap();
                let error = error_of(env.cmd().args(["extend", &lease, "--for", "1h"]), 4);
                assert_eq!(error["code"], "extend_refused");
                assert_eq!(error["details"]["waiting_purpose"], "urgent flash");
            }
        }
    }

    mod run {
        use super::*;

        mod on_agent_session_with_another_lease {
            use super::*;

            #[test]
            fn leaves_that_leases_notices_for_the_session() {
                let env = Env::new();
                seed(&env, "board", "k1");
                add_u2(&env);
                let dir = env.dir("alpha");
                let other = agent_holds_u2(&env, "sess-1", &dir);
                env.agent("sess-1", &dir)
                    .env("CLERK", env!("CARGO_BIN_EXE_clerk"))
                    .env("OTHER", &other)
                    .args([
                        "run",
                        "board/u1",
                        "--for",
                        "10m",
                        "--",
                        "sh",
                        "-c",
                        "\"$CLERK\" release \"$OTHER\" >/dev/null && sleep 1",
                    ])
                    .assert()
                    .code(0);
                assert!(session_has_notice_for(&env, "sess-1", &dir, &other));
            }
        }

        mod on_cmd {
            use super::*;

            #[test]
            fn receives_clerk_unit_env() {
                let env = Env::new();
                seed(&env, "board", "k1");
                let out = env
                    .cmd()
                    .args([
                        "run",
                        "board",
                        "--for",
                        "10m",
                        "--",
                        "sh",
                        "-c",
                        "echo \"$CLERK_LEASE_ID|$CLERK_RESOURCE|$CLERK_UNIT|$CLERK_UNIT_IDENTITY_KEY\"",
                    ])
                    .output()
                    .unwrap();
                assert!(out.status.success(), "{out:?}");
                let text = String::from_utf8(out.stdout).unwrap();
                let fields: Vec<&str> = text.trim().split('|').collect();
                assert_eq!(fields.len(), 4, "{text}");
                assert!(!fields[0].is_empty(), "{text}");
                assert_eq!(&fields[1..], ["board", "u1", "k1"]);
            }

            #[test]
            fn lease_held_by_this_cli_process() {
                let env = Env::new();
                seed(&env, "board", "k1");
                let out = env
                    .cmd()
                    .env("CLERK", env!("CARGO_BIN_EXE_clerk"))
                    .args([
                        "run",
                        "board",
                        "--for",
                        "10m",
                        "--",
                        "sh",
                        "-c",
                        "\"$CLERK\" status --json",
                    ])
                    .output()
                    .unwrap();
                assert!(out.status.success(), "{out:?}");
                let status: Value = serde_json::from_slice(&out.stdout).unwrap();
                let holder = &status["resources"][0]["units"][0]["occupancy"]["holder"];
                assert_eq!(holder["kind"], "cli_process", "{status}");
            }
        }

        mod on_queued {
            use super::*;

            #[test]
            fn waits_and_claims_then_runs_cmd() {
                let env = Env::new();
                seed(&env, "board", "k1");
                let theirs = hold(&env, "x");
                let mut child = spawn(
                    &env,
                    &["run", "board", "--for", "10m", "--", "echo", "ran"],
                    None,
                );
                wait_until_queued(&env);
                assert!(child.try_wait().unwrap().is_none(), "ran while queued");
                free(&env, "x", &theirs);
                assert_eq!(code_of(&mut child), 0);
                assert_eq!(stdout_of(&mut child).trim(), "ran");
            }
        }

        mod on_cmd_exit_0 {
            use super::*;

            #[test]
            fn releases_with_confirm_clean_and_exits_0() {
                let env = Env::new();
                seed(&env, "board", "k1");
                env.cmd()
                    .args(["run", "board", "--for", "10m", "--", "true"])
                    .assert()
                    .code(0);
                let ended = &audit(&env, "lease_ended")[0]["detail"];
                assert_eq!(ended["cause"], "released");
                assert_eq!(ended["cleanup_confirmed"], true);
                assert_eq!(unit_status(&env)["dirty"], Value::Null);
            }
        }

        mod on_cmd_exit_3 {
            use super::*;

            #[test]
            fn unit_dirty_command_failed_and_exit_3() {
                let env = Env::new();
                seed(&env, "board", "k1");
                env.cmd()
                    .args(["run", "board", "--for", "10m", "--", "sh", "-c", "exit 3"])
                    .assert()
                    .code(3);
                let unit = unit_status(&env);
                assert_eq!(unit["dirty"]["reason"], "command_failed", "{unit}");
                assert_eq!(unit["occupancy"]["kind"], "free", "{unit}");
            }
        }

        /// A command that says "started", then on SIGTERM says
        /// "terminated" and exits 7.
        const PATIENT: &str =
            "trap 'echo terminated; exit 7' TERM; echo started; while :; do sleep 0.1; done";

        mod on_override {
            use super::*;

            #[test]
            fn sigterms_cmd_at_the_cleanup_deadline() {
                let env = Env::new();
                let config = env.paths().config;
                fs::create_dir_all(config.parent().unwrap()).unwrap();
                fs::write(&config, "cleanup_window = 2\n").unwrap();
                seed(&env, "board", "k1");
                let mut child = spawn(
                    &env,
                    &["run", "board", "--for", "10m", "--", "sh", "-c", PATIENT],
                    None,
                );
                let out = lines(&mut child);
                assert_eq!(out.recv_timeout(PATIENCE).unwrap(), "started");
                let dir = env.dir("alpha");
                let mut agent = agent_caller("sess-1", &dir);
                agent.override_reason = Some("the user asked".to_owned());
                let overridden = Instant::now();
                env.rpc(
                    "acquire",
                    &agent,
                    json!({
                        "target": {"resource": "board"},
                        "duration_ms": 60_000,
                        "purpose": "take it",
                        "override_reason": "the user asked",
                    }),
                )
                .unwrap();
                assert_eq!(out.recv_timeout(PATIENCE).unwrap(), "terminated");
                assert!(
                    overridden.elapsed() >= Duration::from_millis(1500),
                    "{:?}",
                    overridden.elapsed()
                );
                assert_eq!(code_of(&mut child), 7);
            }
        }

        mod on_admin_release {
            use super::*;

            #[test]
            fn sigterms_cmd() {
                let env = Env::new();
                seed(&env, "board", "k1");
                let mut child = spawn(
                    &env,
                    &["run", "board", "--for", "10m", "--", "sh", "-c", PATIENT],
                    None,
                );
                let out = lines(&mut child);
                assert_eq!(out.recv_timeout(PATIENCE).unwrap(), "started");
                let lease = unit_status(&env)["occupancy"]["lease_id"]
                    .as_str()
                    .unwrap()
                    .to_owned();
                env.rpc(
                    "admin_release",
                    &user("admin"),
                    json!({ "lease_id": lease }),
                )
                .unwrap();
                assert_eq!(out.recv_timeout(PATIENCE).unwrap(), "terminated");
                assert_eq!(code_of(&mut child), 7);
            }
        }

        /// A command that says "started", then ignores SIGTERM.
        const STUBBORN: &str = "trap '' TERM; echo started; exec sleep 60";

        /// `run` of `command` under a 2 s cleanup window, the lease then
        /// released by an administrator; its stderr once it ended.
        fn run_ended_by_admin(command: &str) -> (i32, String, Duration) {
            let env = Env::new();
            let config = env.paths().config;
            fs::create_dir_all(config.parent().unwrap()).unwrap();
            fs::write(&config, "cleanup_window = 2\n").unwrap();
            seed(&env, "board", "k1");
            let mut child = spawn(
                &env,
                &["run", "board", "--for", "10m", "--", "sh", "-c", command],
                None,
            );
            let out = lines(&mut child);
            assert_eq!(out.recv_timeout(PATIENCE).unwrap(), "started");
            let lease = unit_status(&env)["occupancy"]["lease_id"]
                .as_str()
                .unwrap()
                .to_owned();
            let released = Instant::now();
            env.rpc(
                "admin_release",
                &user("admin"),
                json!({ "lease_id": lease }),
            )
            .unwrap();
            let code = code_of(&mut child);
            let took = released.elapsed();
            let mut stderr = String::new();
            std::io::Read::read_to_string(&mut child.stderr.take().unwrap(), &mut stderr).unwrap();
            (code, stderr, took)
        }

        mod on_the_lease_ending_while_cmd_ignores_sigterm {
            use super::*;

            #[test]
            fn sigkills_after_the_cleanup_window() {
                let (code, _, took) = run_ended_by_admin(STUBBORN);
                assert_eq!(code, 128 + libc::SIGKILL, "killed, not left running");
                assert!(took >= Duration::from_millis(1500), "{took:?}");
            }

            #[test]
            fn says_so_on_stderr() {
                let (_, stderr, _) = run_ended_by_admin(STUBBORN);
                assert!(stderr.contains("SIGKILL"), "{stderr}");
            }
        }

        mod on_cmd_exiting_after_sigterm {
            use super::*;

            #[test]
            fn sends_no_sigkill() {
                let (code, stderr, _) = run_ended_by_admin(PATIENT);
                assert_eq!(code, 7);
                assert!(!stderr.contains("SIGKILL"), "{stderr}");
            }
        }

        mod on_sigint {
            use super::*;

            #[test]
            fn forwards_it_to_cmd() {
                let env = Env::new();
                seed(&env, "board", "k1");
                let mut child = spawn(
                    &env,
                    &[
                        "run",
                        "board",
                        "--for",
                        "10m",
                        "--",
                        "sh",
                        "-c",
                        "trap 'echo interrupted; exit 9' INT; echo started; while :; do sleep 0.1; done",
                    ],
                    None,
                );
                let out = lines(&mut child);
                assert_eq!(out.recv_timeout(PATIENCE).unwrap(), "started");
                let pid = libc::pid_t::try_from(child.id()).unwrap();
                // SAFETY: plain kill(2) on our own child.
                assert_eq!(unsafe { libc::kill(pid, libc::SIGINT) }, 0);
                assert_eq!(out.recv_timeout(PATIENCE).unwrap(), "interrupted");
                assert_eq!(code_of(&mut child), 9);
                let mut stderr = String::new();
                std::io::Read::read_to_string(&mut child.stderr.take().unwrap(), &mut stderr)
                    .unwrap();
                assert!(stderr.contains("Passing SIGINT on"), "{stderr}");
            }
        }
    }

    mod wait {
        use super::*;

        #[test]
        fn prints_notices_as_they_arrive() {
            let env = Env::new();
            seed(&env, "board", "k1");
            let theirs = hold(&env, "x");
            env.cmd()
                .args(["acquire", "board", "--for", "10m"])
                .assert()
                .code(6);
            let mut child = spawn(&env, &["wait"], None);
            let out = lines(&mut child);
            free(&env, "x", &theirs);
            // Other notices of the same transaction (a `lease_ended`) may
            // come first; the offer must come by the deadline.
            let deadline = Instant::now() + PATIENCE;
            let mut seen = Vec::new();
            let offered = loop {
                let left = deadline.saturating_duration_since(Instant::now());
                let Ok(line) = out.recv_timeout(left) else {
                    break false;
                };
                let notice: Value = serde_json::from_str(&line).unwrap();
                if notice["kind"] == "offered" {
                    break true;
                }
                seen.push(notice);
            };
            let _ = child.kill();
            let _ = child.wait();
            assert!(offered, "no offer; saw {seen:?}");
        }

        mod on_once {
            use super::*;

            #[test]
            fn returns_after_the_first_batch() {
                let env = Env::new();
                seed(&env, "board", "k1");
                let theirs = hold(&env, "x");
                env.cmd()
                    .args(["acquire", "board", "--for", "10m"])
                    .assert()
                    .code(6);
                free(&env, "x", &theirs);
                let body = env.ok(&["wait", "--once"]);
                let kinds = strings(&body, "kind");
                assert!(kinds.contains(&"offered".to_owned()), "{body}");
            }
        }

        /// `sess-1` in `dir` queued for `board` behind user `x`; returns
        /// x's lease.
        fn agent_queued(env: &Env, dir: &Path) -> String {
            seed(env, "board", "k1");
            let theirs = hold(env, "x");
            env.agent("sess-1", dir)
                .args(["acquire", "board", "--for", "10m"])
                .assert()
                .code(6);
            theirs
        }

        mod on_an_agent_session {
            use super::*;

            mod on_pending_notices {
                use super::*;

                #[test]
                fn prints_one_batch_with_summary_and_next_and_exits_0() {
                    let env = Env::new();
                    let dir = env.dir("alpha");
                    let theirs = agent_queued(&env, &dir);
                    free(&env, "x", &theirs);
                    let body = json_of(env.agent("sess-1", &dir).args(["wait"]));
                    let kinds = strings(&body["notices"], "kind");
                    assert!(kinds.contains(&"offered".to_owned()), "{body}");
                    assert!(body["summary"].is_array(), "{body}");
                    assert!(
                        body["next"].as_str().unwrap().contains("clerk wait"),
                        "{body}"
                    );
                }

                #[test]
                fn claims_an_offered_lease_and_carries_the_grant() {
                    let env = Env::new();
                    let dir = env.dir("alpha");
                    let theirs = agent_queued(&env, &dir);
                    free(&env, "x", &theirs);
                    let body = json_of(env.agent("sess-1", &dir).args(["wait"]));
                    let claimed = body["claimed"].as_array().unwrap();
                    assert_eq!(claimed.len(), 1, "{body}");
                    assert_eq!(claimed[0]["state"], "held", "{body}");
                    let mine = json_of(env.agent("sess-1", &dir).args(["leases", "--mine"]));
                    assert_eq!(mine["leases"][0]["state"], "held", "{mine}");
                }

                /// Review finding 3: an offer this session already holds
                /// (claimed by hand, or by a wait that died before acking)
                /// is dropped as superseded, not a failed claim.
                #[test]
                fn an_offer_already_claimed_is_dropped_not_a_failed_claim() {
                    let env = Env::new();
                    let dir = env.dir("alpha");
                    let theirs = agent_queued(&env, &dir);
                    free(&env, "x", &theirs);
                    let lease = lease_of(&unit_status(&env)["occupancy"]);
                    json_of(env.agent("sess-1", &dir).args(["claim", &lease]));
                    let body = json_of(env.agent("sess-1", &dir).args(["wait", "--timeout", "1s"]));
                    // The offer is superseded by the claim: nothing to report,
                    // and no failed claim.
                    assert_eq!(body["notices"], json!([]), "{body}");
                    assert!(
                        !body["summary"].to_string().contains("Could not claim"),
                        "{body}"
                    );
                }

                #[test]
                fn marks_them_delivered_once_printed() {
                    let env = Env::new();
                    let dir = env.dir("alpha");
                    let theirs = agent_queued(&env, &dir);
                    free(&env, "x", &theirs);
                    json_of(env.agent("sess-1", &dir).args(["wait"]));
                    let again =
                        json_of(env.agent("sess-1", &dir).args(["wait", "--timeout", "1s"]));
                    assert_eq!(again["notices"], json!([]), "{again}");
                }
            }

            mod on_timeout {
                use super::*;

                #[test]
                fn exits_0_with_an_empty_batch_saying_to_start_it_again() {
                    let env = Env::new();
                    let dir = env.dir("alpha");
                    let body = json_of(env.agent("sess-1", &dir).args(["wait", "--timeout", "1s"]));
                    assert_eq!(body["notices"], json!([]), "{body}");
                    assert!(
                        body["next"].as_str().unwrap().contains("clerk wait"),
                        "{body}"
                    );
                }

                /// Peer report 3: a wait killed outright (no chance to
                /// disarm) holds the arm a few seconds; the next wait waits
                /// that out instead of exiting "already armed".
                #[test]
                fn a_wait_started_right_after_a_killed_one_arms() {
                    let env = Env::new();
                    let dir = env.dir("alpha");
                    let mut child = spawn(&env, &["wait"], Some("sess-1"));
                    std::thread::sleep(Duration::from_millis(800));
                    let pid = i32::try_from(child.0.id()).unwrap();
                    // SAFETY: plain kill(2) on our own child.
                    unsafe { libc::kill(pid, libc::SIGKILL) };
                    let _ = child.0.wait();
                    let body = json_of(env.agent("sess-1", &dir).args(["wait", "--timeout", "8s"]));
                    assert_ne!(body["armed"], true, "{body}");
                }

                /// Peer report 2: a `--follow` wait that ends says why.
                #[test]
                fn a_follow_wait_that_ends_says_why() {
                    let env = Env::new();
                    let dir = env.dir("alpha");
                    let out = env
                        .agent_md("sess-1", &dir)
                        .args(["wait", "--follow", "--timeout", "1s"])
                        .output()
                        .unwrap();
                    let text = String::from_utf8(out.stdout).unwrap();
                    assert!(text.contains("Next: "), "{text:?}");
                }

                /// Research finding 1: re-arming right after a Monitor
                /// expiry (SIGTERM) arms, instead of "already armed".
                #[test]
                fn a_wait_started_right_after_arms() {
                    let env = Env::new();
                    let dir = env.dir("alpha");
                    let child = spawn(&env, &["wait"], Some("sess-1"));
                    std::thread::sleep(Duration::from_millis(800));
                    let pid = i32::try_from(child.0.id()).unwrap();
                    // SAFETY: plain kill(2) on our own child.
                    unsafe { libc::kill(pid, libc::SIGTERM) };
                    let mut child = child;
                    assert!(child.0.wait().unwrap().success());
                    let body = json_of(env.agent("sess-1", &dir).args(["wait", "--timeout", "1s"]));
                    assert_ne!(body["armed"], true, "{body}");
                }
            }

            mod on_another_wait_already_armed {
                use super::*;

                #[test]
                fn exits_0_at_once_saying_one_is_armed_and_takes_nothing() {
                    let env = Env::new();
                    let dir = env.dir("alpha");
                    let theirs = agent_queued(&env, &dir);
                    let mut first = spawn(&env, &["wait"], Some("sess-1"));
                    std::thread::sleep(Duration::from_millis(800));
                    let started = Instant::now();
                    let body = json_of(env.agent("sess-1", &dir).args(["wait"]));
                    // It waits out the other's arm (ARM_GRACE, 6 s) before giving way.
                    assert!(started.elapsed() < Duration::from_secs(12));
                    assert_eq!(body["armed"], true, "{body}");
                    assert!(
                        body["summary"][0]
                            .as_str()
                            .unwrap()
                            .contains("already armed"),
                        "{body}"
                    );
                    free(&env, "x", &theirs);
                    assert_eq!(code_of(&mut first), 0);
                }
            }

            mod on_the_session_moved_on {
                use super::*;

                #[test]
                fn exits_0_with_an_empty_batch() {
                    // `/clear`: the same process now runs another session.
                    let env = Env::new();
                    let dir = env.dir("alpha");
                    agent_queued(&env, &dir);
                    let mut old = spawn(&env, &["wait"], Some("sess-1"));
                    std::thread::sleep(Duration::from_millis(800));
                    // The SessionStart hook of the new session moves the process.
                    let input = json!({"session_id": "sess-2", "hook_event_name": "SessionStart",
                                       "source": "clear"});
                    env.cmd()
                        .args(["hook", "session-start"])
                        .env(CLAUDE_PID, std::process::id().to_string())
                        .write_stdin(input.to_string())
                        .assert()
                        .success();
                    assert_eq!(code_of(&mut old), 0);
                }
            }

            mod on_the_host_process_exiting {
                use super::*;

                #[test]
                fn exits_0_within_a_few_seconds() {
                    let env = Env::new();
                    let dir = env.dir("alpha");
                    let mut host = std::process::Command::new("sleep")
                        .arg("300")
                        .spawn()
                        .unwrap();
                    let mut wait = std::process::Command::new(env!("CARGO_BIN_EXE_clerk"))
                        .arg("wait")
                        .env("CLERK_HOME", env.home())
                        .env(SESSION_VAR, "sess-1")
                        .env(CLAUDE_PID, host.id().to_string())
                        .current_dir(&dir)
                        .stdin(Stdio::null())
                        .stdout(Stdio::piped())
                        .spawn()
                        .unwrap();
                    std::thread::sleep(Duration::from_millis(800));
                    host.kill().unwrap();
                    host.wait().unwrap();
                    let killed = Instant::now();
                    loop {
                        if let Some(status) = wait.try_wait().unwrap() {
                            assert!(status.success());
                            break;
                        }
                        assert!(killed.elapsed() < Duration::from_secs(5), "wait still runs");
                        std::thread::sleep(Duration::from_millis(100));
                    }
                }
            }

            mod on_sigterm {
                use super::*;

                #[test]
                fn prints_an_empty_batch_saying_to_start_it_again_and_exits_0() {
                    let env = Env::new();
                    let mut child = spawn(&env, &["wait"], Some("sess-1"));
                    std::thread::sleep(Duration::from_millis(800));
                    let pid = i32::try_from(child.0.id()).unwrap();
                    // SAFETY: plain kill(2) on our own child.
                    unsafe { libc::kill(pid, libc::SIGTERM) };
                    let mut stdout = Vec::new();
                    std::io::Read::read_to_end(&mut child.0.stdout.take().unwrap(), &mut stdout)
                        .unwrap();
                    assert!(child.0.wait().unwrap().success());
                    let body: Value = serde_json::from_slice(&stdout).unwrap();
                    assert_eq!(body["notices"], json!([]), "{body}");
                    assert!(
                        body["next"].as_str().unwrap().contains("clerk wait"),
                        "{body}"
                    );
                }
            }

            mod on_follow {
                use super::*;

                #[test]
                fn prints_one_line_per_notice_and_keeps_running() {
                    let env = Env::new();
                    let dir = env.dir("alpha");
                    let theirs = agent_queued(&env, &dir);
                    let mut child = spawn(&env, &["wait", "--follow"], Some("sess-1"));
                    let out = lines(&mut child.0);
                    free(&env, "x", &theirs);
                    let first: Value =
                        serde_json::from_str(&out.recv_timeout(PATIENCE).unwrap()).unwrap();
                    assert_eq!(first["notice"]["kind"], "offered", "{first}");
                    assert!(first["claimed"]["lease_id"].is_string(), "{first}");
                    assert!(first["next"].is_string(), "{first}");
                    let lease = first["claimed"]["lease_id"].as_str().unwrap().to_owned();
                    env.rpc(
                        "admin_release",
                        &user("admin"),
                        json!({ "lease_id": lease }),
                    )
                    .unwrap();
                    let second: Value =
                        serde_json::from_str(&out.recv_timeout(PATIENCE).unwrap()).unwrap();
                    assert_eq!(second["notice"]["kind"], "lease_ended", "{second}");
                    assert!(child.0.try_wait().unwrap().is_none(), "still running");
                }
            }
        }

        /// Research finding 2: Monitor cuts events at ~500 characters, so a
        /// `--follow` event stays short even for a resource with long usage.
        mod on_follow_with_long_usage {
            use super::*;

            fn first_event(env: &Env, dir: &Path, json: bool) -> String {
                env.ok(&[
                    "resource",
                    "create",
                    "board",
                    "--type",
                    "generic",
                    "--usage",
                    &"Flash it with the vendor tool; hold BOOT while plugging in. ".repeat(20),
                ]);
                env.ok(&["unit", "add", "board", "u1", "--key", "k1"]);
                let theirs = hold(env, "x");
                env.agent("sess-1", dir)
                    .args(["acquire", "board", "--for", "10m"])
                    .assert()
                    .code(6);
                let mut cmd = std::process::Command::new(env!("CARGO_BIN_EXE_clerk"));
                if json {
                    cmd.arg("--json");
                }
                let mut child = cmd
                    .args(["wait", "--follow"])
                    .env("CLERK_HOME", env.home())
                    .env(SESSION_VAR, "sess-1")
                    .env(CLAUDE_PID, std::process::id().to_string())
                    .current_dir(dir)
                    .stdin(Stdio::null())
                    .stdout(Stdio::piped())
                    .spawn()
                    .unwrap();
                let out = lines(&mut child);
                free(env, "x", &theirs);
                let mut event = Vec::new();
                while let Ok(line) = out.recv_timeout(Duration::from_secs(3)) {
                    let last = json || line.starts_with("Next: ");
                    event.push(line);
                    if last {
                        break;
                    }
                }
                let _ = child.kill();
                let _ = child.wait();
                event.join("\n")
            }

            #[test]
            fn a_markdown_event_is_under_500_characters_with_notice_lease_and_next() {
                let env = Env::new();
                let dir = env.dir("alpha");
                let event = first_event(&env, &dir, false);
                assert!(
                    event.chars().count() < 500,
                    "{} chars:\n{event}",
                    event.chars().count()
                );
                assert!(event.starts_with("## Notice: offered"), "{event}");
                assert!(event.contains("lse_"), "{event}");
                assert!(
                    event.lines().last().unwrap().starts_with("Next: "),
                    "{event}"
                );
            }

            #[test]
            fn a_json_event_is_under_500_characters_with_notice_lease_and_next() {
                let env = Env::new();
                let dir = env.dir("alpha");
                let event = first_event(&env, &dir, true);
                assert!(
                    event.chars().count() < 500,
                    "{} chars:\n{event}",
                    event.chars().count()
                );
                let v: Value = serde_json::from_str(&event).unwrap();
                assert_eq!(v["notice"]["kind"], "offered", "{v}");
                assert!(v["claimed"]["lease_id"].is_string(), "{v}");
                assert!(v["next"].is_string(), "{v}");
            }
        }

        mod on_an_agent_session_in_markdown {
            use super::*;

            fn text_of(cmd: &mut Command) -> String {
                String::from_utf8(cmd.output().unwrap().stdout).unwrap()
            }

            #[test]
            fn one_batch_is_notice_blocks_the_claimed_lease_and_next_last() {
                let env = Env::new();
                let dir = env.dir("alpha");
                let theirs = agent_queued(&env, &dir);
                free(&env, "x", &theirs);
                let text = text_of(env.agent_md("sess-1", &dir).arg("wait"));
                assert!(text.contains("## Claimed: lease lse_"), "{text}");
                assert!(
                    text.trim_end()
                        .lines()
                        .last()
                        .unwrap()
                        .starts_with("Next: "),
                    "{text}"
                );
                assert!(text.contains("clerk wait"), "{text}");
                assert!(!text.contains('{'), "{text}");
            }

            /// Notices that need no action must not end a wait: each wake
            /// re-reads the agent's whole conversation.
            #[test]
            fn a_cleanup_notice_of_a_finished_lease_does_not_end_the_wait() {
                let env = Env::new();
                let dir = env.dir("alpha");
                seed(&env, "board", "k1");
                let lease = lease_of(&json_of(
                    env.agent("sess-1", &dir)
                        .args(["acquire", "board", "--for", "10m"]),
                ));
                json_of(env.agent("sess-1", &dir).args(["release", &lease]));
                let text = text_of(
                    env.agent_md("sess-1", &dir)
                        .args(["wait", "--timeout", "1s"]),
                );
                assert!(!text.contains("## Notice"), "{text}");
            }

            mod on_an_offer_claimed_by_the_wait {
                use super::*;

                fn claimed_batch() -> String {
                    let env = Env::new();
                    let dir = env.dir("alpha");
                    let theirs = agent_queued(&env, &dir);
                    free(&env, "x", &theirs);
                    text_of(env.agent_md("sess-1", &dir).arg("wait"))
                }

                #[test]
                fn prints_a_claimed_heading_and_no_claim_before_the_deadline_text() {
                    let text = claimed_batch();
                    assert!(text.contains("## Claimed: lease lse_"), "{text}");
                    assert!(!text.contains("before the deadline"), "{text}");
                    assert!(!text.contains("## Notice: offered"), "{text}");
                }

                #[test]
                fn next_does_not_ask_to_claim() {
                    let text = claimed_batch();
                    let next = text.lines().find(|l| l.starts_with("Next: ")).unwrap();
                    assert!(next.contains("It is yours (claimed)"), "{text}");
                    assert!(!next.contains("claim lease"), "{text}");
                    assert!(!next.contains("Act on each notice"), "{text}");
                }
            }

            mod on_a_follow_wait_killed_after_notices_were_printed {
                use super::*;

                #[test]
                fn the_last_line_does_not_say_before_any_notice_arrived() {
                    let env = Env::new();
                    let dir = env.dir("alpha");
                    let theirs = agent_queued(&env, &dir);
                    let mut child = std::process::Command::new(env!("CARGO_BIN_EXE_clerk"))
                        .args(["wait", "--follow"])
                        .env("CLERK_HOME", env.home())
                        .env(SESSION_VAR, "sess-1")
                        .env(CLAUDE_PID, std::process::id().to_string())
                        .current_dir(&dir)
                        .stdin(Stdio::null())
                        .stdout(Stdio::piped())
                        .spawn()
                        .unwrap();
                    let out = lines(&mut child);
                    free(&env, "x", &theirs);
                    let mut seen = Vec::new();
                    while let Ok(line) = out.recv_timeout(PATIENCE) {
                        let next = line.starts_with("Next: ");
                        seen.push(line);
                        if next {
                            break;
                        }
                    }
                    let pid = i32::try_from(child.id()).unwrap();
                    // SAFETY: plain kill(2) on our own child.
                    unsafe { libc::kill(pid, libc::SIGTERM) };
                    while let Ok(line) = out.recv_timeout(PATIENCE) {
                        seen.push(line);
                    }
                    let _ = child.wait();
                    let text = seen.join("\n");
                    assert!(text.contains("## Notice: offered"), "{text}");
                    assert!(
                        text.contains("The wait was stopped (time limit or signal)."),
                        "{text}"
                    );
                    assert!(!text.contains("before any notice arrived"), "{text}");
                }
            }

            #[test]
            fn a_position_change_alone_does_not_end_the_wait() {
                let env = Env::new();
                let dir = env.dir("alpha");
                seed(&env, "board", "k1");
                hold(&env, "x");
                let ahead = env
                    .rpc(
                        "acquire",
                        &user("ahead"),
                        json!({"target": {"resource": "board"}, "duration_ms": 600_000,
                               "purpose": "first in line"}),
                    )
                    .unwrap();
                env.agent("sess-1", &dir)
                    .args(["acquire", "board", "--for", "10m"])
                    .assert()
                    .code(6);
                env.rpc(
                    "cancel",
                    &user("ahead"),
                    json!({"request_id": ahead["request_id"]}),
                )
                .unwrap();
                let text = text_of(
                    env.agent_md("sess-1", &dir)
                        .args(["wait", "--timeout", "1s"]),
                );
                assert!(!text.contains("## Notice"), "{text}");
            }

            #[test]
            fn a_timeout_is_one_sentence_and_next() {
                let env = Env::new();
                let dir = env.dir("alpha");
                let text = text_of(
                    env.agent_md("sess-1", &dir)
                        .args(["wait", "--timeout", "1s"]),
                );
                let lines: Vec<&str> = text.trim().lines().filter(|l| !l.is_empty()).collect();
                assert_eq!(lines.len(), 2, "{text}");
                assert!(lines[1].starts_with("Next: "), "{text}");
            }

            #[test]
            fn follow_prints_one_block_per_notice_each_with_next() {
                let env = Env::new();
                let dir = env.dir("alpha");
                let theirs = agent_queued(&env, &dir);
                let mut child = std::process::Command::new(env!("CARGO_BIN_EXE_clerk"))
                    .args(["wait", "--follow"])
                    .env("CLERK_HOME", env.home())
                    .env(SESSION_VAR, "sess-1")
                    .env(CLAUDE_PID, std::process::id().to_string())
                    .current_dir(&dir)
                    .stdin(Stdio::null())
                    .stdout(Stdio::piped())
                    .spawn()
                    .unwrap();
                let out = lines(&mut child);
                free(&env, "x", &theirs);
                let mut seen = Vec::new();
                while let Ok(line) = out.recv_timeout(Duration::from_secs(3)) {
                    seen.push(line);
                    if seen.last().is_some_and(|l| l.starts_with("Next: ")) {
                        break;
                    }
                }
                let _ = child.kill();
                let _ = child.wait();
                let text = seen.join("\n");
                assert!(text.starts_with("## Notice: offered"), "{text}");
                assert!(text.contains("- claimed: lse_"), "{text}");
                assert!(text.ends_with(&seen.last().unwrap().clone()), "{text}");
                assert!(seen.last().unwrap().starts_with("Next: "), "{text}");
            }

            #[test]
            fn an_error_in_follow_reaches_stdout() {
                let env = Env::new();
                let dir = env.dir("alpha");
                let text = text_of(
                    env.cmd()
                        .args(["wait", "--follow"])
                        .env(SESSION_VAR, "sess-1")
                        .current_dir(&dir),
                );
                assert!(text.starts_with("## Error: agent_unidentified"), "{text}");
            }
        }

        mod on_user {
            use super::*;

            #[test]
            fn sees_the_notices_of_its_detached_requests() {
                let env = Env::new();
                seed(&env, "board", "k1");
                let theirs = hold(&env, "x");
                env.cmd()
                    .args(["acquire", "board", "--for", "10m"])
                    .assert()
                    .code(6);
                free(&env, "x", &theirs);
                let body = env.ok(&["wait", "--once"]);
                let kinds = strings(&body, "kind");
                assert!(kinds.contains(&"offered".to_owned()), "{body}");
            }
        }
    }

    mod agent_commands {
        use super::*;

        /// `sess-1` in a fresh project holding `board`; its lease id.
        fn agent_holds(env: &Env) -> (PathBuf, String) {
            seed(env, "board", "k1");
            let dir = env.dir("alpha");
            let body = json_of(
                env.agent("sess-1", &dir)
                    .args(["acquire", "board", "--for", "10m"]),
            );
            (dir, lease_of(&body))
        }

        /// Spec §14.1: a grant's `Next:` points at `clerk hand` when the
        /// lease looks like a bench.
        mod bench_hint {
            use super::*;

            fn next_of(env: &Env, args: &[&str]) -> String {
                let dir = env.dir("alpha");
                let mut full = vec!["acquire", "board/u1"];
                full.extend_from_slice(args);
                let body = json_of(env.agent("sess-1", &dir).args(&full));
                assert_eq!(body["outcome"], "granted", "{body}");
                body["next"].as_str().unwrap().to_owned()
            }

            #[test]
            fn on_a_lease_of_two_hours_next_has_the_generic_hint_with_the_real_lease_id() {
                let env = Env::new();
                seed(&env, "board", "k1");
                let dir = env.dir("alpha");
                let body = json_of(
                    env.agent("sess-1", &dir)
                        .args(["acquire", "board/u1", "--for", "2h"]),
                );
                let lease = lease_of(&body);
                let next = body["next"].as_str().unwrap();
                assert!(
                    next.contains(&format!("`clerk hand {lease} --pid <pid>`")),
                    "{body}"
                );
                assert!(
                    next.contains("docker inspect -f '{{.State.Pid}}' <name>"),
                    "{body}"
                );
            }

            #[test]
            fn on_an_interruptible_short_lease_next_has_the_generic_hint() {
                let env = Env::new();
                seed(&env, "board", "k1");
                let next = next_of(&env, &["--for", "10m", "--interruptible"]);
                assert!(next.contains("clerk hand"), "{next}");
            }

            #[test]
            fn on_a_short_plain_lease_next_has_no_hand_hint() {
                let env = Env::new();
                seed(&env, "board", "k1");
                let next = next_of(&env, &["--for", "119m"]);
                assert!(!next.contains("clerk hand"), "{next}");
            }

            #[test]
            fn on_a_process_held_lease_next_has_no_hand_hint() {
                let env = Env::new();
                seed(&env, "board", "k1");
                let path = env.home().join("bench-log");
                fs::write(&path, b"").unwrap();
                let bench = Orphan::open(&path);
                let next = next_of(&env, &["--for", "3h", "--held-by", &bench.0.to_string()]);
                assert!(!next.contains("clerk hand"), "{next}");
            }

            #[test]
            fn for_a_persons_grant_there_is_no_hand_hint() {
                let env = Env::new();
                seed(&env, "board", "k1");
                let out = env
                    .cmd()
                    .args(["--json", "acquire", "board/u1", "--for", "3h"])
                    .output()
                    .unwrap();
                let text = String::from_utf8_lossy(&out.stdout);
                assert!(text.contains("granted"), "{text}");
                assert!(!text.contains("clerk hand"), "{text}");
            }
        }

        mod acquire {
            use super::*;

            #[test]
            fn on_a_free_unit_the_grant_carries_summary_and_next_naming_release() {
                let env = Env::new();
                seed(&env, "board", "k1");
                let dir = env.dir("alpha");
                let body = json_of(
                    env.agent("sess-1", &dir)
                        .args(["acquire", "board", "--for", "10m"]),
                );
                assert!(!body["summary"].as_array().unwrap().is_empty(), "{body}");
                assert!(
                    body["next"].as_str().unwrap().contains("clerk release"),
                    "{body}"
                );
            }

            #[test]
            fn on_queued_exits_6_and_next_says_the_clerk_wakes_the_agent() {
                let env = Env::new();
                seed(&env, "board", "k1");
                hold(&env, "x");
                let dir = env.dir("alpha");
                let out = env
                    .agent("sess-1", &dir)
                    .args(["acquire", "board", "--for", "10m"])
                    .output()
                    .unwrap();
                assert_eq!(out.status.code(), Some(6), "{out:?}");
                let body: Value = serde_json::from_slice(&out.stdout).unwrap();
                assert!(
                    body["next"].as_str().unwrap().contains("wakes you"),
                    "{body}"
                );
            }

            /// Research finding 3: no `?` in the summary.
            #[test]
            fn on_queued_the_summary_names_the_resource_and_cancel_names_the_request() {
                let env = Env::new();
                seed(&env, "board", "k1");
                hold(&env, "x");
                let dir = env.dir("alpha");
                let out = env
                    .agent("sess-1", &dir)
                    .args(["acquire", "board/u1", "--for", "10m"])
                    .output()
                    .unwrap();
                let body: Value = serde_json::from_slice(&out.stdout).unwrap();
                let summary = body["summary"][0].as_str().unwrap();
                assert!(
                    summary.starts_with("Queued for board/u1 at position 1"),
                    "{body}"
                );
                let request = body["request_id"].as_str().unwrap();
                let cancelled = json_of(env.agent("sess-1", &dir).args(["cancel", request]));
                assert_eq!(
                    cancelled["summary"][0],
                    format!("Request {request} is withdrawn."),
                    "{cancelled}"
                );
            }

            #[test]
            fn with_wait_is_refused_saying_the_clerk_wakes_the_agent() {
                let env = Env::new();
                seed(&env, "board", "k1");
                let dir = env.dir("alpha");
                let error = error_of(
                    env.agent("sess-1", &dir)
                        .args(["acquire", "board", "--for", "10m", "--wait"]),
                    2,
                );
                assert!(
                    error["message"].as_str().unwrap().contains("wakes you"),
                    "{error}"
                );
            }
        }

        mod types {
            use super::*;

            #[test]
            fn lists_the_three_types_with_summary_and_next() {
                let env = Env::new();
                let dir = env.dir("alpha");
                let body = json_of(env.agent("sess-1", &dir).args(["types"]));
                let names = strings(&body["types"], "type");
                assert_eq!(names, ["device", "service", "generic"], "{body}");
                assert!(
                    body["next"]
                        .as_str()
                        .unwrap()
                        .contains("clerk resource create")
                );
            }
        }

        mod release_with_cleanup {
            use super::*;

            #[test]
            fn starts_the_cleanup_window_and_confirm_clean_ends_it() {
                let env = Env::new();
                let (dir, lease) = agent_holds(&env);
                let body =
                    json_of(
                        env.agent("sess-1", &dir)
                            .args(["release", &lease, "--cleanup"]),
                    );
                assert_eq!(body["state"], "cleaning", "{body}");
                assert!(
                    body["next"].as_str().unwrap().contains("clerk confirm"),
                    "{body}"
                );
                let body = json_of(env.agent("sess-1", &dir).args(["confirm", &lease, "clean"]));
                assert_eq!(body["state"], "ended", "{body}");
            }
        }

        mod interruptible {
            use super::*;

            #[test]
            fn on_turns_the_lease_interruptible() {
                let env = Env::new();
                let (dir, lease) = agent_holds(&env);
                let body = json_of(
                    env.agent("sess-1", &dir)
                        .args(["interruptible", &lease, "on"]),
                );
                assert_eq!(body["interruptible"], true, "{body}");
                assert!(body["next"].is_string(), "{body}");
            }
        }

        mod yield_refuse {
            use super::*;

            #[test]
            fn without_a_yield_request_fails_with_a_next_step() {
                let env = Env::new();
                let (dir, lease) = agent_holds(&env);
                let out = env
                    .agent("sess-1", &dir)
                    .args(["yield", &lease, "--refuse"])
                    .output()
                    .unwrap();
                assert!(!out.status.success(), "{out:?}");
                let body: Value = serde_json::from_slice(&out.stdout).unwrap();
                assert!(
                    body["error"]["message"]
                        .as_str()
                        .unwrap()
                        .contains("clerk leases --mine"),
                    "{body}"
                );
            }
        }

        mod reclaim_and_claim {
            use super::*;

            #[test]
            fn exist_and_fail_cleanly_on_a_lease_with_nothing_to_do() {
                let env = Env::new();
                let (dir, lease) = agent_holds(&env);
                for cmd in ["reclaim", "claim"] {
                    let out = env
                        .agent("sess-1", &dir)
                        .args([cmd, &lease])
                        .output()
                        .unwrap();
                    let body: Value = serde_json::from_slice(&out.stdout)
                        .unwrap_or_else(|e| panic!("{cmd}: {e}: {out:?}"));
                    assert_ne!(body["error"]["code"], "usage_error", "{cmd}: {body}");
                    assert!(
                        body.get("error").is_some() || body["next"].is_string(),
                        "{cmd}: {body}"
                    );
                }
            }
        }

        mod leases_mine {
            use super::*;

            #[test]
            fn says_whether_a_wait_is_armed() {
                let env = Env::new();
                let (dir, _) = agent_holds(&env);
                let body = json_of(env.agent("sess-1", &dir).args(["leases", "--mine"]));
                assert_eq!(body["armed"], false, "{body}");
                let _wait = spawn(&env, &["wait"], Some("sess-1"));
                std::thread::sleep(Duration::from_millis(800));
                let body = json_of(env.agent("sess-1", &dir).args(["leases", "--mine"]));
                assert_eq!(body["armed"], true, "{body}");
            }
        }

        mod errors {
            use super::*;

            #[test]
            fn not_found_ends_with_the_next_step() {
                let env = Env::new();
                let dir = env.dir("alpha");
                let error = error_of(
                    env.agent("sess-1", &dir)
                        .args(["release", "lse_01ARZ3NDEKTSV4RRFFQ69G5FAV"]),
                    3,
                );
                assert!(
                    error["message"]
                        .as_str()
                        .unwrap()
                        .ends_with("to see where you stand."),
                    "{error}"
                );
            }
        }
    }

    /// Graceful restarts: a restart is announced and waiting clients
    /// reconnect; a stop ends them cleanly.
    mod daemon_restart_under_waiting_clients {
        use super::*;

        #[test]
        fn an_agents_wait_survives_a_restart_and_gets_the_offer() {
            let env = Env::new();
            seed(&env, "board", "k1");
            let theirs = hold(&env, "x");
            let dir = env.dir("alpha");
            env.agent("sess-1", &dir)
                .args(["acquire", "board", "--for", "10m"])
                .assert()
                .code(6);
            let mut wait = spawn(&env, &["wait"], Some("sess-1"));
            std::thread::sleep(Duration::from_millis(800));
            env.ok(&["daemon", "restart"]);
            std::thread::sleep(Duration::from_millis(800));
            assert!(
                wait.try_wait().unwrap().is_none(),
                "the wait died on the restart"
            );
            free(&env, "x", &theirs);
            assert_eq!(code_of(&mut wait), 0);
            let mut out = String::new();
            std::io::Read::read_to_string(&mut wait.0.stdout.take().unwrap(), &mut out).unwrap();
            let body: Value = serde_json::from_str(out.trim()).unwrap();
            assert_eq!(body["notices"][0]["kind"], "offered", "{body}");
        }

        #[test]
        fn an_agents_wait_ends_cleanly_on_a_stop() {
            let env = Env::new();
            let dir = env.dir("alpha");
            env.agent("sess-1", &dir)
                .args(["leases", "--mine"])
                .assert()
                .success();
            let mut wait = spawn(&env, &["wait"], Some("sess-1"));
            std::thread::sleep(Duration::from_millis(800));
            env.ok(&["daemon", "stop"]);
            assert_eq!(code_of(&mut wait), 0);
            let mut out = String::new();
            std::io::Read::read_to_string(&mut wait.0.stdout.take().unwrap(), &mut out).unwrap();
            let body: Value = serde_json::from_str(out.trim()).unwrap();
            assert!(
                body["summary"][0].as_str().unwrap().contains("stopped"),
                "{body}"
            );
        }

        #[test]
        fn an_agents_wait_ends_cleanly_when_the_new_daemon_speaks_another_protocol() {
            let env = Env::new();
            let dir = env.dir("alpha");
            env.agent("sess-1", &dir)
                .args(["leases", "--mine"])
                .assert()
                .success();
            let mut wait = spawn(&env, &["wait"], Some("sess-1"));
            std::thread::sleep(Duration::from_millis(800));
            let _ = env
                .cmd()
                .env("CLERK_TEST_DAEMON_PROTOCOL", "1")
                .args(["daemon", "restart"])
                .output()
                .unwrap();
            assert_eq!(code_of(&mut wait), 0);
            let mut out = String::new();
            std::io::Read::read_to_string(&mut wait.0.stdout.take().unwrap(), &mut out).unwrap();
            let body: Value = serde_json::from_str(out.trim()).unwrap();
            assert!(
                body["summary"][0].as_str().unwrap().contains("upgraded"),
                "{body}"
            );
        }

        #[test]
        fn acquire_wait_survives_a_restart_and_gets_the_grant() {
            let env = Env::new();
            seed(&env, "board", "k1");
            let theirs = hold(&env, "x");
            let mut child = spawn(&env, &["acquire", "board", "--for", "10m", "--wait"], None);
            std::thread::sleep(Duration::from_millis(800));
            env.ok(&["daemon", "restart"]);
            std::thread::sleep(Duration::from_millis(800));
            assert!(
                child.try_wait().unwrap().is_none(),
                "acquire --wait died on the restart"
            );
            free(&env, "x", &theirs);
            assert_eq!(code_of(&mut child), 0);
        }
    }

    /// A deliberate stop stays stopped while clients wait: none of them
    /// starts a daemon again, by RPC or by signal.
    mod daemon_stop_with_waiters {
        use super::*;

        /// How long a stopped daemon is watched for coming back: past
        /// `RECONNECT_START_AFTER` and a whole wait step.
        const STAYS_DOWN: Duration = Duration::from_secs(10);

        /// An environment whose clerk is a private copy of the binary, so
        /// whatever daemon its waiters could start runs from that copy.
        struct Stopping {
            env: Env,
            clerk: PathBuf,
        }

        impl Stopping {
            /// With its daemon running, started from the private copy.
            fn new() -> Self {
                let env = Env::new();
                let clerk = env.home().join("clerk-private");
                fs::copy(env!("CARGO_BIN_EXE_clerk"), &clerk).unwrap();
                let this = Self { env, clerk };
                let mut status = std::process::Command::new(&this.clerk);
                status
                    .arg("status")
                    .env("CLERK_HOME", this.env.home())
                    .env_remove(SESSION_VAR)
                    .env_remove(CLAUDE_PID)
                    .stdin(Stdio::null());
                // Another test's fork may hold the copy's write descriptor
                // until that child execs: the copy is "busy" until then.
                let deadline = Instant::now() + PATIENCE;
                let out = loop {
                    match status.output() {
                        Err(e)
                            if e.raw_os_error() == Some(libc::ETXTBSY)
                                && Instant::now() < deadline =>
                        {
                            std::thread::sleep(Duration::from_millis(20));
                        }
                        got => break got.unwrap(),
                    }
                };
                assert!(out.status.success(), "{out:?}");
                this
            }

            /// [`spawn`], from the private copy.
            fn spawn(&self, args: &[&str], session: Option<&str>) -> Bg {
                use std::os::unix::process::CommandExt;
                let mut cmd = std::process::Command::new(&self.clerk);
                cmd.process_group(0);
                cmd.args(args)
                    .env("CLERK_HOME", self.env.home())
                    .env_remove(SESSION_VAR)
                    .env_remove(CLAUDE_PID)
                    .stdin(Stdio::piped())
                    .stdout(Stdio::piped())
                    .stderr(Stdio::piped());
                if let Some(session) = session {
                    cmd.arg("--json")
                        .env(SESSION_VAR, session)
                        .env(CLAUDE_PID, std::process::id().to_string());
                }
                Bg(cmd.spawn().unwrap())
            }

            /// The daemon's pid, from its lock file (`None` while a new
            /// daemon is still writing it).
            fn daemon_pid(&self) -> Option<libc::pid_t> {
                let text = fs::read_to_string(self.env.paths().lock).ok()?;
                text.trim().parse().ok()
            }

            fn signal_daemon(&self, signal: libc::c_int) {
                let pid = self.daemon_pid().expect("the daemon recorded its pid");
                // SAFETY: kill(2) on the daemon this test's clerk started.
                assert_eq!(unsafe { libc::kill(pid, signal) }, 0);
            }

            fn stop_by_rpc(&self) {
                self.env.cmd().args(["daemon", "stop"]).assert().success();
            }

            fn stop_by_sigterm(&self) {
                self.signal_daemon(libc::SIGTERM);
                poll_until("the daemon is gone", || no_daemon(&self.env));
            }

            /// Assert no daemon runs, now and for all of [`STAYS_DOWN`].
            fn assert_stays_down(&self) {
                let until = Instant::now() + STAYS_DOWN;
                while Instant::now() < until {
                    assert!(no_daemon(&self.env), "a daemon came back after the stop");
                    std::thread::sleep(Duration::from_millis(50));
                }
            }

            /// An agent wait of `sess-1` (with `extra` arguments), armed.
            fn armed_wait(&self, extra: &[&str]) -> Bg {
                let dir = self.env.dir("alpha");
                self.env
                    .agent("sess-1", &dir)
                    .args(["leases", "--mine"])
                    .assert()
                    .success();
                let mut args = vec!["wait"];
                args.extend_from_slice(extra);
                let wait = self.spawn(&args, Some("sess-1"));
                poll_until("the wait is armed", || {
                    self.env
                        .rpc("session_brief", &user("x"), json!({"session_id": "sess-1"}))
                        .is_ok_and(|brief| brief["open_waits"].as_u64() > Some(0))
                });
                wait
            }

            /// A user's `acquire --wait`, queued behind another holder.
            fn queued_acquire(&self) -> Bg {
                seed(&self.env, "board", "k1");
                hold(&self.env, "x");
                let child = self.spawn(&["acquire", "board", "--for", "10m", "--wait"], None);
                poll_until("the request is queued", || {
                    self.env.ok(&["queue", "board"])[0]["queue"] != json!([])
                });
                child
            }

            /// `clerk run` supervising a shell that ends once the `go` file
            /// appears; returns it and that file's path.
            fn supervising_run(&self) -> (Bg, PathBuf) {
                seed(&self.env, "board", "k1");
                let started = self.env.home().join("started");
                let go = self.env.home().join("go");
                let script = format!(
                    "touch {}; while [ ! -e {} ]; do sleep 0.05; done",
                    started.display(),
                    go.display()
                );
                let child = self.spawn(
                    &["run", "board", "--for", "10m", "--", "sh", "-c", &script],
                    None,
                );
                poll_until("the command runs", || started.exists());
                (child, go)
            }

            /// A live view holding the board, on a terminal.
            fn live_view(&self) -> common::Tty {
                seed(&self.env, "board", "k1");
                let tty = common::Tty::spawn_in(
                    self.env.home(),
                    "\"$CLERK\" acquire board --for 10m; echo EXIT=$?",
                    &[("CLERK", self.clerk.to_str().unwrap())],
                );
                tty.expect("Granted");
                tty
            }
        }

        /// Poll `done` until it holds; panic after [`PATIENCE`].
        fn poll_until(what: &str, mut done: impl FnMut() -> bool) {
            let deadline = Instant::now() + PATIENCE;
            while !done() {
                assert!(Instant::now() < deadline, "timed out waiting until {what}");
                std::thread::sleep(Duration::from_millis(20));
            }
        }

        mod on_daemon_stop_with_an_agent_wait_follow {
            use super::*;

            #[test]
            fn no_daemon_runs_10_s_later() {
                let s = Stopping::new();
                let _wait = s.armed_wait(&["--follow"]);
                s.stop_by_rpc();
                s.assert_stays_down();
            }

            #[test]
            fn the_wait_prints_the_stopped_notice_and_exits_5() {
                let s = Stopping::new();
                let mut wait = s.armed_wait(&["--follow"]);
                s.stop_by_rpc();
                assert_eq!(code_of(&mut wait), 5);
                let out = stdout_of(&mut wait);
                let body: Value = serde_json::from_str(out.trim()).unwrap();
                assert!(
                    body["summary"][0].as_str().unwrap().contains("stopped"),
                    "{body}"
                );
            }
        }

        mod on_sigterm_with_an_agent_wait_follow {
            use super::*;

            #[test]
            fn no_daemon_runs_10_s_later() {
                let s = Stopping::new();
                let _wait = s.armed_wait(&["--follow"]);
                s.stop_by_sigterm();
                s.assert_stays_down();
            }
        }

        mod on_daemon_stop_with_an_agent_wait {
            use super::*;

            #[test]
            fn no_daemon_runs_10_s_later() {
                let s = Stopping::new();
                let _wait = s.armed_wait(&[]);
                s.stop_by_rpc();
                s.assert_stays_down();
            }
        }

        mod on_sigterm_with_an_agent_wait {
            use super::*;

            #[test]
            fn no_daemon_runs_10_s_later() {
                let s = Stopping::new();
                let _wait = s.armed_wait(&[]);
                s.stop_by_sigterm();
                s.assert_stays_down();
            }
        }

        /// CQ-L3: `--timeout` also bounds the time a step spends
        /// reconnecting to a daemon that does not come back.
        mod on_timeout_5s_while_the_daemon_is_unreachable {
            use super::*;

            #[test]
            fn ends_within_5_s_plus_one_step() {
                let s = Stopping::new();
                let mut wait = s.armed_wait(&["--timeout", "5s"]);
                let started = Instant::now();
                // Killed, and no daemon can start again: the private copy
                // is gone, so the waiter's relaunch fails.
                s.signal_daemon(libc::SIGKILL);
                fs::remove_file(&s.clerk).unwrap();
                let status = wait_within(&mut wait, Duration::from_secs(12));
                assert!(status.is_some(), "the wait outlived --timeout by far");
                let took = started.elapsed();
                assert!(took < Duration::from_secs(9), "took {took:?}");
                let out = stdout_of(&mut wait);
                assert!(out.contains("--timeout"), "{out}");
            }
        }

        /// A wait without --timeout still gives up on a daemon that never
        /// comes back, as the reconnect budget says.
        mod on_no_timeout_while_the_daemon_cannot_come_back {
            use super::*;

            #[test]
            fn ends_with_daemon_unavailable_after_about_the_reconnect_budget() {
                let s = Stopping::new();
                let mut wait = s.armed_wait(&[]);
                let started = Instant::now();
                s.signal_daemon(libc::SIGKILL);
                fs::remove_file(&s.clerk).unwrap();
                let status = wait_within(&mut wait, Duration::from_secs(50));
                let status = status.expect("the wait never gave up");
                let took = started.elapsed();
                assert!(!status.success(), "{status:?}");
                assert!(took >= Duration::from_secs(25), "took {took:?}");
                let out = stdout_of(&mut wait) + &stderr_of(&mut wait);
                assert!(out.contains("daemon_unavailable"), "{out}");
            }
        }

        mod on_an_agent_wait_started_after_a_stop {
            use super::*;

            #[test]
            fn says_stopped_without_starting_a_daemon() {
                let s = Stopping::new();
                s.stop_by_rpc();
                let mut wait = s.spawn(&["wait", "--follow"], Some("sess-1"));
                assert_eq!(code_of(&mut wait), 5);
                let out = stdout_of(&mut wait);
                assert!(out.contains("stopped"), "{out}");
                assert!(no_daemon(&s.env), "the wait started a daemon");
            }
        }

        mod on_daemon_stop_with_acquire_wait_queued {
            use super::*;

            #[test]
            fn no_daemon_runs_10_s_later() {
                let s = Stopping::new();
                let _child = s.queued_acquire();
                s.stop_by_rpc();
                s.assert_stays_down();
            }

            #[test]
            fn the_waiter_says_its_request_ends_with_the_daemon() {
                let s = Stopping::new();
                let mut child = s.queued_acquire();
                s.stop_by_rpc();
                assert_eq!(code_of(&mut child), 5);
                let said = stderr_of(&mut child);
                assert!(said.contains("ends with the daemon"), "{said}");
                assert!(!said.contains("cancel"), "{said}");
            }
        }

        mod on_daemon_stop_with_an_agents_clerk_run_queued {
            use super::*;

            /// An agent session's `clerk run`, queued behind another
            /// holder; returns it and the request id.
            fn queued_run(s: &Stopping) -> (Bg, String) {
                seed(&s.env, "board", "k1");
                hold(&s.env, "x");
                let child = s.spawn(
                    &["run", "board", "--for", "10m", "--wait", "--", "true"],
                    Some("sess-1"),
                );
                let mut request = None;
                poll_until("the request is queued", || {
                    let queue = s.env.ok(&["queue", "board"])[0]["queue"].clone();
                    request = queue[0]["request_id"].as_str().map(str::to_owned);
                    request.is_some()
                });
                (child, request.unwrap())
            }

            #[test]
            fn the_waiter_says_the_request_stays_queued_and_how_to_cancel_it() {
                let s = Stopping::new();
                let (mut child, request) = queued_run(&s);
                s.stop_by_rpc();
                assert_eq!(code_of(&mut child), 5);
                let said = stderr_of(&mut child);
                assert!(said.contains("stays queued"), "{said}");
                assert!(said.contains(&format!("clerk cancel {request}")), "{said}");
                assert!(!said.contains("ends with the daemon"), "{said}");
            }

            #[test]
            fn the_request_is_still_queued_after_the_next_start() {
                let s = Stopping::new();
                let (mut child, request) = queued_run(&s);
                s.stop_by_rpc();
                assert_eq!(code_of(&mut child), 5);
                let queue = s.env.ok(&["queue", "board"])[0]["queue"].clone();
                assert_eq!(queue[0]["request_id"], request.as_str(), "{queue}");
            }
        }

        mod on_daemon_stop_with_an_agents_live_view_holding {
            use super::*;

            #[test]
            fn the_view_says_the_lease_stays_and_how_to_release_it() {
                let s = Stopping::new();
                seed(&s.env, "board", "k1");
                let pid = std::process::id().to_string();
                let tty = common::Tty::spawn_in(
                    s.env.home(),
                    "\"$CLERK\" acquire board --for 10m; echo EXIT=$?",
                    &[
                        ("CLERK", s.clerk.to_str().unwrap()),
                        (SESSION_VAR, "sess-1"),
                        (CLAUDE_PID, &pid),
                    ],
                );
                let mut lease = None;
                poll_until("the session holds the board", || {
                    let occupancy = unit_status(&s.env)["occupancy"].clone();
                    lease = occupancy["lease_id"].as_str().map(str::to_owned);
                    lease.is_some()
                });
                s.stop_by_rpc();
                tty.expect("stays yours");
                tty.expect(&format!("clerk release {}", lease.unwrap()));
                tty.expect("EXIT=5");
            }
        }

        mod on_sigterm_with_acquire_wait_queued {
            use super::*;

            #[test]
            fn no_daemon_runs_10_s_later() {
                let s = Stopping::new();
                let _child = s.queued_acquire();
                s.stop_by_sigterm();
                s.assert_stays_down();
            }
        }

        mod on_daemon_stop_with_clerk_run_supervising_a_child {
            use super::*;

            #[test]
            fn no_daemon_runs_10_s_later() {
                let s = Stopping::new();
                let (_child, _go) = s.supervising_run();
                s.stop_by_rpc();
                s.assert_stays_down();
            }

            #[test]
            fn run_keeps_supervising_the_child_without_notices_and_says_so_on_stderr() {
                let s = Stopping::new();
                let (mut child, go) = s.supervising_run();
                s.stop_by_rpc();
                assert!(child.try_wait().unwrap().is_none(), "run ended on the stop");
                fs::write(&go, "").unwrap();
                assert_eq!(code_of(&mut child), 0);
                let said = stderr_of(&mut child);
                assert!(said.contains("without notices"), "{said}");
            }
        }

        mod on_sigterm_with_clerk_run_supervising_a_child {
            use super::*;

            #[test]
            fn no_daemon_runs_10_s_later() {
                let s = Stopping::new();
                let (_child, _go) = s.supervising_run();
                s.stop_by_sigterm();
                s.assert_stays_down();
            }
        }

        mod on_daemon_stop_with_clerk_live_open {
            use super::*;

            #[test]
            fn no_daemon_runs_10_s_later() {
                let s = Stopping::new();
                let _tty = s.live_view();
                s.stop_by_rpc();
                s.assert_stays_down();
            }

            #[test]
            fn the_view_says_so_and_exits_5() {
                let s = Stopping::new();
                let tty = s.live_view();
                s.stop_by_rpc();
                tty.expect("was stopped");
                tty.expect("EXIT=5");
            }
        }

        mod on_sigterm_with_clerk_live_open {
            use super::*;

            #[test]
            fn no_daemon_runs_10_s_later() {
                let s = Stopping::new();
                let _tty = s.live_view();
                s.stop_by_sigterm();
                s.assert_stays_down();
            }
        }

        mod on_a_one_shot_command_after_a_stop {
            use super::*;

            #[test]
            fn starts_the_daemon_and_removes_the_marker() {
                let s = Stopping::new();
                s.stop_by_rpc();
                assert!(
                    s.env.paths().stop_marker().exists(),
                    "no marker after a stop"
                );
                s.env.ok(&["status"]);
                assert!(!no_daemon(&s.env), "the command started no daemon");
                assert!(!s.env.paths().stop_marker().exists());
            }
        }

        mod on_a_crash_with_an_agent_wait_running {
            use super::*;

            #[test]
            fn the_wait_starts_a_daemon_again() {
                let s = Stopping::new();
                let mut wait = s.armed_wait(&["--follow"]);
                let old = s.daemon_pid();
                s.signal_daemon(libc::SIGKILL);
                let socket = s.env.paths().socket;
                // No lock probe here: it could make the new daemon's own
                // try-lock fail.
                poll_until("a new daemon answers", || {
                    s.daemon_pid().is_some_and(|pid| Some(pid) != old)
                        && std::os::unix::net::UnixStream::connect(&socket).is_ok()
                });
                assert!(wait.try_wait().unwrap().is_none(), "the wait ended");
            }
        }
    }

    mod next_after_daemon_stop {
        use super::*;

        mod on_agent_daemon_stop {
            use super::*;

            #[test]
            fn next_says_the_daemon_stays_stopped_until_the_next_clerk_command() {
                let env = Env::new();
                let dir = env.dir("alpha");
                env.agent("sess-1", &dir)
                    .args(["leases", "--mine"])
                    .assert()
                    .success();
                let body = json_of(env.agent("sess-1", &dir).args([
                    "daemon",
                    "stop",
                    "--override",
                    "the user asked",
                ]));
                let next = body["next"].as_str().unwrap();
                assert!(
                    next.contains("stays stopped until the next clerk command"),
                    "{body}"
                );
            }
        }
    }

    mod agent_md {
        use super::*;

        fn stdout(cmd: &mut Command) -> (String, Option<i32>) {
            let out = cmd.output().unwrap();
            (String::from_utf8(out.stdout).unwrap(), out.status.code())
        }

        #[test]
        fn a_grant_is_markdown_with_its_heading_and_next_last() {
            let env = Env::new();
            seed(&env, "board", "k1");
            let dir = env.dir("alpha");
            let (text, code) = stdout(
                env.agent_md("sess-1", &dir)
                    .args(["acquire", "board", "--for", "10m"]),
            );
            assert_eq!(code, Some(0), "{text}");
            assert!(text.starts_with("## Granted: board/u1\n"), "{text}");
            assert!(text.contains("- lease_id: lse_"), "{text}");
            assert!(
                text.trim_end()
                    .lines()
                    .last()
                    .unwrap()
                    .starts_with("Next: "),
                "{text}"
            );
            assert!(!text.contains('{') && !text.contains('\u{1b}'), "{text}");
        }

        #[test]
        fn queued_is_markdown_and_next_says_the_clerk_wakes_the_agent() {
            let env = Env::new();
            seed(&env, "board", "k1");
            hold(&env, "x");
            let dir = env.dir("alpha");
            let (text, code) = stdout(
                env.agent_md("sess-1", &dir)
                    .args(["acquire", "board", "--for", "10m"]),
            );
            assert_eq!(code, Some(6), "{text}");
            assert!(text.starts_with("## Queued: board\n"), "{text}");
            assert!(text.contains("- request_id: req_"), "{text}");
            assert!(text.contains("wakes you"), "{text}");
        }

        #[test]
        fn a_list_is_one_block_per_item() {
            let env = Env::new();
            seed(&env, "board", "k1");
            let dir = env.dir("alpha");
            let (text, _) = stdout(env.agent_md("sess-1", &dir).arg("resources"));
            assert!(text.starts_with("## board\n"), "{text}");
        }

        #[test]
        fn an_error_is_markdown_on_stdout_with_the_next_step() {
            let env = Env::new();
            let dir = env.dir("alpha");
            let (text, code) = stdout(
                env.agent_md("sess-1", &dir)
                    .args(["release", "lse_01ARZ3NDEKTSV4RRFFQ69G5FAV"]),
            );
            assert_eq!(code, Some(3), "{text}");
            assert!(text.starts_with("## Error: not_found\n"), "{text}");
            let message = text.lines().nth(1).unwrap();
            assert!(message.ends_with("to see where you stand."), "{text}");
            assert!(text.contains("- kind: lease"), "details follow: {text}");
        }

        #[test]
        fn a_mistyped_command_is_a_markdown_error() {
            let env = Env::new();
            let dir = env.dir("alpha");
            let (text, code) = stdout(env.agent_md("sess-1", &dir).args(["aquire", "board"]));
            assert_eq!(code, Some(2), "{text}");
            assert!(text.starts_with("## Error: usage_error\n"), "{text}");
            assert!(text.trim_end().ends_with("run it again."), "{text}");
        }

        /// Research finding 4: no epoch milliseconds in an agent's error.
        #[test]
        fn an_earlier_extension_shows_the_current_end_as_a_time() {
            let env = Env::new();
            seed(&env, "board", "k1");
            let dir = env.dir("alpha");
            let lease = lease_of(&json_of(
                env.agent("sess-1", &dir)
                    .args(["acquire", "board", "--for", "1h"]),
            ));
            let (text, code) = stdout(
                env.agent_md("sess-1", &dir)
                    .args(["extend", &lease, "--for", "1m"]),
            );
            assert_eq!(code, Some(2), "{text}");
            assert!(text.starts_with("## Error: extend_not_later"), "{text}");
            assert!(
                text.contains("- ends_at: ") && text.contains("(in "),
                "{text}"
            );
            assert!(!regex_like_epoch(&text), "{text}");
        }

        fn regex_like_epoch(text: &str) -> bool {
            text.split(|c: char| !c.is_ascii_digit())
                .any(|w| w.len() >= 13)
        }

        #[test]
        fn json_flag_prints_todays_json() {
            let env = Env::new();
            seed(&env, "board", "k1");
            let dir = env.dir("alpha");
            let body = json_of(
                env.agent_md("sess-1", &dir)
                    .args(["--json", "acquire", "board", "--for", "10m"]),
            );
            assert!(body["next"].is_string(), "{body}");
        }

        #[test]
        fn clerk_agent_format_human_prints_the_person_view_without_colour() {
            let env = Env::new();
            seed(&env, "board", "k1");
            let dir = env.dir("alpha");
            let (text, code) = stdout(
                env.agent_md("sess-1", &dir)
                    .env("CLERK_AGENT_FORMAT", "human")
                    .args(["acquire", "board", "--for", "10m"]),
            );
            assert_eq!(code, Some(0), "{text}");
            assert!(text.starts_with("Granted: board/u1"), "{text}");
            assert!(!text.contains("##") && !text.contains('{') && !text.contains('\u{1b}'));
        }

        #[test]
        fn clerk_agent_format_human_waits_in_the_person_view() {
            let env = Env::new();
            let dir = env.dir("alpha");
            let (text, code) = stdout(
                env.agent_md("sess-1", &dir)
                    .env("CLERK_AGENT_FORMAT", "human")
                    .args(["wait", "--timeout", "1s"]),
            );
            assert_eq!(code, Some(0), "{text}");
            assert!(text.contains("clerk wait") && !text.contains('{') && !text.contains("##"));
        }

        #[test]
        fn clerk_agent_format_json_prints_json() {
            let env = Env::new();
            seed(&env, "board", "k1");
            let dir = env.dir("alpha");
            let body = json_of(
                env.agent_md("sess-1", &dir)
                    .env("CLERK_AGENT_FORMAT", "json")
                    .args(["acquire", "board", "--for", "10m"]),
            );
            assert!(body["next"].is_string(), "{body}");
        }
    }

    /// One voice across the commands: empty states, per-command
    /// next steps, plain words, and the same message in both modes.
    mod output_consistency {
        use super::*;

        const LEASE: &str = "lse_01ARZ3NDEKTSV4RRFFQ69G5FAV";

        /// Stdout and exit code of `cmd`.
        fn stdout(cmd: &mut Command) -> (String, Option<i32>) {
            let out = cmd.output().unwrap();
            (String::from_utf8(out.stdout).unwrap(), out.status.code())
        }

        /// `clerk <args>` as agent session `sess-1`, printing Markdown.
        fn md(env: &Env, dir: &Path, args: &[&str]) -> (String, Option<i32>) {
            stdout(env.agent_md("sess-1", dir).args(args))
        }

        /// The last line, which must be the next step.
        fn next_of(text: &str) -> &str {
            let last = text.trim_end().lines().last().unwrap();
            assert!(last.starts_with("Next: "), "{text}");
            last
        }

        /// The last non-empty line before the next step: the summary.
        fn summary_of(text: &str) -> &str {
            let lines: Vec<&str> = text.trim_end().lines().collect();
            lines[..lines.len() - 1]
                .iter()
                .rev()
                .find(|l| !l.is_empty())
                .unwrap()
        }

        /// A two-unit pool `board` (u1, u2), the users x and y holding both.
        fn pool_held(env: &Env) {
            seed(env, "board", "k1");
            env.ok(&["unit", "add", "board", "u2", "--key", "k2"]);
            for who in ["x", "y"] {
                let grant = acquire(env, &user(who), "board");
                assert_eq!(grant["outcome"], "granted", "{grant}");
            }
        }

        /// A project resource `boards` with unit `b1`, made by `sess-1`.
        fn boards(env: &Env, dir: &Path) {
            md(
                env,
                dir,
                &["resource", "create", "boards", "--type", "generic"],
            );
            md(env, dir, &["unit", "add", "boards", "b1", "--key", "k1"]);
        }

        mod resources_empty {
            use super::*;

            #[test]
            fn says_no_resources_are_registered() {
                let env = Env::new();
                let dir = env.dir("alpha");
                let (text, code) = md(&env, &dir, &["resources"]);
                assert_eq!(code, Some(0), "{text}");
                assert!(text.contains("No resources registered"), "{text}");
            }

            #[test]
            fn next_is_how_to_register() {
                let env = Env::new();
                let dir = env.dir("alpha");
                let (text, _) = md(&env, &dir, &["resources"]);
                assert!(next_of(&text).contains("clerk resource create"), "{text}");
            }

            #[test]
            fn status_says_the_same() {
                let env = Env::new();
                let dir = env.dir("alpha");
                let (text, _) = md(&env, &dir, &["status"]);
                assert!(text.contains("No resources registered"), "{text}");
                assert!(next_of(&text).contains("clerk resource create"), "{text}");
            }

            #[test]
            fn a_person_is_told_how_to_register() {
                let env = Env::new();
                let shown = env.tty("NO_COLOR=1 \"$CLERK\" resources");
                assert!(shown.contains("No resources registered"), "{shown}");
                assert!(shown.contains("clerk resource create"), "{shown}");
            }
        }

        mod resource_create {
            use super::*;

            #[test]
            fn next_says_to_add_units() {
                let env = Env::new();
                let dir = env.dir("alpha");
                let (text, code) = md(
                    &env,
                    &dir,
                    &["resource", "create", "boards", "--type", "generic"],
                );
                assert_eq!(code, Some(0), "{text}");
                let next = next_of(&text);
                assert!(next.contains("clerk unit add boards"), "{next}");
                assert!(!next.contains("clerk acquire"), "{next}");
            }
        }

        mod resource_delete {
            use super::*;

            #[test]
            fn next_says_to_drop_the_ids_from_notes() {
                let env = Env::new();
                let dir = env.dir("alpha");
                md(
                    &env,
                    &dir,
                    &["resource", "create", "boards", "--type", "generic"],
                );
                let (text, code) = md(&env, &dir, &["resource", "delete", "boards"]);
                assert_eq!(code, Some(0), "{text}");
                let next = next_of(&text);
                assert!(next.contains("notes"), "{next}");
                assert!(!next.contains("clerk acquire"), "{next}");
            }
        }

        mod unit_remove {
            use super::*;

            #[test]
            fn next_says_to_drop_the_ids_from_notes() {
                let env = Env::new();
                let dir = env.dir("alpha");
                boards(&env, &dir);
                let (text, code) = md(&env, &dir, &["unit", "remove", "boards", "b1"]);
                assert_eq!(code, Some(0), "{text}");
                let next = next_of(&text);
                assert!(next.contains("notes"), "{next}");
                assert!(!next.contains("clerk acquire"), "{next}");
            }
        }

        mod unit_retire {
            use super::*;

            #[test]
            fn a_free_unit_is_removed_now() {
                let env = Env::new();
                let dir = env.dir("alpha");
                boards(&env, &dir);
                let (text, _) = md(&env, &dir, &["unit", "retire", "boards", "b1"]);
                let next = next_of(&text);
                assert!(next.contains("removed now"), "{next}");
                assert!(next.contains("notes"), "{next}");
            }

            #[test]
            fn a_held_unit_goes_after_the_lease() {
                let env = Env::new();
                let dir = env.dir("alpha");
                boards(&env, &dir);
                md(&env, &dir, &["acquire", "boards", "--for", "10m"]);
                let (text, _) = md(&env, &dir, &["unit", "retire", "boards", "b1"]);
                let next = next_of(&text);
                assert!(next.contains("after its lease"), "{next}");
            }
        }

        mod queue_status_and_resources {
            use super::*;

            #[test]
            fn status_ends_with_a_summary_and_next() {
                let env = Env::new();
                seed(&env, "board", "k1");
                let dir = env.dir("alpha");
                let (text, _) = md(&env, &dir, &["status"]);
                assert!(summary_of(&text).contains("1 resource"), "{text}");
                next_of(&text);
            }

            #[test]
            fn resources_ends_with_a_summary_and_next() {
                let env = Env::new();
                seed(&env, "board", "k1");
                let dir = env.dir("alpha");
                let (text, _) = md(&env, &dir, &["resources"]);
                assert!(summary_of(&text).contains("1 resource"), "{text}");
                next_of(&text);
            }

            #[test]
            fn queue_ends_with_a_summary_and_next() {
                let env = Env::new();
                seed(&env, "board", "k1");
                let dir = env.dir("alpha");
                let (text, code) = md(&env, &dir, &["queue", "board"]);
                assert_eq!(code, Some(0), "{text}");
                assert!(summary_of(&text).contains("queued for board"), "{text}");
                next_of(&text);
            }
        }

        mod not_found {
            use super::*;

            #[test]
            fn an_agent_is_told_the_kind_and_id() {
                let env = Env::new();
                let dir = env.dir("alpha");
                let (text, code) = md(&env, &dir, &["release", LEASE]);
                assert_eq!(code, Some(3), "{text}");
                let message = text.lines().nth(1).unwrap();
                assert!(message.contains(&format!("lease \"{LEASE}\"")), "{text}");
            }

            #[test]
            fn a_resource_the_scheduler_cannot_find_is_named() {
                let env = Env::new();
                let dir = env.dir("alpha");
                let error = error_of(
                    env.agent("sess-1", &dir)
                        .args(["acquire", "nosuch", "--for", "5m"]),
                    3,
                );
                let message = error["message"].as_str().unwrap();
                assert!(message.contains("resource \"nosuch\""), "{message}");
            }

            #[test]
            fn a_person_is_told_the_same() {
                let env = Env::new();
                let error = error_of(env.cmd().args(["--json", "resource", "show", "nope"]), 3);
                let message = error["message"].as_str().unwrap();
                assert!(message.contains("resource \"nope\""), "{message}");
            }
        }

        mod leases_mine {
            use super::*;

            #[test]
            fn says_the_clerk_starts_watching_when_the_turn_ends() {
                let env = Env::new();
                let dir = env.dir("alpha");
                let (text, _) = md(&env, &dir, &["leases", "--mine"]);
                assert!(
                    text.contains("the clerk starts watching when this turn ends"),
                    "{text}"
                );
                assert!(!text.contains("armed"), "{text}");
            }

            #[test]
            fn keeps_the_wire_field_in_json() {
                let env = Env::new();
                let dir = env.dir("alpha");
                let body = json_of(env.agent("sess-1", &dir).args(["leases", "--mine"]));
                assert_eq!(body["armed"], false, "{body}");
                assert!(
                    body["summary"]
                        .to_string()
                        .contains("the clerk starts watching when this turn ends"),
                    "{body}"
                );
            }
        }

        mod release_of_an_ended_lease {
            use super::*;

            fn held(env: &Env, dir: &Path) -> String {
                seed(env, "board", "k1");
                lease_of(&json_of(
                    env.agent("sess-1", dir)
                        .args(["acquire", "board", "--for", "10m"]),
                ))
            }

            #[test]
            fn json_omits_ends_at_and_cleanup_deadline() {
                let env = Env::new();
                let dir = env.dir("alpha");
                let lease = held(&env, &dir);
                let body = json_of(env.agent("sess-1", &dir).args(["release", &lease]));
                assert_eq!(body["state"], "ended", "{body}");
                assert!(body.get("ends_at").is_none(), "{body}");
                assert!(body.get("cleanup_deadline").is_none(), "{body}");
            }

            #[test]
            fn markdown_omits_ends_at_and_cleanup_deadline() {
                let env = Env::new();
                let dir = env.dir("alpha");
                let lease = held(&env, &dir);
                let (text, _) = md(&env, &dir, &["release", &lease]);
                assert!(text.contains("- state: ended"), "{text}");
                assert!(!text.contains("ends_at"), "{text}");
                assert!(!text.contains("cleanup_deadline"), "{text}");
            }
        }

        mod timestamps {
            use super::*;

            #[test]
            fn a_just_written_time_is_not_in_the_future() {
                let env = Env::new();
                let dir = env.dir("alpha");
                md(
                    &env,
                    &dir,
                    &["resource", "create", "boards", "--type", "generic"],
                );
                let (text, _) = md(&env, &dir, &["unit", "add", "boards", "b1", "--key", "k1"]);
                assert!(!text.contains("in 0s"), "{text}");
            }
        }

        mod queued_pooled_request {
            use super::*;

            #[test]
            fn json_lists_every_held_unit() {
                let env = Env::new();
                pool_held(&env);
                let dir = env.dir("alpha");
                let out = env
                    .agent("sess-1", &dir)
                    .args(["acquire", "board", "--for", "5m"])
                    .output()
                    .unwrap();
                assert_eq!(out.status.code(), Some(6), "{out:?}");
                let body: Value = serde_json::from_slice(&out.stdout).unwrap();
                let blocked = &body["blocked_by"];
                assert_eq!(blocked["kind"], "held", "{body}");
                let mut all = vec![blocked["unit"].as_str().unwrap()];
                all.extend(
                    blocked["also_held"]
                        .as_array()
                        .unwrap()
                        .iter()
                        .map(|u| u["unit"].as_str().unwrap()),
                );
                all.sort_unstable();
                assert_eq!(all, ["u1", "u2"], "{body}");
            }

            #[test]
            fn markdown_names_each_unit() {
                let env = Env::new();
                pool_held(&env);
                let dir = env.dir("alpha");
                let (text, code) = md(&env, &dir, &["acquire", "board", "--for", "5m"]);
                assert_eq!(code, Some(6), "{text}");
                assert!(text.contains("u1") && text.contains("u2"), "{text}");
            }

            #[test]
            fn a_person_sees_all_held_and_the_soonest_free() {
                let env = Env::new();
                pool_held(&env);
                let shown = env.tty("NO_COLOR=1 \"$CLERK\" acquire board --for 5m < /dev/null");
                assert!(
                    shown.contains("all 2 units held; soonest free: u"),
                    "{shown}"
                );
            }
        }

        mod help {
            use super::*;

            #[test]
            fn global_flags_sit_under_their_own_heading() {
                let env = Env::new();
                let (text, _) = stdout(env.cmd().args(["extend", "--help"]));
                let at = text
                    .find("Global options:")
                    .unwrap_or_else(|| panic!("{text}"));
                assert!(text[at..].contains("--json"), "{text}");
                assert!(!text[..at].contains("--json"), "{text}");
            }

            #[test]
            fn aquire_suggests_acquire_first() {
                let env = Env::new();
                let error = error_of(env.cmd().args(["--json", "aquire", "board"]), 2);
                let message = error["message"].as_str().unwrap();
                assert!(message.contains("'acquire'"), "{message}");
                assert!(!message.contains("'queue'"), "{message}");
            }

            #[test]
            fn extend_with_a_bare_duration_hints_for() {
                let env = Env::new();
                let error = error_of(env.cmd().args(["--json", "extend", LEASE, "10m"]), 2);
                let message = error["message"].as_str().unwrap();
                assert!(message.contains("--for 10m"), "{message}");
            }
        }

        mod types {
            use super::*;

            #[test]
            fn json_names_the_flag_of_each_setting() {
                let env = Env::new();
                let body = env.ok(&["types"]);
                assert_eq!(body["types"][0]["settings"][0]["flag"], "--path", "{body}");
            }

            #[test]
            fn a_person_sees_the_flags() {
                let env = Env::new();
                let shown = env.tty("NO_COLOR=1 \"$CLERK\" types");
                for flag in ["--path", "--key", "--host", "--port"] {
                    assert!(shown.contains(flag), "{flag}: {shown}");
                }
            }
        }

        mod skip_checks {
            use super::*;

            #[test]
            fn the_message_names_the_flag() {
                let env = Env::new();
                let error = error_of(
                    env.cmd()
                        .args(["--json", "acquire", "board", "--for", "5m", "--skip-checks"]),
                    2,
                );
                let message = error["message"].as_str().unwrap();
                assert!(
                    message.contains("--skip-checks needs a specific unit"),
                    "{message}"
                );
            }
        }

        mod scope_flag {
            use super::*;

            #[test]
            fn project_means_this_directorys_project_everywhere() {
                let env = Env::new();
                let dir = env.dir("alpha");
                json_of(env.cmd().current_dir(&dir).args([
                    "resource", "create", "probe", "--type", "generic", "--scope", "project",
                ]));
                let shown = json_of(
                    env.cmd()
                        .current_dir(&dir)
                        .args(["resource", "show", "probe", "--scope", "project"]),
                );
                assert_eq!(shown["scope"], json!({"project": canonical(&dir)}));
            }

            #[test]
            fn create_takes_project_with_a_path_too() {
                let env = Env::new();
                let dir = env.dir("alpha");
                let scope = format!("project:{}", canonical(&dir));
                let body = json_of(env.cmd().current_dir(&dir).args([
                    "resource", "create", "probe", "--type", "generic", "--scope", &scope,
                ]));
                assert_eq!(
                    body["resource"]["scope"],
                    json!({"project": canonical(&dir)})
                );
            }

            #[test]
            fn create_and_unit_add_help_say_the_same() {
                let env = Env::new();
                for args in [["resource", "create", "--help"], ["unit", "add", "--help"]] {
                    let (text, _) = stdout(env.cmd().args(args));
                    assert!(text.contains("project:<path>"), "{text}");
                    assert!(text.contains("this directory's project"), "{text}");
                }
            }
        }
    }

    mod cold_acquire {
        use super::*;

        /// A generic resource `job` with unit `u1` and health command `cmd`.
        fn custom_check(env: &Env, cmd: &str) {
            env.ok(&[
                "resource",
                "create",
                "job",
                "--type",
                "generic",
                "--health-command",
                cmd,
            ]);
            env.ok(&["unit", "add", "job", "u1", "--key", "k1"]);
        }

        mod on_a_device_with_local_checks {
            use super::*;

            #[test]
            fn grants_at_once_with_exit_0() {
                let env = Env::new();
                let path = env.home().join("tty-u1");
                fs::write(&path, b"").unwrap();
                env.ok(&["resource", "create", "dev", "--type", "device"]);
                env.ok(&["unit", "add", "dev", "u1", "--path", path.to_str().unwrap()]);
                let body = env.ok(&["acquire", "dev/u1", "--for", "10m"]);
                assert_eq!(body["outcome"], "granted", "{body}");
            }
        }

        mod on_a_custom_check_that_passes_in_about_1_s {
            use super::*;

            #[test]
            fn answers_granted() {
                let env = Env::new();
                custom_check(&env, "sleep 1");
                let body = env.ok(&["acquire", "job", "--for", "10m"]);
                assert_eq!(body["outcome"], "granted", "{body}");
            }

            #[test]
            fn leaves_no_offer_notice_behind() {
                let env = Env::new();
                custom_check(&env, "sleep 1");
                let body = env.ok(&["acquire", "job", "--for", "10m"]);
                let log = env.ok(&["log", "--action", "offered", "--limit", "1"]);
                assert_eq!(log, json!([]), "{body}");
            }
        }

        mod on_a_custom_check_that_fails {
            use super::*;

            #[test]
            fn answers_queued_with_blocked_by_unhealthy() {
                let env = Env::new();
                custom_check(&env, "echo broken >&2; exit 1");
                let out = env
                    .cmd()
                    .args(["acquire", "job", "--for", "10m"])
                    .output()
                    .unwrap();
                assert_eq!(out.status.code(), Some(6), "{out:?}");
                let body: Value = serde_json::from_slice(&out.stdout).unwrap();
                assert_eq!(body["blocked_by"]["kind"], "unhealthy", "{body}");
                assert_eq!(
                    body["blocked_by"]["units"][0]["message"], "broken",
                    "{body}"
                );
            }
        }

        mod on_daemon_exit_during_a_custom_check {
            use super::*;

            fn running(pid: &str) -> bool {
                fs::read_to_string(format!("/proc/{pid}/stat"))
                    .is_ok_and(|stat| !stat.rsplit(") ").next().unwrap().starts_with('Z'))
            }

            #[test]
            fn kills_the_check_and_its_process_group() {
                let env = Env::new();
                let marker = env.home().join("pids");
                // The shell and a child in its process group.
                custom_check(
                    &env,
                    &format!(
                        "sleep 300 & echo \"$$ $!\" > {}.tmp; mv {0}.tmp {0}; wait",
                        marker.display()
                    ),
                );
                let mut acquire = std::process::Command::new(env!("CARGO_BIN_EXE_clerk"))
                    .env("CLERK_HOME", env.home())
                    .env_remove(SESSION_VAR)
                    .env_remove(CLAUDE_PID)
                    .args(["acquire", "job", "--for", "10m"])
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .spawn()
                    .unwrap();
                let deadline = Instant::now() + Duration::from_secs(10);
                while !marker.exists() {
                    assert!(Instant::now() < deadline, "the check never started");
                    std::thread::sleep(Duration::from_millis(10));
                }
                let pids = fs::read_to_string(&marker).unwrap();
                env.ok(&["daemon", "stop"]);
                let _ = acquire.wait();
                let deadline = Instant::now() + Duration::from_secs(5);
                while pids.split_whitespace().any(running) {
                    assert!(Instant::now() < deadline, "still running: {pids}");
                    std::thread::sleep(Duration::from_millis(10));
                }
            }
        }
    }

    mod skip_checks {
        use super::*;

        /// A device resource `dev` with unit `u1` at a file a process
        /// elsewhere keeps open (default health: exists and not open).
        fn busy_device(env: &Env) -> Orphan {
            let path = env.home().join("tty-u1");
            fs::write(&path, b"").unwrap();
            env.ok(&["resource", "create", "dev", "--type", "device"]);
            env.ok(&["unit", "add", "dev", "u1", "--path", path.to_str().unwrap()]);
            Orphan::open(&path)
        }

        #[test]
        fn on_a_unit_open_by_a_process_a_normal_acquire_queues() {
            let env = Env::new();
            let _busy = busy_device(&env);
            env.cmd()
                .args(["acquire", "dev/u1", "--for", "10m"])
                .assert()
                .code(6);
        }

        #[test]
        fn grants_the_unit_without_running_its_health_checks() {
            let env = Env::new();
            let _busy = busy_device(&env);
            let body = env.ok(&["acquire", "dev/u1", "--for", "10m", "--skip-checks"]);
            assert_eq!(body["outcome"], "granted", "{body}");
        }

        #[test]
        fn is_recorded_in_the_audit_log() {
            let env = Env::new();
            let _busy = busy_device(&env);
            env.ok(&["acquire", "dev/u1", "--for", "10m", "--skip-checks"]);
            let log = env.ok(&["log", "--action", "granted", "--limit", "1"]);
            assert_eq!(log[0]["detail"]["skip_checks"], true, "{log}");
        }

        /// Peer report 4: a queued answer blocked by a health check points
        /// to --skip-checks (--override does not get past a health check).
        #[test]
        fn a_queued_agent_blocked_by_a_health_check_is_told_about_skip_checks() {
            let env = Env::new();
            let _busy = busy_device(&env);
            let dir = env.dir("alpha");
            let out = env
                .agent("sess-1", &dir)
                .args(["acquire", "dev/u1", "--for", "10m"])
                .output()
                .unwrap();
            assert_eq!(out.status.code(), Some(6), "{out:?}");
            let body: Value = serde_json::from_slice(&out.stdout).unwrap();
            assert!(
                body["next"].as_str().unwrap().contains("--skip-checks"),
                "{body}"
            );
        }

        #[test]
        fn on_a_whole_resource_is_refused() {
            let env = Env::new();
            let _busy = busy_device(&env);
            let error = error_of(
                env.cmd()
                    .args(["acquire", "dev", "--for", "10m", "--skip-checks"]),
                2,
            );
            assert!(
                error["message"].as_str().unwrap().contains("unit"),
                "{error}"
            );
        }

        #[test]
        fn never_takes_a_unit_from_its_lease_holder_and_skips_the_checks_when_offered() {
            let env = Env::new();
            let _busy = busy_device(&env);
            let theirs = env
                .rpc(
                    "acquire",
                    &user("x"),
                    json!({"target": {"resource": "dev", "unit": "u1"}, "duration_ms": 600_000,
                       "purpose": "theirs", "skip_checks": true}),
                )
                .unwrap();
            assert_eq!(theirs["outcome"], "granted", "{theirs}");
            let out = env
                .cmd()
                .args(["acquire", "dev/u1", "--for", "10m", "--skip-checks"])
                .output()
                .unwrap();
            assert_eq!(out.status.code(), Some(6), "{out:?}");
            env.rpc(
                "admin_release",
                &user("admin"),
                json!({ "lease_id": theirs["lease_id"] }),
            )
            .unwrap();
            let occupancy = unit_status(&env)["occupancy"].clone();
            assert_eq!(occupancy["state"], "offered", "{occupancy}");
        }
    }

    /// Spec §13.3: an agent's own processes do not block it.
    mod own_processes {
        use super::*;

        /// A device resource `dev` whose unit `u1` is at a file; its path.
        fn device(env: &Env) -> PathBuf {
            let path = env.home().join("tty-u1");
            fs::write(&path, b"").unwrap();
            env.ok(&["resource", "create", "dev", "--type", "device"]);
            env.ok(&["unit", "add", "dev", "u1", "--path", path.to_str().unwrap()]);
            path
        }

        /// A child of this test process, the agents' host, keeping `path`
        /// open as `sleep`; killed on drop.
        struct OwnOpener(std::process::Child);

        impl OwnOpener {
            fn open(path: &Path) -> Self {
                let child = std::process::Command::new("sh")
                    .arg("-c")
                    .arg("exec 3<\"$1\"; exec sleep 300")
                    .arg("sh")
                    .arg(path)
                    .spawn()
                    .unwrap();
                let pid = child.id();
                let deadline = Instant::now() + PATIENCE;
                while !fs::read_to_string(format!("/proc/{pid}/comm"))
                    .is_ok_and(|c| c.trim() == "sleep")
                {
                    assert!(Instant::now() < deadline, "the opener never ran sleep");
                    std::thread::sleep(Duration::from_millis(10));
                }
                Self(child)
            }
        }

        impl Drop for OwnOpener {
            fn drop(&mut self) {
                let _ = self.0.kill();
                let _ = self.0.wait();
            }
        }

        mod on_a_unit_open_by_the_agents_own_process {
            use super::*;

            fn acquired(env: &Env) -> (Value, u32) {
                let path = device(env);
                let opener = OwnOpener::open(&path);
                let dir = env.dir("alpha");
                let body = json_of(
                    env.agent("sess-1", &dir)
                        .args(["acquire", "dev/u1", "--for", "10m"]),
                );
                (body, opener.0.id())
            }

            #[test]
            fn grants_it() {
                let env = Env::new();
                let (body, _) = acquired(&env);
                assert_eq!(body["outcome"], "granted", "{body}");
            }

            #[test]
            fn the_grant_names_the_process_as_the_agents_own() {
                let env = Env::new();
                let (body, pid) = acquired(&env);
                assert_eq!(
                    body["own_openers"],
                    json!([{"pid": pid, "command": "sleep", "own": true}]),
                    "{body}"
                );
                let summary = body["summary"].to_string();
                assert!(summary.contains("your own process"), "{summary}");
                assert!(summary.contains(&format!("pid {pid} (sleep)")), "{summary}");
            }

            /// Spec §14.1.
            #[test]
            fn next_names_clerk_hand_with_that_pid_and_command_not_the_generic_hint() {
                let env = Env::new();
                let (body, pid) = acquired(&env);
                let lease = lease_of(&body);
                let next = body["next"].as_str().unwrap();
                assert!(
                    next.contains(&format!("Your process pid {pid} (sleep) has it open")),
                    "{body}"
                );
                assert!(
                    next.contains(&format!("`clerk hand {lease} --pid {pid}`")),
                    "{body}"
                );
                assert!(!next.contains("docker inspect"), "{body}");
            }
        }

        /// `sess-1` (hosted by this test process) has its own process and
        /// one elsewhere holding `dev/u1` open; `sess-b`, run by another
        /// process, queued for it first and asks again after `sess-1`'s
        /// check.
        mod on_a_unit_open_by_another_agents_process {
            use super::*;

            fn acquire_b(env: &Env, dir: &Path) -> Value {
                let out = env
                    .agent("sess-b", dir)
                    .env(CLAUDE_PID, env.own_host("sess-b", dir).to_string())
                    .args(["acquire", "dev/u1", "--for", "10m"])
                    .output()
                    .unwrap();
                assert_eq!(out.status.code(), Some(6), "{out:?}");
                serde_json::from_slice(&out.stdout).unwrap()
            }

            /// B's repeated answer, A's process and the other opener.
            fn seen_by_b(env: &Env) -> (Value, OwnOpener, Orphan) {
                let path = device(env);
                let own = OwnOpener::open(&path);
                let elsewhere = Orphan::open(&path);
                let dir = env.dir("alpha");
                acquire_b(env, &dir);
                let out = env
                    .agent("sess-1", &dir)
                    .args(["acquire", "dev/u1", "--for", "10m"])
                    .output()
                    .unwrap();
                assert_eq!(out.status.code(), Some(6), "{out:?}");
                (acquire_b(env, &dir), own, elsewhere)
            }

            #[test]
            fn blocked_by_does_not_mark_any_opener_as_this_sessions() {
                let env = Env::new();
                let (body, _own, _elsewhere) = seen_by_b(&env);
                let message = body["blocked_by"]["units"][0]["message"].to_string();
                assert!(!message.contains("started by this session"), "{body}");
                let openers = body["blocked_by"]["units"][0]["openers"]
                    .as_array()
                    .unwrap();
                assert_eq!(openers.len(), 2, "{body}");
                assert!(openers.iter().all(|o| o["own"] == false), "{body}");
            }

            #[test]
            fn blocked_by_names_the_other_agents_process() {
                let env = Env::new();
                let (body, own, elsewhere) = seen_by_b(&env);
                let openers = body["blocked_by"]["units"][0]["openers"]
                    .as_array()
                    .unwrap();
                let pid_of = |o: &Value| u32::try_from(o["pid"].as_u64().unwrap()).unwrap();
                let a = openers.iter().find(|o| pid_of(o) == own.0.id()).unwrap();
                assert_eq!(a["another_session"], true, "{body}");
                let other = openers.iter().find(|o| pid_of(o) == elsewhere.0).unwrap();
                assert!(other.get("another_session").is_none(), "{body}");
            }

            #[test]
            fn next_does_not_offer_skip_checks_as_yours() {
                let env = Env::new();
                let (body, _own, _elsewhere) = seen_by_b(&env);
                let next = body["next"].as_str().unwrap();
                assert!(!next.contains("if it is yours"), "{next}");
                assert!(
                    !next.contains("run the same `clerk acquire` with `--skip-checks`"),
                    "{next}"
                );
                assert!(next.contains("another agent's process"), "{next}");
            }
        }

        /// Live check 2026-11-16: a bench the agent started with `&` is
        /// reparented, but its environment names the agent's session.
        mod on_a_unit_open_by_a_reparented_process_of_the_agent {
            use super::*;

            fn acquired(env: &Env) -> (Value, Orphan) {
                let path = device(env);
                let opener = Orphan::open_in(&path, Some("sess-1"));
                let dir = env.dir("alpha");
                let body = json_of(
                    env.agent("sess-1", &dir)
                        .args(["acquire", "dev/u1", "--for", "10m"]),
                );
                (body, opener)
            }

            #[test]
            fn grants_it() {
                let env = Env::new();
                let (body, _opener) = acquired(&env);
                assert_eq!(body["outcome"], "granted", "{body}");
            }

            #[test]
            fn the_grant_names_the_process_as_the_agents_own() {
                let env = Env::new();
                let (body, opener) = acquired(&env);
                assert_eq!(
                    body["own_openers"],
                    json!([{"pid": opener.0, "command": "sleep", "own": true}]),
                    "{body}"
                );
            }
        }

        /// `sess-b`, running, started a process that holds `dev/u1` open
        /// and was reparented; `sess-1` asks for the unit.
        mod on_a_unit_open_by_a_reparented_process_of_another_agent {
            use super::*;

            fn queued(env: &Env) -> (Value, Orphan) {
                let path = device(env);
                let dir = env.dir("alpha");
                let b = env
                    .agent("sess-b", &dir)
                    .env(CLAUDE_PID, env.own_host("sess-b", &dir).to_string())
                    .args(["leases", "--mine"])
                    .output()
                    .unwrap();
                assert!(b.status.success(), "{b:?}");
                let opener = Orphan::open_in(&path, Some("sess-b"));
                let out = env
                    .agent("sess-1", &dir)
                    .args(["acquire", "dev/u1", "--for", "10m"])
                    .output()
                    .unwrap();
                assert_eq!(out.status.code(), Some(6), "{out:?}");
                (serde_json::from_slice(&out.stdout).unwrap(), opener)
            }

            #[test]
            fn blocked_by_names_it_as_another_agents_and_not_own() {
                let env = Env::new();
                let (body, opener) = queued(&env);
                let openers = &body["blocked_by"]["units"][0]["openers"];
                assert_eq!(
                    openers,
                    &json!([{"pid": opener.0, "command": "sleep", "own": false,
                             "another_session": true}]),
                    "{body}"
                );
            }
        }

        /// A process naming a session that is not running is nobody's.
        mod on_a_unit_open_by_a_process_of_a_session_not_running {
            use super::*;

            #[test]
            fn blocked_by_does_not_name_it_as_another_agents() {
                let env = Env::new();
                let path = device(&env);
                let opener = Orphan::open_in(&path, Some("sess-gone"));
                let dir = env.dir("alpha");
                let out = env
                    .agent("sess-1", &dir)
                    .args(["acquire", "dev/u1", "--for", "10m"])
                    .output()
                    .unwrap();
                assert_eq!(out.status.code(), Some(6), "{out:?}");
                let body: Value = serde_json::from_slice(&out.stdout).unwrap();
                assert_eq!(
                    body["blocked_by"]["units"][0]["openers"],
                    json!([{"pid": opener.0, "command": "sleep", "own": false}]),
                    "{body}"
                );
            }
        }

        mod on_a_unit_open_by_a_process_elsewhere {
            use super::*;

            fn queued(env: &Env) -> (Value, Orphan) {
                let path = device(env);
                let opener = Orphan::open(&path);
                let dir = env.dir("alpha");
                let out = env
                    .agent("sess-1", &dir)
                    .args(["acquire", "dev/u1", "--for", "10m"])
                    .output()
                    .unwrap();
                assert_eq!(out.status.code(), Some(6), "{out:?}");
                (serde_json::from_slice(&out.stdout).unwrap(), opener)
            }

            #[test]
            fn blocked_by_names_its_pid_and_command() {
                let env = Env::new();
                let (body, opener) = queued(&env);
                assert_eq!(
                    body["blocked_by"]["units"][0]["message"],
                    format!("open by pid {} (sleep)", opener.0),
                    "{body}"
                );
            }

            #[test]
            fn next_says_to_run_the_same_acquire_with_skip_checks_if_it_is_yours() {
                let env = Env::new();
                let (body, _opener) = queued(&env);
                let next = body["next"].as_str().unwrap();
                assert!(next.contains("a bench or container you started"), "{next}");
                assert!(
                    next.contains("run the same `clerk acquire` with `--skip-checks`"),
                    "{next}"
                );
            }

            #[test]
            fn next_says_override_does_not_help() {
                let env = Env::new();
                let (body, _opener) = queued(&env);
                let next = body["next"].as_str().unwrap();
                assert!(next.contains("`--override` does not help"), "{next}");
            }

            #[test]
            fn next_does_not_say_to_cancel_first() {
                let env = Env::new();
                let (body, _opener) = queued(&env);
                let next = body["next"].as_str().unwrap();
                assert!(!next.contains("cancel and"), "{next}");
            }
        }
    }

    mod agent_policy {
        use super::*;

        /// Agent `sess` in `dir` holds `board`; returns its lease id.
        fn agent_holds(env: &Env, sess: &str, dir: &Path) -> String {
            lease_of(&json_of(
                env.agent(sess, dir)
                    .args(["acquire", "board", "--for", "10m"]),
            ))
        }

        /// Agent `session` hosted by a process of its own, so another agent
        /// session may run from this test process too.
        fn other(env: &Env, session: &str, dir: &Path, md: bool) -> Command {
            let mut cmd = if md {
                env.agent_md(session, dir)
            } else {
                env.agent(session, dir)
            };
            cmd.env(CLAUDE_PID, env.own_host(session, dir).to_string());
            cmd
        }

        mod acquire_override_on_a_unit_held_by_another_session {
            use super::*;

            fn overridden(env: &Env, md: bool) -> (String, std::process::Output) {
                seed(env, "board", "k1");
                let (a, b) = (env.dir("alpha"), env.dir("beta"));
                let theirs = agent_holds(env, "sess-1", &a);
                let args = ["acquire", "board", "--for", "10m", "--override", "asked"];
                let out = other(env, "sess-2", &b, md).args(args).output().unwrap();
                assert_eq!(out.status.code(), Some(6), "{out:?}");
                (theirs, out)
            }

            #[test]
            fn the_heading_says_the_unit_was_taken_from_that_session() {
                let env = Env::new();
                let (_, out) = overridden(&env, true);
                let md = String::from_utf8_lossy(&out.stdout).into_owned();
                let heading = md.lines().next().unwrap();
                assert!(heading.starts_with("## Queued: board"), "{md}");
                assert!(heading.contains("taken from"), "{md}");
                assert!(heading.contains("sess-1"), "{md}");
            }

            #[test]
            fn the_summary_names_the_displaced_lease() {
                let env = Env::new();
                let (theirs, out) = overridden(&env, false);
                let body: Value = serde_json::from_slice(&out.stdout).unwrap();
                let summary = body["summary"].to_string();
                assert!(summary.contains(&theirs), "{body}");
                assert!(summary.contains("overridden"), "{body}");
            }

            #[test]
            fn the_answer_names_the_displaced_holder_and_lease() {
                let env = Env::new();
                let (theirs, out) = overridden(&env, false);
                let body: Value = serde_json::from_slice(&out.stdout).unwrap();
                assert_eq!(body["displaced"]["lease_id"], theirs, "{body}");
                assert_eq!(
                    body["displaced"]["holder"],
                    json!({"kind": "agent_session", "session_id": "sess-1"}),
                    "{body}"
                );
            }

            #[test]
            fn without_an_override_nothing_is_displaced() {
                let env = Env::new();
                seed(&env, "board", "k1");
                let (a, b) = (env.dir("alpha"), env.dir("beta"));
                agent_holds(&env, "sess-1", &a);
                let out = other(&env, "sess-2", &b, false)
                    .args(["acquire", "board", "--for", "10m"])
                    .output()
                    .unwrap();
                let body: Value = serde_json::from_slice(&out.stdout).unwrap();
                assert!(body.get("displaced").is_none(), "{body}");
            }
        }

        mod gate_messages {
            use super::*;

            fn next_steps(message: &str) -> usize {
                message.matches("Ask the user").count()
            }

            #[test]
            fn log_without_override_has_exactly_one_next_step() {
                let env = Env::new();
                let dir = env.dir("alpha");
                let error = error_of(env.agent("sess-1", &dir).arg("log"), 4);
                assert_eq!(error["code"], "override_required", "{error}");
                let message = error["message"].as_str().unwrap();
                assert_eq!(next_steps(message), 1, "{message}");
            }

            #[test]
            fn daemon_stop_without_override_has_exactly_one_next_step() {
                let env = Env::new();
                let dir = env.dir("alpha");
                let error = error_of(env.agent("sess-1", &dir).args(["daemon", "stop"]), 4);
                assert_eq!(error["code"], "override_required", "{error}");
                let message = error["message"].as_str().unwrap();
                assert_eq!(next_steps(message), 1, "{message}");
                assert!(message.contains("--override"), "{message}");
            }

            /// The CLI ends a message with the next step; the daemon's must
            /// not carry one of its own.
            #[test]
            fn the_daemons_own_refusal_carries_no_next_step() {
                let env = Env::new();
                let dir = env.dir("alpha");
                seed(&env, "board", "k1");
                let caller = agent_caller("sess-1", &dir);
                let e = env
                    .rpc(
                        "admin_clean",
                        &caller,
                        json!({"resource": "board", "unit": "u1"}),
                    )
                    .unwrap_err();
                assert_eq!(e.code, "override_required");
                assert_eq!(next_steps(&e.message), 0, "{}", e.message);
            }
        }

        mod override_help {
            use super::*;

            #[test]
            fn lists_every_gated_command() {
                let env = Env::new();
                let out = env.cmd().arg("--help").output().unwrap();
                let help = String::from_utf8_lossy(&out.stdout)
                    .split_whitespace()
                    .collect::<Vec<_>>()
                    .join(" ");
                let at = help.find("--override").expect("the flag is documented");
                let flag = &help[at..];
                for gated in [
                    "approve",
                    "admin",
                    "log",
                    "release --force",
                    "acquire",
                    "daemon stop",
                ] {
                    assert!(flag.contains(gated), "{gated} missing in {flag}");
                }
            }

            #[test]
            fn daemon_stop_help_says_agents_need_it() {
                let env = Env::new();
                let out = env.cmd().args(["daemon", "--help"]).output().unwrap();
                let help = String::from_utf8_lossy(&out.stdout)
                    .split_whitespace()
                    .collect::<Vec<_>>()
                    .join(" ");
                assert!(help.contains("--override"), "{help}");
            }
        }

        mod daemon_stop_by_an_agent {
            use super::*;

            #[test]
            fn without_override_is_refused_and_the_daemon_stays_up() {
                let env = Env::new();
                let dir = env.dir("alpha");
                env.ok(&["status"]);
                error_of(env.agent("sess-1", &dir).args(["daemon", "stop"]), 4);
                assert_eq!(env.ok(&["daemon", "status"])["running"], true);
            }

            #[test]
            fn with_override_stops_it() {
                let env = Env::new();
                let dir = env.dir("alpha");
                env.ok(&["status"]);
                env.agent("sess-1", &dir)
                    .args(["daemon", "stop", "--override", "the user asked"])
                    .assert()
                    .success();
                assert_eq!(env.ok(&["daemon", "status"])["running"], false);
            }

            #[test]
            fn restart_needs_no_override() {
                let env = Env::new();
                let dir = env.dir("alpha");
                env.ok(&["status"]);
                env.agent("sess-1", &dir)
                    .args(["daemon", "restart"])
                    .assert()
                    .success();
                assert_eq!(env.ok(&["daemon", "status"])["running"], true);
            }
        }

        mod release_of_another_holders_lease {
            use super::*;

            #[test]
            fn by_an_agent_exits_4_with_not_yours_naming_the_kind() {
                let env = Env::new();
                seed(&env, "board", "k1");
                let (a, b) = (env.dir("alpha"), env.dir("beta"));
                let theirs = agent_holds(&env, "sess-1", &a);
                let error = error_of(
                    other(&env, "sess-2", &b, false).args(["release", &theirs]),
                    4,
                );
                assert_eq!(error["code"], "not_yours", "{error}");
                assert_eq!(
                    error["details"],
                    json!({"holder_kind": "agent_session"}),
                    "{error}"
                );
                assert_eq!(unit_status(&env)["occupancy"]["state"], "held");
            }

            #[test]
            fn by_an_agent_with_cleanup_exits_4_too() {
                let env = Env::new();
                seed(&env, "board", "k1");
                let (a, b) = (env.dir("alpha"), env.dir("beta"));
                let theirs = agent_holds(&env, "sess-1", &a);
                let error = error_of(
                    other(&env, "sess-2", &b, false).args(["release", &theirs, "--cleanup"]),
                    4,
                );
                assert_eq!(error["code"], "not_yours", "{error}");
            }

            #[test]
            fn by_an_agent_on_an_unknown_lease_is_not_found() {
                let env = Env::new();
                seed(&env, "board", "k1");
                let b = env.dir("beta");
                let ghost = leclerk::model::LeaseId::new();
                let error = error_of(
                    other(&env, "sess-2", &b, false).args(["release", ghost.as_str()]),
                    3,
                );
                assert_eq!(error["code"], "not_found", "{error}");
            }

            #[test]
            fn by_the_user_keeps_its_informative_text() {
                let env = Env::new();
                seed(&env, "board", "k1");
                let a = env.dir("alpha");
                let theirs = agent_holds(&env, "sess-1", &a);
                let error = error_of(env.cmd().args(["release", &theirs]), 3);
                let message = error["message"].as_str().unwrap();
                assert!(message.contains("belongs to an agent session"), "{message}");
                assert!(message.contains("clerk leases"), "{message}");
            }

            #[test]
            fn with_force_and_override_an_agent_ends_it() {
                let env = Env::new();
                seed(&env, "board", "k1");
                let (a, b) = (env.dir("alpha"), env.dir("beta"));
                let theirs = agent_holds(&env, "sess-1", &a);
                other(&env, "sess-2", &b, false)
                    .args([
                        "release",
                        "--force",
                        "--yes",
                        &theirs,
                        "--override",
                        "asked",
                    ])
                    .assert()
                    .success();
                assert_eq!(unit_status(&env)["occupancy"]["kind"], "free");
            }
        }

        mod launcher_spawn {
            use super::*;

            fn environ(pid: u64) -> Vec<String> {
                fs::read(format!("/proc/{pid}/environ"))
                    .unwrap()
                    .split(|b| *b == 0)
                    .filter(|e| !e.is_empty())
                    .map(|e| String::from_utf8_lossy(e).into_owned())
                    .collect()
            }

            #[test]
            fn the_daemon_environment_has_no_claude_variables() {
                let env = Env::new();
                let dir = env.dir("alpha");
                env.agent("sess-1", &dir)
                    .env("CLAUDE_LEAK_TEST", "1")
                    .env("UNRELATED_SECRET", "x")
                    .arg("status")
                    .assert()
                    .success();
                let pid = env.ok(&["daemon", "status"])["pid"].as_u64().unwrap();
                let vars = environ(pid);
                assert!(vars.iter().all(|v| !v.starts_with("CLAUDE_")), "{vars:?}");
                assert!(
                    vars.iter().all(|v| !v.starts_with("UNRELATED_SECRET")),
                    "{vars:?}"
                );
            }

            #[test]
            fn the_daemon_keeps_home_path_and_clerk_home() {
                let env = Env::new();
                env.ok(&["status"]);
                let pid = env.ok(&["daemon", "status"])["pid"].as_u64().unwrap();
                let vars = environ(pid);
                for kept in ["CLERK_HOME=", "PATH="] {
                    assert!(vars.iter().any(|v| v.starts_with(kept)), "{kept}: {vars:?}");
                }
            }
        }
    }

    mod socket_path_too_long {
        use super::*;

        /// A `CLERK_HOME` whose socket path is over the Unix limit.
        fn long_home(env: &Env) -> PathBuf {
            let dir = env.home().join("a".repeat(120));
            fs::create_dir_all(&dir).unwrap();
            dir
        }

        mod on_a_client_command {
            use super::*;

            #[test]
            fn exits_5() {
                let env = Env::new();
                let home = long_home(&env);
                let error = error_of(env.cmd().env("CLERK_HOME", &home).arg("status"), 5);
                assert_eq!(error["code"], "socket_path_too_long", "{error}");
            }

            #[test]
            fn names_the_length_and_the_fix() {
                let env = Env::new();
                let home = long_home(&env);
                let error = error_of(env.cmd().env("CLERK_HOME", &home).arg("status"), 5);
                let message = error["message"].as_str().unwrap();
                assert!(message.contains("bytes long"), "{message}");
                assert!(
                    message.contains("CLERK_HOME or XDG_RUNTIME_DIR"),
                    "{message}"
                );
            }
        }

        mod on_the_daemon {
            use super::*;

            #[test]
            fn exits_nonzero() {
                let env = Env::new();
                let home = long_home(&env);
                let out = env
                    .cmd()
                    .env("CLERK_HOME", &home)
                    .arg("daemon")
                    .output()
                    .unwrap();
                assert!(!out.status.success(), "{out:?}");
            }

            #[test]
            fn names_the_fix() {
                let env = Env::new();
                let home = long_home(&env);
                let out = env
                    .cmd()
                    .env("CLERK_HOME", &home)
                    .arg("daemon")
                    .output()
                    .unwrap();
                let text = String::from_utf8_lossy(&out.stdout);
                assert!(text.contains("CLERK_HOME or XDG_RUNTIME_DIR"), "{out:?}");
            }
        }
    }

    /// Human output on a terminal, against `docs/cli-output.md`.
    mod human_output {
        use super::*;

        use crossterm::style::Stylize;

        /// A 100-column UTF-8 terminal without colour.
        const PLAIN: &str = "stty cols 100 rows 40; export NO_COLOR=1 LC_ALL=C.UTF-8;";
        /// A 100-column UTF-8 terminal with colour.
        const COLOURED: &str = "stty cols 100 rows 40; unset NO_COLOR; export LC_ALL=C.UTF-8;";
        /// A long device path, longer than a narrow terminal.
        const LONG_PATH: &str =
            "/dev/serial/by-id/usb-Espressif_USB_JTAG_serial_debug_unit_F0:F5:BD:01:02:03-if00";

        /// `clerk <args>` on a plain terminal (stdin a terminal too).
        fn human(env: &Env, args: &str) -> String {
            env.tty(&format!("{PLAIN} \"$CLERK\" {args}"))
        }

        /// `clerk <args>` on a plain terminal, stdin not a terminal.
        fn human_detached(env: &Env, args: &str) -> String {
            env.tty(&format!("{PLAIN} \"$CLERK\" {args} < /dev/null"))
        }

        /// A local TCP port nothing listens on.
        fn closed_port() -> u16 {
            let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            listener.local_addr().unwrap().port()
        }

        /// esp32-c6 (generic: b1 described, b2 not; tags; usage) and otbr (a
        /// service on a closed port).
        fn bench(env: &Env) {
            env.ok(&[
                "resource",
                "create",
                "esp32-c6",
                "--type",
                "generic",
                "--description",
                "ESP32-C6 devkits on the bench hub",
                "--tag",
                "devboard,esp32",
                "--usage",
                "Flash with key {unit.identity_key}",
            ]);
            env.ok(&[
                "unit",
                "add",
                "esp32-c6",
                "b1",
                "--key",
                "k1",
                "--description",
                "hub port 1",
            ]);
            env.ok(&["unit", "add", "esp32-c6", "b2", "--key", "k2"]);
            env.ok(&[
                "resource",
                "create",
                "otbr",
                "--type",
                "service",
                "--description",
                "Thread border router REST API",
                "--tag",
                "otbr,thread",
            ]);
            let port = closed_port().to_string();
            env.ok(&[
                "unit",
                "add",
                "otbr",
                "main",
                "--host",
                "127.0.0.1",
                "--port",
                &port,
            ]);
        }

        /// A detached user lease on `target` for `purpose`; its id.
        fn hold_for(env: &Env, target: &str, duration: &str, purpose: &str) -> String {
            env.ok(&["acquire", target, "--for", duration, "--purpose", purpose])["lease_id"]
                .as_str()
                .unwrap()
                .to_owned()
        }

        /// A detached user request on `target` that queues (exit 6); its
        /// JSON answer.
        fn queue_on(env: &Env, target: &str) -> Value {
            let out = env
                .cmd()
                .args(["acquire", target, "--for", "10m"])
                .output()
                .unwrap();
            assert_eq!(out.status.code(), Some(6), "{out:?}");
            serde_json::from_slice(&out.stdout).unwrap()
        }

        /// The probe: a device resource whose unit has a long path.
        fn probe(env: &Env) {
            env.ok(&["resource", "create", "probe", "--type", "device"]);
            env.ok(&["unit", "add", "probe", "p1", "--path", LONG_PATH]);
        }

        /// The prefix of the escape sequence crossterm writes for `styled`
        /// (a style applied to "X").
        fn prefix(styled: &str) -> String {
            styled.split('X').next().unwrap().to_owned()
        }

        /// Every `ESC [ ... m` sequence in `text`.
        fn escapes(text: &str) -> Vec<String> {
            let mut out = Vec::new();
            let mut rest = text;
            while let Some(start) = rest.find('\x1b') {
                let tail = &rest[start..];
                let end = tail.find('m').map_or(tail.len(), |e| e + 1);
                out.push(tail[..end].to_owned());
                rest = &tail[end..];
            }
            out
        }

        mod any_list_or_detail_view {
            use super::*;

            #[test]
            fn never_shortens_lease_ids() {
                let env = Env::new();
                bench(&env);
                let lease = hold_for(&env, "esp32-c6/b1", "30m", "third");
                let shown = env.tty(
                    "stty cols 40 rows 20; export NO_COLOR=1 LC_ALL=C.UTF-8; \
                     \"$CLERK\" leases; \"$CLERK\" status",
                );
                assert_eq!(shown.matches(&lease).count(), 2, "{shown}");
            }

            #[test]
            fn never_shortens_settings() {
                let env = Env::new();
                probe(&env);
                let shown = env.tty(
                    "stty cols 40 rows 20; export NO_COLOR=1 LC_ALL=C.UTF-8; \
                     \"$CLERK\" resource show probe",
                );
                assert!(shown.contains(LONG_PATH), "{shown}");
            }

            #[test]
            fn wraps_free_text_instead_of_truncating() {
                let env = Env::new();
                let words: Vec<String> = (0..30).map(|i| format!("word{i}")).collect();
                env.ok(&[
                    "resource",
                    "create",
                    "board",
                    "--type",
                    "generic",
                    "--description",
                    &words.join(" "),
                ]);
                let shown = env.tty(
                    "stty cols 60 rows 20; export NO_COLOR=1 LC_ALL=C.UTF-8; \"$CLERK\" status",
                );
                for word in &words {
                    assert!(
                        shown.contains(&format!("{word} ")) || shown.contains(&format!("{word}\n")),
                        "{word}: {shown}"
                    );
                }
                for line in shown.lines() {
                    assert!(line.chars().count() <= 60, "{line:?} in {shown}");
                }
            }

            #[test]
            fn shows_projects_as_the_repo_folder_with_tilde_for_home() {
                let env = Env::new();
                let dir = env.dir("zigbee-fw");
                let git = std::process::Command::new("git")
                    .args(["init", "-q"])
                    .current_dir(&dir)
                    .status()
                    .unwrap();
                assert!(git.success());
                json_of(env.cmd().current_dir(&dir).args([
                    "resource", "create", "nrf52", "--type", "generic", "--scope", "project",
                ]));
                let home = env.home().canonicalize().unwrap();
                let shown = env.tty(&format!(
                    "{PLAIN} export HOME='{}'; \"$CLERK\" resources",
                    home.display()
                ));
                assert!(
                    shown.contains("• nrf52 0/0 free · generic · project ~/projects/zigbee-fw\n"),
                    "{shown}"
                );
            }

            #[test]
            fn never_shows_the_git_directory() {
                let env = Env::new();
                let dir = env.dir("zigbee-fw");
                std::process::Command::new("git")
                    .args(["init", "-q"])
                    .current_dir(&dir)
                    .status()
                    .unwrap();
                json_of(env.cmd().current_dir(&dir).args([
                    "resource", "create", "nrf52", "--type", "generic", "--scope", "project",
                ]));
                let shown = human(&env, "resources; \"$CLERK\" status");
                assert!(!shown.contains(".git"), "{shown}");
            }

            #[test]
            fn shows_a_user_lease_holder_as_cli() {
                let env = Env::new();
                bench(&env);
                let lease = hold_for(&env, "esp32-c6/b1", "30m", "third");
                let shown = human(&env, "leases");
                let line = shown.lines().find(|l| l.contains(&lease)).unwrap();
                assert!(line.ends_with(" · cli"), "{shown}");
            }

            #[test]
            fn shows_an_agent_holder_by_its_first_8_characters() {
                let env = Env::new();
                bench(&env);
                let dir = env.dir("alpha");
                acquire(&env, &agent_caller("3f2a9c1e-77aa-4c1b", &dir), "esp32-c6");
                let shown = human(&env, "leases");
                assert!(shown.contains(" · agent 3f2a9c1e\n"), "{shown}");
            }

            #[test]
            fn omits_the_unit_line_without_a_unit_description() {
                let env = Env::new();
                bench(&env);
                let shown = human_detached(&env, "acquire esp32-c6/b2 --for 10m");
                assert!(shown.contains("Granted: esp32-c6/b2 until "), "{shown}");
                assert!(!shown.contains("b2:"), "{shown}");
                assert!(!shown.contains("unit:"), "{shown}");
            }

            #[test]
            fn omits_the_tags_line_without_tags() {
                let env = Env::new();
                probe(&env);
                let shown = human(&env, "resource show probe");
                assert!(!shown.contains("tags"), "{shown}");
            }
        }

        mod style {
            use super::*;

            mod on_a_tty_without_no_color {
                use super::*;

                fn coloured_status(env: &Env) -> String {
                    bench(env);
                    queue_on(env, "otbr");
                    env.tty(&format!("{COLOURED} \"$CLERK\" status"))
                }

                #[test]
                fn tags_are_bold_cyan() {
                    let env = Env::new();
                    let shown = coloured_status(&env);
                    let style = prefix(&format!("{}", "X".cyan().bold()));
                    assert!(shown.contains(&format!("{style}esp32")), "{shown:?}");
                }

                #[test]
                fn resource_ids_are_bold() {
                    let env = Env::new();
                    let shown = coloured_status(&env);
                    let style = prefix(&format!("{}", "X".bold()));
                    assert!(shown.contains(&format!("{style}esp32-c6")), "{shown:?}");
                }

                #[test]
                fn warning_lines_are_yellow() {
                    let env = Env::new();
                    let shown = coloured_status(&env);
                    let style = prefix(&format!("{}", "X".yellow()));
                    assert!(shown.contains(&format!("{style}⚠ unhealthy")), "{shown:?}");
                }

                #[test]
                fn nothing_else_is_coloured() {
                    let env = Env::new();
                    let shown = coloured_status(&env);
                    let allowed = [
                        prefix(&format!("{}", "X".cyan().bold())),
                        prefix(&format!("{}", "X".bold())),
                        prefix(&format!("{}", "X".yellow())),
                    ];
                    let resets: Vec<String> = [
                        format!("{}", "X".cyan().bold()),
                        format!("{}", "X".bold()),
                        format!("{}", "X".yellow()),
                    ]
                    .iter()
                    .map(|s| s.split('X').nth(1).unwrap().to_owned())
                    .collect();
                    let known: Vec<String> = escapes(&allowed.concat())
                        .into_iter()
                        .chain(escapes(&resets.concat()))
                        .collect();
                    for e in escapes(&shown) {
                        assert!(known.contains(&e), "{e:?} in {shown:?}");
                    }
                }
            }

            mod on_no_color {
                use super::*;

                #[test]
                fn prints_no_escape_sequences() {
                    let env = Env::new();
                    bench(&env);
                    queue_on(&env, "otbr");
                    let shown = human(&env, "status");
                    assert!(!shown.contains('\x1b'), "{shown:?}");
                }
            }

            mod on_ascii_flag {
                use super::*;

                #[test]
                fn prints_only_ascii() {
                    let env = Env::new();
                    bench(&env);
                    hold_for(&env, "esp32-c6/b1", "30m", "third");
                    queue_on(&env, "otbr");
                    let shown = human(&env, "--ascii status");
                    assert!(shown.contains("* esp32-c6 #. 1/2 free"), "{shown}");
                    assert!(shown.is_ascii(), "{shown}");
                }
            }

            mod on_a_non_utf8_locale {
                use super::*;

                #[test]
                fn prints_only_ascii() {
                    let env = Env::new();
                    bench(&env);
                    queue_on(&env, "otbr");
                    let shown = env.tty(
                        "stty cols 100 rows 40; export NO_COLOR=1 LC_ALL=C; \"$CLERK\" status",
                    );
                    assert!(shown.contains("  - main . ! unhealthy"), "{shown}");
                    assert!(shown.is_ascii(), "{shown}");
                }
            }
        }

        mod resources {
            use super::*;

            #[test]
            fn shows_one_block_per_resource_with_its_occupancy_bar() {
                let env = Env::new();
                bench(&env);
                hold_for(&env, "esp32-c6/b1", "30m", "third");
                queue_on(&env, "otbr");
                let shown = human(&env, "resources");
                assert!(
                    shown.contains(
                        "• esp32-c6 ▮▯ 1/2 free · generic · user\n  \
                         ESP32-C6 devkits on the bench hub\n  tags: devboard esp32\n\n• otbr"
                    ),
                    "{shown}"
                );
                assert!(
                    shown.contains(
                        "• otbr ▯ 0/1 free ⚠ · service · user\n  \
                         Thread border router REST API\n  tags: otbr thread\n"
                    ),
                    "{shown}"
                );
            }
        }

        mod status {
            use super::*;

            fn shown(env: &Env) -> (String, String, String) {
                bench(env);
                let lease = hold_for(env, "esp32-c6/b1", "30m", "third");
                let request = queue_on(env, "otbr")["request_id"]
                    .as_str()
                    .unwrap()
                    .to_owned();
                (human(env, "status"), lease, request)
            }

            #[test]
            fn shows_the_header_with_the_bar_and_tags() {
                let env = Env::new();
                let (shown, ..) = shown(&env);
                assert!(
                    shown.contains(
                        "• esp32-c6 ▮▯ 1/2 free · generic · user · devboard esp32\n  \
                         ESP32-C6 devkits on the bench hub\n"
                    ),
                    "{shown}"
                );
            }

            #[test]
            fn shows_each_unit_with_its_holder_and_lease() {
                let env = Env::new();
                let (shown, lease, _) = shown(&env);
                let line = shown
                    .lines()
                    .find(|l| l.starts_with("  ◦ b1 ▯ held by cli · ends in "))
                    .unwrap_or_else(|| panic!("{shown}"));
                assert!(line.ends_with(&format!(" · {lease}")), "{shown}");
                assert!(
                    shown.contains("\n      hub port 1 · \"third\"\n"),
                    "{shown}"
                );
                assert!(shown.contains("\n  ◦ b2 ▮ free\n"), "{shown}");
            }

            #[test]
            fn shows_an_unhealthy_unit_with_its_check_message() {
                let env = Env::new();
                let (shown, ..) = shown(&env);
                assert!(
                    shown.contains("\n  ◦ main ▯ ⚠ unhealthy: connect failed (checked "),
                    "{shown}"
                );
                assert!(
                    shown.contains("• otbr ▯ 0/1 free ⚠ · service · user"),
                    "{shown}"
                );
            }

            #[test]
            fn shows_the_queue_under_its_resource() {
                let env = Env::new();
                let (shown, _, request) = shown(&env);
                assert!(
                    shown.contains(&format!(
                        "\n  queue:\n  ◦ 1. cli · normal · \"held from the command line\" · \
                         {request}\n"
                    )),
                    "{shown}"
                );
            }
        }

        mod leases {
            use super::*;

            #[test]
            fn shows_one_block_per_lease_with_its_purpose() {
                let env = Env::new();
                bench(&env);
                let lease = hold_for(&env, "esp32-c6/b1", "30m", "third");
                let shown = human(&env, "leases");
                let header = format!("• {lease}  esp32-c6/b1 · held · ends in ");
                assert!(shown.contains(&header), "{shown}");
                assert!(shown.contains(" · cli\n  \"third\""), "{shown}");
            }
        }

        mod queue {
            use super::*;

            #[test]
            fn shows_one_block_per_request() {
                let env = Env::new();
                bench(&env);
                let request = queue_on(&env, "otbr")["request_id"]
                    .as_str()
                    .unwrap()
                    .to_owned();
                let shown = human(&env, "queue otbr");
                assert!(
                    shown.contains(&format!(
                        "• 1. {request} · cli · normal\n  \"held from the command line\""
                    )),
                    "{shown}"
                );
            }
        }

        mod resource_show {
            use super::*;

            #[test]
            fn matches_the_mock_up() {
                let env = Env::new();
                bench(&env);
                let shown = human(&env, "resource show esp32-c6");
                let expected = "esp32-c6  generic · user\n  \
                                ESP32-C6 devkits on the bench hub\n  \
                                tags:   devboard esp32\n  \
                                health: type default (none)\n  \
                                units:\n  \
                                ◦ b1  key k1\n        \
                                hub port 1\n  \
                                ◦ b2  key k2\n  \
                                usage (template):\n    \
                                Flash with key {unit.identity_key}\n";
                assert!(shown.contains(expected), "{shown}");
            }
        }

        mod grant {
            use super::*;

            #[test]
            fn shows_the_brief_with_usage_indented_under_its_label() {
                let env = Env::new();
                bench(&env);
                let shown = human_detached(&env, "acquire esp32-c6/b1 --for 2h");
                let header = shown
                    .lines()
                    .find(|l| l.starts_with("Granted: esp32-c6/b1 until "))
                    .unwrap_or_else(|| panic!("{shown}"));
                assert!(header.contains(" (in 2h) · lse_"), "{shown}");
                assert!(
                    shown.contains(
                        "\n  ESP32-C6 devkits on the bench hub\n  b1: hub port 1\n  \
                         tags: devboard esp32\n  key: k1\n  usage:\n    Flash with key k1\n"
                    ),
                    "{shown}"
                );
            }
        }

        mod queued_acquire {
            use super::*;

            mod on_every_free_unit_unhealthy {
                use super::*;

                #[test]
                fn names_the_units_and_their_check_message_and_the_recheck() {
                    let env = Env::new();
                    bench(&env);
                    let shown = human_detached(&env, "acquire otbr --for 10m");
                    assert!(
                        shown.contains("Queued: position 1 on otbr · req_"),
                        "{shown}"
                    );
                    assert!(
                        shown.contains(
                            "\n  main is free but ⚠ unhealthy (connect failed); it is \
                             re-checked every 30s.\n"
                        ),
                        "{shown}"
                    );
                }

                #[test]
                fn json_carries_blocked_by() {
                    let env = Env::new();
                    bench(&env);
                    let body = queue_on(&env, "otbr");
                    let blocked = &body["blocked_by"];
                    assert_eq!(blocked["kind"], "unhealthy", "{body}");
                    assert_eq!(blocked["units"][0]["unit"], "main", "{body}");
                    assert_eq!(blocked["units"][0]["message"], "connect failed", "{body}");
                }
            }

            mod on_units_held {
                use super::*;

                #[test]
                fn says_all_are_held_and_names_the_holder_of_the_one_ending_first() {
                    let env = Env::new();
                    bench(&env);
                    hold_for(&env, "esp32-c6/b1", "30m", "third");
                    hold_for(&env, "esp32-c6/b2", "10m", "fourth");
                    let shown = human_detached(&env, "acquire esp32-c6 --for 10m");
                    assert!(
                        shown.contains("\n  b2 is held by cli for \"fourth\", ends in "),
                        "{shown}"
                    );
                    assert!(
                        shown.contains("all 2 units held; soonest free: b2 in 10m, then b1 in "),
                        "{shown}"
                    );
                }

                #[test]
                fn json_carries_blocked_by() {
                    let env = Env::new();
                    bench(&env);
                    hold_for(&env, "esp32-c6/b1", "30m", "third");
                    hold_for(&env, "esp32-c6/b2", "10m", "fourth");
                    let body = queue_on(&env, "esp32-c6");
                    let blocked = &body["blocked_by"];
                    assert_eq!(blocked["kind"], "held", "{body}");
                    assert_eq!(blocked["unit"], "b2", "{body}");
                    assert_eq!(blocked["purpose"], "fourth", "{body}");
                }
            }
        }

        mod log {
            use super::*;

            #[test]
            fn shortens_ids_in_the_action_column() {
                let env = Env::new();
                bench(&env);
                let request = queue_on(&env, "otbr")["request_id"]
                    .as_str()
                    .unwrap()
                    .to_owned();
                let shown = human(&env, "log");
                let line = shown
                    .lines()
                    .find(|l| l.contains(" queued "))
                    .unwrap_or_else(|| panic!("{shown}"));
                assert!(line.starts_with("• "), "{shown}");
                assert!(line.contains("otbr by cli"), "{shown}");
                assert!(line.contains(&format!("{}…", &request[..12])), "{shown}");
                assert!(!shown.contains(&request), "{shown}");
            }

            #[test]
            fn wide_shows_ids_whole() {
                let env = Env::new();
                bench(&env);
                let request = queue_on(&env, "otbr")["request_id"]
                    .as_str()
                    .unwrap()
                    .to_owned();
                let shown = human(&env, "log --wide");
                assert!(shown.contains(&request), "{shown}");
            }
        }

        mod promotions {
            use super::*;

            #[test]
            fn shows_one_block_per_promotion() {
                let env = Env::new();
                let id = promotion(&env);
                let home = env.home().canonicalize().unwrap();
                let shown = env.tty(&format!(
                    "{PLAIN} export HOME='{}'; \"$CLERK\" promotions",
                    home.display()
                ));
                assert!(
                    shown.contains(&format!("• {id}  a-board · project ~/projects/alpha\n")),
                    "{shown}"
                );
                assert!(
                    shown.contains(&format!("Approve with `clerk approve {id}`.")),
                    "{shown}"
                );
            }
        }

        /// Review fixes: linked blockers, stderr style, wrapping, reasons.
        mod review_fixes {
            use super::*;

            /// r1/u1 and r2/u2 linked by the admin; r2 held for "other";
            /// a user request on r1 queued. Its JSON answer.
            fn linked_visible(env: &Env) -> Value {
                for (r, u, k) in [("r1", "u1", "k1"), ("r2", "u2", "k2")] {
                    env.ok(&["resource", "create", r, "--type", "generic"]);
                    env.ok(&["unit", "add", r, u, "--key", k]);
                }
                env.rpc(
                    "admin_link",
                    &user("me"),
                    json!({"a": {"resource": "r1", "unit": "u1"},
                           "b": {"resource": "r2", "unit": "u2"}}),
                )
                .unwrap();
                hold_for(env, "r2", "10m", "other");
                queue_on(env, "r1")
            }

            /// `shared/u1` (user) linked with project alpha's `a-board/u`,
            /// which an alpha agent holds; returns the beta directory.
            fn linked_elsewhere(env: &Env) -> PathBuf {
                let (a, b) = (env.dir("alpha"), env.dir("beta"));
                seed(env, "shared", "k1");
                json_of(env.agent("sess-a", &a).args([
                    "resource", "create", "a-board", "--type", "generic", "--scope", "project",
                ]));
                json_of(
                    env.agent("sess-a", &a)
                        .args(["unit", "add", "a-board", "u", "--key", "k1"]),
                );
                acquire(env, &agent_caller("sess-a", &a), "a-board");
                b
            }

            /// A beta agent's queued request on `shared`; its JSON answer.
            fn queue_from_beta(env: &Env, beta: &Path) -> Value {
                acquire(env, &agent_caller("sess-b", beta), "shared")
            }

            mod queued_acquire_on_a_busy_linked_unit {
                use super::*;

                #[test]
                fn json_names_the_linked_resource_and_unit() {
                    let env = Env::new();
                    let body = linked_visible(&env);
                    let b = &body["blocked_by"];
                    assert_eq!(b["kind"], "linked", "{body}");
                    assert_eq!(b["held_resource"], "r2", "{body}");
                    assert_eq!(b["held_unit"], "u2", "{body}");
                }

                #[test]
                fn json_names_the_holder_and_purpose() {
                    let env = Env::new();
                    let body = linked_visible(&env);
                    let b = &body["blocked_by"];
                    assert_eq!(b["holder"]["kind"], "user", "{body}");
                    assert_eq!(b["purpose"], "other", "{body}");
                }

                #[test]
                fn human_names_where_it_is_held() {
                    let env = Env::new();
                    linked_visible(&env);
                    let shown = human_detached(&env, "acquire r1 --for 10m");
                    assert!(
                        shown.contains(
                            "\n  u1 is busy: the same device is held as r2/u2 by cli for \
                             \"other\", ends in "
                        ),
                        "{shown}"
                    );
                }
            }

            mod override_of_a_linked_unit_busy_in_another_project {
                use super::*;

                fn forced(env: &Env, beta: &Path, md: bool) -> std::process::Output {
                    let mut cmd = if md {
                        env.agent_md("sess-b", beta)
                    } else {
                        env.agent("sess-b", beta)
                    };
                    let out = cmd
                        .env(CLAUDE_PID, env.own_host("sess-b", beta).to_string())
                        .args(["acquire", "shared", "--for", "10m", "--override", "asked"])
                        .output()
                        .unwrap();
                    assert_eq!(out.status.code(), Some(6), "{out:?}");
                    out
                }

                /// The JSON answer of the override and the lease it took.
                fn overridden(env: &Env) -> (Value, String) {
                    let beta = linked_elsewhere(env);
                    let alpha = env.dir("alpha");
                    let mine = json_of(env.agent("sess-a", &alpha).args(["leases", "--mine"]));
                    let theirs = mine["leases"][0]["lease_id"].as_str().unwrap().to_owned();
                    let out = forced(env, &beta, false);
                    (serde_json::from_slice(&out.stdout).unwrap(), theirs)
                }

                #[test]
                fn json_withholds_the_holder_and_lease() {
                    let env = Env::new();
                    let (body, _) = overridden(&env);
                    assert!(body["displaced"]["holder"].is_null(), "{body}");
                    assert!(body["displaced"]["lease_id"].is_null(), "{body}");
                }

                #[test]
                fn json_still_says_a_unit_was_taken() {
                    let env = Env::new();
                    let (body, _) = overridden(&env);
                    assert!(body["displaced"].is_object(), "{body}");
                }

                #[test]
                fn the_answer_names_neither_anywhere() {
                    let env = Env::new();
                    let (body, theirs) = overridden(&env);
                    let text = body.to_string();
                    assert!(!text.contains(&theirs), "{text}");
                    assert!(!text.contains("sess-a"), "{text}");
                }

                #[test]
                fn the_summary_says_it_was_in_another_project() {
                    let env = Env::new();
                    let (body, _) = overridden(&env);
                    let summary = body["summary"].to_string();
                    assert!(summary.contains("another project"), "{body}");
                    assert!(summary.contains("overridden"), "{body}");
                }

                #[test]
                fn the_heading_says_it_was_taken_from_another_project() {
                    let env = Env::new();
                    let beta = linked_elsewhere(&env);
                    let out = forced(&env, &beta, true);
                    let md = String::from_utf8_lossy(&out.stdout).into_owned();
                    let heading = md.lines().next().unwrap();
                    assert!(heading.contains("taken from another project"), "{md}");
                }

                #[test]
                fn human_says_it_was_taken_from_another_project() {
                    let env = Env::new();
                    let beta = linked_elsewhere(&env);
                    let shown = env.tty(&format!(
                        "{PLAIN} cd '{}' && {SESSION_VAR}=sess-b {CLAUDE_PID}={} \"$CLERK\" \
                         acquire shared --for 1m --override asked < /dev/null",
                        beta.display(),
                        env.own_host("sess-b", &beta)
                    ));
                    assert!(
                        shown.contains("Taken from a lease in another project"),
                        "{shown}"
                    );
                }
            }

            mod queued_acquire_on_a_linked_unit_busy_in_another_project {
                use super::*;

                #[test]
                fn json_hides_the_resource_unit_holder_and_purpose() {
                    let env = Env::new();
                    let beta = linked_elsewhere(&env);
                    let body = queue_from_beta(&env, &beta);
                    let b = &body["blocked_by"];
                    assert_eq!(b["kind"], "linked", "{body}");
                    for key in ["held_resource", "held_unit", "holder", "purpose"] {
                        assert!(b[key].is_null(), "{key}: {body}");
                    }
                }

                #[test]
                fn json_keeps_the_unit_and_end() {
                    let env = Env::new();
                    let beta = linked_elsewhere(&env);
                    let body = queue_from_beta(&env, &beta);
                    let b = &body["blocked_by"];
                    assert_eq!(b["unit"], "u1", "{body}");
                    assert!(b["ends_at"].is_i64(), "{body}");
                }

                #[test]
                fn human_says_it_is_held_in_another_project() {
                    let env = Env::new();
                    let beta = linked_elsewhere(&env);
                    let shown = env.tty(&format!(
                        "{PLAIN} cd '{}' && {SESSION_VAR}=sess-b {CLAUDE_PID}={} \"$CLERK\" \
                         acquire shared --for 1m < /dev/null",
                        beta.display(),
                        env.own_host("sess-b", &beta)
                    ));
                    assert!(
                        shown.contains(
                            "\n  u1 is busy: the same device is held in another project, ends in "
                        ),
                        "{shown}"
                    );
                }
            }

            mod not_found_for_another_projects_unit {
                use super::*;

                #[test]
                fn json_details_name_the_resource() {
                    let env = Env::new();
                    let beta = linked_elsewhere(&env);
                    let error = error_of(
                        env.agent("sess-b", &beta)
                            .env(CLAUDE_PID, env.own_host("sess-b", &beta).to_string())
                            .args(["acquire", "a-board/u", "--for", "1m"]),
                        3,
                    );
                    assert_eq!(
                        error["details"],
                        json!({"kind": "resource", "id": "a-board"})
                    );
                }
            }

            mod queue_on_a_missing_resource {
                use super::*;

                #[test]
                fn json_details_name_it() {
                    let env = Env::new();
                    bench(&env);
                    let error = error_of(env.cmd().args(["queue", "nope"]), 3);
                    assert_eq!(error["details"], json!({"kind": "resource", "id": "nope"}));
                }

                #[test]
                fn human_names_it() {
                    let env = Env::new();
                    bench(&env);
                    let shown = human(&env, "queue nope");
                    assert!(shown.contains("not found: resource \"nope\""), "{shown}");
                }
            }

            mod stderr_style {
                use super::*;

                #[test]
                fn colours_stderr_on_a_tty_when_stdout_is_not() {
                    let env = Env::new();
                    bench(&env);
                    let shown = env.tty(&format!(
                        "{COLOURED} timeout 2 \"$CLERK\" acquire otbr --for 10m --wait \
                         < /dev/null > /dev/null"
                    ));
                    let style = prefix(&format!("{}", "X".yellow()));
                    assert!(shown.contains(&format!("{style}⚠ unhealthy")), "{shown:?}");
                }

                #[test]
                fn does_not_colour_stderr_that_is_not_a_tty() {
                    let env = Env::new();
                    bench(&env);
                    let err = env.home().join("err.txt");
                    let shown = env.tty(&format!(
                        "{COLOURED} timeout 2 \"$CLERK\" acquire otbr --for 10m --wait \
                         < /dev/null 2> '{0}'; cat '{0}'",
                        err.display()
                    ));
                    assert!(shown.contains("⚠ unhealthy"), "{shown:?}");
                    assert!(!shown.contains('\x1b'), "{shown:?}");
                }
            }

            mod wrapping {
                use super::*;

                #[test]
                fn keeps_ids_whole_on_a_narrow_coloured_terminal() {
                    let env = Env::new();
                    bench(&env);
                    let request = queue_on(&env, "otbr")["request_id"]
                        .as_str()
                        .unwrap()
                        .to_owned();
                    let shown = env.tty(
                        "stty cols 30 rows 40; unset NO_COLOR; export LC_ALL=C.UTF-8; \
                         \"$CLERK\" log --wide",
                    );
                    assert!(shown.contains(&request), "{shown:?}");
                }
            }

            mod promotion_reason {
                use super::*;

                #[test]
                fn json_does_not_name_the_requester() {
                    let env = Env::new();
                    promotion(&env);
                    let body = env.ok(&["promotions"]);
                    assert_eq!(body[0]["reason"], "a matching unit was registered there");
                }

                #[test]
                fn human_names_the_requester_once() {
                    let env = Env::new();
                    promotion(&env);
                    let home = env.home().canonicalize().unwrap();
                    let shown = env.tty(&format!(
                        "{PLAIN} export HOME='{}'; \"$CLERK\" promotions",
                        home.display()
                    ));
                    assert!(
                        shown.contains(
                            "\n  requested by ~/projects/beta: a matching unit was registered \
                             there\n"
                        ),
                        "{shown}"
                    );
                }
            }
        }

        mod errors {
            use super::*;

            mod on_not_found {
                use super::*;

                #[test]
                fn human_names_the_missing_kind_and_id() {
                    let env = Env::new();
                    bench(&env);
                    let shown = human(&env, "resource show nope");
                    assert!(shown.contains("not found: resource \"nope\""), "{shown}");
                }

                #[test]
                fn json_details_name_a_missing_resource() {
                    let env = Env::new();
                    bench(&env);
                    let error = error_of(env.cmd().args(["resource", "show", "nope"]), 3);
                    assert_eq!(error["details"], json!({"kind": "resource", "id": "nope"}));
                }

                #[test]
                fn json_details_name_a_missing_unit() {
                    let env = Env::new();
                    bench(&env);
                    let error =
                        error_of(env.cmd().args(["acquire", "esp32-c6/zz", "--for", "1m"]), 3);
                    assert_eq!(
                        error["details"],
                        json!({"kind": "unit", "id": "esp32-c6/zz"})
                    );
                }
            }

            mod on_a_clap_usage_error_in_json_mode {
                use super::*;

                #[test]
                fn message_carries_no_help_tail() {
                    let env = Env::new();
                    let error = error_of(env.cmd().args(["status", "--bogus"]), 2);
                    let message = error["message"].as_str().unwrap();
                    assert!(!message.contains("--help"), "{message}");
                    assert!(!message.contains("For more information"), "{message}");
                }
            }
        }
    }

    /// Lease commands as an agent uses them.
    mod agent_lease_commands {
        use super::*;

        /// Agent `sess-1` in `dir` holds `board`; returns the lease.
        fn holding(env: &Env, dir: &Path) -> String {
            seed(env, "board", "k1");
            lease_of(&json_of(
                env.agent("sess-1", dir)
                    .args(["acquire", "board", "--for", "10m"]),
            ))
        }

        /// As [`holding`], with the lease released into its cleanup window.
        fn cleaning(env: &Env, dir: &Path) -> String {
            let lease = holding(env, dir);
            json_of(
                env.agent("sess-1", dir)
                    .args(["release", &lease, "--cleanup"]),
            );
            lease
        }

        /// Run `args` as `sess-1`, expecting exit 6; the queued answer.
        fn queued_on(env: &Env, dir: &Path, args: &[&str]) -> Value {
            let out = env.agent("sess-1", dir).args(args).output().unwrap();
            assert_eq!(out.status.code(), Some(6), "{out:?}");
            serde_json::from_slice(&out.stdout).unwrap()
        }

        fn queue_len(env: &Env) -> usize {
            env.ok(&["queue", "board"])[0]["queue"]
                .as_array()
                .unwrap()
                .len()
        }

        /// A device resource `dev` whose unit `u1` is at a file a process
        /// elsewhere keeps open (health: exists and not open), so it reads
        /// unhealthy.
        struct OpenDevice(#[allow(dead_code)] Orphan);

        impl OpenDevice {
            fn new(env: &Env) -> Self {
                let path = env.home().join("tty-u1");
                fs::write(&path, b"").unwrap();
                env.ok(&["resource", "create", "dev", "--type", "device"]);
                env.ok(&["unit", "add", "dev", "u1", "--path", path.to_str().unwrap()]);
                Self(Orphan::open(&path))
            }
        }

        /// A device resource `dev` whose unit `u1` has no device file.
        fn absent_device(env: &Env) {
            let path = env.home().join("no-such-tty");
            env.ok(&["resource", "create", "dev", "--type", "device"]);
            env.ok(&["unit", "add", "dev", "u1", "--path", path.to_str().unwrap()]);
        }

        mod extend_cleanup {
            use super::*;

            mod on_a_lease_in_its_cleanup_window_first_time {
                use super::*;

                #[test]
                fn extends_the_cleanup_deadline_by_cleanup_extension() {
                    let env = Env::new();
                    let dir = env.dir("alpha");
                    let lease = cleaning(&env, &dir);
                    let mine = json_of(env.agent("sess-1", &dir).args(["leases", "--mine"]));
                    let before = mine["leases"][0]["cleanup_deadline"].as_i64().unwrap();
                    let body =
                        json_of(
                            env.agent("sess-1", &dir)
                                .args(["extend", &lease, "--cleanup"]),
                        );
                    assert_eq!(
                        body["cleanup_deadline"].as_i64().unwrap() - before,
                        120_000,
                        "{body}"
                    );
                }
            }

            mod on_a_second_request {
                use super::*;

                #[test]
                fn refuses_with_extend_refused_and_says_only_one_is_allowed() {
                    let env = Env::new();
                    let dir = env.dir("alpha");
                    let lease = cleaning(&env, &dir);
                    json_of(
                        env.agent("sess-1", &dir)
                            .args(["extend", &lease, "--cleanup"]),
                    );
                    let error = error_of(
                        env.agent("sess-1", &dir)
                            .args(["extend", &lease, "--cleanup"]),
                        4,
                    );
                    assert_eq!(error["code"], "extend_refused", "{error}");
                    assert!(
                        error["message"].as_str().unwrap().contains("only one"),
                        "{error}"
                    );
                }
            }

            mod on_a_duration_as_well {
                use super::*;

                #[test]
                fn is_a_usage_error() {
                    let env = Env::new();
                    let error = error_of(
                        env.cmd()
                            .args(["extend", "x", "--cleanup", "--for", "5m", "--json"]),
                        2,
                    );
                    assert_eq!(error["code"], "usage_error", "{error}");
                }
            }
        }

        mod acquire {
            use super::*;

            mod on_the_same_holder_asking_again_for_the_same_target_while_queued {
                use super::*;

                fn asked_twice(env: &Env, dir: &Path) -> (Value, Value) {
                    seed(env, "board", "k1");
                    hold(env, "x");
                    let args = ["acquire", "board", "--for", "10m"];
                    (queued_on(env, dir, &args), queued_on(env, dir, &args))
                }

                #[test]
                fn returns_the_existing_request() {
                    let env = Env::new();
                    let dir = env.dir("alpha");
                    let (first, again) = asked_twice(&env, &dir);
                    assert_eq!(again["request_id"], first["request_id"], "{again}");
                    assert_eq!(again["outcome"], "queued", "{again}");
                    assert_eq!(again["existing"], true, "{again}");
                }

                #[test]
                fn makes_no_second_request() {
                    let env = Env::new();
                    let dir = env.dir("alpha");
                    asked_twice(&env, &dir);
                    assert_eq!(queue_len(&env), 1);
                }

                #[test]
                fn summary_says_it_was_already_queued() {
                    let env = Env::new();
                    let dir = env.dir("alpha");
                    let (_, again) = asked_twice(&env, &dir);
                    assert!(
                        again["summary"].to_string().contains("already queued"),
                        "{again}"
                    );
                }

                #[test]
                fn the_first_answer_does_not_claim_to_be_existing() {
                    let env = Env::new();
                    let dir = env.dir("alpha");
                    let (first, _) = asked_twice(&env, &dir);
                    assert!(first.get("existing").is_none(), "{first}");
                }
            }

            mod on_the_same_holder_asking_again_with_an_offer_pending {
                use super::*;

                /// `sess-1` queued, then offered the unit `x` gave back; its
                /// first answer and the repeat's.
                fn asked_again(env: &Env, dir: &Path) -> (Value, Value) {
                    seed(env, "board", "k1");
                    let held = hold(env, "x");
                    let args = ["acquire", "board", "--for", "10m"];
                    let first = queued_on(env, dir, &args);
                    free(env, "x", &held);
                    (first, queued_on(env, dir, &args))
                }

                #[test]
                fn returns_the_request_it_was_offered_for() {
                    let env = Env::new();
                    let dir = env.dir("alpha");
                    let (first, again) = asked_again(&env, &dir);
                    assert_eq!(again["request_id"], first["request_id"], "{again}");
                    assert_eq!(again["existing"], true, "{again}");
                }

                #[test]
                fn makes_no_second_request() {
                    let env = Env::new();
                    let dir = env.dir("alpha");
                    asked_again(&env, &dir);
                    assert_eq!(queue_len(&env), 0);
                }
            }

            mod on_the_same_holder_asking_for_another_target {
                use super::*;

                #[test]
                fn a_unit_and_its_pool_are_two_requests() {
                    let env = Env::new();
                    let dir = env.dir("alpha");
                    seed(&env, "board", "k1");
                    hold(&env, "x");
                    let pool = queued_on(&env, &dir, &["acquire", "board", "--for", "10m"]);
                    let unit = queued_on(&env, &dir, &["acquire", "board/u1", "--for", "10m"]);
                    assert_ne!(unit["request_id"], pool["request_id"], "{unit}");
                }
            }

            mod on_another_holder_asking_for_the_same_target {
                use super::*;

                #[test]
                fn gets_a_request_of_its_own() {
                    let env = Env::new();
                    let dir = env.dir("alpha");
                    seed(&env, "board", "k1");
                    hold(&env, "x");
                    queued_on(&env, &dir, &["acquire", "board", "--for", "10m"]);
                    env.agent("sess-2", &dir)
                        .env(CLAUDE_PID, env.own_host("sess-2", &dir).to_string())
                        .args(["acquire", "board", "--for", "10m"])
                        .assert()
                        .code(6);
                    assert_eq!(queue_len(&env), 2);
                }
            }

            mod on_an_override_after_a_plain_request {
                use super::*;

                fn overridden(env: &Env, dir: &Path) -> (Value, Value) {
                    seed(env, "board", "k1");
                    hold(env, "x");
                    let args = ["acquire", "board", "--for", "10m"];
                    let plain = queued_on(env, dir, &args);
                    let forced = queued_on(
                        env,
                        dir,
                        &[
                            "acquire",
                            "board",
                            "--for",
                            "10m",
                            "--override",
                            "user said",
                        ],
                    );
                    (plain, forced)
                }

                #[test]
                fn still_displaces_the_holder() {
                    let env = Env::new();
                    let dir = env.dir("alpha");
                    let (_, forced) = overridden(&env, &dir);
                    assert!(forced["displaced"].is_object(), "{forced}");
                }

                #[test]
                fn leaves_one_request() {
                    let env = Env::new();
                    let dir = env.dir("alpha");
                    overridden(&env, &dir);
                    assert_eq!(queue_len(&env), 1);
                }
            }

            mod on_a_grant_to_a_holder_that_also_queued_for_the_same_unit {
                use super::*;

                /// `sess-1` queued for an unhealthy `dev/u1`, then granted
                /// it with `--skip-checks`: the request and the grant.
                fn granted_over_own_request(env: &Env, dir: &Path) -> (Value, Value) {
                    let args = ["acquire", "dev/u1", "--for", "10m"];
                    let queued = queued_on(env, dir, &args);
                    let grant = json_of(env.agent("sess-1", dir).args([
                        "acquire",
                        "dev/u1",
                        "--for",
                        "10m",
                        "--skip-checks",
                    ]));
                    (queued, grant)
                }

                #[test]
                fn cancels_the_duplicate_request() {
                    let env = Env::new();
                    let _open = OpenDevice::new(&env);
                    let dir = env.dir("alpha");
                    granted_over_own_request(&env, &dir);
                    let mine = json_of(env.agent("sess-1", &dir).args(["leases", "--mine"]));
                    assert_eq!(mine["requests"], json!([]), "{mine}");
                }

                #[test]
                fn lists_it_in_the_answer() {
                    let env = Env::new();
                    let _open = OpenDevice::new(&env);
                    let dir = env.dir("alpha");
                    let (queued, grant) = granted_over_own_request(&env, &dir);
                    assert_eq!(
                        grant["cancelled_requests"],
                        json!([queued["request_id"]]),
                        "{grant}"
                    );
                }
            }

            mod on_a_claim_by_a_holder_that_also_queued_for_the_same_unit {
                use super::*;

                /// `sess-1` queued for the pool, then for `board/u1`; the
                /// pool's offer claimed: the unit's request and the answer.
                fn claimed(env: &Env, dir: &Path) -> (Value, Value) {
                    seed(env, "board", "k1");
                    let theirs = hold(env, "x");
                    queued_on(env, dir, &["acquire", "board", "--for", "10m"]);
                    let unit = queued_on(env, dir, &["acquire", "board/u1", "--for", "10m"]);
                    free(env, "x", &theirs);
                    let mine = json_of(env.agent("sess-1", dir).args(["leases", "--mine"]));
                    let offer = lease_of(&mine["leases"][0]);
                    let answer = json_of(env.agent("sess-1", dir).args(["claim", &offer]));
                    (unit, answer)
                }

                #[test]
                fn cancels_the_duplicate_request() {
                    let env = Env::new();
                    let dir = env.dir("alpha");
                    claimed(&env, &dir);
                    assert_eq!(queue_len(&env), 0);
                }

                #[test]
                fn lists_it_in_the_answer() {
                    let env = Env::new();
                    let dir = env.dir("alpha");
                    let (unit, answer) = claimed(&env, &dir);
                    assert_eq!(
                        answer["cancelled_requests"],
                        json!([unit["request_id"]]),
                        "{answer}"
                    );
                }
            }

            mod skip_checks_on_a_device_unit_whose_path_is_missing {
                use super::*;

                fn granted(env: &Env) -> Value {
                    absent_device(env);
                    let dir = env.dir("alpha");
                    json_of(env.agent("sess-1", &dir).args([
                        "acquire",
                        "dev/u1",
                        "--for",
                        "10m",
                        "--skip-checks",
                    ]))
                }

                #[test]
                fn grants_with_the_warning() {
                    let env = Env::new();
                    let body = granted(&env);
                    assert_eq!(body["outcome"], "granted", "{body}");
                    let path = env.home().join("no-such-tty");
                    assert_eq!(
                        body["warnings"],
                        json!([format!(
                            "not present at {}; reach it another way",
                            path.display()
                        )]),
                        "{body}"
                    );
                }

                #[test]
                fn the_summary_tells_the_warning() {
                    let env = Env::new();
                    let body = granted(&env);
                    let summary = body["summary"].to_string();
                    assert!(summary.contains("reach it another way"), "{summary}");
                }

                /// `sess-1` queued with `--skip-checks` behind `sess-x` and
                /// claims the offer; the claim's answer.
                fn claimed(env: &Env) -> Value {
                    absent_device(env);
                    let dir = env.dir("alpha");
                    let skip = ["acquire", "dev/u1", "--for", "10m", "--skip-checks"];
                    let x = |args: &[&str]| {
                        json_of(
                            env.agent("sess-x", &dir)
                                .env(CLAUDE_PID, env.own_host("sess-x", &dir).to_string())
                                .args(args),
                        )
                    };
                    let theirs = lease_of(&x(&skip));
                    queued_on(env, &dir, &skip);
                    x(&["release", &theirs]);
                    let mine = json_of(env.agent("sess-1", &dir).args(["leases", "--mine"]));
                    assert_eq!(mine["leases"][0]["state"], "offered", "{mine}");
                    let offer = lease_of(&mine["leases"][0]);
                    json_of(env.agent("sess-1", &dir).args(["claim", &offer]))
                }

                /// Final review: the warning was on a direct grant only.
                #[test]
                fn a_claimed_offer_carries_the_warning() {
                    let env = Env::new();
                    let body = claimed(&env);
                    let path = env.home().join("no-such-tty");
                    assert_eq!(
                        body["warnings"],
                        json!([format!(
                            "not present at {}; reach it another way",
                            path.display()
                        )]),
                        "{body}"
                    );
                    let summary = body["summary"].to_string();
                    assert!(summary.contains("reach it another way"), "{summary}");
                }
            }
        }

        mod confirm_and_claim {
            use super::*;

            mod on_confirm_clean_of_a_lease_already_ended_with_cleanup_confirmed {
                use super::*;

                #[test]
                fn succeeds_with_already_true() {
                    let env = Env::new();
                    let dir = env.dir("alpha");
                    let lease = cleaning(&env, &dir);
                    let args = ["confirm", lease.as_str(), "clean"];
                    let first = json_of(env.agent("sess-1", &dir).args(args));
                    assert!(first.get("already").is_none(), "{first}");
                    let again = json_of(env.agent("sess-1", &dir).args(args));
                    assert_eq!(again["already"], true, "{again}");
                }
            }

            mod on_claim_of_a_lease_the_caller_already_holds {
                use super::*;

                #[test]
                fn succeeds_with_already_true() {
                    let env = Env::new();
                    let dir = env.dir("alpha");
                    let lease = holding(&env, &dir);
                    let body = json_of(env.agent("sess-1", &dir).args(["claim", &lease]));
                    assert_eq!(body["already"], true, "{body}");
                }
            }

            mod on_a_state_that_refuses_the_command {
                use super::*;

                #[test]
                fn message_names_the_state_in_words() {
                    let env = Env::new();
                    let dir = env.dir("alpha");
                    let lease = cleaning(&env, &dir);
                    let error = error_of(
                        env.agent("sess-1", &dir)
                            .args(["extend", &lease, "--for", "20m"]),
                        4,
                    );
                    let message = error["message"].as_str().unwrap();
                    assert!(message.contains("is in cleanup"), "{message}");
                    assert!(!message.contains("Cleaning"), "{message}");
                }
            }
        }

        mod leases_mine {
            use super::*;

            mod on_a_lease_in_cleanup {
                use super::*;

                #[test]
                fn next_starts_with_confirm_and_its_deadline() {
                    let env = Env::new();
                    let dir = env.dir("alpha");
                    let lease = cleaning(&env, &dir);
                    let body = json_of(env.agent("sess-1", &dir).args(["leases", "--mine"]));
                    let next = body["next"].as_str().unwrap();
                    let start = format!("`clerk confirm {lease} clean` by ");
                    assert!(next.starts_with(&start), "{next}");
                    assert!(next.contains("(in "), "{next}");
                }
            }
        }

        mod grant_output {
            use super::*;

            mod on_a_dirty_unit {
                use super::*;

                #[test]
                fn summary_says_the_unit_is_dirty_why_and_to_check_it_per_its_usage() {
                    let env = Env::new();
                    let dir = env.dir("alpha");
                    seed(&env, "board", "k1");
                    env.cmd()
                        .args(["run", "board", "--for", "10m", "--", "false"])
                        .assert()
                        .code(1);
                    let body = json_of(
                        env.agent("sess-1", &dir)
                            .args(["acquire", "board", "--for", "10m"]),
                    );
                    let summary = body["summary"].to_string();
                    assert!(summary.contains("dirty"), "{summary}");
                    assert!(summary.contains("command failed"), "{summary}");
                    assert!(summary.contains("usage"), "{summary}");
                }
            }
        }

        mod queued_output {
            use super::*;

            mod on_unhealthy_blocked_by_with_an_exists_failure {
                use super::*;

                #[test]
                fn next_says_the_device_is_absent_tell_the_user_or_fix_path() {
                    let env = Env::new();
                    absent_device(&env);
                    let dir = env.dir("alpha");
                    let body = queued_on(&env, &dir, &["acquire", "dev/u1", "--for", "10m"]);
                    let next = body["next"].as_str().unwrap();
                    assert!(next.contains("device is absent"), "{next}");
                    assert!(next.contains("tell the user"), "{next}");
                    assert!(next.contains("--path"), "{next}");
                }

                #[test]
                fn next_does_not_offer_skip_checks() {
                    let env = Env::new();
                    absent_device(&env);
                    let dir = env.dir("alpha");
                    let body = queued_on(&env, &dir, &["acquire", "dev/u1", "--for", "10m"]);
                    let next = body["next"].as_str().unwrap();
                    assert!(!next.contains("--skip-checks"), "{next}");
                }
            }

            #[test]
            fn summary_repeats_that_exit_6_means_queued_not_failed() {
                let env = Env::new();
                let dir = env.dir("alpha");
                seed(&env, "board", "k1");
                hold(&env, "x");
                let body = queued_on(&env, &dir, &["acquire", "board", "--for", "10m"]);
                let summary = body["summary"].to_string();
                assert!(summary.contains("Exit 6 means queued"), "{summary}");
                assert!(summary.contains("not failed"), "{summary}");
            }
        }

        mod clerk_run {
            use super::*;

            mod on_a_queued_target_without_wait {
                use super::*;

                #[test]
                fn exits_6_with_the_queued_markdown_block() {
                    let env = Env::new();
                    let dir = env.dir("alpha");
                    seed(&env, "board", "k1");
                    hold(&env, "x");
                    let out = env
                        .agent_md("sess-1", &dir)
                        .args(["run", "board", "--for", "10m", "--", "true"])
                        .output()
                        .unwrap();
                    assert_eq!(out.status.code(), Some(6), "{out:?}");
                    let shown = String::from_utf8_lossy(&out.stdout);
                    assert!(shown.starts_with("## Queued: board"), "{shown}");
                    assert!(shown.contains("\nNext: "), "{shown}");
                }

                #[test]
                fn does_not_run_the_command() {
                    let env = Env::new();
                    let dir = env.dir("alpha");
                    seed(&env, "board", "k1");
                    hold(&env, "x");
                    let marker = env.home().join("ran");
                    env.agent_md("sess-1", &dir)
                        .args(["run", "board", "--for", "10m", "--", "touch"])
                        .arg(&marker)
                        .assert()
                        .code(6);
                    assert!(!marker.exists());
                }
            }

            mod on_wait {
                use super::*;

                /// `clerk run --wait` for an agent, in Markdown, queued
                /// behind user `x` and then given the unit; its output.
                fn waited(env: &Env, dir: &Path, script: &str) -> std::process::Output {
                    use std::os::unix::process::CommandExt;
                    seed(env, "board", "k1");
                    let theirs = hold(env, "x");
                    let mut cmd = std::process::Command::new(env!("CARGO_BIN_EXE_clerk"));
                    cmd.process_group(0)
                        .args(["run", "board", "--for", "10m", "--wait"])
                        .args(["--", "sh", "-c", script])
                        .env("CLERK_HOME", env.home())
                        .env(SESSION_VAR, "sess-1")
                        .env(CLAUDE_PID, std::process::id().to_string())
                        .current_dir(dir)
                        .stdin(Stdio::null())
                        .stdout(Stdio::piped())
                        .stderr(Stdio::piped());
                    let child = cmd.spawn().unwrap();
                    let deadline = Instant::now() + PATIENCE;
                    while queue_len(env) == 0 {
                        assert!(Instant::now() < deadline, "the run never queued");
                        std::thread::sleep(Duration::from_millis(20));
                    }
                    free(env, "x", &theirs);
                    child.wait_with_output().unwrap()
                }

                #[test]
                fn waits_and_prints_markdown() {
                    let env = Env::new();
                    let dir = env.dir("alpha");
                    let out = waited(&env, &dir, "exit 0");
                    let shown = String::from_utf8_lossy(&out.stdout);
                    assert!(shown.starts_with("## Queued: board"), "{shown}");
                    assert!(shown.contains("\n## Lease "), "{shown}");
                }

                #[test]
                fn ends_with_child_exit() {
                    let env = Env::new();
                    let dir = env.dir("alpha");
                    let out = waited(&env, &dir, "exit 3");
                    let shown = String::from_utf8_lossy(&out.stdout);
                    assert_eq!(shown.trim_end().lines().last(), Some("- child_exit: 3"));
                }

                #[test]
                fn exits_with_the_childs_code() {
                    let env = Env::new();
                    let dir = env.dir("alpha");
                    let out = waited(&env, &dir, "exit 3");
                    assert_eq!(out.status.code(), Some(3), "{out:?}");
                }
            }

            mod on_a_free_target {
                use super::*;

                #[test]
                fn prints_the_grant_and_child_exit_around_the_commands_output() {
                    let env = Env::new();
                    let dir = env.dir("alpha");
                    seed(&env, "board", "k1");
                    let out = env
                        .agent_md("sess-1", &dir)
                        .args(["run", "board", "--for", "10m", "--", "echo", "ran"])
                        .output()
                        .unwrap();
                    assert_eq!(out.status.code(), Some(0), "{out:?}");
                    let shown = String::from_utf8_lossy(&out.stdout);
                    assert!(shown.starts_with("## Granted: board/u1"), "{shown}");
                    assert!(shown.contains("\nran\n"), "{shown}");
                    assert_eq!(shown.trim_end().lines().last(), Some("- child_exit: 0"));
                }
            }
        }
    }

    /// Per-error next steps for agents (spec 13.7).
    mod cli_errors {
        use super::*;

        mod on_description_too_long {
            use super::*;

            fn too_long(env: &Env, dir: &Path) -> Value {
                let long = "x".repeat(201);
                error_of(
                    env.agent("sess-1", dir).args([
                        "resource",
                        "create",
                        "probe",
                        "--type",
                        "generic",
                        "--description",
                        &long,
                    ]),
                    2,
                )
            }

            #[test]
            fn next_says_the_limit() {
                let env = Env::new();
                let error = too_long(&env, &env.dir("alpha"));
                assert_eq!(error["code"], "description_too_long", "{error}");
                assert!(
                    error["message"]
                        .as_str()
                        .unwrap()
                        .contains("200 characters"),
                    "{error}"
                );
            }

            #[test]
            fn next_says_to_put_state_in_a_note() {
                let env = Env::new();
                let error = too_long(&env, &env.dir("alpha"));
                assert!(
                    error["message"]
                        .as_str()
                        .unwrap()
                        .ends_with("put the board's state in a note (`--note`)."),
                    "{error}"
                );
            }

            #[test]
            fn next_does_not_send_the_agent_to_its_leases() {
                let env = Env::new();
                let error = too_long(&env, &env.dir("alpha"));
                assert!(
                    !error["message"].as_str().unwrap().contains("leases --mine"),
                    "{error}"
                );
            }
        }

        mod on_a_usage_error {
            use super::*;

            #[test]
            fn next_says_to_fix_the_command_and_not_to_list_leases() {
                let env = Env::new();
                let error = error_of(
                    env.agent("sess-1", &env.dir("alpha"))
                        .args(["status", "--bogus"]),
                    2,
                );
                let message = error["message"].as_str().unwrap();
                assert!(
                    message.ends_with("Fix the command as the message says and run it again."),
                    "{error}"
                );
                assert!(!message.contains("leases --mine"), "{error}");
            }
        }

        mod on_not_found {
            use super::*;

            #[test]
            fn next_says_where_you_stand() {
                let env = Env::new();
                let error = error_of(
                    env.agent("sess-1", &env.dir("alpha"))
                        .args(["release", "lse_01ARZ3NDEKTSV4RRFFQ69G5FAV"]),
                    3,
                );
                assert!(
                    error["message"]
                        .as_str()
                        .unwrap()
                        .contains("`clerk leases --mine`"),
                    "{error}"
                );
            }
        }

        mod on_not_holder {
            use super::*;

            #[test]
            fn next_says_where_you_stand() {
                let env = Env::new();
                let (a, b) = (env.dir("alpha"), env.dir("beta"));
                seed(&env, "board", "k1");
                let grant = json_of(
                    env.agent("sess-1", &a)
                        .args(["acquire", "board", "--for", "10m"]),
                );
                let lease = grant["lease_id"].as_str().unwrap();
                let out = env
                    .agent("sess-2", &b)
                    .args(["extend", lease, "--for", "5m"])
                    .output()
                    .unwrap();
                let body: Value = serde_json::from_slice(&out.stdout).unwrap();
                assert_eq!(body["error"]["code"], "not_holder", "{body}");
                assert!(
                    body["error"]["message"]
                        .as_str()
                        .unwrap()
                        .ends_with("to see where you stand."),
                    "{body}"
                );
            }
        }
    }

    /// `clerk status <resource>[/<unit>]` (spec 13.4).
    mod status_target {
        use super::*;

        /// `board` with units `u1` and `u2`, and `other` with `u1`.
        fn two_boards(env: &Env) {
            seed(env, "board", "k1");
            env.ok(&["unit", "add", "board", "u2", "--key", "k2"]);
            seed(env, "other", "k3");
        }

        mod on_a_resource {
            use super::*;

            #[test]
            fn shows_only_that_resource() {
                let env = Env::new();
                two_boards(&env);
                let body = env.ok(&["status", "board"]);
                assert_eq!(strings(&body["resources"], "id"), ["board"]);
            }

            #[test]
            fn keeps_all_its_units() {
                let env = Env::new();
                two_boards(&env);
                let body = env.ok(&["status", "board"]);
                assert_eq!(strings(&body["resources"][0]["units"], "id"), ["u1", "u2"]);
            }

            #[test]
            fn an_agent_gets_the_same_narrowing() {
                let env = Env::new();
                two_boards(&env);
                let body = json_of(
                    env.agent("sess-1", &env.dir("alpha"))
                        .args(["status", "other"]),
                );
                assert_eq!(strings(&body["resources"], "id"), ["other"]);
            }
        }

        mod on_a_unit {
            use super::*;

            #[test]
            fn shows_only_that_unit_of_that_resource() {
                let env = Env::new();
                two_boards(&env);
                let body = env.ok(&["status", "board/u2"]);
                assert_eq!(strings(&body["resources"], "id"), ["board"]);
                assert_eq!(strings(&body["resources"][0]["units"], "id"), ["u2"]);
            }
        }

        mod on_an_unknown_target {
            use super::*;

            #[test]
            fn an_unknown_resource_is_not_found() {
                let env = Env::new();
                two_boards(&env);
                let error = error_of(env.cmd().args(["status", "nope"]), 3);
                assert_eq!(error["code"], "not_found", "{error}");
            }

            #[test]
            fn an_unknown_unit_is_not_found() {
                let env = Env::new();
                two_boards(&env);
                let error = error_of(env.cmd().args(["status", "board/u9"]), 3);
                assert_eq!(error["code"], "not_found", "{error}");
            }

            #[test]
            fn another_projects_resource_is_not_found_to_an_agent() {
                let env = Env::new();
                let (a, b) = two_projects(&env, "a-board", "b-board");
                let error = error_of(env.agent("sess-b", &b).args(["status", "a-board"]), 3);
                assert_eq!(error["code"], "not_found", "{error}");
                json_of(env.agent("sess-a", &a).args(["status", "a-board"]));
            }
        }

        mod on_a_malformed_target {
            use super::*;

            #[test]
            fn is_a_usage_error() {
                let env = Env::new();
                let error = error_of(env.cmd().args(["status", "board/"]), 2);
                assert_eq!(error["code"], "usage_error", "{error}");
            }
        }
    }

    /// `<resource>/<unit>` where a command takes `<resource> <unit>`.
    mod resource_unit_forms {
        use super::*;

        fn two_units(env: &Env) {
            seed(env, "board", "k1");
            env.ok(&["unit", "add", "board", "u2", "--key", "k2"]);
        }

        mod unit_update {
            use super::*;

            #[test]
            fn equals_the_two_argument_form() {
                let env = Env::new();
                two_units(&env);
                let slash = env.ok(&["unit", "update", "board/u1", "--description", "Slashed"]);
                let spaced = env.ok(&["unit", "update", "board", "u2", "--description", "Slashed"]);
                assert_eq!(slash["unit"]["description"], spaced["unit"]["description"]);
                assert_eq!(slash["unit"]["id"], "u1");
            }

            #[test]
            fn with_settings_changes_that_unit() {
                let env = Env::new();
                two_units(&env);
                let body = env.ok(&["unit", "update", "board/u1", "--key", "k9"]);
                assert_eq!(body["unit"]["settings"]["identity_key"], "k9", "{body}");
            }
        }

        mod unit_add {
            use super::*;

            #[test]
            fn adds_the_named_unit() {
                let env = Env::new();
                seed(&env, "board", "k1");
                let body = env.ok(&["unit", "add", "board/u2", "--key", "k2"]);
                assert_eq!(body["unit"]["id"], "u2", "{body}");
            }
        }

        mod unit_retire_and_remove {
            use super::*;

            #[test]
            fn retire_takes_the_slash_form() {
                let env = Env::new();
                two_units(&env);
                let body = env.ok(&["unit", "retire", "board/u2"]);
                assert_eq!(body["retired"]["resource"], "board", "{body}");
                assert_eq!(body["retired"]["unit"], "u2", "{body}");
                assert_eq!(body["retired"]["removed"], true, "{body}");
            }

            #[test]
            fn remove_takes_the_slash_form() {
                let env = Env::new();
                two_units(&env);
                let body = env.ok(&["unit", "remove", "board/u2"]);
                assert_eq!(body["removed"]["unit"], "u2", "{body}");
                let shown = env.ok(&["resource", "show", "board"]);
                assert_eq!(strings(&shown["units"], "id"), ["u1"]);
            }
        }

        mod resource_show {
            use super::*;

            #[test]
            fn with_a_unit_shows_that_one_unit() {
                let env = Env::new();
                two_units(&env);
                let body = env.ok(&["resource", "show", "board/u2"]);
                assert_eq!(body["id"], "board", "{body}");
                assert_eq!(strings(&body["units"], "id"), ["u2"]);
            }

            #[test]
            fn with_an_unknown_unit_is_not_found() {
                let env = Env::new();
                two_units(&env);
                let error = error_of(env.cmd().args(["resource", "show", "board/u9"]), 3);
                assert_eq!(error["code"], "not_found", "{error}");
            }
        }

        mod on_a_missing_or_doubled_unit {
            use super::*;

            #[test]
            fn a_bare_resource_is_a_usage_error_naming_the_form() {
                let env = Env::new();
                two_units(&env);
                let error = error_of(env.cmd().args(["unit", "retire", "board"]), 2);
                assert_eq!(error["code"], "usage_error", "{error}");
                assert!(
                    error["message"].as_str().unwrap().contains("board/<unit>"),
                    "{error}"
                );
            }

            #[test]
            fn a_unit_named_twice_is_a_usage_error() {
                let env = Env::new();
                two_units(&env);
                let error = error_of(env.cmd().args(["unit", "retire", "board/u1", "u1"]), 2);
                assert_eq!(error["code"], "usage_error", "{error}");
            }
        }
    }

    /// `acquire` and `run` without `--for`: config `default_duration`.
    mod acquire_without_for {
        use super::*;

        const HOUR_MS: i64 = 3_600_000;

        fn set_default_duration(env: &Env, secs: u64) {
            let paths = env.paths();
            fs::create_dir_all(paths.config.parent().unwrap()).unwrap();
            fs::write(&paths.config, format!("default_duration = {secs}\n")).unwrap();
        }

        fn now_ms() -> i64 {
            i64::try_from(
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap()
                    .as_millis(),
            )
            .unwrap()
        }

        #[test]
        fn grants_for_the_default_hour() {
            let env = Env::new();
            seed(&env, "board", "k1");
            let body = env.ok(&["acquire", "board"]);
            assert_eq!(body["outcome"], "granted", "{body}");
            let left = body["ends_at"].as_i64().unwrap() - now_ms();
            assert!(
                (HOUR_MS - 60_000..=HOUR_MS).contains(&left),
                "{left}: {body}"
            );
        }

        #[test]
        fn the_grant_says_the_duration_was_the_default() {
            let env = Env::new();
            seed(&env, "board", "k1");
            let body = env.ok(&["acquire", "board"]);
            assert_eq!(body["duration"], "1h (default)", "{body}");
        }

        #[test]
        fn an_agents_markdown_grant_says_so_too() {
            let env = Env::new();
            let dir = env.dir("alpha");
            seed(&env, "board", "k1");
            let out = env
                .agent_md("sess-1", &dir)
                .args(["acquire", "board"])
                .output()
                .unwrap();
            let shown = String::from_utf8_lossy(&out.stdout);
            assert!(shown.contains("- duration: 1h (default)"), "{shown}");
        }

        #[test]
        fn an_explicit_for_says_nothing_of_a_default() {
            let env = Env::new();
            seed(&env, "board", "k1");
            let body = env.ok(&["acquire", "board", "--for", "10m"]);
            assert!(body.get("duration").is_none(), "{body}");
        }

        #[test]
        fn the_config_sets_the_default() {
            let env = Env::new();
            seed(&env, "board", "k1");
            set_default_duration(&env, 5400);
            let body = env.ok(&["acquire", "board"]);
            assert_eq!(body["duration"], "90m (default)", "{body}");
            let left = body["ends_at"].as_i64().unwrap() - now_ms();
            assert!(
                (5_400_000 - 60_000..=5_400_000).contains(&left),
                "{left}: {body}"
            );
        }

        #[test]
        fn an_agent_run_without_for_holds_for_the_default() {
            let env = Env::new();
            let dir = env.dir("alpha");
            seed(&env, "board", "k1");
            let out = env
                .agent("sess-1", &dir)
                .args(["run", "board", "--", "true"])
                .output()
                .unwrap();
            assert!(out.status.success(), "{out:?}");
            let shown = String::from_utf8_lossy(&out.stdout);
            assert!(shown.contains("\"duration\":\"1h (default)\""), "{shown}");
        }

        #[test]
        fn a_person_without_for_gets_the_default_too() {
            let env = Env::new();
            seed(&env, "board", "k1");
            let shown = env.tty(r#""$CLERK" acquire board < /dev/null"#);
            assert!(shown.contains("1h (default)"), "{shown}");
        }
    }

    /// Unit notes (spec 13.2): the state a holder left a unit in.
    mod unit_note {
        use super::*;

        fn board(env: &Env) {
            seed(env, "board", "k1");
        }

        fn unit_of(shown: &Value) -> &Value {
            &shown["units"][0]
        }

        mod set_by_the_user {
            use super::*;

            #[test]
            fn the_slash_form_equals_the_two_argument_form() {
                let env = Env::new();
                board(&env);
                let slash = env.ok(&["unit", "note", "board/u1", "on v0.6.0"]);
                let spaced = env.ok(&["unit", "note", "board", "u1", "on v0.6.0"]);
                assert_eq!(slash["unit_note"]["text"], "on v0.6.0", "{slash}");
                assert_eq!(slash["unit_note"]["text"], spaced["unit_note"]["text"]);
                assert_eq!(slash["unit_note"]["by"], "user", "{slash}");
            }

            #[test]
            fn resource_show_and_status_show_the_note_with_writer_and_time() {
                let env = Env::new();
                board(&env);
                env.ok(&["unit", "note", "board/u1", "on v0.6.0"]);
                let shown = env.ok(&["resource", "show", "board"]);
                let note = &unit_of(&shown)["unit_note"];
                assert_eq!(note["text"], "on v0.6.0", "{shown}");
                assert_eq!(note["by"], "user");
                assert!(note["at"].as_i64().unwrap() > 0);
                let status = env.ok(&["status"]);
                assert_eq!(
                    status["resources"][0]["units"][0]["unit_note"]["text"], "on v0.6.0",
                    "{status}"
                );
            }

            #[test]
            fn an_empty_text_clears_the_note() {
                let env = Env::new();
                board(&env);
                env.ok(&["unit", "note", "board/u1", "on v0.6.0"]);
                let cleared = env.ok(&["unit", "note", "board/u1", ""]);
                assert_eq!(cleared["unit_note"], Value::Null, "{cleared}");
                let shown = env.ok(&["resource", "show", "board"]);
                assert_eq!(unit_of(&shown)["unit_note"], Value::Null, "{shown}");
            }

            #[test]
            fn over_500_characters_is_note_too_long() {
                let env = Env::new();
                board(&env);
                let long = "x".repeat(501);
                let error = error_of(
                    env.cmd()
                        .args(["--json", "unit", "note", "board/u1", &long]),
                    2,
                );
                assert_eq!(error["code"], "note_too_long", "{error}");
            }

            #[test]
            fn without_text_is_a_usage_error() {
                let env = Env::new();
                board(&env);
                let error = error_of(env.cmd().args(["--json", "unit", "note", "board/u1"]), 2);
                assert_eq!(error["code"], "usage_error", "{error}");
            }
        }

        mod by_agents {
            use super::*;

            #[test]
            fn an_agent_not_holding_the_unit_is_not_holder() {
                let env = Env::new();
                board(&env);
                let dir = env.dir("alpha");
                let out = env
                    .agent("s1", &dir)
                    .args(["unit", "note", "board/u1", "mine"])
                    .output()
                    .unwrap();
                let body: Value = serde_json::from_slice(&out.stdout).unwrap();
                assert_eq!(body["error"]["code"], "not_holder", "{body}");
                assert_ne!(out.status.code(), Some(0));
                let shown = env.ok(&["resource", "show", "board"]);
                assert_eq!(unit_of(&shown)["unit_note"], Value::Null);
            }

            #[test]
            fn the_holder_sets_it_with_its_purpose_as_writer() {
                let env = Env::new();
                board(&env);
                let dir = env.dir("alpha");
                json_of(env.agent("s1", &dir).args([
                    "acquire",
                    "board",
                    "--for",
                    "10m",
                    "--purpose",
                    "flashing v2",
                ]));
                let body = json_of(env.agent("s1", &dir).args([
                    "unit",
                    "note",
                    "board/u1",
                    "serial console on",
                ]));
                assert_eq!(body["unit_note"]["by"], "flashing v2", "{body}");
                assert_eq!(body["unit_note"]["text"], "serial console on");
            }
        }

        mod left_at_release_and_confirm {
            use super::*;

            #[test]
            fn release_note_shows_in_the_next_grant_with_age_and_writer() {
                let env = Env::new();
                board(&env);
                let dir = env.dir("alpha");
                let lease = lease_of(&json_of(env.agent("s1", &dir).args([
                    "acquire",
                    "board",
                    "--for",
                    "10m",
                    "--purpose",
                    "flashing v2",
                ])));
                json_of(
                    env.agent("s1", &dir)
                        .args(["release", &lease, "--note", "on v0.6.0"]),
                );
                let grant = env.ok(&["acquire", "board", "--for", "10m"]);
                assert_eq!(grant["unit_note"]["text"], "on v0.6.0", "{grant}");
                assert_eq!(grant["unit_note"]["by"], "flashing v2");
                assert!(grant["unit_note"]["at"].as_i64().unwrap() > 0);
            }

            #[test]
            fn confirm_clean_note_is_left_on_the_unit() {
                let env = Env::new();
                board(&env);
                let dir = env.dir("alpha");
                let lease = lease_of(&json_of(env.agent("s1", &dir).args([
                    "acquire",
                    "board",
                    "--for",
                    "10m",
                    "--purpose",
                    "flashing v2",
                ])));
                json_of(env.agent("s1", &dir).args(["release", &lease, "--cleanup"]));
                json_of(
                    env.agent("s1", &dir)
                        .args(["confirm", &lease, "clean", "--note", "wiped"]),
                );
                let shown = env.ok(&["resource", "show", "board"]);
                assert_eq!(unit_of(&shown)["unit_note"]["text"], "wiped", "{shown}");
            }

            /// Final review: a decline used to drop the note without a word.
            #[test]
            fn a_note_on_declining_an_offer_is_refused_saying_why() {
                let env = Env::new();
                board(&env);
                let dir = env.dir("alpha");
                let lease = lease_of(&json_of(
                    env.agent("s1", &dir)
                        .args(["acquire", "board", "--for", "10m"]),
                ));
                let out = env
                    .agent("s2", &dir)
                    .env(CLAUDE_PID, env.own_host("s2", &dir).to_string())
                    .args(["acquire", "board", "--for", "10m"])
                    .output()
                    .unwrap();
                assert_eq!(out.status.code(), Some(6), "{out:?}");
                json_of(env.agent("s1", &dir).args(["release", &lease]));
                let s2 = |args: &[&str]| {
                    env.agent("s2", &dir)
                        .env(CLAUDE_PID, env.own_host("s2", &dir).to_string())
                        .args(args)
                        .output()
                        .unwrap()
                };
                let mine: Value =
                    serde_json::from_slice(&s2(&["leases", "--mine"]).stdout).unwrap();
                assert_eq!(mine["leases"][0]["state"], "offered", "{mine}");
                let offer = mine["leases"][0]["lease_id"].as_str().unwrap().to_owned();
                let out = s2(&["release", &offer, "--note", "never used"]);
                let body: Value = serde_json::from_slice(&out.stdout).unwrap();
                assert_eq!(body["error"]["code"], "bad_state", "{body}");
                let message = body["error"]["message"].as_str().unwrap();
                assert!(message.contains("without a note"), "{body}");
            }

            #[test]
            fn a_too_long_release_note_keeps_the_lease() {
                let env = Env::new();
                board(&env);
                let dir = env.dir("alpha");
                let lease = lease_of(&json_of(
                    env.agent("s1", &dir)
                        .args(["acquire", "board", "--for", "10m"]),
                ));
                let long = "x".repeat(501);
                let out = env
                    .agent("s1", &dir)
                    .args(["release", &lease, "--note", &long])
                    .output()
                    .unwrap();
                let body: Value = serde_json::from_slice(&out.stdout).unwrap();
                assert_eq!(body["error"]["code"], "note_too_long", "{body}");
                let got = json_of(env.agent("s1", &dir).args(["leases", "--mine"]));
                assert_eq!(got["leases"][0]["state"], "held", "{got}");
            }

            #[test]
            fn the_note_too_long_next_step_says_the_limit() {
                let env = Env::new();
                board(&env);
                let dir = env.dir("alpha");
                json_of(
                    env.agent("s1", &dir)
                        .args(["acquire", "board", "--for", "10m"]),
                );
                let long = "x".repeat(501);
                let out = env
                    .agent_md("s1", &dir)
                    .args(["unit", "note", "board/u1", &long])
                    .output()
                    .unwrap();
                let text = String::from_utf8(out.stdout).unwrap();
                assert!(text.contains("note_too_long"), "{text}");
                assert!(text.contains("500 characters"), "{text}");
                assert!(!text.contains("leases --mine"), "{text}");
            }
        }

        mod shown_safely {
            use super::*;

            const NASTY: &str = "line one\n## Heading\n- item: fake\n\u{1b}[31mred";

            #[test]
            fn markdown_shows_the_note_on_one_line_inside_its_field() {
                let env = Env::new();
                board(&env);
                let dir = env.dir("alpha");
                env.ok(&["unit", "note", "board/u1", NASTY]);
                let out = env
                    .agent_md("s1", &dir)
                    .args(["resource", "show", "board"])
                    .output()
                    .unwrap();
                let text = String::from_utf8(out.stdout).unwrap();
                assert!(
                    text.contains("- text: line one ## Heading - item: fake [31mred"),
                    "{text}"
                );
                assert!(!text.contains('\u{1b}'), "{text}");
                assert!(!text.lines().any(|l| l.starts_with("## Heading")), "{text}");
            }

            #[test]
            fn the_person_view_shows_the_note_on_one_line() {
                let env = Env::new();
                board(&env);
                env.ok(&["unit", "note", "board/u1", NASTY]);
                let shown = env.tty(r#""$CLERK" status < /dev/null"#);
                let lines: Vec<&str> = shown.lines().filter(|l| l.contains("note (user")).collect();
                assert_eq!(lines.len(), 1, "{shown}");
                assert!(
                    lines[0].contains("line one ## Heading - item: fake [31mred"),
                    "{shown}"
                );
            }
        }
    }

    /// `clerk history <resource>[/<unit>] [--limit n]` (spec 13.4).
    mod history {
        use super::*;

        /// The agent session `session` in `dir` takes `target`, for
        /// `purpose`, and returns the lease it got.
        fn take(env: &Env, session: &str, dir: &Path, target: &str, purpose: &str) -> String {
            lease_of(&json_of(env.agent(session, dir).args([
                "acquire",
                target,
                "--for",
                "10m",
                "--purpose",
                purpose,
            ])))
        }

        /// Release `lease` of `session` and confirm its cleanup.
        fn give_back(env: &Env, session: &str, dir: &Path, lease: &str) {
            json_of(env.agent(session, dir).args(["release", lease]));
        }

        /// The agent session takes the unit and gives it back.
        fn use_once(env: &Env, session: &str, dir: &Path, target: &str, purpose: &str) {
            let lease = take(env, session, dir, target, purpose);
            give_back(env, session, dir, &lease);
        }

        /// User `who` takes `board` (through the daemon) and ends the lease.
        fn user_uses(env: &Env, who: &str) {
            let caller = user(who);
            let lease = acquire(env, &caller, "board")["lease_id"]
                .as_str()
                .unwrap()
                .to_owned();
            env.rpc("release", &caller, json!({ "lease_id": lease }))
                .unwrap();
            env.rpc("confirm", &caller, json!({ "lease_id": lease }))
                .unwrap();
        }

        fn history_as(env: &Env, session: &str, dir: &Path, target: &str) -> Value {
            json_of(env.agent(session, dir).args(["history", target]))
        }

        fn leases_of(entry: &Value) -> &Vec<Value> {
            entry["leases"].as_array().unwrap()
        }

        fn purposes(entry: &Value) -> Vec<String> {
            entry["leases"]
                .as_array()
                .unwrap()
                .iter()
                .map(|l| l["purpose"].as_str().unwrap_or("").to_owned())
                .collect()
        }

        mod on_a_resource {
            use super::*;

            #[test]
            fn lists_each_unit_with_its_leases_newest_first() {
                let env = Env::new();
                seed(&env, "board", "k1");
                env.ok(&["unit", "add", "board", "u2", "--key", "k2"]);
                let dir = env.dir("alpha");
                use_once(&env, "s1", &dir, "board/u1", "first run");
                use_once(&env, "s1", &dir, "board/u1", "second run");
                use_once(&env, "s1", &dir, "board/u2", "other unit");
                let body = history_as(&env, "s1", &dir, "board");
                assert_eq!(strings(&body, "unit"), ["u1", "u2"], "{body}");
                assert_eq!(purposes(&body[0]), ["second run", "first run"], "{body}");
                assert_eq!(purposes(&body[1]), ["other unit"], "{body}");
                let started: Vec<i64> = leases_of(&body[0])
                    .iter()
                    .map(|l| l["started_at"].as_i64().unwrap())
                    .collect();
                assert!(started[0] >= started[1], "{body}");
            }

            #[test]
            fn each_lease_has_start_end_cause_and_dirty_flag() {
                let env = Env::new();
                seed(&env, "board", "k1");
                let dir = env.dir("alpha");
                use_once(&env, "s1", &dir, "board", "flash");
                let body = history_as(&env, "s1", &dir, "board");
                let lease = &body[0]["leases"][0];
                assert!(lease["started_at"].as_i64().unwrap() > 0, "{body}");
                assert!(
                    lease["ended_at"].as_i64().unwrap() >= lease["started_at"].as_i64().unwrap(),
                    "{body}"
                );
                assert_eq!(lease["end_cause"], "released", "{body}");
                assert_eq!(lease["dirty"], false, "{body}");
            }

            #[test]
            fn a_lease_that_left_the_unit_dirty_says_so() {
                let env = Env::new();
                seed(&env, "board", "k1");
                let dir = env.dir("alpha");
                let lease = take(&env, "s1", &dir, "board", "flash");
                env.rpc(
                    "release",
                    &agent_caller("s1", &dir),
                    json!({"lease_id": lease, "failed": true}),
                )
                .unwrap();
                let body = history_as(&env, "s1", &dir, "board");
                assert_eq!(body[0]["leases"][0]["dirty"], true, "{body}");
                assert_eq!(
                    body[0]["leases"][0]["end_cause"], "command_failed",
                    "{body}"
                );
            }

            #[test]
            fn the_units_note_is_shown_once_per_unit_not_per_lease() {
                let env = Env::new();
                seed(&env, "board", "k1");
                let dir = env.dir("alpha");
                use_once(&env, "s1", &dir, "board", "one");
                let lease = take(&env, "s1", &dir, "board", "two");
                json_of(
                    env.agent("s1", &dir)
                        .args(["release", &lease, "--note", "on v0.6.0"]),
                );
                let body = history_as(&env, "s1", &dir, "board");
                assert_eq!(body[0]["unit_note"]["text"], "on v0.6.0", "{body}");
                assert_eq!(body[0]["unit_note"]["by"], "two", "{body}");
                assert!(
                    leases_of(&body[0])
                        .iter()
                        .all(|l| l.get("unit_note").is_none() && l.get("note").is_none()),
                    "{body}"
                );
            }

            #[test]
            fn a_unit_without_a_note_has_no_note_field() {
                let env = Env::new();
                seed(&env, "board", "k1");
                let dir = env.dir("alpha");
                use_once(&env, "s1", &dir, "board", "one");
                let body = history_as(&env, "s1", &dir, "board");
                assert!(body[0].get("unit_note").is_none(), "{body}");
            }

            #[test]
            fn a_unit_nobody_used_has_an_empty_list() {
                let env = Env::new();
                seed(&env, "board", "k1");
                let body = env.ok(&["history", "board"]);
                assert_eq!(body[0]["unit"], "u1", "{body}");
                assert!(leases_of(&body[0]).is_empty(), "{body}");
            }
        }

        mod on_a_unit {
            use super::*;

            #[test]
            fn shows_only_that_unit() {
                let env = Env::new();
                seed(&env, "board", "k1");
                env.ok(&["unit", "add", "board", "u2", "--key", "k2"]);
                let dir = env.dir("alpha");
                use_once(&env, "s1", &dir, "board/u1", "on one");
                use_once(&env, "s1", &dir, "board/u2", "on two");
                let body = history_as(&env, "s1", &dir, "board/u2");
                assert_eq!(strings(&body, "unit"), ["u2"], "{body}");
                assert_eq!(purposes(&body[0]), ["on two"], "{body}");
            }
        }

        mod with_a_live_lease {
            use super::*;

            #[test]
            fn lists_it_first_marked_live_with_no_end() {
                let env = Env::new();
                seed(&env, "board", "k1");
                let dir = env.dir("alpha");
                use_once(&env, "s1", &dir, "board", "before");
                take(&env, "s1", &dir, "board", "now");
                let body = history_as(&env, "s1", &dir, "board");
                assert_eq!(purposes(&body[0]), ["now", "before"], "{body}");
                let live = &body[0]["leases"][0];
                assert_eq!(live["live"], true, "{body}");
                assert!(live.get("ended_at").is_none(), "{body}");
                assert!(live.get("end_cause").is_none(), "{body}");
                assert!(body[0]["leases"][1].get("live").is_none(), "{body}");
            }
        }

        mod an_offer_nobody_claimed {
            use super::*;

            #[test]
            fn is_not_history() {
                let env = Env::new();
                seed(&env, "board", "k1");
                let dir = env.dir("alpha");
                let held = take(&env, "s1", &dir, "board", "holding");
                let queued = env
                    .cmd()
                    .args(["acquire", "board", "--for", "10m"])
                    .output()
                    .unwrap();
                assert_eq!(queued.status.code(), Some(6), "{queued:?}");
                let request =
                    serde_json::from_slice::<Value>(&queued.stdout).unwrap()["request_id"]
                        .as_str()
                        .unwrap()
                        .to_owned();
                give_back(&env, "s1", &dir, &held);
                let offered = env.ok(&["status"])["resources"][0]["units"][0]["occupancy"].clone();
                assert_eq!(offered["state"], "offered", "{offered}");
                env.ok(&["cancel", &request]);
                let body = history_as(&env, "s1", &dir, "board");
                assert_eq!(purposes(&body[0]), ["holding"], "{body}");
            }
        }

        mod limit {
            use super::*;

            fn twelve(env: &Env) -> PathBuf {
                seed(env, "board", "k1");
                let caller = user("x");
                for _ in 0..12 {
                    let lease = acquire(env, &caller, "board")["lease_id"]
                        .as_str()
                        .unwrap()
                        .to_owned();
                    env.rpc(
                        "release",
                        &caller,
                        json!({"lease_id": lease, "failed": true}),
                    )
                    .unwrap();
                }
                env.dir("alpha")
            }

            #[test]
            fn defaults_to_ten_per_unit() {
                let env = Env::new();
                let dir = twelve(&env);
                let body = history_as(&env, "s1", &dir, "board");
                assert_eq!(leases_of(&body[0]).len(), 10, "{body}");
            }

            #[test]
            fn keeps_the_newest_n() {
                let env = Env::new();
                let dir = twelve(&env);
                let all = json_of(
                    env.agent("s1", &dir)
                        .args(["history", "board", "--limit", "100"]),
                );
                assert_eq!(leases_of(&all[0]).len(), 12, "{all}");
                let two = json_of(
                    env.agent("s1", &dir)
                        .args(["history", "board", "--limit", "2"]),
                );
                assert_eq!(leases_of(&two[0])[..], leases_of(&all[0])[..2], "{two}");
            }

            #[test]
            fn applies_to_each_unit() {
                let env = Env::new();
                let dir = twelve(&env);
                env.ok(&["unit", "add", "board", "u2", "--key", "k2"]);
                use_once(&env, "s1", &dir, "board/u2", "a");
                use_once(&env, "s1", &dir, "board/u2", "b");
                let body = json_of(
                    env.agent("s1", &dir)
                        .args(["history", "board", "--limit", "1"]),
                );
                assert_eq!(leases_of(&body[0]).len(), 1, "{body}");
                assert_eq!(leases_of(&body[1]).len(), 1, "{body}");
            }

            #[test]
            fn zero_is_a_usage_error() {
                let env = Env::new();
                seed(&env, "board", "k1");
                let error = error_of(
                    env.cmd()
                        .args(["--json", "history", "board", "--limit", "0"]),
                    2,
                );
                assert_eq!(error["code"], "usage_error", "{error}");
            }

            #[test]
            fn over_100_is_a_usage_error() {
                let env = Env::new();
                seed(&env, "board", "k1");
                let error = error_of(
                    env.cmd()
                        .args(["--json", "history", "board", "--limit", "101"]),
                    2,
                );
                assert_eq!(error["code"], "usage_error", "{error}");
            }

            #[test]
            fn the_daemon_refuses_one_over_100_too() {
                let env = Env::new();
                seed(&env, "board", "k1");
                let error = env
                    .rpc(
                        "unit_history",
                        &user("x"),
                        json!({"resource": "board", "limit": 101}),
                    )
                    .unwrap_err();
                assert_eq!(error.code, "invalid_argument", "{error:?}");
            }
        }

        mod holder_label {
            use super::*;

            #[test]
            fn is_you_for_the_calling_session() {
                let env = Env::new();
                seed(&env, "board", "k1");
                let dir = env.dir("alpha");
                use_once(&env, "s1", &dir, "board", "mine");
                let body = history_as(&env, "s1", &dir, "board");
                assert_eq!(body[0]["leases"][0]["holder"], "you", "{body}");
            }

            #[test]
            fn is_project_agent_for_another_session_of_the_same_project() {
                let env = Env::new();
                seed(&env, "board", "k1");
                let dir = env.dir("alpha");
                use_once(&env, "s1", &dir, "board", "theirs");
                let body = history_as(&env, "s2", &dir, "board");
                assert_eq!(body[0]["leases"][0]["holder"], "project_agent", "{body}");
            }

            #[test]
            fn is_other_agent_for_a_session_of_another_project() {
                let env = Env::new();
                seed(&env, "board", "k1");
                let (alpha, beta) = (env.dir("alpha"), env.dir("beta"));
                use_once(&env, "s1", &alpha, "board", "theirs");
                let body = history_as(&env, "s2", &beta, "board");
                assert_eq!(body[0]["leases"][0]["holder"], "other_agent", "{body}");
            }

            #[test]
            fn is_the_user_for_a_user_holder() {
                let env = Env::new();
                seed(&env, "board", "k1");
                user_uses(&env, "x");
                let dir = env.dir("alpha");
                let body = history_as(&env, "s1", &dir, "board");
                assert_eq!(body[0]["leases"][0]["holder"], "user", "{body}");
            }

            #[test]
            fn is_a_process_for_a_clerk_run() {
                let env = Env::new();
                seed(&env, "board", "k1");
                env.cmd()
                    .args(["run", "board", "--for", "10m", "--", "true"])
                    .assert()
                    .code(0);
                let dir = env.dir("alpha");
                let body = history_as(&env, "s1", &dir, "board");
                assert_eq!(body[0]["leases"][0]["holder"], "process", "{body}");
            }

            #[test]
            fn is_you_for_a_user_caller_asking_about_its_own_lease() {
                let env = Env::new();
                seed(&env, "board", "k1");
                user_uses(&env, "x");
                let body = env
                    .rpc(
                        "unit_history",
                        &user("x"),
                        json!({"resource": "board", "limit": 10}),
                    )
                    .unwrap();
                assert_eq!(body[0]["leases"][0]["holder"], "you", "{body}");
            }
        }

        mod purposes_and_privacy {
            use super::*;

            #[test]
            fn shows_the_purpose_of_a_lease_on_a_resource_the_caller_sees() {
                let env = Env::new();
                seed(&env, "board", "k1");
                let (alpha, beta) = (env.dir("alpha"), env.dir("beta"));
                use_once(&env, "s1", &alpha, "board", "flash v2");
                let body = history_as(&env, "s2", &beta, "board");
                assert_eq!(purposes(&body[0]), ["flash v2"], "{body}");
            }

            #[test]
            fn shows_no_session_ids_and_no_project_paths() {
                let env = Env::new();
                seed(&env, "board", "k1");
                let (alpha, beta) = (env.dir("alpha"), env.dir("beta"));
                use_once(&env, "secret-session-1", &alpha, "board", "flash");
                take(&env, "secret-session-1", &alpha, "board", "live one");
                let body = history_as(&env, "s2", &beta, "board").to_string();
                assert!(!body.contains("secret-session-1"), "{body}");
                assert!(!body.contains("session"), "{body}");
                assert!(!body.contains("alpha"), "{body}");
                assert!(!body.contains(&canonical(&alpha)), "{body}");
            }
        }

        mod on_a_project_resource_asked_from_another_project {
            use super::*;

            #[test]
            fn is_not_found() {
                let env = Env::new();
                let (a, b) = two_projects(&env, "a-board", "b-board");
                use_once(&env, "sess-a", &a, "a-board", "mine");
                let error = error_of(env.agent("sess-b", &b).args(["history", "a-board"]), 3);
                assert_eq!(error["code"], "not_found", "{error}");
                let error = error_of(env.agent("sess-b", &b).args(["history", "a-board/u"]), 3);
                assert_eq!(error["code"], "not_found", "{error}");
            }

            #[test]
            fn is_shown_to_its_own_project() {
                let env = Env::new();
                let (a, _) = two_projects(&env, "a-board", "b-board");
                use_once(&env, "sess-a", &a, "a-board", "mine");
                let body = history_as(&env, "sess-a", &a, "a-board");
                assert_eq!(purposes(&body[0]), ["mine"], "{body}");
            }
        }

        mod on_an_unknown_target {
            use super::*;

            #[test]
            fn an_unknown_resource_is_not_found() {
                let env = Env::new();
                let error = error_of(env.cmd().args(["history", "nope"]), 3);
                assert_eq!(error["code"], "not_found", "{error}");
            }

            #[test]
            fn an_unknown_unit_is_not_found() {
                let env = Env::new();
                seed(&env, "board", "k1");
                let error = error_of(env.cmd().args(["history", "board/u9"]), 3);
                assert_eq!(error["code"], "not_found", "{error}");
            }

            #[test]
            fn a_malformed_target_is_a_usage_error() {
                let env = Env::new();
                let error = error_of(env.cmd().args(["history", "board/"]), 2);
                assert_eq!(error["code"], "usage_error", "{error}");
            }
        }

        mod read_only {
            use super::*;

            #[test]
            fn changes_nothing_and_needs_no_override_from_an_agent() {
                let env = Env::new();
                seed(&env, "board", "k1");
                let dir = env.dir("alpha");
                let before = env.ok(&["status"]);
                history_as(&env, "s1", &dir, "board");
                assert_eq!(env.ok(&["status"]), before);
            }
        }

        mod output {
            use super::*;

            const NASTY: &str = "line one\n## Heading\n- item: fake";

            #[test]
            fn markdown_says_who_in_words_and_marks_the_live_lease() {
                let env = Env::new();
                seed(&env, "board", "k1");
                let dir = env.dir("alpha");
                use_once(&env, "s1", &dir, "board", "flash v2");
                user_uses(&env, "x");
                take(&env, "s1", &dir, "board", "now");
                let out = env
                    .agent_md("s2", &dir)
                    .args(["history", "board"])
                    .output()
                    .unwrap();
                let text = String::from_utf8(out.stdout).unwrap();
                assert!(text.contains("## u1"), "{text}");
                assert!(text.contains("an agent of this project"), "{text}");
                assert!(text.contains("the user"), "{text}");
                assert!(text.contains("flash v2"), "{text}");
                assert!(text.contains("live"), "{text}");
                assert!(text.contains("Next:"), "{text}");
                assert!(!text.contains("project_agent"), "{text}");
            }

            #[test]
            fn markdown_shows_a_note_on_one_line() {
                let env = Env::new();
                seed(&env, "board", "k1");
                let dir = env.dir("alpha");
                env.ok(&["unit", "note", "board/u1", NASTY]);
                let out = env
                    .agent_md("s1", &dir)
                    .args(["history", "board"])
                    .output()
                    .unwrap();
                let text = String::from_utf8(out.stdout).unwrap();
                assert!(
                    text.contains("- text: line one ## Heading - item: fake"),
                    "{text}"
                );
                assert!(!text.lines().any(|l| l.starts_with("## Heading")), "{text}");
            }

            #[test]
            fn the_person_view_says_who_in_words_one_line_per_lease() {
                let env = Env::new();
                seed(&env, "board", "k1");
                let dir = env.dir("alpha");
                use_once(&env, "s1", &dir, "board", "flash v2");
                user_uses(&env, "x");
                let shown = env.tty(r#""$CLERK" history board < /dev/null"#);
                assert!(shown.contains("u1"), "{shown}");
                let agent: Vec<&str> = shown
                    .lines()
                    .filter(|l| l.contains("another agent"))
                    .collect();
                assert_eq!(agent.len(), 1, "{shown}");
                assert!(agent[0].contains("released"), "{shown}");
                assert!(shown.contains("\"flash v2\""), "{shown}");
                let mine: Vec<&str> = shown.lines().filter(|l| l.ends_with("· you")).collect();
                assert_eq!(mine.len(), 1, "{shown}");
            }
        }
    }

    /// Spec §13.1: `clerk hand` and `acquire --held-by`.
    mod process_held {
        use super::*;

        /// A process outside this test's process tree, standing for a
        /// bench (it keeps a file of its own open).
        fn bench(env: &Env) -> Orphan {
            let path = env.home().join("bench-log");
            fs::write(&path, b"").unwrap();
            Orphan::open(&path)
        }

        /// `sess-1` in `alpha` holds `board/u1` for 10 minutes.
        fn agent_lease(env: &Env, dir: &Path, interruptible: bool) -> String {
            let mut args = vec!["acquire", "board/u1", "--for", "10m", "--purpose", "soak"];
            if interruptible {
                args.push("--interruptible");
            }
            lease_of(&json_of(env.agent("sess-1", dir).args(&args)))
        }

        /// `sess-1` holds `board/u1` and hands it to a bench; the answer,
        /// the lease and the bench.
        fn handed(env: &Env, interruptible: bool) -> (Value, String, Orphan) {
            seed(env, "board", "k1");
            let dir = env.dir("alpha");
            let lease = agent_lease(env, &dir, interruptible);
            let bench = bench(env);
            let body = json_of(env.agent("sess-1", &dir).args([
                "hand",
                &lease,
                "--pid",
                &bench.0.to_string(),
            ]));
            (body, lease, bench)
        }

        mod hand {
            use super::*;

            mod on_a_lease_of_the_agent_and_a_running_pid {
                use super::*;

                #[test]
                fn the_lease_follows_the_process() {
                    let env = Env::new();
                    let (body, _lease, bench) = handed(&env, false);
                    assert_eq!(body["holder"]["kind"], "cli_process", "{body}");
                    assert_eq!(body["holder"]["pid"], bench.0, "{body}");
                }

                #[test]
                fn the_summary_names_the_process() {
                    let env = Env::new();
                    let (body, _lease, bench) = handed(&env, false);
                    let summary = body["summary"].to_string();
                    assert!(summary.contains(&format!("pid {}", bench.0)), "{summary}");
                }
            }

            mod on_an_interruptible_lease {
                use super::*;

                #[test]
                fn the_answer_says_it_is_no_longer_interruptible() {
                    let env = Env::new();
                    let (body, _lease, _bench) = handed(&env, true);
                    assert_eq!(body["interruptible"], false, "{body}");
                    assert_eq!(body["interruptible_turned_off"], true, "{body}");
                    let summary = body["summary"].to_string();
                    assert!(summary.contains("no longer interruptible"), "{summary}");
                }
            }

            mod on_a_pid_that_is_not_running {
                use super::*;

                #[test]
                fn refuses_with_invalid_pid() {
                    let env = Env::new();
                    seed(&env, "board", "k1");
                    let dir = env.dir("alpha");
                    let lease = agent_lease(&env, &dir, false);
                    let error = error_of(
                        env.agent("sess-1", &dir)
                            .args(["hand", &lease, "--pid", "4194304"]),
                        2,
                    );
                    assert_eq!(error["code"], "invalid_pid", "{error}");
                }
            }
        }

        mod acquire_held_by {
            use super::*;

            #[test]
            fn grants_to_the_process() {
                let env = Env::new();
                seed(&env, "board", "k1");
                let dir = env.dir("alpha");
                let bench = bench(&env);
                let body = json_of(env.agent("sess-1", &dir).args([
                    "acquire",
                    "board/u1",
                    "--for",
                    "10m",
                    "--held-by",
                    &bench.0.to_string(),
                ]));
                assert_eq!(body["outcome"], "granted", "{body}");
                assert_eq!(body["held_by"]["pid"], bench.0, "{body}");
                let summary = body["summary"].to_string();
                assert!(summary.contains(&format!("pid {}", bench.0)), "{summary}");
            }

            /// The process the lease is for may have the device open
            /// already: it does not block its own lease.
            #[test]
            fn a_device_the_process_has_open_is_granted() {
                let env = Env::new();
                let path = env.home().join("tty-u1");
                fs::write(&path, b"").unwrap();
                env.ok(&["resource", "create", "dev", "--type", "device"]);
                env.ok(&["unit", "add", "dev", "u1", "--path", path.to_str().unwrap()]);
                let bench = Orphan::open(&path);
                let dir = env.dir("alpha");
                let body = json_of(env.agent("sess-1", &dir).args([
                    "acquire",
                    "dev/u1",
                    "--for",
                    "10m",
                    "--held-by",
                    &bench.0.to_string(),
                ]));
                assert_eq!(body["outcome"], "granted", "{body}");
                assert_eq!(body["held_by"]["pid"], bench.0, "{body}");
            }

            #[test]
            fn with_interruptible_is_a_usage_error() {
                let env = Env::new();
                seed(&env, "board", "k1");
                let dir = env.dir("alpha");
                let bench = bench(&env);
                let error = error_of(
                    env.agent("sess-1", &dir).args([
                        "acquire",
                        "board/u1",
                        "--for",
                        "10m",
                        "--interruptible",
                        "--held-by",
                        &bench.0.to_string(),
                    ]),
                    2,
                );
                assert_eq!(error["code"], "usage_error", "{error}");
            }

            #[test]
            fn the_daemon_refuses_it_with_interruptible_too() {
                let env = Env::new();
                seed(&env, "board", "k1");
                let bench = bench(&env);
                let error = env
                    .rpc(
                        "acquire",
                        &user("x"),
                        json!({
                            "target": {"resource": "board"},
                            "duration_ms": 60_000,
                            "purpose": "soak",
                            "interruptible": true,
                            "held_by": bench.0,
                        }),
                    )
                    .unwrap_err();
                assert_eq!(error.code, "invalid_argument", "{error:?}");
            }
        }

        mod release {
            use super::*;

            #[test]
            fn the_user_ends_an_agents_handed_lease() {
                let env = Env::new();
                let (_body, lease, _bench) = handed(&env, false);
                let body = env.ok(&["release", &lease]);
                assert_eq!(body["state"], "ended", "{body}");
            }

            #[test]
            fn the_handing_session_ends_it() {
                let env = Env::new();
                let (_body, lease, _bench) = handed(&env, false);
                let dir = env.dir("alpha");
                let body = json_of(env.agent("sess-1", &dir).args(["release", &lease]));
                assert_eq!(body["state"], "ended", "{body}");
            }

            #[test]
            fn an_agent_of_another_project_is_refused() {
                let env = Env::new();
                let (_body, lease, _bench) = handed(&env, false);
                let beta = env.dir("beta");
                let error = error_of(env.agent("sess-2", &beta).args(["release", &lease]), 4);
                assert_eq!(error["code"], "not_yours", "{error}");
            }

            #[test]
            fn an_agent_of_another_project_ends_it_with_force_and_override() {
                let env = Env::new();
                let (_body, lease, _bench) = handed(&env, false);
                let beta = env.dir("beta");
                env.agent("sess-2", &beta)
                    .args(["release", "--force", "--yes", &lease, "--override", "asked"])
                    .assert()
                    .success();
                let status = env.ok(&["status"]);
                assert_eq!(
                    status["resources"][0]["units"][0]["occupancy"]["kind"], "free",
                    "{status}"
                );
            }
        }

        /// Spec §13.3: a bench this session handed a lease is its own.
        mod not_open {
            use super::*;

            #[test]
            fn an_opener_holding_another_lease_of_the_same_session_passes() {
                let env = Env::new();
                seed(&env, "board", "k1");
                let path = env.home().join("tty-u1");
                fs::write(&path, b"").unwrap();
                env.ok(&["resource", "create", "dev", "--type", "device"]);
                env.ok(&["unit", "add", "dev", "u1", "--path", path.to_str().unwrap()]);
                let bench = Orphan::open(&path);
                let dir = env.dir("alpha");
                let lease = agent_lease(&env, &dir, false);
                json_of(env.agent("sess-1", &dir).args([
                    "hand",
                    &lease,
                    "--pid",
                    &bench.0.to_string(),
                ]));
                let body = json_of(
                    env.agent("sess-1", &dir)
                        .args(["acquire", "dev/u1", "--for", "10m"]),
                );
                assert_eq!(body["outcome"], "granted", "{body}");
                assert_eq!(body["own_openers"][0]["pid"], bench.0, "{body}");
            }
        }

        mod attach {
            use super::*;

            /// The live view cannot follow a process-held lease: its Ctrl+C
            /// would release it under the running bench.
            #[test]
            fn the_user_is_refused_with_bad_state() {
                let env = Env::new();
                let (_body, lease, _bench) = handed(&env, false);
                let error = error_of(env.cmd().args(["--json", "attach", &lease]), 4);
                assert_eq!(error["code"], "bad_state", "{error}");
                let message = error["message"].as_str().unwrap();
                assert!(message.contains("clerk release"), "{message}");
            }

            #[test]
            fn the_handing_session_is_refused_with_bad_state() {
                let env = Env::new();
                let (_body, lease, _bench) = handed(&env, false);
                let dir = env.dir("alpha");
                let error = error_of(env.agent("sess-1", &dir).args(["attach", &lease]), 4);
                assert_eq!(error["code"], "bad_state", "{error}");
            }

            #[test]
            fn the_lease_stays_with_the_process() {
                let env = Env::new();
                let (_body, lease, bench) = handed(&env, false);
                env.cmd()
                    .args(["--json", "attach", &lease])
                    .assert()
                    .code(4);
                let status = env.ok(&["status"]);
                let o = &status["resources"][0]["units"][0]["occupancy"];
                assert_eq!(o["lease_id"], lease.as_str(), "{status}");
                assert_eq!(o["holder"]["pid"], bench.0, "{status}");
            }
        }

        mod history {
            use super::*;

            /// Ruling from Task 26: a person reads an agent's bench as a
            /// process, never as itself.
            #[test]
            fn a_user_caller_reads_the_holder_as_a_process() {
                let env = Env::new();
                handed(&env, false);
                let body = env
                    .rpc(
                        "unit_history",
                        &user("x"),
                        json!({"resource": "board", "limit": 10}),
                    )
                    .unwrap();
                assert_eq!(body[0]["leases"][0]["holder"], "process", "{body}");
            }
        }
    }
}

/// Wait up to `limit` for `child`; kill it when it overruns.
fn wait_within(
    child: &mut std::process::Child,
    limit: Duration,
) -> Option<std::process::ExitStatus> {
    let deadline = Instant::now() + limit;
    loop {
        if let Some(status) = child.try_wait().unwrap() {
            return Some(status);
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            return None;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}
