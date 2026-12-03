//! Behaviour tests for health checks.

use std::fs;
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::thread;
use std::time::{Duration, Instant};

use leclerk::health::{self, Checked, HealthChecker, HealthContext, HealthResult, Opener};
use leclerk::model::{
    BuiltinCheck, Check, HealthSpec, Host, ResourceId, ServiceMode, UnitId, UnitSettings,
};
use leclerk::platform;
use leclerk::scheduler::checks::{CHECK_CONCURRENCY, CheckJob, CheckPool, CheckTicket};
use leclerk::scheduler::{HealthProbe, liveness};

fn checker() -> HealthChecker {
    HealthChecker::new(Duration::from_secs(1))
}

fn spec(checks: Vec<Check>) -> HealthSpec {
    HealthSpec { checks }
}

fn builtin(c: BuiltinCheck) -> Check {
    Check::Builtin(c)
}

fn custom(cmd: &str) -> Check {
    Check::Custom {
        command: cmd.to_owned(),
    }
}

fn run(checks: Vec<Check>, settings: &UnitSettings) -> HealthResult {
    checker().check(&spec(checks), settings)
}

fn device(path: &Path) -> UnitSettings {
    UnitSettings::Device {
        path: path.to_path_buf(),
    }
}

fn service(port: u16, scheme: Option<&str>) -> UnitSettings {
    UnitSettings::Service {
        mode: ServiceMode::Connect,
        scheme: scheme.map(str::to_owned),
        host: "127.0.0.1".into(),
        port,
        service_id: None,
    }
}

fn unhealthy(r: HealthResult) -> String {
    match r {
        HealthResult::Unhealthy(m) => m,
        HealthResult::Healthy => panic!("expected Unhealthy"),
    }
}

fn free_port() -> u16 {
    TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port()
}

mod device_exists {
    use super::*;

    #[test]
    fn healthy_when_path_exists() {
        let f = tempfile::NamedTempFile::new().unwrap();
        let r = run(vec![builtin(BuiltinCheck::Exists)], &device(f.path()));
        assert_eq!(r, HealthResult::Healthy);
    }

    #[test]
    fn unhealthy_when_path_missing() {
        let d = tempfile::tempdir().unwrap();
        let r = run(
            vec![builtin(BuiltinCheck::Exists)],
            &device(&d.path().join("nope")),
        );
        assert_eq!(unhealthy(r), "path missing");
    }
}

mod device_accessible {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    #[test]
    fn healthy_when_openable_read_write() {
        let f = tempfile::NamedTempFile::new().unwrap();
        let r = run(vec![builtin(BuiltinCheck::Accessible)], &device(f.path()));
        assert_eq!(r, HealthResult::Healthy);
    }

    fn euid_is_root() -> bool {
        // SAFETY: geteuid has no preconditions.
        unsafe { libc::geteuid() == 0 }
    }

    #[test]
    fn unhealthy_when_not_openable() {
        if euid_is_root() {
            eprintln!("SKIPPED: root bypasses file permissions");
            return;
        }
        let f = tempfile::NamedTempFile::new().unwrap();
        fs::set_permissions(f.path(), fs::Permissions::from_mode(0o400)).unwrap();
        let r = run(vec![builtin(BuiltinCheck::Accessible)], &device(f.path()));
        assert!(unhealthy(r).starts_with("not accessible"));
    }

    #[test]
    fn healthy_for_fifo_without_reader_proving_no_open() {
        use std::ffi::CString;
        use std::os::unix::ffi::OsStrExt;
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join("fifo");
        let c = CString::new(p.as_os_str().as_bytes()).unwrap();
        // SAFETY: valid NUL-terminated path.
        assert_eq!(unsafe { libc::mkfifo(c.as_ptr(), 0o600) }, 0);
        // open(O_WRONLY|O_NONBLOCK) would fail with ENXIO here.
        let r = run(vec![builtin(BuiltinCheck::Accessible)], &device(&p));
        assert_eq!(r, HealthResult::Healthy);
    }
}

mod service_tcp_connect {
    use super::*;

    #[test]
    fn healthy_with_listening_port() {
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = l.local_addr().unwrap().port();
        let r = run(
            vec![builtin(BuiltinCheck::TcpConnect)],
            &service(port, None),
        );
        assert_eq!(r, HealthResult::Healthy);
    }

