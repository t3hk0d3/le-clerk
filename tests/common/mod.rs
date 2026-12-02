// Shared by every test crate; each one uses only a subset.
#![allow(dead_code)]

use std::collections::HashMap;
use std::fs::{self, File};
use std::io::{Read, Write};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::path::{Path, PathBuf};
use std::process::{Child, Command as StdCommand, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use assert_cmd::Command;
use leclerk::client::{ApiError, Client};
use leclerk::config::Paths;
use leclerk::model::{Caller, HolderRef, Host, Resource, Unit};
use leclerk::scheduler::liveness;
use leclerk::store::Tx;
use serde_json::Value;
use tempfile::TempDir;

/// An isolated clerk environment: every command it builds runs with
/// `CLERK_HOME` pointing into a private tempdir.
pub struct TestEnv {
    home: TempDir,
}

impl TestEnv {
    pub fn new() -> Self {
        Self {
            home: short_tempdir(),
        }
    }

    pub fn home(&self) -> &std::path::Path {
        self.home.path()
    }

    /// A `clerk` command bound to this environment.
    pub fn cmd(&self) -> Command {
        let mut cmd = Command::cargo_bin("clerk").expect("clerk binary");
        // Tests may run inside a Claude Code session: none of its identity
        // leaks into the commands under test.
        cmd.env("CLERK_HOME", self.home.path())
            .env_remove(SESSION_VAR)
            .env_remove(PID_VAR);
        cmd
    }
}

/// The longest system temp dir [`short_tempdir`] uses; anything deeper
/// would leave too little of the Unix socket path limit for the clerk paths
/// below it.
const SHORT_BASE_MAX: usize = 20;

/// A private temp dir (`clerk-test-<random>`) short enough for daemon
/// sockets below it: in the system temp dir when that is short (`/tmp` on
/// Linux), else in `/tmp` (macOS's `$TMPDIR` is deep below
/// `/var/folders`).
pub fn short_tempdir() -> TempDir {
    let system = std::env::temp_dir();
    let base = if system.as_os_str().len() <= SHORT_BASE_MAX {
        system
    } else {
        PathBuf::from("/tmp")
    };
    tempfile::Builder::new()
        .prefix("clerk-test-")
        .tempdir_in(base)
        .expect("create tempdir")
}

/// Insert a lease row for `unit` directly, bypassing the scheduler.
/// `state` is the stored text of a `LeaseState`, e.g. `"held"`.
pub fn insert_lease(tx: &Tx, unit: &Unit, state: &str) {
    tx.conn()
        .execute(
            "INSERT INTO leases (lease_id, unit_row, resource_row, state, holder, priority, \
             interruptible, purpose, duration_ms, created_at) \
             VALUES (?1, ?2, ?3, ?4, ?5, 'normal', 0, 'test', 60000, 0)",
            rusqlite::params![
                leclerk::model::LeaseId::new().as_str(),
                unit.row,
                unit.resource_row,
                state,
                r#"{"kind":"user","tag":"holder"}"#,
            ],
        )
        .expect("insert lease");
}

/// Insert a queued request row for `resource`, optionally pinned to `unit`.
pub fn insert_queued_request(tx: &Tx, resource: &Resource, unit: Option<&Unit>) {
    tx.conn()
        .execute(
            "INSERT INTO requests (request_id, resource_row, unit_row, state, holder, priority, \
             interruptible, purpose, duration_ms, created_at) \
             VALUES (?1, ?2, ?3, 'queued', ?4, 'normal', 0, 'test', 60000, 0)",
            rusqlite::params![
                leclerk::model::RequestId::new().as_str(),
                resource.row,
                unit.map(|u| u.row),
                r#"{"kind":"user","tag":"waiter"}"#,
            ],
        )
        .expect("insert request");
}

// ---------------------------------------------------------------------------
// Harness shared by the daemon-backed CLI tests
// ---------------------------------------------------------------------------

/// Upper bound for one step; generous so a loaded machine never flakes.
pub const PATIENCE: Duration = Duration::from_secs(30);
/// The variable that marks an agent session.
pub const SESSION_VAR: &str = "CLAUDE_CODE_SESSION_ID";
/// The variable Claude Code sets to its own pid for Bash commands.
pub const PID_VAR: &str = "CLAUDE_PID";
/// Ctrl+C.
pub const CTRL_C: &[u8] = b"\x03";
/// Ctrl+].
pub const CTRL_BRACKET: &[u8] = b"\x1d";

// ---------------------------------------------------------------------------
// Harness
// ---------------------------------------------------------------------------

/// A process standing for Claude Code for each agent session that calls
/// the daemon directly, as a call must say which process runs its session.
/// Dropping it kills them.
#[derive(Default)]
pub struct AgentHosts(Mutex<HashMap<String, (Child, Host)>>);

impl AgentHosts {
    /// The process running `caller`, when it is an agent session.
    pub fn of(&self, caller: &Caller) -> Option<Host> {
        let HolderRef::AgentSession { session_id } = &caller.holder else {
            return None;
        };
        let mut hosts = self.0.lock().unwrap();
        let (_, host) = hosts.entry(session_id.clone()).or_insert_with(|| {
            let child = StdCommand::new("sleep").arg("300").spawn().unwrap();
            let pid = child.id();
            let start_time = liveness::start_time(pid).expect("a running child has a start time");
            (
                child,
                Host {
                    pid,
                    start_time,
                    boot_id: None,
                },
            )
        });
        Some(host.clone())
    }
}

impl Drop for AgentHosts {
    fn drop(&mut self) {
        for (child, _) in self.0.lock().unwrap().values_mut() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

/// A private clerk home. Dropping it stops the daemon its commands started.
pub struct Env {
    env: TestEnv,
    hosts: AgentHosts,
}

impl Env {
    pub fn new() -> Self {
        Self {
            env: TestEnv::new(),
            hosts: AgentHosts::default(),
        }
    }

    pub fn home(&self) -> &Path {
        self.env.home()
    }

    pub fn paths(&self) -> Paths {
        let home = self.home().to_path_buf();
        Paths::from_lookup(move |k| (k == "CLERK_HOME").then(|| home.clone().into_os_string()))
            .unwrap()
    }

    /// A clerk command run by the user: no agent session, bounded by
    /// [`PATIENCE`].
    pub fn cmd(&self) -> Command {
        let mut cmd = self.env.cmd();
        cmd.env_remove(SESSION_VAR).timeout(PATIENCE);
        cmd
    }

    /// Run `args` as the user without a terminal; assert success and parse
    /// stdout as JSON.
    pub fn ok(&self, args: &[&str]) -> Value {
        let out = self.cmd().args(args).output().unwrap();
        assert!(out.status.success(), "{out:?}");
        serde_json::from_slice(&out.stdout).unwrap_or_else(|e| panic!("{e}: {out:?}"))
    }

    /// A fresh directory below the home, standing for a project.
    pub fn dir(&self, name: &str) -> PathBuf {
        let dir = self.home().join("projects").join(name);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// Call the daemon directly.
    pub fn rpc(&self, method: &str, caller: &Caller, args: Value) -> Result<Value, ApiError> {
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
        let _ = StdCommand::new(env!("CARGO_BIN_EXE_clerk"))
            .args(["daemon", "stop"])
            .env("CLERK_HOME", self.home())
            .env_remove(SESSION_VAR)
            .env_remove(PID_VAR)
            .stdin(Stdio::null())
            .output();
    }
}

/// A bash snippet running on a pseudo-terminal of its own, so clerk's
/// stdin, stdout and stderr are a terminal (with echo off, as `script`
/// gives a piped stdin). `$CLERK` names the clerk binary. Dropping it
/// kills the shell.
pub struct Tty {
    child: Child,
    stdin: Option<File>,
    shown: Arc<Mutex<Vec<u8>>>,
}

impl Tty {
    pub fn spawn(env: &Env, sh: &str) -> Self {
        Self::spawn_with(env, sh, &[])
    }

    pub fn spawn_with(env: &Env, sh: &str, vars: &[(&str, &str)]) -> Self {
        Self::spawn_in(env.home(), sh, vars)
    }

    /// [`Tty::spawn_with`] for the clerk home `home`.
    pub fn spawn_in(home: &Path, sh: &str, vars: &[(&str, &str)]) -> Self {
        // bash, as `script` ran it via `$SHELL`: on Ctrl+C a bash waiting
        // for a command that survives SIGINT exits with that command's
        // code, where dash dies of the signal.
        let mut cmd = StdCommand::new("bash");
        cmd.args(["-c", sh])
            .env("CLERK", env!("CARGO_BIN_EXE_clerk"))
            .env("CLERK_HOME", home)
            .env_remove(SESSION_VAR)
            .env_remove(PID_VAR)
            .envs(vars.iter().copied());
        let (child, master) = spawn_on_pty(cmd);
        let mut output = master.try_clone().unwrap();
        let shown = Arc::new(Mutex::new(Vec::new()));
        let sink = Arc::clone(&shown);
        std::thread::spawn(move || {
            let mut buf = [0u8; 4096];
            // Ends on EOF or, on Linux, EIO once no process holds the
            // terminal any more.
            while let Ok(n) = output.read(&mut buf) {
                if n == 0 {
                    break;
                }
                sink.lock().unwrap().extend_from_slice(&buf[..n]);
            }
        });
        Self {
            child,
            stdin: Some(master),
            shown,
        }
    }

    /// What the terminal showed so far, with `\r\n` as `\n`.
    pub fn shown(&self) -> String {
        String::from_utf8_lossy(&self.shown.lock().unwrap()).replace("\r\n", "\n")
    }

    /// Wait until the terminal shows `needle`; panic after [`PATIENCE`].
    pub fn expect(&self, needle: &str) {
        let deadline = Instant::now() + PATIENCE;
        while !self.shown().contains(needle) {
            assert!(
                Instant::now() < deadline,
                "never showed {needle:?}:\n{}",
                self.shown()
            );
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    /// Type `bytes`.
    pub fn send(&mut self, bytes: &[u8]) {
        let stdin = self.stdin.as_mut().unwrap();
        stdin.write_all(bytes).unwrap();
        stdin.flush().unwrap();
    }

    /// Wait for the snippet to end; its exit code and what it showed.
    pub fn finish(mut self) -> (i32, String) {
        let deadline = Instant::now() + PATIENCE;
        loop {
            if let Some(status) = self.child.try_wait().unwrap() {
                // Let the reader drain what is left.
                std::thread::sleep(Duration::from_millis(100));
                // A shell killed by a signal reports 128 + the signal.
                let code = status
                    .code()
                    .or_else(|| status.signal().map(|s| 128 + s))
                    .unwrap_or(-1);
                return (code, self.shown());
            }
            assert!(Instant::now() < deadline, "did not end:\n{}", self.shown());
            std::thread::sleep(Duration::from_millis(20));
        }
    }
}

impl Drop for Tty {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// Spawn `cmd` on a new pseudo-terminal: its stdin, stdout and stderr are
/// the terminal, which is the controlling terminal of the new session it
/// leads, with echo off. Returns the child and the terminal's master side.
fn spawn_on_pty(mut cmd: StdCommand) -> (Child, File) {
    let (mut master, mut slave): (libc::c_int, libc::c_int) = (-1, -1);
    // SAFETY: openpty writes two fds through the pointers, which point at
    // live locals; a null name, termios and window size are allowed.
    let rc = unsafe {
        libc::openpty(
            &raw mut master,
            &raw mut slave,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            std::ptr::null_mut(),
        )
    };
    assert_eq!(rc, 0, "openpty: {}", std::io::Error::last_os_error());
    // SAFETY: openpty just opened both fds and nothing else owns them.
    let (master, slave) = unsafe { (OwnedFd::from_raw_fd(master), OwnedFd::from_raw_fd(slave)) };
    // Other tests spawn processes concurrently: neither end may leak into
    // them, so swap both for close-on-exec copies and close the originals.
    let cloexec = |fd: OwnedFd| fd.try_clone().unwrap();
    let (master, slave) = (cloexec(master), cloexec(slave));
    echo_off(&slave);
    cmd.stdin(Stdio::from(slave.try_clone().unwrap()))
        .stdout(Stdio::from(slave.try_clone().unwrap()))
        .stderr(Stdio::from(slave));
    // SAFETY: the hook runs in the child between fork and exec and only
    // calls login_tty, which makes the child a session leader with its
    // stdin (the terminal) as controlling terminal.
    unsafe {
        cmd.pre_exec(|| {
            if libc::login_tty(0) == -1 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
    let child = cmd.spawn().unwrap();
    // Dropping `cmd` closes this process's copies of the terminal side, so
    // reads of the master end once the child's processes are gone.
    drop(cmd);
    (child, File::from(master))
}

/// Turn echo off on the terminal `tty`.
fn echo_off(tty: &OwnedFd) {
    // SAFETY: `termios` is plain old data; tcgetattr fills it in.
    let mut attrs: libc::termios = unsafe { std::mem::zeroed() };
    // SAFETY: `tty` is an open terminal fd and `attrs` a live termios.
    assert_eq!(
        unsafe { libc::tcgetattr(tty.as_raw_fd(), &raw mut attrs) },
        0
    );
    attrs.c_lflag &= !libc::ECHO;
    // SAFETY: as above; `attrs` came from tcgetattr.
    assert_eq!(
        unsafe { libc::tcsetattr(tty.as_raw_fd(), libc::TCSANOW, &raw const attrs) },
        0
    );
}
