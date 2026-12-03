//! Health checks: pure I/O against a unit's settings.
//!
//! The checker is synchronous from the caller's view. The HTTP check blocks
//! on the process's one check [`runtime`], so it must not be called from
//! inside a tokio runtime's async context.

use std::ffi::CString;
use std::fs;
use std::io::{self, Read};
use std::net::{SocketAddr, TcpListener, TcpStream, ToSocketAddrs};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{FileTypeExt, MetadataExt};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Mutex, MutexGuard, PoisonError, mpsc};
use std::thread;
use std::time::{Duration, Instant};

use bytes::Bytes;
use http_body_util::Empty;
use hyper::Request;
use hyper_util::rt::TokioIo;
use serde::Serialize;
use tokio::runtime::{Handle, Runtime};
use tokio::task::JoinHandle;

use crate::model::{BuiltinCheck, Check, HealthSpec, Host, ResourceId, UnitId, UnitSettings};
use crate::platform::{self, OpenFile};
use crate::scheduler::liveness;

/// Longest stderr excerpt kept from a failing custom command.
const STDERR_LIMIT: usize = 1024;

/// The runtime http checks and the check pool use; built on first use and
/// kept for the life of the process.
static RUNTIME: Mutex<Option<Runtime>> = Mutex::new(None);
/// How many times [`RUNTIME`] was built.
static RUNTIMES_BUILT: AtomicUsize = AtomicUsize::new(0);

/// A handle to the process's one check runtime.
///
/// # Errors
/// [`io::Error`] when the runtime cannot be started.
pub fn runtime() -> io::Result<Handle> {
    // Only ever holds a finished runtime, so a panic leaves nothing to repair.
    let mut slot = RUNTIME.lock().unwrap_or_else(PoisonError::into_inner);
    if let Some(runtime) = slot.as_ref() {
        return Ok(runtime.handle().clone());
    }
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(1)
        .thread_name("clerk-check")
        .enable_all()
        .build()?;
    RUNTIMES_BUILT.fetch_add(1, Ordering::Relaxed);
    let handle = runtime.handle().clone();
    *slot = Some(runtime);
    Ok(handle)
}

/// How many check runtimes this process has built; at most one.
#[must_use]
pub fn runtimes_built() -> usize {
    RUNTIMES_BUILT.load(Ordering::Relaxed)
}

/// The custom commands running now, by process group.
static RUNNING: Mutex<Running> = Mutex::new(Running {
    groups: Vec::new(),
    stopped: false,
});

struct Running {
    groups: Vec<libc::pid_t>,
    /// Set by [`stop_checks`]: no command starts any more.
    stopped: bool,
}

fn running() -> MutexGuard<'static, Running> {
    // A list of ids and a flag; a panic leaves nothing to repair.
    RUNNING.lock().unwrap_or_else(PoisonError::into_inner)
}

/// The process is going away: kill the process group of every custom
/// command still running, and start no more.
pub fn stop_checks() {
    let mut running = running();
    running.stopped = true;
    for group in &running.groups {
        // SAFETY: `kill` has no memory-safety preconditions. The negative
        // pid addresses a group created via `process_group(0)`, listed
        // only until its command has been waited for.
        unsafe {
            libc::kill(-group, libc::SIGKILL);
        }
    }
}

/// A custom command's place in [`RUNNING`], until dropped.
struct Tracked(libc::pid_t);

impl Drop for Tracked {
    fn drop(&mut self) {
        running().groups.retain(|g| *g != self.0);
    }
}

/// Spawn `cmd` (in its own process group) and list it in [`RUNNING`], under
/// one lock, so that [`stop_checks`] misses no command.
fn spawn_tracked(cmd: &mut Command) -> io::Result<(Child, Tracked)> {
    let mut running = running();
    if running.stopped {
        return Err(io::Error::other("the daemon is stopping"));
    }
    let child = cmd.spawn()?;
    let group = libc::pid_t::try_from(child.id()).map_err(io::Error::other)?;
    running.groups.push(group);
    Ok((child, Tracked(group)))
}

/// Outcome of a health check run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HealthResult {
    /// Every check passed.
    Healthy,
    /// A check failed; the text says why.
    Unhealthy(String),
}

fn unhealthy(reason: impl Into<String>) -> HealthResult {
    HealthResult::Unhealthy(reason.into())
}