    #[test]
    fn gives_up_on_an_unroutable_address_within_the_timeout() {
        let blackhole = UnitSettings::Service {
            mode: ServiceMode::Connect,
            scheme: None,
            // TEST-NET-1: never routed, so the connect hangs until timed out.
            host: "192.0.2.1".into(),
            port: 9,
            service_id: None,
        };
        let started = Instant::now();
        let r = run(vec![builtin(BuiltinCheck::TcpConnect)], &blackhole);
        assert_eq!(unhealthy(r), "connect failed");
        assert!(
            started.elapsed() < Duration::from_millis(1500),
            "{:?}",
            started.elapsed()
        );
    }

    #[test]
    fn unhealthy_with_nothing_listening() {
        let r = run(
            vec![builtin(BuiltinCheck::TcpConnect)],
            &service(free_port(), None),
        );
        assert_eq!(unhealthy(r), "connect failed");
    }
}

mod service_port_free {
    use super::*;

    #[test]
    fn healthy_when_port_unbound() {
        let r = run(
            vec![builtin(BuiltinCheck::PortFree)],
            &service(free_port(), None),
        );
        assert_eq!(r, HealthResult::Healthy);
    }

    #[test]
    fn unhealthy_when_port_bound() {
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = l.local_addr().unwrap().port();
        let r = run(vec![builtin(BuiltinCheck::PortFree)], &service(port, None));
        assert_eq!(unhealthy(r), "port in use");
    }
}

mod service_http {
    use super::*;
    use std::convert::Infallible;

    use bytes::Bytes;
    use http_body_util::Full;
    use hyper::service::service_fn;
    use hyper::{Response, StatusCode};
    use hyper_util::rt::TokioIo;

    /// Serve fixed `status` on a port-0 listener from a background thread.
    fn serve(status: StatusCode) -> u16 {
        let std_l = TcpListener::bind("127.0.0.1:0").unwrap();
        std_l.set_nonblocking(true).unwrap();
        let port = std_l.local_addr().unwrap().port();
        thread::spawn(move || {
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap();
            rt.block_on(async move {
                let l = tokio::net::TcpListener::from_std(std_l).unwrap();
                loop {
                    let (s, _) = l.accept().await.unwrap();
                    tokio::spawn(async move {
                        let svc = service_fn(move |_req| async move {
                            Ok::<_, Infallible>(
                                Response::builder()
                                    .status(status)
                                    .body(Full::new(Bytes::from_static(b"hi")))
                                    .unwrap(),
                            )
                        });
                        let _ = hyper::server::conn::http1::Builder::new()
                            .serve_connection(TokioIo::new(s), svc)
                            .await;
                    });
                }
            });
        });
        port
    }

    #[test]
    fn healthy_on_2xx() {
        let port = serve(StatusCode::OK);
        let r = run(vec![builtin(BuiltinCheck::Http)], &service(port, None));
        assert_eq!(r, HealthResult::Healthy);
    }

    #[test]
    fn unhealthy_with_status_on_non_2xx() {
        let port = serve(StatusCode::SERVICE_UNAVAILABLE);
        let r = run(vec![builtin(BuiltinCheck::Http)], &service(port, None));
        assert!(unhealthy(r).contains("503"));
    }

    #[test]
    fn unhealthy_with_error_when_no_answer() {
        let r = run(
            vec![builtin(BuiltinCheck::Http)],
            &service(free_port(), None),
        );
        assert!(unhealthy(r).starts_with("http error"));
    }

    #[test]
    fn unhealthy_for_https_scheme() {
        let port = serve(StatusCode::OK);
        let r = run(
            vec![builtin(BuiltinCheck::Http)],
            &service(port, Some("https")),
        );
        assert_eq!(unhealthy(r), "https not supported");
    }
}

/// Wait until `pid`, a shell that said it is ready, has run `exec sleep`.
fn until_sleeping(pid: u32) {
    let deadline = Instant::now() + Duration::from_secs(5);
    while platform::process(pid).is_none_or(|p| p.command != "sleep") {
        assert!(Instant::now() < deadline, "{pid} never ran sleep");
        thread::sleep(Duration::from_millis(10));
    }
}

mod device_not_open {
    use super::*;

    fn holder(path: &Path) -> Child {
        Command::new("sh")
            .arg("-c")
            .arg("exec 3<\"$1\"; echo ready; exec sleep 30")
            .arg("sh")
            .arg(path)
            .stdout(Stdio::piped())
            .spawn()
            .unwrap()
    }

    fn wait_ready(child: &mut Child) {
        use std::io::Read;
        let mut byte = [0u8; 1];
        child
            .stdout
            .as_mut()
            .unwrap()
            .read_exact(&mut byte)
            .unwrap();
        until_sleeping(child.id());
    }

    #[test]
    fn unhealthy_naming_pid_while_held_then_healthy_after() {
        let f = tempfile::NamedTempFile::new().unwrap();
        let mut child = holder(f.path());
        wait_ready(&mut child);
        let s = device(f.path());

        let msg = unhealthy(run(vec![builtin(BuiltinCheck::NotOpen)], &s));
        assert!(
            msg.starts_with(&format!("open by pid {} (", child.id())),
            "{msg}"
        );

        child.kill().unwrap();
        child.wait().unwrap();
        assert_eq!(
            run(vec![builtin(BuiltinCheck::NotOpen)], &s),
            HealthResult::Healthy
        );
    }

    #[test]
    fn healthy_when_nobody_holds_it() {
        let f = tempfile::NamedTempFile::new().unwrap();
        // This test process itself holds `f` open; the check must ignore it.
        let r = run(vec![builtin(BuiltinCheck::NotOpen)], &device(f.path()));
        assert_eq!(r, HealthResult::Healthy);
    }
}

/// `not-open` for a request from an agent whose host (its Claude Code
/// process) is this test process.
mod not_open {
    use std::io::Read;

    use super::*;

    /// This test process, as the requesting agent's host.
    fn this_host() -> Host {
        let pid = std::process::id();
        Host {
            pid,
            start_time: liveness::start_time(pid).unwrap(),
            boot_id: liveness::boot_id(),
        }
    }

    fn hosted_by(host: Host) -> HealthContext {
        HealthContext {
            host: Some(host),
            benches: Vec::new(),
            session_id: None,
        }
    }

    fn checked_for(ctx: &HealthContext, path: &Path) -> Checked {
        checker().check_unit_for(
            &spec(vec![builtin(BuiltinCheck::NotOpen)]),
            &ResourceId::parse("dev").unwrap(),
            &UnitId::parse("u1").unwrap(),
            &device(path),
            ctx,
        )
    }

    /// The result for the requester in `ctx`.
    fn not_open_for(ctx: &HealthContext, path: &Path) -> HealthResult {
        checked_for(ctx, path).result
    }

    /// A child of this process holding `path` open; killed on drop.
    struct Child(std::process::Child);

    impl Child {
        fn open(path: &Path) -> Self {
            let mut child = Command::new("sh")
                .arg("-c")
                .arg("exec 3<\"$1\"; echo ready; exec sleep 30")
                .arg("sh")
                .arg(path)
                .stdout(Stdio::piped())
                .spawn()
                .unwrap();
            let mut byte = [0u8; 1];
            child
                .stdout
                .as_mut()
                .unwrap()
                .read_exact(&mut byte)
                .unwrap();
            until_sleeping(child.id());
            Self(child)
        }

        fn pid(&self) -> u32 {
            self.0.id()
        }
    }

    impl Drop for Child {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }

    /// A process holding `path` open that does not descend from this
    /// process: a shell starts it in the background and exits, so it is
    /// re-parented. Killed on drop.
    struct Orphan(u32);

    impl Orphan {
        fn open(path: &Path) -> Self {
            Self::open_in(path, None)
        }