/// Who a check runs for: what decides whether a process holding a device
/// open is the requester's own.
#[derive(Debug, Clone, Default, PartialEq, Eq, Hash)]
pub struct HealthContext {
    /// The requesting agent's host, its Claude Code process; `None` for a
    /// request that has none (a person's).
    pub host: Option<Host>,
    /// The processes holding the requesting agent's other leases, which
    /// its session handed them (its benches, spec §13.1). Empty for anyone
    /// else.
    pub benches: Vec<Host>,
    /// The requesting agent's session id: a process whose environment
    /// carries it (`CLAUDE_CODE_SESSION_ID`, inherited from the agent) is
    /// the agent's own, wherever it was reparented. `None` for anyone else.
    pub session_id: Option<String>,
}

/// A process holding a device open.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Opener {
    pub pid: u32,
    /// Its command name.
    pub command: String,
    /// It is the requesting agent's host or one of its benches, or
    /// descends from one, or its environment names the requesting
    /// agent's session.
    pub own: bool,
    /// It descends from another live agent session's host or bench, or
    /// its environment names that session; absent from the answer
    /// otherwise. [`openers`] leaves it false: only the scheduler
    /// knows the other sessions.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub another_session: bool,
}

/// A check's outcome for one requester, and for nobody in particular.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Checked {
    /// The result for the requester: whether it may have the unit.
    pub result: HealthResult,
    /// The result whoever asks, which is what the unit's record keeps and
    /// every requester reads: a process holding the device open fails it,
    /// whosever it is.
    pub shared: HealthResult,
}

impl Checked {
    /// The same `result` for the requester and for everyone.
    #[must_use]
    pub fn same(result: HealthResult) -> Self {
        Self {
            shared: result.clone(),
            result,
        }
    }
}

/// Whether running `spec` looks at who has a device open, so that its
/// result depends on the [`HealthContext`].
#[must_use]
pub fn reads_openers(spec: &HealthSpec) -> bool {
    spec.checks.contains(&Check::Builtin(BuiltinCheck::NotOpen))
}

/// Runs health checks with a per-check timeout.
#[derive(Debug, Clone, Copy)]
pub struct HealthChecker {
    timeout: Duration,
}

/// Which resource and unit a run is for; exported to custom commands.
#[derive(Clone, Copy)]
struct Ids<'a> {
    resource: &'a ResourceId,
    unit: &'a UnitId,
}

impl HealthChecker {
    /// A checker whose network and command checks give up after `timeout`.
    #[must_use]
    pub fn new(timeout: Duration) -> Self {
        Self { timeout }
    }

    /// Run `spec` in order against `settings`, stopping at the first failure.
    ///
    /// # Panics
    /// The http check panics when called from a tokio runtime's async
    /// context (it blocks on the check runtime).
    ///
    /// Custom commands get no `CLERK_RESOURCE` / `CLERK_UNIT`; use
    /// [`HealthChecker::check_unit`] when the ids are known.
    #[must_use]
    pub fn check(&self, spec: &HealthSpec, settings: &UnitSettings) -> HealthResult {
        self.run(spec, None, settings, &HealthContext::default())
            .result
    }

    /// Like [`HealthChecker::check`], also exporting `CLERK_RESOURCE` and
    /// `CLERK_UNIT` to custom commands.
    ///
    /// # Panics
    /// As [`HealthChecker::check`]: not callable from inside a tokio runtime.
    #[must_use]
    pub fn check_unit(
        &self,
        spec: &HealthSpec,
        resource: &ResourceId,
        unit: &UnitId,
        settings: &UnitSettings,
    ) -> HealthResult {
        self.check_unit_for(spec, resource, unit, settings, &HealthContext::default())
            .result
    }

    /// Like [`HealthChecker::check_unit`], for a request from `ctx`: a
    /// `not-open` check passes for the requester when every process
    /// holding the device open is the requesting agent's own, and the
    /// checks after it still run for it. The shared result is as for
    /// nobody in particular.
    ///
    /// # Panics
    /// As [`HealthChecker::check`]: not callable from inside a tokio runtime.
    #[must_use]
    pub fn check_unit_for(
        &self,
        spec: &HealthSpec,
        resource: &ResourceId,
        unit: &UnitId,
        settings: &UnitSettings,
        ctx: &HealthContext,
    ) -> Checked {
        self.run(spec, Some(Ids { resource, unit }), settings, ctx)
    }

    /// Run the checks in order, stopping at the first that fails for the
    /// requester. The shared result is the first failure for nobody in
    /// particular, which can come before the requester's.
    fn run(
        &self,
        spec: &HealthSpec,
        ids: Option<Ids<'_>>,
        settings: &UnitSettings,
        ctx: &HealthContext,
    ) -> Checked {
        let mut shared = None;
        for check in &spec.checks {
            let checked = match (check, settings) {
                (Check::Builtin(BuiltinCheck::NotOpen), UnitSettings::Device { path }) => {
                    not_open(path, ctx)
                }
                (Check::Builtin(b), _) => Checked::same(self.builtin(*b, settings)),
                (Check::Custom { command }, _) => {
                    Checked::same(self.custom(command, ids, settings))
                }
            };
            if shared.is_none() && checked.shared != HealthResult::Healthy {
                shared = Some(checked.shared);
            }
            if checked.result != HealthResult::Healthy {
                return Checked {
                    shared: shared.unwrap_or_else(|| checked.result.clone()),
                    result: checked.result,
                };
            }
        }
        Checked {
            result: HealthResult::Healthy,
            shared: shared.unwrap_or(HealthResult::Healthy),
        }
    }

    fn builtin(&self, check: BuiltinCheck, settings: &UnitSettings) -> HealthResult {
        match (check, settings) {
            (BuiltinCheck::None, _) => HealthResult::Healthy,
            (BuiltinCheck::Exists, UnitSettings::Device { path }) => exists(path),
            (BuiltinCheck::Accessible, UnitSettings::Device { path }) => accessible(path),
            (BuiltinCheck::TcpConnect, UnitSettings::Service { host, port, .. }) => {
                self.tcp_connect(host, *port)
            }
            (BuiltinCheck::PortFree, UnitSettings::Service { host, port, .. }) => {
                port_free(host, *port)
            }
            (
                BuiltinCheck::Http,
                UnitSettings::Service {
                    scheme, host, port, ..
                },
            ) => self.http(scheme.as_deref(), host, *port),
            _ => unhealthy("check does not apply to this unit"),
        }
    }

    fn tcp_connect(&self, host: &str, port: u16) -> HealthResult {
        let host = host.to_owned();
        connect_within(
            move || {
                (host.as_str(), port)
                    .to_socket_addrs()
                    .map(Iterator::collect)
            },
            self.timeout,
        )
    }

    fn http(&self, scheme: Option<&str>, host: &str, port: u16) -> HealthResult {
        if scheme.is_some_and(|s| !s.eq_ignore_ascii_case("http")) {
            return unhealthy(format!("{} not supported", scheme.unwrap_or_default()));
        }
        let rt = match runtime() {
            Ok(rt) => rt,
            Err(e) => return unhealthy(format!("http error: {e}")),
        };
        let timeout = self.timeout;
        let fetch = async move { tokio::time::timeout(timeout, http_get_status(host, port)).await };
        match rt.block_on(fetch) {
            Err(_) => unhealthy("timeout"),
            Ok(Err(e)) => unhealthy(format!("http error: {e}")),
            Ok(Ok(status)) if status.is_success() => HealthResult::Healthy,
            Ok(Ok(status)) => unhealthy(format!("http status {}", status.as_u16())),
        }
    }

    /// Run `sh -c command`. Settings reach it only as environment variables.
    fn custom(&self, command: &str, ids: Option<Ids<'_>>, settings: &UnitSettings) -> HealthResult {
        let mut cmd = Command::new("sh");
        // An explicit environment: the daemon's variables a check may need,
        // the unit's settings and its ids, and nothing else.
        cmd.arg("-c")
            .arg(command)
            .env_clear()
            .envs(std::env::vars_os().filter(|(k, _)| crate::config::inherited_env_var(k)))
            .envs(settings.env_vars())
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            // Own process group, so a timeout kills the whole tree.
            .process_group(0);
        if let Some(ids) = ids {
            cmd.env("CLERK_RESOURCE", ids.resource.as_str())
                .env("CLERK_UNIT", ids.unit.as_str());
        }
        let (mut child, _tracked) = match spawn_tracked(&mut cmd) {
            Ok(spawned) => spawned,
            Err(e) => return unhealthy(format!("cannot run command: {e}")),
        };
        let stderr_rx = capture_stderr(&mut child);
        let deadline = Instant::now() + self.timeout;
        let status = loop {
            match child.try_wait() {
                Ok(Some(status)) => break status,
                Ok(None) if Instant::now() >= deadline => {
                    kill_group(&child);
                    let _ = child.wait();
                    return unhealthy("timeout");
                }
                Ok(None) => thread::sleep(Duration::from_millis(10)),
                Err(e) => {
                    kill_group(&child);
                    let _ = child.wait();
                    return unhealthy(format!("cannot wait for command: {e}"));
                }
            }
        };
        if status.success() {
            return HealthResult::Healthy;
        }
        // A background grandchild may keep the pipe open; do not wait for it.
        let stderr = stderr_rx
            .recv_timeout(Duration::from_millis(200))
            .unwrap_or_default();
        let stderr = stderr.trim();
        if stderr.is_empty() {
            unhealthy(format!("command failed ({status})"))
        } else {
            unhealthy(stderr)
        }
    }
}