        /// As [`Orphan::open`], with `CLAUDE_CODE_SESSION_ID` set to
        /// `session` in its environment, or unset for `None`.
        fn open_in(path: &Path, session: Option<&str>) -> Self {
            let mut sh = Command::new("sh");
            match session {
                Some(id) => sh.env(SESSION_VAR, id),
                None => sh.env_remove(SESSION_VAR),
            };
            let out = sh
                .arg("-c")
                .arg("exec 3<\"$1\"; sleep 30 >/dev/null 2>&1 & echo $!")
                .arg("sh")
                .arg(path)
                .output()
                .unwrap();
            let pid: u32 = String::from_utf8(out.stdout)
                .unwrap()
                .trim()
                .parse()
                .unwrap();
            let deadline = Instant::now() + Duration::from_secs(5);
            while platform::process(pid).is_some_and(|p| p.command != "sleep") {
                assert!(Instant::now() < deadline, "the orphan never ran sleep");
                thread::sleep(Duration::from_millis(10));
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

    const SESSION_VAR: &str = "CLAUDE_CODE_SESSION_ID";

    /// The context of agent session `s1`, hosted by this process.
    fn session_s1() -> HealthContext {
        HealthContext {
            session_id: Some("s1".to_owned()),
            ..hosted_by(this_host())
        }
    }

    /// Live check 2026-11-16: a bench started with `&` is reparented away
    /// from the agent's host, but its environment still names the session.
    mod on_an_opener_that_inherited_the_requesting_session {
        use super::*;

        #[test]
        fn passes() {
            let f = tempfile::NamedTempFile::new().unwrap();
            let _orphan = Orphan::open_in(f.path(), Some("s1"));
            assert_eq!(not_open_for(&session_s1(), f.path()), HealthResult::Healthy);
        }

        #[test]
        fn reports_it_as_own() {
            let f = tempfile::NamedTempFile::new().unwrap();
            let orphan = Orphan::open_in(f.path(), Some("s1"));
            let openers = health::openers(f.path(), &session_s1()).unwrap();
            assert_eq!(openers.len(), 1);
            assert_eq!(openers[0].pid, orphan.0);
            assert!(openers[0].own, "{openers:?}");
        }
    }

    mod on_an_opener_of_another_session {
        use super::*;

        #[test]
        fn fails_naming_it() {
            let f = tempfile::NamedTempFile::new().unwrap();
            let orphan = Orphan::open_in(f.path(), Some("s2"));
            let msg = unhealthy(not_open_for(&session_s1(), f.path()));
            assert_eq!(msg, format!("open by pid {} (sleep)", orphan.0));
        }

        #[test]
        fn reports_it_as_not_own() {
            let f = tempfile::NamedTempFile::new().unwrap();
            let _orphan = Orphan::open_in(f.path(), Some("s2"));
            let openers = health::openers(f.path(), &session_s1()).unwrap();
            assert_eq!(openers.len(), 1);
            assert!(!openers[0].own, "{openers:?}");
        }
    }

    mod on_an_opener_naming_no_session {
        use super::*;

        #[test]
        fn fails_naming_it() {
            let f = tempfile::NamedTempFile::new().unwrap();
            let orphan = Orphan::open_in(f.path(), None);
            let msg = unhealthy(not_open_for(&session_s1(), f.path()));
            assert_eq!(msg, format!("open by pid {} (sleep)", orphan.0));
        }
    }

    mod on_an_unreadable_environment {
        use super::*;

        /// Pid 1's environment is another user's, unless run as root,
        /// when it carries no session; a pid not running has none.
        #[test]
        fn names_no_session() {
            assert_eq!(health::session_of(1), None);
            assert_eq!(health::session_of(u32::MAX - 1), None);
        }
    }

    mod on_openers_all_descending_from_the_requesting_host {
        use super::*;

        #[test]
        fn passes() {
            let f = tempfile::NamedTempFile::new().unwrap();
            let _a = Child::open(f.path());
            let _b = Child::open(f.path());
            assert_eq!(
                not_open_for(&hosted_by(this_host()), f.path()),
                HealthResult::Healthy
            );
        }

        /// What is recorded on the unit, for everyone to read, stays the
        /// verdict for nobody in particular.
        #[test]
        fn the_shared_result_still_names_them() {
            let f = tempfile::NamedTempFile::new().unwrap();
            let child = Child::open(f.path());
            assert_eq!(
                checked_for(&hosted_by(this_host()), f.path()).shared,
                HealthResult::Unhealthy(format!("open by pid {} (sleep)", child.pid()))
            );
        }

        #[test]
        fn reports_each_opener_as_own_with_its_pid_and_command() {
            let f = tempfile::NamedTempFile::new().unwrap();
            let child = Child::open(f.path());
            let openers = health::openers(f.path(), &hosted_by(this_host())).unwrap();
            assert_eq!(
                openers,
                vec![Opener {
                    pid: child.pid(),
                    command: "sleep".to_owned(),
                    own: true,
                    another_session: false,
                }]
            );
        }
    }

    mod on_an_opener_elsewhere {
        use super::*;

        #[test]
        fn fails_naming_its_pid_and_command() {
            let f = tempfile::NamedTempFile::new().unwrap();
            let orphan = Orphan::open(f.path());
            let msg = unhealthy(not_open_for(&hosted_by(this_host()), f.path()));
            assert_eq!(msg, format!("open by pid {} (sleep)", orphan.0));
        }

        #[test]
        fn reports_it_as_not_own() {
            let f = tempfile::NamedTempFile::new().unwrap();
            let orphan = Orphan::open(f.path());
            let openers = health::openers(f.path(), &hosted_by(this_host())).unwrap();
            assert_eq!(
                openers,
                vec![Opener {
                    pid: orphan.0,
                    command: "sleep".to_owned(),
                    own: false,
                    another_session: false,
                }]
            );
        }
    }

    mod on_an_own_opener_beside_one_elsewhere {
        use super::*;

        /// The text is recorded on the unit and read by every requester,
        /// so it says nothing of whose an opener is.
        #[test]
        fn fails_naming_both_in_pid_order_and_neither_as_own() {
            let f = tempfile::NamedTempFile::new().unwrap();
            let child = Child::open(f.path());
            let orphan = Orphan::open(f.path());
            let msg = unhealthy(not_open_for(&hosted_by(this_host()), f.path()));
            let (low, high) = (child.pid().min(orphan.0), child.pid().max(orphan.0));
            assert_eq!(
                msg,
                format!("open by pid {low} (sleep), pid {high} (sleep)")
            );
        }

        #[test]
        fn the_shared_result_is_the_same() {
            let f = tempfile::NamedTempFile::new().unwrap();
            let _child = Child::open(f.path());
            let _orphan = Orphan::open(f.path());
            let checked = checked_for(&hosted_by(this_host()), f.path());
            assert_eq!(checked.shared, checked.result);
        }
    }

    mod on_a_host_pid_with_another_start_time {
        use super::*;

        /// The pid was reused: the process at it is not the host.
        #[test]
        fn fails_for_a_child_of_that_pid() {
            let f = tempfile::NamedTempFile::new().unwrap();
            let child = Child::open(f.path());
            let mut host = this_host();
            host.start_time += 1;
            let msg = unhealthy(not_open_for(&hosted_by(host), f.path()));
            assert_eq!(msg, format!("open by pid {} (sleep)", child.pid()));
        }
    }

    mod on_a_host_from_another_boot {
        use super::*;

        #[test]
        fn fails_for_a_child_of_that_pid() {
            let f = tempfile::NamedTempFile::new().unwrap();
            let _child = Child::open(f.path());
            let mut host = this_host();
            host.boot_id = Some("another-boot".to_owned());
            assert_ne!(
                not_open_for(&hosted_by(host), f.path()),
                HealthResult::Healthy
            );
        }
    }

    mod on_a_request_with_no_host {
        use super::*;

        /// A person's request: no opener is its own.
        #[test]
        fn fails_for_a_child_of_this_process() {
            let f = tempfile::NamedTempFile::new().unwrap();
            let child = Child::open(f.path());
            let msg = unhealthy(not_open_for(&HealthContext::default(), f.path()));
            assert_eq!(msg, format!("open by pid {} (sleep)", child.pid()));
        }
    }

    /// Spec §13.3: a process holding another lease of the same session (a
    /// bench it handed one, §13.1) is the agent's own.
    mod on_an_opener_holding_another_lease_of_the_same_session {
        use super::*;

        /// The context of an agent whose host is elsewhere and whose
        /// bench is `bench`.
        fn with_bench(bench: Host) -> HealthContext {
            HealthContext {
                host: None,
                benches: vec![bench],
                session_id: None,
            }
        }

        fn bench_of(pid: u32) -> Host {
            Host {
                pid,
                start_time: liveness::start_time(pid).unwrap(),
                boot_id: liveness::boot_id(),
            }
        }

        #[test]
        fn passes() {
            let f = tempfile::NamedTempFile::new().unwrap();
            let orphan = Orphan::open(f.path());
            assert_eq!(
                not_open_for(&with_bench(bench_of(orphan.0)), f.path()),
                HealthResult::Healthy
            );
        }

        #[test]
        fn reports_it_as_own() {
            let f = tempfile::NamedTempFile::new().unwrap();
            let orphan = Orphan::open(f.path());
            let openers = health::openers(f.path(), &with_bench(bench_of(orphan.0))).unwrap();
            assert_eq!(openers.len(), 1);
            assert!(openers[0].own, "{openers:?}");
        }

        /// Review Focus: a pid reused is not the bench.
        #[test]
        fn fails_for_a_bench_pid_with_another_start_time() {
            let f = tempfile::NamedTempFile::new().unwrap();
            let orphan = Orphan::open(f.path());
            let mut bench = bench_of(orphan.0);
            bench.start_time += 1;
            let msg = unhealthy(not_open_for(&with_bench(bench), f.path()));
            assert_eq!(msg, format!("open by pid {} (sleep)", orphan.0));
        }
    }
}

mod none_and_lists {
    use super::*;

    #[test]
    fn none_is_healthy() {
        let s = UnitSettings::Generic {
            identity_key: "k".into(),
        };
        assert_eq!(
            run(vec![builtin(BuiltinCheck::None)], &s),
            HealthResult::Healthy
        );
    }

    #[test]
    fn list_stops_at_first_failure() {
        let d = tempfile::tempdir().unwrap();
        let r = run(
            vec![
                builtin(BuiltinCheck::Exists),
                builtin(BuiltinCheck::NotOpen),
                custom("touch \"$CLERK_UNIT_PATH.ran\""),
            ],
            &device(&d.path().join("nope")),
        );
        assert_eq!(unhealthy(r), "path missing");
        assert!(!d.path().join("nope.ran").exists());
    }

    #[test]
    fn list_is_healthy_when_every_entry_passes() {
        let f = tempfile::NamedTempFile::new().unwrap();
        let r = run(
            vec![
                builtin(BuiltinCheck::Exists),
                builtin(BuiltinCheck::NotOpen),
                custom("true"),
            ],
            &device(f.path()),
        );
        assert_eq!(r, HealthResult::Healthy);
    }
}

mod custom_command {
    use super::*;

    #[test]
    fn exit_zero_is_healthy_and_env_not_argv_carries_settings() {
        let dir = tempfile::tempdir().unwrap();
        let out = dir.path().join("out");
        let argv_out = dir.path().join("argv");
        let dev = dir.path().join("$(touch pwned)");
        let cmd = format!(
            "printf '%s' \"$CLERK_UNIT_PATH\" > {out}; \
             printf '%s|%s' \"$CLERK_RESOURCE\" \"$CLERK_UNIT\" > {out}.ids; \
             ps -ww -o args= -p $$ > {argv}",
            out = out.display(),
            argv = argv_out.display()
        );
        let r = checker().check_unit(
            &spec(vec![custom(&cmd)]),
            &ResourceId::parse("esp32").unwrap(),
            &UnitId::parse("u1").unwrap(),
            &device(&dev),
        );
        assert_eq!(r, HealthResult::Healthy);
        assert_eq!(fs::read_to_string(&out).unwrap(), dev.display().to_string());
        assert_eq!(
            fs::read_to_string(dir.path().join("out.ids")).unwrap(),
            "esp32|u1"
        );
        assert!(
            !fs::read_to_string(&argv_out)
                .unwrap()
                .contains(&dev.display().to_string())
        );
    }

    /// `cargo test` gives this process `CARGO_*` variables: a check does
    /// not inherit them, only the documented ones.
    #[test]
    fn runs_with_only_the_documented_variables() {
        let dir = tempfile::tempdir().unwrap();
        let seen = dir.path().join("env");
        let cmd = format!("env > {}", seen.display());
        let s = UnitSettings::Generic {
            identity_key: "k".into(),
        };
        let r = checker().check_unit(
            &spec(vec![custom(&cmd)]),
            &ResourceId::parse("esp32").unwrap(),
            &UnitId::parse("u1").unwrap(),
            &s,
        );
        assert_eq!(r, HealthResult::Healthy);
        let text = fs::read_to_string(&seen).unwrap();
        let names: Vec<&str> = text
            .lines()
            .filter_map(|l| l.split_once('=').map(|(k, _)| k))
            .collect();
        for name in &names {
            let allowed = matches!(
                *name,
                "HOME" | "PATH" | "LANG" | "RUST_LOG" | "PWD" | "SHLVL" | "_" | "OLDPWD"
            ) || name.starts_with("XDG_")
                || name.starts_with("CLERK_");
            assert!(allowed, "{name} leaked into the check: {names:?}");
        }
        assert!(names.contains(&"PATH"), "{names:?}");
        assert!(names.contains(&"CLERK_RESOURCE"), "{names:?}");
        assert!(names.contains(&"CLERK_UNIT_IDENTITY_KEY"), "{names:?}");
    }

    #[test]
    fn settings_are_never_executed() {
        let dir = tempfile::tempdir().unwrap();
        let pwned = dir.path().join("pwned");
        let key = format!("$(touch {})", pwned.display());
        let s = UnitSettings::Generic { identity_key: key };
        let r = run(vec![custom("test -n \"$CLERK_UNIT_IDENTITY_KEY\"")], &s);
        assert_eq!(r, HealthResult::Healthy);
        let dev = device(&PathBuf::from(format!("`touch {}`", pwned.display())));
        let r = run(vec![custom("echo \"$CLERK_UNIT_PATH\" >/dev/null")], &dev);
        assert_eq!(r, HealthResult::Healthy);
        assert!(!pwned.exists());
    }

    #[test]
    fn nonzero_exit_is_unhealthy_with_stderr() {
        let s = UnitSettings::Generic {
            identity_key: "k".into(),
        };
        let msg = unhealthy(run(vec![custom("echo boom >&2; exit 3")], &s));
        assert!(msg.contains("boom"), "{msg}");
    }

    #[test]
    fn stderr_is_truncated_to_1_kib() {
        let s = UnitSettings::Generic {
            identity_key: "k".into(),
        };
        let msg = unhealthy(run(
            vec![custom("head -c 5000 /dev/zero | tr '\\0' x >&2; exit 1")],
            &s,
        ));
        assert!(msg.matches('x').count() == 1024, "{}", msg.len());
    }

    #[test]
    fn stdin_is_null() {
        let s = UnitSettings::Generic {
            identity_key: "k".into(),
        };
        let r = run(vec![custom("cat >/dev/null")], &s);
        assert_eq!(r, HealthResult::Healthy);
    }

    #[test]
    fn exceeding_timeout_is_unhealthy_and_child_is_killed() {
        let dir = tempfile::tempdir().unwrap();
        let pidfile = dir.path().join("pid");
        let s = UnitSettings::Generic {
            identity_key: "k".into(),
        };
        let cmd = format!("echo $$ > {}; sleep 30", pidfile.display());
        let start = Instant::now();
        let msg = unhealthy(run(vec![custom(&cmd)], &s));
        assert!(start.elapsed() < Duration::from_secs(2));
        assert_eq!(msg, "timeout");
        let pid: u32 = fs::read_to_string(&pidfile)
            .unwrap()
            .trim()
            .parse()
            .unwrap();
        let deadline = Instant::now() + Duration::from_secs(2);
        while platform::process(pid).is_some() && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(20));
        }
        assert!(platform::process(pid).is_none(), "child still alive");
    }
}

mod blocks {
    use super::*;