/// Resolve with `resolve`, then connect to the addresses in turn, all
/// within one `budget`. Resolution runs on a helper thread so that a slow
/// resolver cannot hold the caller past the budget (the thread is left to
/// finish on its own); each connect gets only the time that is left.
fn connect_within<F>(resolve: F, budget: Duration) -> HealthResult
where
    F: FnOnce() -> io::Result<Vec<SocketAddr>> + Send + 'static,
{
    let deadline = Instant::now() + budget;
    let (tx, rx) = mpsc::channel();
    let spawned = thread::Builder::new()
        .name("clerk-resolve".to_owned())
        .spawn(move || {
            // The receiver may have given up; nothing to do then.
            let _ = tx.send(resolve());
        });
    if spawned.is_err() {
        return unhealthy("connect failed");
    }
    let Ok(Ok(addrs)) = rx.recv_timeout(budget) else {
        return unhealthy("connect failed");
    };
    for addr in addrs {
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            break;
        }
        if TcpStream::connect_timeout(&addr, left).is_ok() {
            return HealthResult::Healthy;
        }
    }
    unhealthy("connect failed")
}

/// Read the child's stderr on a helper thread; yields at most 1 KiB of text.
fn capture_stderr(child: &mut Child) -> mpsc::Receiver<String> {
    let (tx, rx) = mpsc::channel();
    if let Some(mut pipe) = child.stderr.take() {
        thread::spawn(move || {
            let mut kept = Vec::new();
            let mut buf = [0u8; 4096];
            // Keep reading after the limit so the child never blocks on a
            // full pipe.
            while let Ok(n) = pipe.read(&mut buf) {
                if n == 0 {
                    break;
                }
                let room = STDERR_LIMIT.saturating_sub(kept.len());
                kept.extend_from_slice(&buf[..n.min(room)]);
            }
            let _ = tx.send(String::from_utf8_lossy(&kept).into_owned());
        });
    }
    rx
}

fn kill_group(child: &Child) {
    let Ok(pid) = libc::pid_t::try_from(child.id()) else {
        return;
    };
    // SAFETY: `kill` has no memory-safety preconditions. The negative pid
    // addresses the process group created for this child via `process_group(0)`.
    unsafe {
        libc::kill(-pid, libc::SIGKILL);
    }
}

/// The message of a failed `exists` check: the device is not there.
pub const PATH_MISSING: &str = "path missing";

/// How the message of a failed `not-open` check starts.
pub const OPEN_BY: &str = "open by ";

/// True when something exists at `path` (following symlinks).
#[must_use]
pub fn path_exists(path: &Path) -> bool {
    fs::metadata(path).is_ok()
}

fn exists(path: &Path) -> HealthResult {
    if path_exists(path) {
        HealthResult::Healthy
    } else {
        unhealthy(PATH_MISSING)
    }
}

fn accessible(path: &Path) -> HealthResult {
    // access(2), never open(2): opening a USB serial node toggles DTR/RTS,
    // which resets ESP32 boards on every check.
    let Ok(cpath) = CString::new(path.as_os_str().as_bytes()) else {
        return unhealthy("not accessible: path contains NUL");
    };
    // SAFETY: `cpath` is a valid NUL-terminated string that outlives the call.
    let rc = unsafe { libc::faccessat(libc::AT_FDCWD, cpath.as_ptr(), libc::R_OK | libc::W_OK, 0) };
    if rc == 0 {
        HealthResult::Healthy
    } else {
        unhealthy(format!("not accessible: {}", io::Error::last_os_error()))
    }
}

/// Fails while any process holds `path` open, naming every opener (pid and
/// command) and nothing of whose it is: that text is shared. For the
/// requester in `ctx` it passes when every opener is its own.
fn not_open(path: &Path, ctx: &HealthContext) -> Checked {
    let Ok(openers) = openers(path, ctx) else {
        return Checked::same(unhealthy("cannot list processes"));
    };
    if openers.is_empty() {
        return Checked::same(HealthResult::Healthy);
    }
    let named: Vec<String> = openers
        .iter()
        .map(|o| format!("pid {} ({})", o.pid, o.command))
        .collect();
    let shared = unhealthy(format!("{OPEN_BY}{}", named.join(", ")));
    let result = if openers.iter().all(|o| o.own) {
        HealthResult::Healthy
    } else {
        shared.clone()
    };
    Checked { result, shared }
}

/// The processes holding `path` open, in pid order. This process is never
/// one. Each is `own` when it is, or descends from, the requester's host or
/// one of its benches in `ctx` that is running (same pid, start time and
/// boot). Other users' processes whose open files cannot be read are not
/// seen; nothing at `path` has no openers.
///
/// # Errors
/// [`io::Error`] when the processes cannot be listed.
pub fn openers(path: &Path, ctx: &HealthContext) -> io::Result<Vec<Opener>> {
    let Ok(target) = fs::metadata(path) else {
        // Nothing to hold open.
        return Ok(Vec::new());
    };
    let targets = Targets::of(path, &target);
    let roots: Vec<u32> = ctx
        .host
        .iter()
        .chain(&ctx.benches)
        .filter(|h| liveness::host_alive(h))
        .map(|h| h.pid)
        .collect();
    let this = std::process::id();
    let mut found = Vec::new();
    for pid in platform::pids()? {
        if pid == this {
            continue;
        }
        // Other users' open files are unreadable: skip silently.
        let Some(mut files) = platform::open_files(pid) else {
            continue;
        };
        if files.any(|file| holds(&file, &targets)) {
            found.push(Opener {
                pid,
                command: liveness::command_name(pid).unwrap_or_default(),
                own: roots.iter().any(|root| descends(pid, *root, parent_of))
                    || ctx
                        .session_id
                        .as_deref()
                        .is_some_and(|mine| session_of(pid).as_deref() == Some(mine)),
                another_session: false,
            });
        }
    }
    found.sort_by_key(|o| o.pid);
    Ok(found)
}

/// What an open file must be to hold the checked path open.
struct Targets {
    /// `(st_dev, st_ino)` of the checked path.
    file: (u64, u64),
    /// Its device number, when it is a character or block device.
    rdev: Option<u64>,
    /// The other name of the same device node (macOS `cu`/`tty` pairs).
    twin: Option<TwinTarget>,
}

/// A twin's path and, when it exists, what its metadata says.
struct TwinTarget {
    path: PathBuf,
    file: Option<(u64, u64)>,
    rdev: Option<u64>,
}

impl Targets {
    /// The targets of `path`, whose metadata is `meta`, plus its twin's.
    fn of(path: &Path, meta: &fs::Metadata) -> Self {
        Self::of_with(path, meta, |p: &Path| fs::canonicalize(p))
    }

    /// [`Targets::of`] with the symlink resolver given. `meta` follows a
    /// link, so the twin is that of the node `path` resolves to (`path`
    /// itself when it cannot be resolved).
    fn of_with(
        path: &Path,
        meta: &fs::Metadata,
        resolve: impl Fn(&Path) -> io::Result<PathBuf>,
    ) -> Self {
        let resolved = resolve(path).unwrap_or_else(|_| path.to_path_buf());
        let twin = platform::twin(&resolved).map(|twin_path| {
            let twin_meta = fs::metadata(&twin_path).ok();
            TwinTarget {
                file: twin_meta.as_ref().map(|m| (m.dev(), m.ino())),
                rdev: twin_meta.as_ref().and_then(device_number),
                path: twin_path,
            }
        });
        Self {
            file: (meta.dev(), meta.ino()),
            rdev: device_number(meta),
            twin,
        }
    }
}

/// The device number of a character or block device.
fn device_number(meta: &fs::Metadata) -> Option<u64> {
    let ft = meta.file_type();
    (ft.is_char_device() || ft.is_block_device()).then(|| meta.rdev())
}