    fn blocks(checks: Vec<Check>) -> bool {
        HealthProbe::blocks(&checker(), &spec(checks))
    }

    #[test]
    fn is_false_for_local_checks() {
        assert!(!blocks(vec![
            builtin(BuiltinCheck::None),
            builtin(BuiltinCheck::Exists),
            builtin(BuiltinCheck::Accessible),
            builtin(BuiltinCheck::NotOpen),
            builtin(BuiltinCheck::PortFree),
        ]));
    }

    #[test]
    fn is_true_for_tcp_connect() {
        assert!(blocks(vec![builtin(BuiltinCheck::TcpConnect)]));
    }

    #[test]
    fn is_true_for_http() {
        assert!(blocks(vec![builtin(BuiltinCheck::Http)]));
    }

    #[test]
    fn is_true_for_a_custom_command_among_local_checks() {
        assert!(blocks(vec![builtin(BuiltinCheck::Exists), custom("true")]));
    }
}

mod http_check {
    use super::*;

    #[test]
    fn does_not_build_a_runtime_per_call() {
        let port = free_port();
        for _ in 0..3 {
            let r = run(vec![builtin(BuiltinCheck::Http)], &service(port, None));
            assert_ne!(r, HealthResult::Healthy);
        }
        assert_eq!(health::runtimes_built(), 1);
    }
}

/// A job for unit row `row` with one custom check.
fn job(row: i64) -> CheckJob {
    CheckJob {
        ticket: CheckTicket { row, token: 1 },
        spec: spec(vec![custom("unused")]),
        resource: ResourceId::parse("board").unwrap(),
        unit: UnitId::parse("u1").unwrap(),
        settings: UnitSettings::Generic {
            identity_key: "k".into(),
        },
        context: HealthContext::default(),
    }
}

/// A probe that does not answer until the test ends (the sender drops).
struct Hanging {
    release: Mutex<mpsc::Receiver<()>>,
}

impl HealthProbe for Hanging {
    fn check(
        &self,
        _spec: &HealthSpec,
        _resource: &ResourceId,
        _unit: &UnitId,
        _settings: &UnitSettings,
    ) -> HealthResult {
        let _ = self.release.lock().unwrap().recv();
        HealthResult::Healthy
    }
}

/// A probe that notes how many of its checks run at once.
#[derive(Default)]
struct Counting {
    running: AtomicUsize,
    most: AtomicUsize,
}

impl HealthProbe for Counting {
    fn check(
        &self,
        _spec: &HealthSpec,
        _resource: &ResourceId,
        _unit: &UnitId,
        _settings: &UnitSettings,
    ) -> HealthResult {
        let now = self.running.fetch_add(1, Ordering::SeqCst) + 1;
        self.most.fetch_max(now, Ordering::SeqCst);
        // Hold until the pool is full, then long enough for any excess
        // check to show.
        let patience = Instant::now() + Duration::from_secs(5);
        while self.most.load(Ordering::SeqCst) < CHECK_CONCURRENCY && Instant::now() < patience {
            thread::sleep(Duration::from_millis(1));
        }
        thread::sleep(Duration::from_millis(100));
        self.running.fetch_sub(1, Ordering::SeqCst);
        HealthResult::Healthy
    }
}

mod scheduler_checks {
    use super::*;