/// Whether `file` holds a target open: the same file, or, for a device, a
/// device node with the same device number; or the twin's path, file or
/// device number.
fn holds(file: &OpenFile, targets: &Targets) -> bool {
    let same_file = (file.dev, file.ino) == targets.file;
    let same_device = targets.rdev.is_some() && file.rdev == targets.rdev;
    let same_twin = targets.twin.as_ref().is_some_and(|twin| {
        file.path.as_deref() == Some(twin.path.as_path())
            || twin.file == Some((file.dev, file.ino))
            || (twin.rdev.is_some() && file.rdev == twin.rdev)
    });
    same_file || same_device || same_twin
}

/// The variable naming a Claude Code session in its processes'
/// environments; a process started by an agent inherits it.
const SESSION_VAR: &str = "CLAUDE_CODE_SESSION_ID";

/// The agent session process `pid` was started by: the
/// `CLAUDE_CODE_SESSION_ID` its environment carries. `None` when it
/// carries none, or its environment cannot be read (another user's
/// process, one gone).
#[must_use]
pub fn session_of(pid: u32) -> Option<String> {
    session_in(&platform::environ(pid)?)
}

/// The non-empty `CLAUDE_CODE_SESSION_ID` in `environ`, NUL-separated
/// `KEY=value` entries as [`platform::environ`] gives them.
fn session_in(environ: &[u8]) -> Option<String> {
    environ
        .split(|b| *b == 0)
        .find_map(|entry| {
            entry
                .strip_prefix(SESSION_VAR.as_bytes())?
                .strip_prefix(b"=")
        })
        .filter(|value| !value.is_empty())
        .map(|value| String::from_utf8_lossy(value).into_owned())
}

/// Whether process `pid` is `host` or descends from it, while `host`
/// runs (same pid, start time and boot). An ancestry that cannot be read
/// does not descend.
#[must_use]
pub fn descends_from(pid: u32, host: &Host) -> bool {
    liveness::host_alive(host) && descends(pid, host.pid, parent_of)
}

/// Most parent links followed before a walk gives up: no real process tree
/// is this deep, so only a loop (pids reused mid-walk) gets there.
const MAX_ANCESTRY: usize = 4096;

/// Whether `pid` is `host_pid` or descends from it, following `parent`
/// links up to pid 1. A link that cannot be read (another user's process,
/// one gone mid-walk) ends the walk: not a descendant.
fn descends(pid: u32, host_pid: u32, parent: impl Fn(u32) -> Option<u32>) -> bool {
    let mut current = pid;
    for _ in 0..MAX_ANCESTRY {
        if current == host_pid {
            return true;
        }
        if current <= 1 {
            return false;
        }
        match parent(current) {
            Some(next) => current = next,
            None => return false,
        }
    }
    false
}

/// The parent pid of process `pid`.
fn parent_of(pid: u32) -> Option<u32> {
    platform::process(pid).map(|p| p.parent)
}

fn port_free(host: &str, port: u16) -> HealthResult {
    // std's TcpListener::bind sets SO_REUSEADDR on Unix, so sockets lingering
    // in TIME_WAIT do not count as "in use"; only a live listener does.
    match TcpListener::bind((host, port)) {
        Ok(_) => HealthResult::Healthy,
        Err(e) if e.kind() == io::ErrorKind::AddrInUse => unhealthy("port in use"),
        Err(e) => unhealthy(format!("bind failed: {e}")),
    }
}

/// Ends a task when dropped: the runtime outlives the check, and a
/// connection must not.
struct AbortOnDrop<T>(JoinHandle<T>);

impl<T> Drop for AbortOnDrop<T> {
    fn drop(&mut self) {
        self.0.abort();
    }
}

/// A plain HTTP/1.1 `GET /`; yields the response status.
async fn http_get_status(host: &str, port: u16) -> Result<hyper::StatusCode, String> {
    let stream = tokio::net::TcpStream::connect((host, port))
        .await
        .map_err(|e| e.to_string())?;
    let (mut sender, conn) = hyper::client::conn::http1::handshake(TokioIo::new(stream))
        .await
        .map_err(|e| e.to_string())?;
    let _conn = AbortOnDrop(tokio::spawn(conn));
    let req = Request::get("/")
        .header(hyper::header::HOST, host_header(host, port))
        .body(Empty::<Bytes>::new())
        .map_err(|e| e.to_string())?;
    let resp = sender.send_request(req).await.map_err(|e| e.to_string())?;
    Ok(resp.status())
}

/// `host:port`, with an IPv6 literal bracketed.
fn host_header(host: &str, port: u16) -> String {
    if host.contains(':') && !host.starts_with('[') {
        format!("[{host}]:{port}")
    } else {
        format!("{host}:{port}")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const BUDGET: Duration = Duration::from_secs(1);
    const SLACK: Duration = Duration::from_millis(500);

    /// TEST-NET addresses: never routed, so a connect hangs until timed out.
    fn blackholes() -> Vec<SocketAddr> {
        vec![
            "192.0.2.1:9".parse().unwrap(),
            "198.51.100.7:9".parse().unwrap(),
        ]
    }

    #[test]
    fn tcp_connect_budget_covers_every_resolved_address() {
        let started = Instant::now();
        let r = connect_within(|| Ok(blackholes()), BUDGET);
        assert_eq!(r, unhealthy("connect failed"));
        assert!(
            started.elapsed() < BUDGET + SLACK,
            "{:?}",
            started.elapsed()
        );
    }

    #[test]
    fn tcp_connect_budget_covers_a_slow_resolver() {
        let started = Instant::now();
        let r = connect_within(
            || {
                thread::sleep(Duration::from_secs(3));
                Ok(blackholes())
            },
            BUDGET,
        );
        assert_eq!(r, unhealthy("connect failed"));
        assert!(
            started.elapsed() < BUDGET + SLACK,
            "{:?}",
            started.elapsed()
        );
    }

    #[test]
    fn the_session_variable_names_the_session() {
        let environ = b"PATH=/bin\0CLAUDE_CODE_SESSION_ID=s1\0HOME=/h\0";
        assert_eq!(session_in(environ), Some("s1".to_owned()));
    }

    #[test]
    fn an_environment_without_it_names_none() {
        assert_eq!(session_in(b"PATH=/bin\0HOME=/h\0"), None);
    }

    #[test]
    fn an_empty_session_variable_names_none() {
        assert_eq!(session_in(b"CLAUDE_CODE_SESSION_ID=\0"), None);
    }

    #[test]
    fn a_longer_variable_name_is_not_the_session_variable() {
        assert_eq!(session_in(b"XCLAUDE_CODE_SESSION_ID=s1\0"), None);
        assert_eq!(session_in(b"CLAUDE_CODE_SESSION_ID_X=s1\0"), None);
    }

    /// Parent links as `(child, parent)` pairs; any other pid's
    /// parent cannot be read.
    fn links(pairs: &[(u32, u32)]) -> impl Fn(u32) -> Option<u32> + '_ {
        move |pid| pairs.iter().find(|(c, _)| *c == pid).map(|(_, p)| *p)
    }

    #[test]
    fn a_descendant_of_the_host_descends_from_it() {
        assert!(descends(30, 10, links(&[(30, 20), (20, 10), (10, 1)])));
    }

    #[test]
    fn the_host_itself_counts_as_descending() {
        assert!(descends(10, 10, links(&[])));
    }

    #[test]
    fn a_chain_reaching_pid_1_without_the_host_does_not_descend() {
        assert!(!descends(30, 10, links(&[(30, 20), (20, 1)])));
    }

    /// Another user's process, or one gone mid-walk: someone else's.
    #[test]
    fn an_unreadable_step_does_not_descend() {
        assert!(!descends(30, 10, links(&[(30, 20)])));
    }

    #[test]
    fn an_unreadable_opener_does_not_descend() {
        assert!(!descends(30, 10, links(&[])));
    }

    #[test]
    fn a_parent_loop_does_not_descend() {
        assert!(!descends(30, 10, links(&[(30, 20), (20, 30)])));
    }

    /// The targets of a regular file `(dev, ino)`, or of a device numbered
    /// `rdev` there.
    fn targets(file: (u64, u64), rdev: Option<u64>) -> Targets {
        Targets {
            file,
            rdev,
            twin: None,
        }
    }

    fn open_file(dev: u64, ino: u64, rdev: Option<u64>) -> OpenFile {
        OpenFile {
            dev,
            ino,
            rdev,
            path: None,
        }
    }

    #[test]
    fn the_same_file_is_held() {
        assert!(holds(&open_file(1, 2, None), &targets((1, 2), None)));
    }

    #[test]
    fn a_device_node_with_the_same_rdev_is_held() {
        assert!(holds(
            &open_file(5, 9, Some(77)),
            &targets((1, 2), Some(77))
        ));
    }

    #[test]
    fn an_unrelated_file_is_not_held() {
        assert!(!holds(&open_file(1, 3, None), &targets((1, 2), None)));
        assert!(!holds(
            &open_file(5, 9, Some(78)),
            &targets((1, 2), Some(77))
        ));
    }

    #[cfg(target_os = "macos")]
    mod on_a_twin {
        use super::*;

        fn with_twin(path: &str) -> Targets {
            Targets {
                twin: Some(TwinTarget {
                    path: PathBuf::from(path),
                    file: None,
                    rdev: None,
                }),
                ..targets((1, 2), Some(77))
            }
        }

        #[test]
        fn a_file_at_the_twin_path_is_held() {
            let file = OpenFile {
                path: Some(PathBuf::from("/dev/tty.usbserial-1")),
                ..open_file(9, 9, Some(5))
            };
            assert!(holds(&file, &with_twin("/dev/tty.usbserial-1")));
        }

        #[test]
        fn a_file_at_another_path_is_not_held() {
            let file = OpenFile {
                path: Some(PathBuf::from("/dev/tty.other")),
                ..open_file(9, 9, Some(5))
            };
            assert!(!holds(&file, &with_twin("/dev/tty.usbserial-1")));
        }

        /// A link to `/dev/tty.<rest>` is held through `/dev/cu.<rest>`,
        /// the twin of the node it resolves to.
        #[test]
        fn a_link_takes_the_twin_of_the_node_it_resolves_to() {
            let meta = fs::metadata(".").unwrap();
            let t = Targets::of_with(Path::new("/tmp/board"), &meta, |_: &Path| {
                Ok(PathBuf::from("/dev/tty.usbserial-test"))
            });
            let twin = t.twin.as_ref().map(|twin| twin.path.as_path());
            assert_eq!(twin, Some(Path::new("/dev/cu.usbserial-test")));
            let file = OpenFile {
                path: Some(PathBuf::from("/dev/cu.usbserial-test")),
                ..open_file(9, 9, None)
            };
            assert!(holds(&file, &t));
        }

        #[test]
        fn the_twin_file_or_device_number_is_held() {
            let t = Targets {
                twin: Some(TwinTarget {
                    path: PathBuf::from("/dev/tty.x"),
                    file: Some((3, 4)),
                    rdev: Some(88),
                }),
                ..targets((1, 2), Some(77))
            };
            assert!(holds(&open_file(3, 4, None), &t));
            assert!(holds(&open_file(9, 9, Some(88)), &t));
        }
    }

    #[test]
    fn a_device_number_counts_only_for_a_device_target() {
        assert!(!holds(&open_file(5, 9, None), &targets((1, 2), None)));
    }

    mod session_of {
        use super::*;

        /// `sleep 30` with `env` applied, killed and reaped when dropped.
        struct Sleeper(Child);

        impl Sleeper {
            /// Spawns it and waits until it has exec'd `sleep` and its
            /// arguments are readable (so its environment is too).
            fn spawn(env: impl FnOnce(&mut Command) -> &mut Command) -> Self {
                let mut cmd = Command::new("sleep");
                cmd.arg("30");
                let kid = Self(env(&mut cmd).spawn().unwrap());
                let pid = kid.0.id();
                let deadline = Instant::now() + Duration::from_secs(5);
                while !(platform::process(pid).is_some_and(|p| p.command == "sleep")
                    && platform::args(pid).is_some_and(|args| !args.is_empty()))
                {
                    assert!(Instant::now() < deadline, "sleep never started");
                    thread::sleep(Duration::from_millis(10));
                }
                kid
            }
        }

        impl Drop for Sleeper {
            fn drop(&mut self) {
                let _ = self.0.kill();
                let _ = self.0.wait();
            }
        }

        mod on_a_child_with_the_session_variable {
            use super::*;

            #[test]
            fn returns_it() {
                let kid = Sleeper::spawn(|c| c.env(SESSION_VAR, "s-test"));
                assert_eq!(session_of(kid.0.id()), Some("s-test".into()));
            }
        }

        mod on_a_child_without_it {
            use super::*;

            #[test]
            fn is_none() {
                let kid = Sleeper::spawn(|c| c.env_remove(SESSION_VAR));
                assert_eq!(session_of(kid.0.id()), None);
            }
        }
    }

    #[test]
    fn tcp_connect_still_reaches_a_listener() {
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = l.local_addr().unwrap();
        assert_eq!(
            connect_within(move || Ok(vec![addr]), BUDGET),
            HealthResult::Healthy
        );
    }
}