    mod run {
        use super::*;

        const LIMIT: Duration = Duration::from_secs(1);

        fn pool(
            probe: Arc<dyn HealthProbe>,
        ) -> (CheckPool, mpsc::Receiver<(CheckTicket, HealthResult)>) {
            let (tx, rx) = mpsc::channel();
            let tx = Mutex::new(tx);
            let pool = CheckPool::new(probe, LIMIT, move |ticket, checked: Checked| {
                assert_eq!(checked.shared, checked.result);
                tx.lock().unwrap().send((ticket, checked.result)).unwrap();
            })
            .unwrap();
            (pool, rx)
        }

        mod on_a_check_that_hangs_past_health_timeout {
            use super::*;

            #[test]
            fn reports_unhealthy_timed_out_after_health_timeout() {
                let (_release, held) = mpsc::channel();
                let (pool, done) = pool(Arc::new(Hanging {
                    release: Mutex::new(held),
                }));
                let started = Instant::now();
                pool.run(job(7));
                let (ticket, result) = done.recv_timeout(Duration::from_secs(5)).unwrap();
                assert_eq!(ticket, CheckTicket { row: 7, token: 1 });
                assert_eq!(result, HealthResult::Unhealthy("timed out".into()));
                let took = started.elapsed();
                assert!(took >= LIMIT, "reported after {took:?}");
                assert!(took < LIMIT * 3, "reported after {took:?}");
            }
        }

        mod on_more_checks_than_the_bound {
            use super::*;

            #[test]
            fn runs_at_most_four_at_once() {
                let probe = Arc::new(Counting::default());
                let (pool, done) = pool(probe.clone());
                for row in 0..12 {
                    pool.run(job(row));
                }
                for _ in 0..12 {
                    let (_, result) = done.recv_timeout(Duration::from_secs(10)).unwrap();
                    assert_eq!(result, HealthResult::Healthy);
                }
                assert_eq!(CHECK_CONCURRENCY, 4);
                assert_eq!(probe.most.load(Ordering::SeqCst), 4);
            }
        }
    }
}
