use std::sync::{Arc, Mutex, mpsc};
use std::time::{Duration, Instant};

use axum::body::{self, Body};
use axum::http::{Request, StatusCode};
use leclerk::clock::ManualClock;
use leclerk::config::Config;
use leclerk::daemon::server as http;
use leclerk::engine::{ApiError, Command, Engine, EngineHandle, EngineOptions, MAX_WAIT};
use leclerk::health::{HealthChecker, HealthResult};
use leclerk::model::{
    Caller, HealthSpec, HolderRef, Host, LeaseId, NoticeId, ProjectKey, ResourceId, UnitId,
    UnitSettings,
};
use leclerk::scheduler::{HealthProbe, liveness};
use leclerk::store::Store;
use leclerk::store::notices::{Notice, NoticeFilter, NoticeKind};
use serde_json::{Value, json};
use tower::ServiceExt;

const T0: i64 = 1_000_000;
/// Upper bound for anything event-driven; generous so slow CI never flakes.
const PATIENCE: Duration = Duration::from_secs(10);

/// Every unit is healthy.
struct Healthy;

impl HealthProbe for Healthy {
    fn check(
        &self,
        _spec: &HealthSpec,
        _resource: &ResourceId,
        _unit: &UnitId,
        _settings: &UnitSettings,
    ) -> HealthResult {
        HealthResult::Healthy
    }
}

fn spawn_with(options: EngineOptions) -> (EngineHandle, Arc<ManualClock>) {
    let clock = Arc::new(ManualClock::new(T0));
    let handle = Engine::spawn_with(
        Store::open_in_memory().unwrap(),
        clock.clone(),
        Config::default(),
        Arc::new(Healthy),
        options,
    )
    .unwrap();
    (handle, clock)
}

fn spawn() -> (EngineHandle, Arc<ManualClock>) {
    let clock = Arc::new(ManualClock::new(T0));
    let handle = Engine::spawn(
        Store::open_in_memory().unwrap(),
        clock.clone(),
        Config::default(),
        Arc::new(Healthy),
    )
    .unwrap();
    (handle, clock)
}

/// Options whose liveness probe never fires during a test, so the only
/// thing that can wake an idle engine is a deadline.
fn no_liveness() -> EngineOptions {
    EngineOptions {
        liveness_interval: Duration::from_secs(3600),
    }
}

fn holder(tag: &str) -> HolderRef {
    HolderRef::User { tag: tag.into() }
}

fn user(tag: &str) -> Caller {
    Caller {
        holder: holder(tag),
        project: None,
        override_reason: None,
    }
}

fn in_project(tag: &str, project: &str) -> Caller {
    Caller {
        project: Some(ProjectKey(project.into())),
        ..user(tag)
    }
}

/// This test process, standing for the Claude Code process of the agent
/// sessions a test calls as.
fn me() -> Host {
    let pid = std::process::id();
    let start_time = liveness::start_time(pid).expect("this process is running");
    Host {
        pid,
        start_time,
        boot_id: None,
    }
}

async fn rpc(
    h: &EngineHandle,
    method: &str,
    caller: &Caller,
    args: Value,
) -> Result<Value, ApiError> {
    h.call_from(Command::parse(method, caller.clone(), args)?, Some(me()))
        .await
}

async fn ok(h: &EngineHandle, method: &str, caller: &Caller, args: Value) -> Value {
    rpc(h, method, caller, args)
        .await
        .unwrap_or_else(|e| panic!("{method} failed: {e:?}"))
}

/// A user-scope generic resource `board` with one unit per id.
async fn seed_board(h: &EngineHandle, units: &[&str]) {
    let admin = user("admin");
    ok(
        h,
        "create_resource",
        &admin,
        json!({"id": "board", "type": "generic", "scope": "user"}),
    )
    .await;
    for u in units {
        ok(
            h,
            "add_unit",
            &admin,
            json!({
                "resource": "board",
                "id": u,
                "settings": {"type": "generic", "identity_key": format!("key-{u}")},
            }),
        )
        .await;
    }
}

async fn acquire(h: &EngineHandle, who: &Caller, duration_ms: u64) -> Value {
    ok(
        h,
        "acquire",
        who,
        json!({"target": {"resource": "board"}, "duration_ms": duration_ms, "purpose": "test"}),
    )
    .await
}

/// Wait (bounded) until a long-poll for `who` is parked in the engine.
async fn until_parked(h: &EngineHandle, who: &HolderRef) {
    tokio::time::timeout(PATIENCE, async {
        while !h.is_waiting(who) {
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    })
    .await
    .expect("waiter never parked");
}

fn kinds(notices: &[Notice]) -> Vec<NoticeKind> {
    notices.iter().map(|n| n.kind).collect()
}

/// A resource `slow` whose unit `u1` has a custom check that touches
/// `marker`, then sleeps 8 s; an engine that runs real checks.
async fn slow_check(marker: &std::path::Path) -> EngineHandle {
    let clock = Arc::new(ManualClock::new(T0));
    let h = Engine::spawn(
        Store::open_in_memory().unwrap(),
        clock,
        Config::default(),
        Arc::new(HealthChecker::new(Duration::from_secs(10))),
    )
    .unwrap();
    let admin = user("admin");
    let command = format!("touch {}; sleep 8", marker.display());
    ok(
        &h,
        "create_resource",
        &admin,
        json!({"id": "slow", "type": "generic", "scope": "user",
               "health": [{"custom": command}]}),
    )
    .await;
    ok(
        &h,
        "add_unit",
        &admin,
        json!({"resource": "slow", "id": "u1",
               "settings": {"type": "generic", "identity_key": "slow-u1"}}),
    )
    .await;
    h
}

/// Start an acquire of `slow` (without waiting for it) and return once its
/// health check is running.
async fn start_slow_acquire(h: &EngineHandle, marker: &std::path::Path) {
    let engine = h.clone();
    tokio::spawn(async move {
        let _ = rpc(
            &engine,
            "acquire",
            &user("slow-user"),
            json!({"target": {"resource": "slow"}, "duration_ms": 60_000, "purpose": "test"}),
        )
        .await;
    });
    tokio::time::timeout(PATIENCE, async {
        while !marker.exists() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("the check never started");
}

/// A probe that blocks past any test's `health_timeout`.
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
        let _ = self
            .release
            .lock()
            .unwrap()
            .recv_timeout(Duration::from_secs(8));
        HealthResult::Healthy
    }

    fn blocks(&self, _spec: &HealthSpec) -> bool {
        true
    }
}

const FAST: Duration = Duration::from_secs(1);

/// An engine with a `health_timeout` of 1 s whose checks hang.
fn hanging_engine(held: mpsc::Receiver<()>) -> EngineHandle {
    Engine::spawn(
        Store::open_in_memory().unwrap(),
        Arc::new(ManualClock::new(T0)),
        Config {
            health_timeout: 1,
            ..Config::default()
        },
        Arc::new(Hanging {
            release: Mutex::new(held),
        }),
    )
    .unwrap()
}

mod engine {
    use super::*;

    mod sessions_watched {
        use super::*;
        use leclerk::engine::HookCommand;

        const STEP: Duration = Duration::from_millis(20);

        async fn watched(h: &EngineHandle, session: &str) -> Value {
            let brief = HookCommand::parse("session_brief", json!({ "session_id": session }));
            h.hook(brief.unwrap()).await.unwrap()["watched"].clone()
        }

        async fn end(h: &EngineHandle, session: &str, reason: &str) {
            let args = json!({ "session_id": session, "host": me(), "reason": reason });
            h.hook(HookCommand::parse("session_end", args).unwrap())
                .await
                .unwrap();
        }

        mod on_a_watcher_arming_for_a_session {
            use super::*;

            #[tokio::test]
            async fn session_brief_answers_watched_true() {
                let (h, _clock) = spawn();
                h.agent_wait("s1".into(), me(), STEP, true, "watch-01ABC".into())
                    .await
                    .unwrap();
                assert_eq!(watched(&h, "s1").await, json!(true));
            }

            #[tokio::test]
            async fn another_session_is_not_watched() {
                let (h, _clock) = spawn();
                h.agent_wait("s1".into(), me(), STEP, true, "watch-01ABC".into())
                    .await
                    .unwrap();
                assert_eq!(watched(&h, "s2").await, json!(false));
            }
        }

        mod on_a_watcher_turned_away_by_another_wait {
            use super::*;

            #[tokio::test]
            async fn the_session_is_marked_watched() {
                let (h, _clock) = spawn();
                h.agent_wait("s1".into(), me(), STEP, true, "arm-a".into())
                    .await
                    .unwrap();
                let got = h
                    .agent_wait("s1".into(), me(), STEP, true, "watch-01ABC".into())
                    .await
                    .unwrap();
                assert_eq!(got, leclerk::engine::AgentWait::Armed);
                assert_eq!(watched(&h, "s1").await, json!(true));
            }
        }

        mod on_a_plain_clerk_wait_arming {
            use super::*;

            #[tokio::test]
            async fn watched_stays_false() {
                let (h, _clock) = spawn();
                h.agent_wait("s1".into(), me(), STEP, true, "01ABC".into())
                    .await
                    .unwrap();
                assert_eq!(watched(&h, "s1").await, json!(false));
            }
        }

        mod on_the_session_ending {
            use super::*;

            #[tokio::test]
            async fn the_flag_goes_with_it() {
                let (h, _clock) = spawn();
                h.agent_wait("s1".into(), me(), STEP, true, "watch-01ABC".into())
                    .await
                    .unwrap();
                end(&h, "s1", "clear").await;
                assert_eq!(watched(&h, "s1").await, json!(false));
            }
        }

        mod on_the_session_losing_its_process {
            use super::*;

            #[tokio::test]
            async fn a_session_the_process_left_is_no_longer_watched() {
                let (h, _clock) = spawn();
                h.agent_wait("s1".into(), me(), STEP, true, "watch-01ABC".into())
                    .await
                    .unwrap();
                let args = json!({ "session_id": "s2", "host": me(), "source": "clear" });
                h.hook(HookCommand::parse("session_start", args).unwrap())
                    .await
                    .unwrap();
                assert_eq!(watched(&h, "s1").await, json!(false));
            }
        }
    }

    mod on_a_slow_custom_check_during_hook_calls {
        use super::*;
        use leclerk::engine::{AgentWait, HookCommand};

        #[tokio::test(flavor = "multi_thread")]
        async fn session_brief_answers_within_1_s() {
            let dir = tempfile::tempdir().unwrap();
            let marker = dir.path().join("started");
            let h = slow_check(&marker).await;
            start_slow_acquire(&h, &marker).await;
            let started = Instant::now();
            let brief = HookCommand::parse("session_brief", json!({"session_id": "s1"})).unwrap();
            h.hook(brief).await.unwrap();
            assert!(started.elapsed() < FAST, "took {:?}", started.elapsed());
        }

        #[tokio::test(flavor = "multi_thread")]
        async fn agent_wait_steps_keep_their_arm_hold() {
            let dir = tempfile::tempdir().unwrap();
            let marker = dir.path().join("started");
            let h = slow_check(&marker).await;
            let step = Duration::from_millis(50);
            let first = h
                .agent_wait("s1".into(), me(), step, true, "arm-a".into())
                .await
                .unwrap();
            assert_eq!(first, AgentWait::Timeout);
            start_slow_acquire(&h, &marker).await;
            let second = h
                .agent_wait("s1".into(), me(), step, true, "arm-b".into())
                .await
                .unwrap();
            assert_eq!(second, AgentWait::Armed);
        }
    }

    mod acquire_during_a_check {
        use super::*;

        /// Checks run off the engine thread and answer `result` at once.
        struct OffThread(HealthResult);

        impl HealthProbe for OffThread {
            fn check(
                &self,
                _spec: &HealthSpec,
                _resource: &ResourceId,
                _unit: &UnitId,
                _settings: &UnitSettings,
            ) -> HealthResult {
                self.0.clone()
            }

            fn blocks(&self, _spec: &HealthSpec) -> bool {
                true
            }
        }

        fn engine_with(result: HealthResult) -> EngineHandle {
            Engine::spawn(
                Store::open_in_memory().unwrap(),
                Arc::new(ManualClock::new(T0)),
                Config::default(),
                Arc::new(OffThread(result)),
            )
            .unwrap()
        }

        mod on_a_check_that_passes {
            use super::*;

            #[tokio::test(flavor = "multi_thread")]
            async fn answers_granted() {
                let h = engine_with(HealthResult::Healthy);
                seed_board(&h, &["u1"]).await;
                let out = acquire(&h, &user("a"), 60_000).await;
                assert_eq!(out["outcome"], "granted", "{out}");
            }

            #[tokio::test(flavor = "multi_thread")]
            async fn leaves_no_notice_pending() {
                let h = engine_with(HealthResult::Healthy);
                seed_board(&h, &["u1"]).await;
                let who = user("a");
                acquire(&h, &who, 60_000).await;
                assert_eq!(h.pending_notices(who.holder).await.unwrap(), vec![]);
            }
        }

        mod on_a_check_that_fails {
            use super::*;

            #[tokio::test(flavor = "multi_thread")]
            async fn answers_queued_with_blocked_by_unhealthy() {
                let h = engine_with(HealthResult::Unhealthy("no".into()));
                seed_board(&h, &["u1"]).await;
                let out = acquire(&h, &user("a"), 60_000).await;
                assert_eq!(out["outcome"], "queued", "{out}");
                assert_eq!(out["blocked_by"]["kind"], "unhealthy", "{out}");
            }
        }

        mod on_a_check_that_outlasts_the_wait {
            use super::*;

            #[tokio::test(flavor = "multi_thread")]
            async fn answers_queued_with_blocked_by_checking_after_timeout_plus_2_s() {
                let (_release, held) = mpsc::channel();
                let h = hanging_engine(held);
                let admin = user("admin");
                // Four checks: the pool gives them 4 s, the acquire waits 3 s.
                let checks: Vec<Value> = (0..4).map(|_| json!({"custom": "x"})).collect();
                ok(
                    &h,
                    "create_resource",
                    &admin,
                    json!({"id": "board", "type": "generic", "scope": "user", "health": checks}),
                )
                .await;
                ok(
                    &h,
                    "add_unit",
                    &admin,
                    json!({"resource": "board", "id": "u1",
                           "settings": {"type": "generic", "identity_key": "k"}}),
                )
                .await;
                let started = Instant::now();
                let out = acquire(&h, &user("a"), 60_000).await;
                let took = started.elapsed();
                assert_eq!(out["blocked_by"]["kind"], "checking", "{out}");
                assert!(took >= Duration::from_secs(3), "took {took:?}");
                assert!(took < Duration::from_secs(4), "took {took:?}");
            }
        }
    }

    mod on_a_check_that_hangs_past_health_timeout {
        use super::*;

        #[tokio::test(flavor = "multi_thread")]
        async fn other_engine_jobs_complete_within_1_s_meanwhile() {
            let (_release, held) = mpsc::channel();
            let h = hanging_engine(held);
            seed_board(&h, &["u1"]).await;
            let who = user("a");
            let engine = h.clone();
            let caller = who.clone();
            let waiting = tokio::spawn(async move { acquire(&engine, &caller, 60_000).await });
            until_parked(&h, &who.holder).await;
            assert!(!waiting.is_finished());
            let started = Instant::now();
            ok(&h, "status", &who, json!({})).await;
            assert!(started.elapsed() < FAST, "took {:?}", started.elapsed());
        }

        #[tokio::test(flavor = "multi_thread")]
        async fn the_acquire_answers_unhealthy_timed_out() {
            let (_release, held) = mpsc::channel();
            let h = hanging_engine(held);
            seed_board(&h, &["u1"]).await;
            let out = acquire(&h, &user("a"), 60_000).await;
            assert_eq!(out["blocked_by"]["kind"], "unhealthy", "{out}");
            assert_eq!(
                out["blocked_by"]["units"][0]["message"], "timed out",
                "{out}"
            );
        }
    }

    mod call {
        use super::*;

        mod on_concurrent_acquires {
            use super::*;

            #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
            async fn grants_each_unit_once() {
                let (h, _clock) = spawn();
                seed_board(&h, &["u1", "u2"]).await;
                let tasks: Vec<_> = (0..20)
                    .map(|i| {
                        let h = h.clone();
                        tokio::spawn(async move {
                            acquire(&h, &user(&format!("agent-{i}")), 60_000).await
                        })
                    })
                    .collect();
                let mut granted_units = Vec::new();
                let mut queued = 0;
                for t in tasks {
                    let out = t.await.unwrap();
                    match out["outcome"].as_str().unwrap() {
                        "granted" => granted_units.push(out["unit"].as_str().unwrap().to_owned()),
                        "queued" => queued += 1,
                        other => panic!("unexpected outcome {other}"),
                    }
                }
                granted_units.sort();
                assert_eq!(granted_units, vec!["u1", "u2"]);
                assert_eq!(queued, 18);
            }
        }

        mod on_engine_stopped {
            use super::*;

            #[tokio::test]
            async fn returns_engine_unavailable() {
                let (h, _clock) = spawn();
                ok(&h, "daemon_stop", &user("admin"), json!({})).await;
                tokio::time::timeout(PATIENCE, h.stopped()).await.unwrap();
                let err = rpc(&h, "list_resources", &user("a"), json!({}))
                    .await
                    .unwrap_err();
                assert_eq!(err.code, "engine_unavailable");
            }
        }
    }

    mod parse {
        use super::*;

        mod on_unknown_method {
            use super::*;

            #[test]
            fn returns_unknown_method() {
                let err = Command::parse("frobnicate", user("a"), json!({})).unwrap_err();
                assert_eq!(err.code, "unknown_method");
            }
        }

        mod on_unknown_field {
            use super::*;

            #[test]
            fn returns_invalid_request() {
                let err = Command::parse("get_resource", user("a"), json!({"id": "x", "zap": 1}))
                    .unwrap_err();
                assert_eq!(err.code, "invalid_request");
            }
        }

        mod on_zero_duration {
            use super::*;

            #[test]
            fn returns_invalid_argument() {
                let err = Command::parse(
                    "acquire",
                    user("a"),
                    json!({"target": {"resource": "board"}, "duration_ms": 0, "purpose": "p"}),
                )
                .unwrap_err();
                assert_eq!(err.code, "invalid_argument");
            }
        }
    }

    mod timer {
        use super::*;

        mod on_deadline_without_commands {
            use super::*;

            /// Deterministic: the liveness probe is pushed an hour out and
            /// no command is sent after the clock moves, so the only thing
            /// that can wake the engine is its own deadline timer. The
            /// engine sleeps (real time) for the gap between the manual
            /// clock and the next deadline (400 ms here), then re-reads the
            /// clock, which by then is past the deadline.
            #[tokio::test]
            async fn wakes_and_publishes_the_due_notices() {
                let (h, clock) = spawn_with(no_liveness());
                seed_board(&h, &["u1"]).await;
                let a = user("a");
                // 500 ms: warning at 400 ms (20%), expiry at 500 ms; the clock
                // is moved between the two.
                acquire(&h, &a, 500).await;
                let drained = h
                    .wait_notices(a.holder.clone(), Duration::ZERO)
                    .await
                    .unwrap();
                assert_eq!(kinds(&drained), vec![]);
                let waiter = {
                    let h = h.clone();
                    let who = a.holder.clone();
                    tokio::spawn(async move { h.wait_notices(who, Duration::from_secs(30)).await })
                };
                until_parked(&h, &a.holder).await;
                clock.set(T0 + 450);
                let got = tokio::time::timeout(PATIENCE, waiter)
                    .await
                    .expect("deadline never woke the engine")
                    .unwrap()
                    .unwrap();
                assert_eq!(got[0].kind, NoticeKind::ExpiryWarning);
            }
        }
    }

    mod liveness {
        use super::*;

        mod on_dead_cli_holder {
            use super::*;

            #[tokio::test]
            async fn offers_its_unit_to_the_next_waiter() {
                let (h, _clock) = spawn_with(EngineOptions {
                    liveness_interval: Duration::from_millis(20),
                });
                seed_board(&h, &["u1"]).await;
                let mut child = std::process::Command::new("sleep")
                    .arg("30")
                    .spawn()
                    .unwrap();
                let pid = child.id();
                let start_time = leclerk::scheduler::liveness::start_time(pid).unwrap();
                let gone = Caller {
                    holder: HolderRef::CliProcess {
                        pid,
                        start_time,
                        boot_id: None,
                    },
                    project: None,
                    override_reason: None,
                };
                assert_eq!(acquire(&h, &gone, 60_000).await["outcome"], "granted");
                let b = user("b");
                assert_eq!(acquire(&h, &b, 60_000).await["outcome"], "queued");
                child.kill().unwrap();
                child.wait().unwrap();
                let got = h.wait_notices(b.holder.clone(), PATIENCE).await.unwrap();
                assert_eq!(kinds(&got), vec![NoticeKind::Offered]);
            }
        }
    }

    mod wait_notices {
        use super::*;

        /// `a` holds the only unit; `b` waits in the queue.
        async fn holder_and_waiter() -> (EngineHandle, Value) {
            let (h, _clock) = spawn();
            seed_board(&h, &["u1"]).await;
            let lease = acquire(&h, &user("a"), 60_000).await;
            assert_eq!(acquire(&h, &user("b"), 60_000).await["outcome"], "queued");
            // Drain whatever queueing told b.
            h.wait_notices(holder("b"), Duration::ZERO).await.unwrap();
            (h, lease)
        }

        mod on_offer_while_waiting {
            use super::*;

            #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
            async fn returns_within_100ms() {
                let (h, lease) = holder_and_waiter().await;
                let waiter = {
                    let h = h.clone();
                    tokio::spawn(async move {
                        let got = h.wait_notices(holder("b"), Duration::from_secs(30)).await;
                        (got, std::time::Instant::now())
                    })
                };
                until_parked(&h, &holder("b")).await;
                let id = lease["lease_id"].clone();
                ok(&h, "release", &user("a"), json!({"lease_id": id})).await;
                ok(&h, "confirm", &user("a"), json!({"lease_id": id})).await;
                let offered_at = std::time::Instant::now();
                let (got, returned_at) = tokio::time::timeout(PATIENCE, waiter)
                    .await
                    .unwrap()
                    .unwrap();
                assert_eq!(kinds(&got.unwrap()), vec![NoticeKind::Offered]);
                let latency = returned_at.saturating_duration_since(offered_at);
                assert!(latency < Duration::from_millis(100), "took {latency:?}");
            }
        }

        mod on_pending_notices {
            use super::*;

            #[tokio::test]
            async fn returns_them_at_once_and_marks_them_delivered() {
                let (h, lease) = holder_and_waiter().await;
                let id = lease["lease_id"].clone();
                ok(&h, "release", &user("a"), json!({"lease_id": id})).await;
                ok(&h, "confirm", &user("a"), json!({"lease_id": id})).await;
                let got = h
                    .wait_notices(holder("b"), Duration::from_secs(30))
                    .await
                    .unwrap();
                assert_eq!(kinds(&got), vec![NoticeKind::Offered]);
                let again = h.wait_notices(holder("b"), Duration::ZERO).await.unwrap();
                assert_eq!(kinds(&again), vec![]);
            }
        }

        mod on_nothing_to_deliver {
            use super::*;

            #[tokio::test]
            async fn returns_empty_after_the_timeout() {
                let (h, _lease) = holder_and_waiter().await;
                let started = std::time::Instant::now();
                let got = h
                    .wait_notices(holder("b"), Duration::from_millis(50))
                    .await
                    .unwrap();
                assert_eq!(kinds(&got), vec![]);
                assert!(started.elapsed() >= Duration::from_millis(50));
                assert!(!h.is_waiting(&holder("b")));
            }
        }

        mod on_notice_for_another_holder {
            use super::*;

            #[tokio::test]
            async fn keeps_waiting() {
                let (h, lease) = holder_and_waiter().await;
                let c = user("c");
                let waiter = {
                    let h = h.clone();
                    let who = c.holder.clone();
                    tokio::spawn(
                        async move { h.wait_notices(who, Duration::from_millis(300)).await },
                    )
                };
                until_parked(&h, &c.holder).await;
                let id = lease["lease_id"].clone();
                ok(&h, "release", &user("a"), json!({"lease_id": id})).await;
                ok(&h, "confirm", &user("a"), json!({"lease_id": id})).await;
                let got = waiter.await.unwrap().unwrap();
                assert_eq!(kinds(&got), vec![]);
            }
        }
    }

    /// Acknowledged delivery (MCP): `return_notices` and `ack_notices`.
    mod acknowledged_delivery {
        use super::*;

        /// `a` holds the only unit, `b` queues, `a` hands it over: `b` has
        /// an offer pending.
        async fn offered_to_b() -> EngineHandle {
            let (h, _clock) = spawn();
            seed_board(&h, &["u1"]).await;
            let lease = acquire(&h, &user("a"), 60_000).await;
            assert_eq!(acquire(&h, &user("b"), 60_000).await["outcome"], "queued");
            let id = lease["lease_id"].clone();
            ok(&h, "release", &user("a"), json!({"lease_id": id})).await;
            ok(&h, "confirm", &user("a"), json!({"lease_id": id})).await;
            h
        }

        fn ids(notices: &[Notice]) -> Vec<NoticeId> {
            notices.iter().map(|n| n.id.clone()).collect()
        }

        mod return_notices {
            use super::*;

            #[tokio::test]
            async fn returns_pending_notices_without_delivering_them() {
                let h = offered_to_b().await;
                let first = h.return_notices(holder("b"), None).await.unwrap();
                assert!(kinds(&first).contains(&NoticeKind::Offered));
                let again = h.return_notices(holder("b"), None).await.unwrap();
                assert_eq!(ids(&again), ids(&first));
                assert_eq!(
                    ids(&h.pending_notices(holder("b")).await.unwrap()),
                    ids(&first)
                );
            }
        }

        mod ack_notices {
            use super::*;

            #[tokio::test]
            async fn marks_returned_notices_delivered() {
                let h = offered_to_b().await;
                let returned = h.return_notices(holder("b"), None).await.unwrap();
                let marked = h.ack_notices(holder("b"), ids(&returned)).await.unwrap();
                assert_eq!(marked, returned.len());
                assert_eq!(h.pending_notices(holder("b")).await.unwrap(), vec![]);
            }

            #[tokio::test]
            async fn ignores_notices_never_returned() {
                let h = offered_to_b().await;
                let pending = h.pending_notices(holder("b")).await.unwrap();
                assert_eq!(h.ack_notices(holder("b"), ids(&pending)).await.unwrap(), 0);
                assert_eq!(h.pending_notices(holder("b")).await.unwrap(), pending);
            }

            #[tokio::test]
            async fn ignores_another_holders_notices() {
                let h = offered_to_b().await;
                let returned = h.return_notices(holder("b"), None).await.unwrap();
                assert_eq!(h.ack_notices(holder("a"), ids(&returned)).await.unwrap(), 0);
                assert_eq!(h.pending_notices(holder("b")).await.unwrap(), returned);
            }

            #[tokio::test]
            async fn leaves_the_take_path_unchanged() {
                let h = offered_to_b().await;
                h.return_notices(holder("b"), None).await.unwrap();
                let taken = h.wait_notices(holder("b"), Duration::ZERO).await.unwrap();
                assert!(kinds(&taken).contains(&NoticeKind::Offered));
                assert_eq!(h.pending_notices(holder("b")).await.unwrap(), vec![]);
            }
        }
    }

    mod open_waits {
        use super::*;

        #[tokio::test]
        async fn counts_each_open_wait_of_a_holder() {
            let (h, _clock) = spawn();
            let first = h.open_wait(&holder("a"));
            let _second = h.open_wait(&holder("a"));
            assert_eq!(h.open_waits(&holder("a")), 2);
            assert_eq!(h.open_waits(&holder("b")), 0);
            drop(first);
            assert_eq!(h.open_waits(&holder("a")), 1);
        }

        #[tokio::test]
        async fn drops_to_zero_when_every_wait_closes() {
            let (h, _clock) = spawn();
            drop(h.open_wait(&holder("a")));
            assert_eq!(h.open_waits(&holder("a")), 0);
        }
    }

    mod daemon_stop {
        use super::*;

        mod on_parked_long_poll {
            use super::*;

            /// The daemon announces a stop to the clients waiting on it.
            #[tokio::test]
            async fn answers_daemon_stopping_at_once() {
                let (h, _clock) = spawn();
                let waiter = {
                    let h = h.clone();
                    tokio::spawn(async move { h.wait_notices(holder("b"), MAX_WAIT).await })
                };
                until_parked(&h, &holder("b")).await;
                ok(&h, "daemon_stop", &user("admin"), json!({})).await;
                let got = tokio::time::timeout(PATIENCE, waiter)
                    .await
                    .expect("parked long-poll outlived the engine")
                    .unwrap();
                assert_eq!(got.unwrap_err().code, "daemon_stopping");
            }

            /// ... and a restart, so they reconnect instead of giving up.
            #[tokio::test]
            async fn answers_daemon_restarting_on_a_restart() {
                let (h, _clock) = spawn();
                let waiter = {
                    let h = h.clone();
                    tokio::spawn(async move { h.wait_notices(holder("b"), MAX_WAIT).await })
                };
                until_parked(&h, &holder("b")).await;
                ok(&h, "daemon_stop", &user("admin"), json!({"restart": true})).await;
                let got = tokio::time::timeout(PATIENCE, waiter)
                    .await
                    .expect("parked long-poll outlived the engine")
                    .unwrap();
                assert_eq!(got.unwrap_err().code, "daemon_restarting");
            }
        }

        mod on_call {
            use super::*;

            #[tokio::test]
            async fn replies_then_stops_the_engine() {
                let (h, _clock) = spawn();
                let out = ok(&h, "daemon_stop", &user("admin"), json!({})).await;
                assert_eq!(out, json!({"stopping": true}));
                tokio::time::timeout(PATIENCE, h.stopped()).await.unwrap();
            }
        }
    }

    mod begin_shutdown {
        use super::*;

        /// A long-poll of `b`, parked.
        async fn parked(
            h: &EngineHandle,
        ) -> tokio::task::JoinHandle<Result<Vec<Notice>, ApiError>> {
            let waiter = {
                let h = h.clone();
                tokio::spawn(async move { h.wait_notices(holder("b"), MAX_WAIT).await })
            };
            until_parked(h, &holder("b")).await;
            waiter
        }

        mod on_a_stop_while_long_polls_are_parked {
            use super::*;

            /// The engine still runs: the drain has not even begun.
            #[tokio::test]
            async fn parked_long_polls_answer_daemon_stopping_at_once() {
                let (h, _clock) = spawn();
                let waiter = parked(&h).await;
                h.begin_shutdown(false);
                let got = tokio::time::timeout(PATIENCE, waiter)
                    .await
                    .expect("the parked long-poll was not woken")
                    .unwrap();
                assert_eq!(got.unwrap_err().code, "daemon_stopping");
                ok(&h, "list_resources", &user("a"), json!({})).await;
            }

            #[tokio::test]
            async fn a_new_long_poll_answers_daemon_stopping_at_once() {
                let (h, _clock) = spawn();
                h.begin_shutdown(false);
                let got = tokio::time::timeout(PATIENCE, h.wait_notices(holder("b"), MAX_WAIT))
                    .await
                    .expect("the long-poll parked during a stop");
                assert_eq!(got.unwrap_err().code, "daemon_stopping");
            }

            #[tokio::test]
            async fn reads_as_stopping() {
                let (h, _clock) = spawn();
                assert!(!h.is_stopping());
                h.begin_shutdown(false);
                assert!(h.is_stopping());
            }
        }

        mod on_a_restart_while_long_polls_are_parked {
            use super::*;

            #[tokio::test]
            async fn parked_long_polls_answer_daemon_restarting() {
                let (h, _clock) = spawn();
                let waiter = parked(&h).await;
                h.begin_shutdown(true);
                let got = tokio::time::timeout(PATIENCE, waiter)
                    .await
                    .expect("the parked long-poll was not woken")
                    .unwrap();
                assert_eq!(got.unwrap_err().code, "daemon_restarting");
            }

            #[tokio::test]
            async fn does_not_read_as_stopping() {
                let (h, _clock) = spawn();
                h.begin_shutdown(true);
                assert!(!h.is_stopping());
            }
        }

        mod on_a_second_shutdown {
            use super::*;

            /// The shutdown's own stop must not turn a restart into a stop.
            #[tokio::test]
            async fn the_first_says_how() {
                let (h, _clock) = spawn();
                h.begin_shutdown(true);
                h.begin_shutdown(false);
                assert!(!h.is_stopping());
            }
        }
    }

    mod ask {
        use super::*;

        mod on_a_job_sent_after_the_inbox_closed_during_a_stop {
            use super::*;

            #[tokio::test]
            async fn answers_daemon_stopping() {
                let (h, _clock) = spawn();
                ok(&h, "daemon_stop", &user("admin"), json!({})).await;
                tokio::time::timeout(PATIENCE, h.stopped()).await.unwrap();
                let err = h.session_alive("s".to_owned()).await.unwrap_err();
                assert_eq!(err.code, "daemon_stopping");
            }
        }

        mod on_a_job_sent_after_the_inbox_closed_during_a_restart {
            use super::*;

            #[tokio::test]
            async fn answers_daemon_restarting() {
                let (h, _clock) = spawn();
                ok(&h, "daemon_stop", &user("admin"), json!({"restart": true})).await;
                tokio::time::timeout(PATIENCE, h.stopped()).await.unwrap();
                let err = h.session_alive("s".to_owned()).await.unwrap_err();
                assert_eq!(err.code, "daemon_restarting");
            }
        }
    }

    mod wait_notices_matching {
        use super::*;

        /// User a holds units u1 and u2 and released both, so each lease has
        /// a pending `CleanupWindowStarted`. Returns the two lease ids.
        async fn two_released_leases(h: &EngineHandle) -> (String, String) {
            seed_board(h, &["u1", "u2"]).await;
            let mut ids = Vec::new();
            for unit in ["u1", "u2"] {
                let grant = ok(
                    h,
                    "acquire",
                    &user("a"),
                    json!({"target": {"resource": "board", "unit": unit},
                           "duration_ms": 60_000, "purpose": "test"}),
                )
                .await;
                let id = grant["lease_id"].as_str().unwrap().to_owned();
                ok(h, "release", &user("a"), json!({"lease_id": id})).await;
                ids.push(id);
            }
            (ids.remove(0), ids.remove(0))
        }

        fn only(lease: &str) -> NoticeFilter {
            NoticeFilter {
                leases: vec![LeaseId::parse(lease).unwrap()],
                requests: Vec::new(),
                kinds: None,
            }
        }

        mod on_filter {
            use super::*;

            #[tokio::test]
            async fn delivers_only_matching_notices() {
                let (h, _clock) = spawn();
                let (first, _second) = two_released_leases(&h).await;
                let got = h
                    .wait_notices_matching(holder("a"), Some(only(&first)), Duration::ZERO)
                    .await
                    .unwrap();
                assert_ne!(got, Vec::<Notice>::new());
                assert!(
                    got.iter()
                        .all(|n| n.lease_id.as_ref().map(LeaseId::as_str) == Some(first.as_str())),
                    "{got:?}"
                );
            }

            #[tokio::test]
            async fn leaves_other_notices_pending() {
                let (h, _clock) = spawn();
                let (first, second) = two_released_leases(&h).await;
                h.wait_notices_matching(holder("a"), Some(only(&first)), Duration::ZERO)
                    .await
                    .unwrap();
                let rest = h.wait_notices(holder("a"), Duration::ZERO).await.unwrap();
                assert!(
                    rest.iter()
                        .any(|n| n.lease_id.as_ref().map(LeaseId::as_str) == Some(second.as_str())),
                    "{rest:?}"
                );
                assert!(
                    rest.iter()
                        .all(|n| n.lease_id.as_ref().map(LeaseId::as_str) != Some(first.as_str())),
                    "{rest:?}"
                );
            }
        }

        mod without_filter {
            use super::*;

            #[tokio::test]
            async fn delivers_every_notice() {
                let (h, _clock) = spawn();
                let (first, second) = two_released_leases(&h).await;
                let got = h
                    .wait_notices_matching(holder("a"), None, Duration::ZERO)
                    .await
                    .unwrap();
                for id in [&first, &second] {
                    assert!(
                        got.iter()
                            .any(|n| n.lease_id.as_ref().map(LeaseId::as_str) == Some(id.as_str())),
                        "{got:?}"
                    );
                }
            }
        }
    }

    mod lease_holder {
        use super::*;

        fn agent(session: &str) -> Caller {
            Caller {
                holder: HolderRef::AgentSession {
                    session_id: session.into(),
                },
                project: None,
                override_reason: None,
            }
        }

        mod on_live_user_lease {
            use super::*;

            #[tokio::test]
            async fn returns_its_user_holder() {
                let (h, _clock) = spawn();
                seed_board(&h, &["u1"]).await;
                let lease = acquire(&h, &user("a"), 60_000).await["lease_id"].clone();
                let got = ok(&h, "lease_holder", &user("x"), json!({"lease_id": lease})).await;
                assert_eq!(got, json!({"holder": {"kind": "user", "tag": "a"}}));
            }
        }

        mod on_agent_lease {
            use super::*;

            #[tokio::test]
            async fn is_not_found() {
                let (h, _clock) = spawn();
                seed_board(&h, &["u1"]).await;
                let lease = acquire(&h, &agent("s1"), 60_000).await["lease_id"].clone();
                let err = rpc(&h, "lease_holder", &user("x"), json!({"lease_id": lease}))
                    .await
                    .unwrap_err();
                assert_eq!(err.code, "not_found");
            }
        }

        mod on_ended_lease {
            use super::*;

            #[tokio::test]
            async fn is_not_found() {
                let (h, _clock) = spawn();
                seed_board(&h, &["u1"]).await;
                let lease = acquire(&h, &user("a"), 60_000).await["lease_id"].clone();
                ok(&h, "release", &user("a"), json!({"lease_id": lease})).await;
                ok(&h, "confirm", &user("a"), json!({"lease_id": lease})).await;
                let err = rpc(&h, "lease_holder", &user("x"), json!({"lease_id": lease}))
                    .await
                    .unwrap_err();
                assert_eq!(err.code, "not_found");
            }
        }

        mod on_agent_session_caller {
            use super::*;

            #[tokio::test]
            async fn is_refused_scope_not_allowed() {
                let (h, _clock) = spawn();
                seed_board(&h, &["u1"]).await;
                let lease = acquire(&h, &user("a"), 60_000).await["lease_id"].clone();
                let err = rpc(&h, "lease_holder", &agent("s1"), json!({"lease_id": lease}))
                    .await
                    .unwrap_err();
                assert_eq!(err.code, "scope_not_allowed");
            }
        }
    }

    mod request_holder {
        use super::*;

        fn agent(session: &str) -> Caller {
            Caller {
                holder: HolderRef::AgentSession {
                    session_id: session.into(),
                },
                project: None,
                override_reason: None,
            }
        }

        /// Board `u1` held by `user("x")`, and `waiter` queued for it;
        /// returns (x's lease, the queued request).
        async fn queued(h: &EngineHandle, waiter: &Caller) -> (Value, Value) {
            seed_board(h, &["u1"]).await;
            let theirs = acquire(h, &user("x"), 60_000).await["lease_id"].clone();
            let request = acquire(h, waiter, 60_000).await["request_id"].clone();
            (theirs, request)
        }

        mod on_queued_user_request {
            use super::*;

            #[tokio::test]
            async fn returns_its_user_holder() {
                let (h, _clock) = spawn();
                let (_, request) = queued(&h, &user("w")).await;
                let got = ok(
                    &h,
                    "request_holder",
                    &user("y"),
                    json!({"request_id": request}),
                )
                .await;
                assert_eq!(got, json!({"holder": {"kind": "user", "tag": "w"}}));
            }
        }

        mod on_pending_offer {
            use super::*;

            #[tokio::test]
            async fn returns_its_user_holder() {
                let (h, _clock) = spawn();
                let (theirs, request) = queued(&h, &user("w")).await;
                ok(&h, "release", &user("x"), json!({"lease_id": theirs})).await;
                ok(&h, "confirm", &user("x"), json!({"lease_id": theirs})).await;
                let got = ok(
                    &h,
                    "request_holder",
                    &user("y"),
                    json!({"request_id": request}),
                )
                .await;
                assert_eq!(got, json!({"holder": {"kind": "user", "tag": "w"}}));
            }
        }

        mod on_agent_request {
            use super::*;

            #[tokio::test]
            async fn is_not_found() {
                let (h, _clock) = spawn();
                let (_, request) = queued(&h, &agent("s1")).await;
                let err = rpc(
                    &h,
                    "request_holder",
                    &user("y"),
                    json!({"request_id": request}),
                )
                .await
                .unwrap_err();
                assert_eq!(err.code, "not_found");
            }
        }

        mod on_unknown_request {
            use super::*;

            #[tokio::test]
            async fn is_not_found() {
                let (h, _clock) = spawn();
                let ghost = leclerk::model::RequestId::new();
                let err = rpc(
                    &h,
                    "request_holder",
                    &user("y"),
                    json!({"request_id": ghost.as_str()}),
                )
                .await
                .unwrap_err();
                assert_eq!(err.code, "not_found");
            }
        }

        mod on_agent_session_caller {
            use super::*;

            #[tokio::test]
            async fn is_refused_scope_not_allowed() {
                let (h, _clock) = spawn();
                let (_, request) = queued(&h, &user("w")).await;
                let err = rpc(
                    &h,
                    "request_holder",
                    &agent("s1"),
                    json!({"request_id": request}),
                )
                .await
                .unwrap_err();
                assert_eq!(err.code, "scope_not_allowed");
            }
        }
    }

    /// Inventory calls naming the resource's scope (`user` or
    /// `project:<path>`), for the user's CLI, which sees every scope.
    mod explicit_scope {
        use super::*;

        const ALPHA: &str = "project:/work/alpha";

        /// Project alpha's `board`, with unit `u1`.
        async fn alpha_board(h: &EngineHandle) {
            let a = in_project("a", "/work/alpha");
            ok(
                h,
                "create_resource",
                &a,
                json!({"id": "board", "type": "generic", "scope": {"project": "/work/alpha"}}),
            )
            .await;
            ok(
                h,
                "add_unit",
                &a,
                json!({"resource": "board", "id": "u1",
                       "settings": {"type": "generic", "identity_key": "k1"}}),
            )
            .await;
        }

        fn agent() -> Caller {
            Caller {
                holder: HolderRef::AgentSession {
                    session_id: "s1".into(),
                },
                project: Some(ProjectKey("/work/alpha".into())),
                override_reason: None,
            }
        }

        mod on_user_outside_the_project {
            use super::*;

            #[tokio::test]
            async fn get_resource_finds_it() {
                let (h, _clock) = spawn();
                alpha_board(&h).await;
                let got = ok(
                    &h,
                    "get_resource",
                    &user("x"),
                    json!({"id": "board", "scope": ALPHA}),
                )
                .await;
                assert_eq!(got["scope"], json!({"project": "/work/alpha"}), "{got}");
            }

            #[tokio::test]
            async fn update_resource_changes_it() {
                let (h, _clock) = spawn();
                alpha_board(&h).await;
                ok(
                    &h,
                    "update_resource",
                    &user("x"),
                    json!({"id": "board", "scope": ALPHA, "description": "moved"}),
                )
                .await;
                let got = ok(
                    &h,
                    "get_resource",
                    &in_project("a", "/work/alpha"),
                    json!({"id": "board"}),
                )
                .await;
                assert_eq!(got["description"], "moved");
            }

            #[tokio::test]
            async fn add_and_retire_unit_change_its_units() {
                let (h, _clock) = spawn();
                alpha_board(&h).await;
                ok(
                    &h,
                    "add_unit",
                    &user("x"),
                    json!({"resource": "board", "scope": ALPHA, "id": "u2",
                           "settings": {"type": "generic", "identity_key": "k2"}}),
                )
                .await;
                ok(
                    &h,
                    "retire_unit",
                    &user("x"),
                    json!({"resource": "board", "scope": ALPHA, "unit": "u1"}),
                )
                .await;
                let got = ok(
                    &h,
                    "get_resource",
                    &in_project("a", "/work/alpha"),
                    json!({"id": "board"}),
                )
                .await;
                let ids: Vec<&Value> = got["units"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .map(|u| &u["id"])
                    .collect();
                assert_eq!(ids, [&json!("u2")], "{got}");
            }

            #[tokio::test]
            async fn delete_resource_deletes_it() {
                let (h, _clock) = spawn();
                alpha_board(&h).await;
                ok(
                    &h,
                    "delete_resource",
                    &user("x"),
                    json!({"id": "board", "scope": ALPHA}),
                )
                .await;
                let err = rpc(
                    &h,
                    "get_resource",
                    &in_project("a", "/work/alpha"),
                    json!({"id": "board"}),
                )
                .await
                .unwrap_err();
                assert_eq!(err.code, "not_found");
            }
        }

        mod without_scope {
            use super::*;

            #[tokio::test]
            async fn another_projects_resource_stays_not_found() {
                let (h, _clock) = spawn();
                alpha_board(&h).await;
                let err = rpc(&h, "get_resource", &user("x"), json!({"id": "board"}))
                    .await
                    .unwrap_err();
                assert_eq!(err.code, "not_found");
            }
        }

        mod on_scope_without_that_resource {
            use super::*;

            #[tokio::test]
            async fn is_not_found_even_when_user_scope_has_it() {
                let (h, _clock) = spawn();
                seed_board(&h, &["u1"]).await;
                let err = rpc(
                    &h,
                    "get_resource",
                    &user("x"),
                    json!({"id": "board", "scope": ALPHA}),
                )
                .await
                .unwrap_err();
                assert_eq!(err.code, "not_found");
            }
        }

        mod on_agent_session_caller {
            use super::*;

            #[tokio::test]
            async fn get_resource_is_refused_scope_not_allowed() {
                let (h, _clock) = spawn();
                alpha_board(&h).await;
                let err = rpc(
                    &h,
                    "get_resource",
                    &agent(),
                    json!({"id": "board", "scope": ALPHA}),
                )
                .await
                .unwrap_err();
                assert_eq!(err.code, "scope_not_allowed");
            }

            #[tokio::test]
            async fn unit_calls_are_refused_scope_not_allowed() {
                let (h, _clock) = spawn();
                alpha_board(&h).await;
                for (method, args) in [
                    (
                        "remove_unit",
                        json!({"resource": "board", "scope": ALPHA, "unit": "u1"}),
                    ),
                    (
                        "retire_unit",
                        json!({"resource": "board", "scope": "user", "unit": "u1"}),
                    ),
                    (
                        "update_unit",
                        json!({"resource": "board", "scope": ALPHA, "unit": "u1"}),
                    ),
                ] {
                    let err = rpc(&h, method, &agent(), args).await.unwrap_err();
                    assert_eq!(err.code, "scope_not_allowed", "{method}");
                }
            }

            #[tokio::test]
            async fn nothing_changes() {
                let (h, _clock) = spawn();
                alpha_board(&h).await;
                let _ = rpc(
                    &h,
                    "delete_resource",
                    &agent(),
                    json!({"id": "board", "scope": ALPHA}),
                )
                .await;
                ok(
                    &h,
                    "get_resource",
                    &in_project("a", "/work/alpha"),
                    json!({"id": "board"}),
                )
                .await;
            }
        }
    }

    /// Daemon-side guard: agent sessions never get a view of every scope.
    mod agent_session_guard {
        use super::*;

        fn agent() -> Caller {
            Caller {
                holder: HolderRef::AgentSession {
                    session_id: "s1".into(),
                },
                project: None,
                override_reason: None,
            }
        }

        mod on_status_view_all {
            use super::*;

            #[tokio::test]
            async fn is_refused_scope_not_allowed() {
                let (h, _clock) = spawn();
                let err = rpc(&h, "status", &agent(), json!({"view": "all"}))
                    .await
                    .unwrap_err();
                assert_eq!(err.code, "scope_not_allowed");
            }
        }

        mod on_list_resources_view_all {
            use super::*;

            #[tokio::test]
            async fn is_refused_scope_not_allowed() {
                let (h, _clock) = spawn();
                let err = rpc(&h, "list_resources", &agent(), json!({"view": "all"}))
                    .await
                    .unwrap_err();
                assert_eq!(err.code, "scope_not_allowed");
            }
        }

        mod on_caller_view {
            use super::*;

            #[tokio::test]
            async fn status_is_answered() {
                let (h, _clock) = spawn();
                ok(&h, "status", &agent(), json!({"view": "caller"})).await;
            }
        }
    }
}

mod server {
    use super::*;

    async fn send(h: &EngineHandle, req: Request<Body>) -> (StatusCode, Value) {
        let resp = http::router(h.clone()).oneshot(req).await.unwrap();
        let status = resp.status();
        let bytes = body::to_bytes(resp.into_body(), usize::MAX).await.unwrap();
        (status, serde_json::from_slice(&bytes).unwrap())
    }

    async fn post(h: &EngineHandle, method: &str, body: String) -> (StatusCode, Value) {
        let req = Request::post(format!("/v1/rpc/{method}"))
            .header("content-type", "application/json")
            .body(Body::from(body))
            .unwrap();
        send(h, req).await
    }

    async fn call(
        h: &EngineHandle,
        method: &str,
        caller: &Caller,
        args: Value,
    ) -> (StatusCode, Value) {
        post(
            h,
            method,
            json!({"caller": caller, "args": args}).to_string(),
        )
        .await
    }

    /// The `result` of a call that must succeed.
    async fn result(h: &EngineHandle, method: &str, caller: &Caller, args: Value) -> Value {
        let (status, body) = call(h, method, caller, args).await;
        assert_eq!(status, StatusCode::OK, "{method}: {body}");
        body["result"].clone()
    }

    fn error_code(body: &Value) -> &str {
        body["error"]["code"].as_str().unwrap()
    }

    mod version {
        use super::*;

        #[tokio::test]
        async fn returns_the_crate_version_and_protocol() {
            let (h, _clock) = spawn();
            let req = Request::get("/v1/version").body(Body::empty()).unwrap();
            let (status, body) = send(&h, req).await;
            assert_eq!(status, StatusCode::OK);
            assert_eq!(
                body,
                json!({"version": leclerk::VERSION, "protocol": leclerk::PROTOCOL,
                       "pid": std::process::id()})
            );
        }
    }

    mod rpc {
        use super::*;

        mod on_unknown_method {
            use super::*;

            #[tokio::test]
            async fn returns_404_error_json() {
                let (h, _clock) = spawn();
                let (status, body) = call(&h, "frobnicate", &user("a"), json!({})).await;
                assert_eq!(status, StatusCode::NOT_FOUND);
                assert_eq!(error_code(&body), "unknown_method");
                assert!(
                    body["error"]["message"]
                        .as_str()
                        .unwrap()
                        .contains("frobnicate")
                );
            }
        }

        mod on_domain_error {
            use super::*;

            #[tokio::test]
            async fn maps_code_and_status() {
                let (h, _clock) = spawn();
                let (status, body) =
                    call(&h, "get_resource", &user("a"), json!({"id": "nope"})).await;
                assert_eq!(status, StatusCode::NOT_FOUND);
                assert_eq!(error_code(&body), "not_found");
                assert_ne!(body["error"]["message"].as_str().unwrap(), "");
            }

            #[tokio::test]
            async fn maps_a_conflict_to_409() {
                let (h, _clock) = spawn();
                seed_board(&h, &[]).await;
                let (status, body) = call(
                    &h,
                    "create_resource",
                    &user("a"),
                    json!({"id": "board", "type": "generic", "scope": "user"}),
                )
                .await;
                assert_eq!(status, StatusCode::CONFLICT);
                assert_eq!(error_code(&body), "already_exists");
            }

            #[tokio::test]
            async fn maps_invalid_settings_to_422() {
                let (h, _clock) = spawn();
                seed_board(&h, &[]).await;
                let (status, body) = call(
                    &h,
                    "add_unit",
                    &user("a"),
                    json!({"resource": "board", "id": "u1",
                           "settings": {"type": "generic", "identity_key": ""}}),
                )
                .await;
                assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
                assert_eq!(error_code(&body), "invalid_settings");
            }
        }

        mod on_malformed_json {
            use super::*;

            #[tokio::test]
            async fn returns_422_invalid_request() {
                let (h, _clock) = spawn();
                let (status, body) = post(&h, "list_resources", "{not json".into()).await;
                assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
                assert_eq!(error_code(&body), "invalid_request");
            }
        }

        mod on_invalid_args {
            use super::*;

            #[tokio::test]
            async fn returns_422_invalid_request() {
                let (h, _clock) = spawn();
                let (status, body) =
                    call(&h, "get_resource", &user("a"), json!({"id": "Not An Id"})).await;
                assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
                assert_eq!(error_code(&body), "invalid_request");
            }
        }

        mod inventory_round_trip {
            use super::*;

            #[tokio::test]
            async fn creates_reads_changes_and_deletes() {
                let (h, _clock) = spawn();
                let a = user("a");
                let created = result(
                    &h,
                    "create_resource",
                    &a,
                    json!({"id": "board", "type": "generic", "scope": "user", "description": "esp"}),
                )
                .await;
                assert_eq!(created["resource"]["id"], "board");
                assert_eq!(created["resource"]["type"], "generic");
                assert_eq!(created["warnings"], json!([]));
                let unit = result(
                    &h,
                    "add_unit",
                    &a,
                    json!({"resource": "board", "id": "u1",
                           "settings": {"type": "generic", "identity_key": "k1"}}),
                )
                .await;
                assert_eq!(unit["unit"]["id"], "u1");
                let got = result(&h, "get_resource", &a, json!({"id": "board"})).await;
                assert_eq!(got["description"], "esp");
                assert_eq!(got["units"][0]["settings"]["identity_key"], "k1");
                let list = result(&h, "list_resources", &a, json!({})).await;
                assert_eq!(list.as_array().unwrap().len(), 1);
                let all = result(&h, "list_resources", &a, json!({"view": "all"})).await;
                assert_eq!(all.as_array().unwrap().len(), 1);
                let updated = result(
                    &h,
                    "update_resource",
                    &a,
                    json!({"id": "board", "usage": "on desk", "health": null}),
                )
                .await;
                assert_eq!(updated["usage"], "on desk");
                assert_eq!(updated["health"], Value::Null);
                let unit = result(
                    &h,
                    "update_unit",
                    &a,
                    json!({"resource": "board", "unit": "u1", "description": "blue"}),
                )
                .await;
                assert_eq!(unit["unit"]["description"], "blue");
                result(
                    &h,
                    "add_unit",
                    &a,
                    json!({"resource": "board", "id": "u2",
                    "settings": {"type": "generic", "identity_key": "k2"}}),
                )
                .await;
                assert_eq!(
                    result(
                        &h,
                        "retire_unit",
                        &a,
                        json!({"resource": "board", "unit": "u2"})
                    )
                    .await,
                    Value::Null
                );
                result(
                    &h,
                    "remove_unit",
                    &a,
                    json!({"resource": "board", "unit": "u1"}),
                )
                .await;
                assert_eq!(
                    result(&h, "get_resource", &a, json!({"id": "board"})).await["units"],
                    json!([])
                );
                result(&h, "delete_resource", &a, json!({"id": "board"})).await;
                let (status, _) = call(&h, "get_resource", &a, json!({"id": "board"})).await;
                assert_eq!(status, StatusCode::NOT_FOUND);
            }
        }

        mod promotions_round_trip {
            use super::*;

            #[tokio::test]
            async fn lists_and_approves_a_pending_promotion() {
                let (h, _clock) = spawn();
                let b = in_project("b", "/p/b");
                let a = in_project("a", "/p/a");
                for (who, project, id) in [(&b, "/p/b", "theirs"), (&a, "/p/a", "mine")] {
                    result(
                        &h,
                        "create_resource",
                        who,
                        json!({"id": id, "type": "generic", "scope": {"project": project}}),
                    )
                    .await;
                }
                result(
                    &h,
                    "add_unit",
                    &b,
                    json!({"resource": "theirs", "id": "t1",
                    "settings": {"type": "generic", "identity_key": "same"}}),
                )
                .await;
                let added = result(
                    &h,
                    "add_unit",
                    &a,
                    json!({"resource": "mine", "id": "m1",
                    "settings": {"type": "generic", "identity_key": "same"}}),
                )
                .await;
                assert_eq!(added["warnings"][0]["kind"], "similar_in_other_project");
                let promos = result(&h, "list_promotions", &user("u"), json!({})).await;
                assert_eq!(promos[0]["resource"], "theirs");
                let promoted = result(
                    &h,
                    "approve_promotion",
                    &user("u"),
                    json!({"id": promos[0]["id"], "new_id": "shared"}),
                )
                .await;
                assert_eq!(promoted["id"], "shared");
                assert_eq!(promoted["scope"], "user");
                assert_eq!(
                    result(&h, "list_promotions", &user("u"), json!({})).await,
                    json!([])
                );
            }
        }

        mod lease_round_trip {
            use super::*;

            #[tokio::test]
            async fn runs_a_lease_from_grant_to_handover() {
                let (h, _clock) = spawn();
                seed_board(&h, &["u1"]).await;
                let (a, b, c) = (user("a"), user("b"), user("c"));
                let acquire = |who: &Caller| {
                    let who = who.clone();
                    let h = h.clone();
                    async move {
                        result(
                            &h,
                            "acquire",
                            &who,
                            json!({
                                "target": {"resource": "board", "unit": "u1"},
                                "duration_ms": 60_000, "priority": "normal", "purpose": "flash",
                            }),
                        )
                        .await
                    }
                };
                let grant = acquire(&a).await;
                assert_eq!(grant["outcome"], "granted");
                let lease = json!({"lease_id": grant["lease_id"]});
                let queued = acquire(&b).await;
                assert_eq!(queued["outcome"], "queued");
                assert_eq!(queued["position"], 1);
                assert!(queued.get("estimated_wait_ms").is_some());
                let cq = acquire(&c).await;
                result(&h, "cancel", &c, json!({"request_id": cq["request_id"]})).await;

                let view = result(
                    &h,
                    "set_interruptible",
                    &a,
                    json!({"lease_id": grant["lease_id"], "interruptible": true}),
                )
                .await;
                assert_eq!(view["interruptible"], true);
                assert_eq!(view["duration_ms"], 60_000);
                let ext = result(
                    &h,
                    "extend",
                    &a,
                    json!({"lease_id": grant["lease_id"], "ends_at": T0 + 120_000}),
                )
                .await;
                assert_eq!(ext["ends_at"], T0 + 120_000);
                let (status, body) = call(&h, "refuse_yield", &a, lease.clone()).await;
                assert_eq!(
                    (status, error_code(&body)),
                    (StatusCode::CONFLICT, "bad_state")
                );
                let (status, body) = call(&h, "reclaim", &a, lease.clone()).await;
                assert_eq!(
                    (status, error_code(&body)),
                    (StatusCode::CONFLICT, "bad_state")
                );

                let released = result(&h, "release", &a, lease.clone()).await;
                assert_eq!(released["state"], "cleaning");
                let more = result(
                    &h,
                    "request_cleanup_extension",
                    &a,
                    json!({"lease_id": grant["lease_id"], "reason": "flashing"}),
                )
                .await;
                assert_eq!(more["state"], "cleaning");
                result(
                    &h,
                    "confirm",
                    &a,
                    json!({"lease_id": grant["lease_id"], "how": "clean"}),
                )
                .await;

                let offer = h.wait_notices(b.holder.clone(), PATIENCE).await.unwrap();
                let offered = offer
                    .iter()
                    .find(|n| n.kind == NoticeKind::Offered)
                    .unwrap();
                let lease_b = offered.lease_id.clone().unwrap();
                let claimed = result(&h, "claim", &b, json!({"lease_id": lease_b})).await;
                assert_eq!(claimed["state"], "held");
                let (status, body) = call(&h, "claim", &a, json!({"lease_id": lease_b})).await;
                assert_eq!(
                    (status, error_code(&body)),
                    (StatusCode::CONFLICT, "not_holder")
                );
            }
        }

        mod status_round_trip {
            use super::*;

            #[tokio::test]
            async fn reports_units_and_holders() {
                let (h, _clock) = spawn();
                seed_board(&h, &["u1"]).await;
                acquire(&h, &user("a"), 60_000).await;
                let status = result(&h, "status", &user("b"), json!({"view": "caller"})).await;
                let unit = &status["resources"][0]["units"][0];
                assert_eq!(unit["id"], "u1");
                assert_eq!(unit["occupancy"]["kind"], "held");
                let resource = &status["resources"][0];
                assert_eq!(resource["type"], "generic");
                assert_eq!(resource.get("ty"), None);
                let all = result(&h, "status", &user("b"), json!({"view": "all"})).await;
                assert_eq!(all["resources"].as_array().unwrap().len(), 1);
            }
        }

        mod audit_round_trip {
            use super::*;

            #[tokio::test]
            async fn lists_entries_newest_first_with_filters() {
                let (h, _clock) = spawn();
                seed_board(&h, &["u1"]).await;
                let all = result(&h, "list_audit", &user("a"), json!({})).await;
                assert_eq!(all[0]["action"], "unit_added");
                assert_eq!(all[1]["action"], "resource_created");
                assert_eq!(all[1]["actor"], json!({"kind": "user", "tag": "admin"}));
                let only = result(
                    &h,
                    "list_audit",
                    &user("a"),
                    json!({"action": "resource_created", "limit": 5, "since": T0}),
                )
                .await;
                assert_eq!(only.as_array().unwrap().len(), 1);
            }
        }

        mod daemon_stop_round_trip {
            use super::*;

            #[tokio::test]
            async fn answers_and_stops() {
                let (h, _clock) = spawn();
                let out = result(&h, "daemon_stop", &user("admin"), json!({})).await;
                assert_eq!(out, json!({"stopping": true}));
                tokio::time::timeout(PATIENCE, h.stopped()).await.unwrap();
            }
        }
    }

    mod notices {
        use super::*;

        /// `value`'s JSON encoding, percent-encoded for a query string.
        fn encoded(value: &impl serde::Serialize) -> String {
            serde_json::to_string(value)
                .unwrap()
                .bytes()
                .map(|b| match b {
                    b'a'..=b'z' | b'A'..=b'Z' | b'0'..=b'9' | b'-' | b'_' | b'.' => {
                        (b as char).to_string()
                    }
                    _ => format!("%{b:02X}"),
                })
                .collect()
        }

        /// The long-poll of `holder`'s notices, asked by `caller`.
        fn url_as(caller: &Caller, holder: &HolderRef, wait: u64) -> String {
            let (caller, holder) = (encoded(caller), encoded(holder));
            format!("/v1/notices?holder={holder}&caller={caller}&wait={wait}")
        }

        /// The long-poll of `holder`'s notices, asked by `holder` itself.
        fn url(holder: &HolderRef, wait: u64) -> String {
            let caller = Caller {
                holder: holder.clone(),
                project: None,
                override_reason: None,
            };
            url_as(&caller, holder, wait)
        }

        mod on_pending_notices {
            use super::*;

            #[tokio::test]
            async fn returns_them_as_result() {
                let (h, _clock) = spawn();
                seed_board(&h, &["u1"]).await;
                let grant = acquire(&h, &user("a"), 60_000).await;
                acquire(&h, &user("b"), 60_000).await;
                h.wait_notices(holder("b"), Duration::ZERO).await.unwrap();
                let id = grant["lease_id"].clone();
                ok(&h, "release", &user("a"), json!({"lease_id": id})).await;
                ok(&h, "confirm", &user("a"), json!({"lease_id": id})).await;
                let req = Request::get(url(&holder("b"), 5))
                    .body(Body::empty())
                    .unwrap();
                let (status, body) = send(&h, req).await;
                assert_eq!(status, StatusCode::OK);
                assert_eq!(body["result"][0]["kind"], "offered");
            }
        }

        mod on_nothing_pending {
            use super::*;

            #[tokio::test]
            async fn returns_an_empty_list() {
                let (h, _clock) = spawn();
                let req = Request::get(url(&holder("b"), 0))
                    .body(Body::empty())
                    .unwrap();
                let (status, body) = send(&h, req).await;
                assert_eq!(status, StatusCode::OK);
                assert_eq!(body, json!({"result": []}));
            }
        }

        mod on_pending_notices_not_acknowledged {
            use super::*;

            #[tokio::test]
            async fn returns_them_again() {
                let (h, _clock) = spawn();
                seed_board(&h, &["u1"]).await;
                let grant = acquire(&h, &user("b"), 60_000).await;
                ok(
                    &h,
                    "release",
                    &user("b"),
                    json!({"lease_id": grant["lease_id"]}),
                )
                .await;
                let get = || {
                    Request::get(url(&holder("b"), 0))
                        .body(Body::empty())
                        .unwrap()
                };
                let (_, first) = send(&h, get()).await;
                let (_, second) = send(&h, get()).await;
                assert_eq!(first["result"].as_array().map(Vec::len), Some(1));
                assert_eq!(second, first);
            }
        }

        mod on_an_acknowledgement {
            use super::*;

            /// `POST /v1/notices/ack` as `caller`, naming `ids`.
            fn ack(caller: &Caller, ids: &Value) -> Request<Body> {
                Request::post("/v1/notices/ack")
                    .body(Body::from(
                        json!({"caller": caller, "ids": ids}).to_string(),
                    ))
                    .unwrap()
            }

            /// `b` has one notice, already returned: its id.
            async fn returned(h: &EngineHandle) -> Value {
                seed_board(h, &["u1"]).await;
                let grant = acquire(h, &user("b"), 60_000).await;
                ok(
                    h,
                    "release",
                    &user("b"),
                    json!({"lease_id": grant["lease_id"]}),
                )
                .await;
                let req = Request::get(url(&holder("b"), 0))
                    .body(Body::empty())
                    .unwrap();
                let (_, body) = send(h, req).await;
                json!([body["result"][0]["id"]])
            }

            #[tokio::test]
            async fn marks_the_callers_notices_delivered() {
                let (h, _clock) = spawn();
                let ids = returned(&h).await;
                let (status, body) = send(&h, ack(&user("b"), &ids)).await;
                assert_eq!(status, StatusCode::OK);
                assert_eq!(body, json!({"result": 1}));
            }

            #[tokio::test]
            async fn leaves_another_holders_notices_pending() {
                let (h, _clock) = spawn();
                let ids = returned(&h).await;
                let (_, body) = send(&h, ack(&user("a"), &ids)).await;
                assert_eq!(body, json!({"result": 0}));
            }
        }

        mod on_a_holder_other_than_the_callers {
            use super::*;

            #[tokio::test]
            async fn refuses_with_not_yours() {
                let (h, _clock) = spawn();
                let req = Request::get(url_as(&user("a"), &holder("b"), 0))
                    .body(Body::empty())
                    .unwrap();
                let (status, body) = send(&h, req).await;
                assert_eq!(status, StatusCode::CONFLICT);
                assert_eq!(error_code(&body), "not_yours");
            }
        }

        mod on_bad_holder {
            use super::*;

            #[tokio::test]
            async fn returns_422_invalid_request() {
                let (h, _clock) = spawn();
                let caller = encoded(&user("a"));
                let req = Request::get(format!("/v1/notices?holder=nope&caller={caller}&wait=0"))
                    .body(Body::empty())
                    .unwrap();
                let (status, body) = send(&h, req).await;
                assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
                assert_eq!(error_code(&body), "invalid_request");
            }
        }

        mod on_no_caller {
            use super::*;

            #[tokio::test]
            async fn returns_422_invalid_request() {
                let (h, _clock) = spawn();
                let who = encoded(&holder("a"));
                let req = Request::get(format!("/v1/notices?holder={who}&wait=0"))
                    .body(Body::empty())
                    .unwrap();
                let (status, body) = send(&h, req).await;
                assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
                assert_eq!(error_code(&body), "invalid_request");
            }
        }
    }
}

mod api_error {
    use super::*;
    use leclerk::admin::AdminError;
    use leclerk::inventory::InventoryError;
    use leclerk::model::LeaseId;
    use leclerk::scheduler::SchedulerError;

    fn details(e: impl Into<ApiError>) -> Option<Value> {
        e.into().details
    }

    mod details {
        use super::*;

        #[test]
        fn extend_refused_carries_waiting_purpose() {
            let e = SchedulerError::ExtendRefused {
                waiting_purpose: Some("flash".into()),
            };
            assert_eq!(details(e), Some(json!({"waiting_purpose": "flash"})));
        }

        #[test]
        fn borrower_not_overrun_carries_due_at() {
            let e = SchedulerError::BorrowerNotOverrun { due_at: Some(42) };
            assert_eq!(details(e), Some(json!({"due_at": 42})));
        }

        #[test]
        fn link_conflict_carries_leases() {
            let (a, b) = (LeaseId::new(), LeaseId::new());
            let e = InventoryError::LinkConflict {
                units: vec!["r/a".into(), "r/b".into()],
                leases: vec![a.clone(), b.clone()],
            };
            assert_eq!(details(e), Some(json!({"leases": [a, b]})));
            let e = AdminError::LinkConflict {
                units: vec!["r/a".into(), "r/b".into()],
                leases: vec![a.clone()],
            };
            assert_eq!(details(e), Some(json!({"leases": [a]})));
        }

        #[test]
        fn ambiguous_duplicate_carries_units() {
            let e = InventoryError::AmbiguousDuplicate {
                units: vec!["r/a".into(), "s/b".into()],
            };
            assert_eq!(details(e), Some(json!({"units": ["r/a", "s/b"]})));
        }

        #[test]
        fn ambiguous_path_carries_the_suggested_path_when_known() {
            let e = InventoryError::AmbiguousPath {
                path: "/dev/serial/by-id/x".into(),
                suggested: Some("/dev/serial/by-path/p".into()),
            };
            assert_eq!(
                details(e),
                Some(json!({"suggested_path": "/dev/serial/by-path/p"}))
            );
        }

        #[test]
        fn ambiguous_path_carries_no_details_without_a_suggestion() {
            let e = InventoryError::AmbiguousPath {
                path: "/dev/serial/by-id/x".into(),
                suggested: None,
            };
            assert_eq!(details(e), None);
        }

        #[test]
        fn import_clash_carries_ids() {
            let e = AdminError::ImportClash {
                ids: vec!["board (user)".into()],
            };
            assert_eq!(details(e), Some(json!({"ids": ["board (user)"]})));
        }

        #[test]
        fn duplicate_in_scope_carries_resource_unit_and_descriptions() {
            let e = InventoryError::DuplicateInScope {
                resource: ResourceId::parse("board").unwrap(),
                unit: UnitId::parse("u1").unwrap(),
                resource_description: "boards".into(),
                unit_description: "left port".into(),
            };
            assert_eq!(
                details(e),
                Some(json!({"resource": "board", "unit": "u1",
                            "resource_description": "boards", "unit_description": "left port"}))
            );
        }

        #[test]
        fn not_directly_linked_carries_via() {
            let e = AdminError::NotDirectlyLinked {
                via: vec!["r/c".into()],
            };
            assert_eq!(details(e), Some(json!({"via": ["r/c"]})));
        }

        #[test]
        fn an_error_without_details_omits_the_field_on_the_wire() {
            let e = ApiError::from(SchedulerError::NotFound);
            assert_eq!(e.details, None);
            let wire = serde_json::to_value(&e).unwrap();
            assert_eq!(wire.get("details"), None, "{wire}");
        }

        #[tokio::test]
        async fn travels_inside_the_error_object_over_http() {
            let (h, _clock) = spawn();
            seed_board(&h, &["u1"]).await;
            let resp = http::router(h.clone())
                .oneshot(
                    Request::post("/v1/rpc/add_unit")
                        .header("content-type", "application/json")
                        .body(Body::from(
                            json!({"caller": user("admin"), "args": {
                                "resource": "board", "id": "u2",
                                "settings": {"type": "generic", "identity_key": "key-u1"}}})
                            .to_string(),
                        ))
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(resp.status(), StatusCode::CONFLICT);
            let bytes = body::to_bytes(resp.into_body(), usize::MAX).await.unwrap();
            let body: Value = serde_json::from_slice(&bytes).unwrap();
            assert_eq!(body["error"]["code"], "duplicate_in_scope");
            assert_eq!(
                body["error"]["details"],
                json!({"resource": "board", "unit": "u1",
                       "resource_description": "", "unit_description": ""})
            );
        }
    }
}

mod lease_rpc {
    use super::*;

    async fn err(h: &EngineHandle, method: &str, who: &Caller, args: Value) -> ApiError {
        match rpc(h, method, who, args).await {
            Ok(v) => panic!("{method} unexpectedly succeeded: {v}"),
            Err(e) => e,
        }
    }

    async fn granted(h: &EngineHandle, who: &Caller) -> Value {
        let out = acquire(h, who, 600_000).await;
        assert_eq!(out["outcome"], "granted", "{out}");
        out["lease_id"].clone()
    }

    /// `a` held `board/u1` and handed it over; `b` has an open offer and
    /// `c` waits behind it. Returns b's offered lease and request ids.
    async fn offered_to_b(h: &EngineHandle) -> (Value, Value) {
        seed_board(h, &["u1"]).await;
        let lease = granted(h, &user("a")).await;
        let queued = acquire(h, &user("b"), 60_000).await;
        acquire(h, &user("c"), 60_000).await;
        ok(h, "release", &user("a"), json!({"lease_id": lease})).await;
        ok(h, "confirm", &user("a"), json!({"lease_id": lease})).await;
        let mine = ok(h, "list_my_leases", &user("b"), json!({})).await;
        assert_eq!(mine["leases"][0]["state"], "offered", "{mine}");
        (
            mine["leases"][0]["lease_id"].clone(),
            queued["request_id"].clone(),
        )
    }

    async fn offers(h: &EngineHandle, who: &Caller) -> usize {
        h.wait_notices(who.holder.clone(), Duration::ZERO)
            .await
            .unwrap()
            .iter()
            .filter(|n| n.kind == NoticeKind::Offered)
            .count()
    }

    mod release {
        use super::*;

        mod on_failed {
            use super::*;

            #[tokio::test]
            async fn ends_the_lease_at_once_with_command_failed() {
                let (h, _clock) = spawn();
                seed_board(&h, &["u1"]).await;
                let lease = granted(&h, &user("a")).await;
                let view = ok(
                    &h,
                    "release",
                    &user("a"),
                    json!({"lease_id": lease, "failed": true}),
                )
                .await;
                assert_eq!(view["state"], "ended");
                assert_eq!(view["end_cause"], "command_failed");
            }

            #[tokio::test]
            async fn marks_the_unit_dirty_command_failed() {
                let (h, _clock) = spawn();
                seed_board(&h, &["u1"]).await;
                let lease = granted(&h, &user("a")).await;
                ok(
                    &h,
                    "release",
                    &user("a"),
                    json!({"lease_id": lease, "failed": true}),
                )
                .await;
                let board = ok(&h, "get_resource", &user("a"), json!({"id": "board"})).await;
                assert_eq!(board["units"][0]["dirty"]["reason"], "command_failed");
            }
        }

        mod on_not_failed {
            use super::*;

            #[tokio::test]
            async fn starts_cleaning_as_before() {
                let (h, _clock) = spawn();
                seed_board(&h, &["u1"]).await;
                let lease = granted(&h, &user("a")).await;
                let view = ok(&h, "release", &user("a"), json!({"lease_id": lease})).await;
                assert_eq!(view["state"], "cleaning");
            }
        }

        mod on_an_offered_lease {
            use super::*;

            #[tokio::test]
            async fn ends_it_unclaimed() {
                let (h, _clock) = spawn();
                let (lease, _) = offered_to_b(&h).await;
                let view = ok(&h, "release", &user("b"), json!({"lease_id": lease})).await;
                assert_eq!(view["state"], "ended");
                assert_eq!(view["end_cause"], "unclaimed");
            }

            #[tokio::test]
            async fn offers_the_unit_to_the_next_waiter() {
                let (h, _clock) = spawn();
                let (lease, _) = offered_to_b(&h).await;
                ok(&h, "release", &user("b"), json!({"lease_id": lease})).await;
                assert_eq!(offers(&h, &user("c")).await, 1);
            }
        }
    }

    mod cancel {
        use super::*;

        mod on_a_request_already_offered {
            use super::*;

            #[tokio::test]
            async fn ends_the_offer_unclaimed_and_offers_the_next_waiter() {
                let (h, _clock) = spawn();
                let (lease, request) = offered_to_b(&h).await;
                ok(&h, "cancel", &user("b"), json!({"request_id": request})).await;
                let view = ok(&h, "get_lease", &user("b"), json!({"lease_id": lease})).await;
                assert_eq!(view["state"], "ended");
                assert_eq!(view["end_cause"], "unclaimed");
                assert_eq!(offers(&h, &user("c")).await, 1);
            }

            #[tokio::test]
            async fn refuses_someone_else() {
                let (h, _clock) = spawn();
                let (_, request) = offered_to_b(&h).await;
                let e = err(&h, "cancel", &user("c"), json!({"request_id": request})).await;
                assert_eq!(e.code, "not_holder");
            }
        }
    }

    mod get_lease {
        use super::*;

        mod on_the_holders_own_lease {
            use super::*;

            #[tokio::test]
            async fn returns_the_full_lease_view() {
                let (h, _clock) = spawn();
                seed_board(&h, &["u1"]).await;
                let lease = granted(&h, &user("a")).await;
                let view = ok(&h, "get_lease", &user("a"), json!({"lease_id": lease})).await;
                assert_eq!(view["lease_id"], lease);
                assert_eq!(view["state"], "held");
                assert_eq!(view["resource"], "board");
                assert_eq!(view["unit"], "u1");
                assert_eq!(view["settings"]["identity_key"], "key-u1");
                assert_eq!(view["ends_at"], T0 + 600_000);
                assert_eq!(view["priority"], "normal");
                assert_eq!(view["interruptible"], false);
                assert_eq!(view["purpose"], "test");
                for key in ["claim_deadline", "cleanup_deadline", "end_cause"] {
                    assert_eq!(view[key], Value::Null, "{key}");
                    assert!(view.get(key).is_some(), "{key} missing");
                }
            }
        }

        mod on_someone_elses_lease {
            use super::*;

            #[tokio::test]
            async fn returns_not_found() {
                let (h, _clock) = spawn();
                seed_board(&h, &["u1"]).await;
                let lease = granted(&h, &user("a")).await;
                let e = err(&h, "get_lease", &user("b"), json!({"lease_id": lease})).await;
                assert_eq!(e.code, "not_found");
            }
        }
    }

    mod list_my_leases {
        use super::*;

        #[tokio::test]
        async fn returns_live_leases_and_queued_requests_with_positions() {
            let (h, _clock) = spawn();
            seed_board(&h, &["u1"]).await;
            let lease = granted(&h, &user("a")).await;
            acquire(&h, &user("b"), 60_000).await;
            let queued = acquire(&h, &user("a"), 60_000).await;
            let mine = ok(&h, "list_my_leases", &user("a"), json!({})).await;
            let leases = mine["leases"].as_array().unwrap();
            assert_eq!(leases.len(), 1);
            assert_eq!(leases[0]["lease_id"], lease);
            let requests = mine["requests"].as_array().unwrap();
            assert_eq!(requests.len(), 1);
            assert_eq!(requests[0]["request_id"], queued["request_id"]);
            assert_eq!(requests[0]["resource"], "board");
            assert_eq!(requests[0]["position"], 2);
        }

        #[tokio::test]
        async fn leaves_out_ended_leases_and_other_holders() {
            let (h, _clock) = spawn();
            seed_board(&h, &["u1", "u2"]).await;
            let lease = granted(&h, &user("a")).await;
            granted(&h, &user("b")).await;
            ok(
                &h,
                "release",
                &user("a"),
                json!({"lease_id": lease, "failed": true}),
            )
            .await;
            let mine = ok(&h, "list_my_leases", &user("a"), json!({})).await;
            assert_eq!(mine, json!({"leases": [], "requests": []}));
        }
    }
}

mod wire_text {
    use super::*;

    async fn board(h: &EngineHandle) -> Value {
        ok(
            h,
            "create_resource",
            &user("a"),
            json!({"id": "board", "type": "device", "scope": "user",
                   "description": "dev boards", "usage": "flash {unit.path}"}),
        )
        .await;
        ok(
            h,
            "add_unit",
            &user("a"),
            json!({"resource": "board", "id": "u1",
                   "settings": {"type": "device", "path": "/dev/ttyUSB0"},
                   "description": "left port"}),
        )
        .await;
        ok(h, "get_resource", &user("a"), json!({"id": "board"})).await
    }

    mod create_resource {
        use super::*;

        mod on_args_with_description_and_usage {
            use super::*;

            #[tokio::test]
            async fn round_trips_into_get_resource() {
                let (h, _clock) = spawn();
                let got = board(&h).await;
                assert_eq!(got["description"], "dev boards");
                assert_eq!(got["usage"], "flash {unit.path}");
            }
        }

        mod on_args_with_legacy_notes {
            use super::*;

            #[test]
            fn is_rejected_as_an_unknown_field() {
                let e = Command::parse(
                    "create_resource",
                    user("a"),
                    json!({"id": "b", "type": "generic", "scope": "user", "notes": "x"}),
                )
                .unwrap_err();
                assert_eq!(e.code, "invalid_request");
            }
        }

        mod on_an_unknown_placeholder {
            use super::*;

            #[tokio::test]
            async fn fails_with_unknown_placeholder_and_details() {
                let (h, _clock) = spawn();
                let e = rpc(
                    &h,
                    "create_resource",
                    &user("a"),
                    json!({"id": "b", "type": "device", "scope": "user",
                           "usage": "{unit.pth}"}),
                )
                .await
                .unwrap_err();
                assert_eq!(e.code, "unknown_placeholder");
                assert_eq!(e.details.unwrap()["placeholder"], "unit.pth");
            }
        }
    }

    mod update_resource {
        use super::*;

        mod on_args_with_description_and_usage {
            use super::*;

            #[tokio::test]
            async fn round_trips_into_get_resource() {
                let (h, _clock) = spawn();
                board(&h).await;
                ok(
                    &h,
                    "update_resource",
                    &user("a"),
                    json!({"id": "board", "description": "new", "usage": "use {unit.id}"}),
                )
                .await;
                let got = ok(&h, "get_resource", &user("a"), json!({"id": "board"})).await;
                assert_eq!(got["description"], "new");
                assert_eq!(got["usage"], "use {unit.id}");
            }
        }

        mod on_args_with_legacy_notes {
            use super::*;

            #[test]
            fn is_rejected_as_an_unknown_field() {
                let e = Command::parse(
                    "update_resource",
                    user("a"),
                    json!({"id": "board", "notes": "x"}),
                )
                .unwrap_err();
                assert_eq!(e.code, "invalid_request");
            }
        }
    }

    mod add_unit {
        use super::*;

        mod on_args_with_description {
            use super::*;

            #[tokio::test]
            async fn round_trips_into_get_resource() {
                let (h, _clock) = spawn();
                let got = board(&h).await;
                assert_eq!(got["units"][0]["description"], "left port");
            }
        }

        mod on_args_with_legacy_notes {
            use super::*;

            #[test]
            fn is_rejected_as_an_unknown_field() {
                let e = Command::parse(
                    "add_unit",
                    user("a"),
                    json!({"resource": "board", "id": "u1", "notes": "x",
                           "settings": {"type": "generic", "identity_key": "k"}}),
                )
                .unwrap_err();
                assert_eq!(e.code, "invalid_request");
            }
        }
    }

    mod update_unit {
        use super::*;

        mod on_args_with_description {
            use super::*;

            #[tokio::test]
            async fn round_trips_into_get_resource() {
                let (h, _clock) = spawn();
                board(&h).await;
                ok(
                    &h,
                    "update_unit",
                    &user("a"),
                    json!({"resource": "board", "unit": "u1", "description": "right port"}),
                )
                .await;
                let got = ok(&h, "get_resource", &user("a"), json!({"id": "board"})).await;
                assert_eq!(got["units"][0]["description"], "right port");
            }
        }

        mod on_args_with_legacy_notes {
            use super::*;

            #[test]
            fn is_rejected_as_an_unknown_field() {
                let e = Command::parse(
                    "update_unit",
                    user("a"),
                    json!({"resource": "board", "unit": "u1", "notes": "x"}),
                )
                .unwrap_err();
                assert_eq!(e.code, "invalid_request");
            }
        }
    }

    mod resource_and_unit_views {
        use super::*;

        mod on_json {
            use super::*;

            #[tokio::test]
            async fn expose_description_and_usage_and_no_notes() {
                let (h, _clock) = spawn();
                let got = board(&h).await;
                assert!(got.get("notes").is_none(), "{got}");
                assert!(got["units"][0].get("notes").is_none(), "{got}");
                assert!(got.get("usage").is_some());
                assert!(got["units"][0].get("description").is_some());
            }
        }
    }

    mod list_resources {
        use super::*;

        mod on_a_resource_with_text {
            use super::*;

            #[tokio::test]
            async fn includes_descriptions_and_usage() {
                let (h, _clock) = spawn();
                board(&h).await;
                let list = ok(&h, "list_resources", &user("a"), json!({})).await;
                assert_eq!(list[0]["description"], "dev boards");
                assert_eq!(list[0]["usage"], "flash {unit.path}");
                assert_eq!(list[0]["units"][0]["description"], "left port");
            }
        }
    }

    mod list_promotions {
        use super::*;

        mod on_a_pending_promotion {
            use super::*;

            #[tokio::test]
            async fn exposes_the_resources_description() {
                let (h, _clock) = spawn();
                let b = in_project("b", "/p/b");
                let a = in_project("a", "/p/a");
                for (who, project, id, text) in [
                    (&b, "/p/b", "theirs", "their board"),
                    (&a, "/p/a", "mine", "my board"),
                ] {
                    ok(
                        &h,
                        "create_resource",
                        who,
                        json!({"id": id, "type": "generic", "scope": {"project": project},
                               "description": text}),
                    )
                    .await;
                    ok(
                        &h,
                        "add_unit",
                        who,
                        json!({"resource": id, "id": "u1",
                               "settings": {"type": "generic", "identity_key": "same"}}),
                    )
                    .await;
                }
                let promos = ok(&h, "list_promotions", &user("u"), json!({})).await;
                assert_eq!(promos[0]["description"], "their board");
            }
        }
    }
}

mod brief {
    use super::*;

    mod acquire {
        use super::*;

        mod on_a_device_resource_with_a_usage_template {
            use super::*;

            #[tokio::test]
            async fn returns_the_rendered_usage() {
                let (h, _clock) = spawn();
                let admin = user("admin");
                ok(
                    &h,
                    "create_resource",
                    &admin,
                    json!({
                        "id": "rig", "type": "device", "scope": "user",
                        "description": "ESP32 rig",
                        "usage": "flash: idf.py -p {unit.path} flash; env ${PORT}",
                    }),
                )
                .await;
                ok(
                    &h,
                    "add_unit",
                    &admin,
                    json!({
                        "resource": "rig", "id": "u1", "description": "left board",
                        "settings": {"type": "device", "path": "/dev/ttyU1"},
                    }),
                )
                .await;
                let out = ok(
                    &h,
                    "acquire",
                    &user("a"),
                    json!({"target": {"resource": "rig"}, "duration_ms": 60_000, "purpose": "t"}),
                )
                .await;
                assert_eq!(
                    out["usage"],
                    "flash: idf.py -p /dev/ttyU1 flash; env ${PORT}"
                );
                assert_eq!(out["resource_description"], "ESP32 rig");
                assert_eq!(out["unit_description"], "left board");
            }
        }
    }
}

mod wire_tags {
    use super::*;

    async fn err(h: &EngineHandle, method: &str, who: &Caller, args: Value) -> ApiError {
        match rpc(h, method, who, args).await {
            Ok(v) => panic!("{method} unexpectedly succeeded: {v}"),
            Err(e) => e,
        }
    }

    async fn create(h: &EngineHandle, who: &Caller, id: &str, scope: Value, tags: Value) -> Value {
        ok(
            h,
            "create_resource",
            who,
            json!({"id": id, "type": "generic", "scope": scope, "tags": tags}),
        )
        .await
    }

    mod resource_view {
        use super::*;

        mod on_create_with_tags {
            use super::*;

            async fn board_with_tags(h: &EngineHandle) -> Value {
                create(
                    h,
                    &user("a"),
                    "board",
                    json!("user"),
                    json!(["zigbee", "esp32"]),
                )
                .await
            }

            #[tokio::test]
            async fn the_create_result_shows_the_tags_sorted() {
                let (h, _clock) = spawn();
                let created = board_with_tags(&h).await;
                assert_eq!(created["resource"]["tags"], json!(["esp32", "zigbee"]));
            }

            #[tokio::test]
            async fn get_resource_shows_the_tags_sorted() {
                let (h, _clock) = spawn();
                board_with_tags(&h).await;
                let got = ok(&h, "get_resource", &user("a"), json!({"id": "board"})).await;
                assert_eq!(got["tags"], json!(["esp32", "zigbee"]));
            }

            #[tokio::test]
            async fn list_resources_shows_the_tags_sorted() {
                let (h, _clock) = spawn();
                board_with_tags(&h).await;
                let list = ok(&h, "list_resources", &user("a"), json!({})).await;
                assert_eq!(list[0]["tags"], json!(["esp32", "zigbee"]));
            }
        }

        mod on_create_without_tags {
            use super::*;

            #[tokio::test]
            async fn shows_an_empty_array() {
                let (h, _clock) = spawn();
                seed_board(&h, &[]).await;
                let got = ok(&h, "get_resource", &user("a"), json!({"id": "board"})).await;
                assert_eq!(got["tags"], json!([]));
            }
        }
    }

    mod update_resource {
        use super::*;

        mod on_tags_add_tags_and_remove_tags {
            use super::*;

            async fn board() -> EngineHandle {
                let (h, _clock) = spawn();
                create(&h, &user("a"), "board", json!("user"), json!(["esp32"])).await;
                h
            }

            #[tokio::test]
            async fn add_tags_and_remove_tags_edit_the_set() {
                let h = board().await;
                let got = ok(
                    &h,
                    "update_resource",
                    &user("a"),
                    json!({"id": "board", "add_tags": ["thread"], "remove_tags": ["esp32"]}),
                )
                .await;
                assert_eq!(got["tags"], json!(["thread"]));
            }

            #[tokio::test]
            async fn tags_replaces_the_set() {
                let h = board().await;
                let got = ok(
                    &h,
                    "update_resource",
                    &user("a"),
                    json!({"id": "board", "tags": ["c6", "zigbee"]}),
                )
                .await;
                assert_eq!(got["tags"], json!(["c6", "zigbee"]));
            }

            #[tokio::test]
            async fn an_empty_tags_array_clears_the_set() {
                let h = board().await;
                let got = ok(
                    &h,
                    "update_resource",
                    &user("a"),
                    json!({"id": "board", "tags": []}),
                )
                .await;
                assert_eq!(got["tags"], json!([]));
            }
        }

        mod on_tags_with_add_tags {
            use super::*;

            #[tokio::test]
            async fn returns_conflicting_tag_edit_with_details() {
                let (h, _clock) = spawn();
                create(&h, &user("a"), "board", json!("user"), json!(["esp32"])).await;
                let e = err(
                    &h,
                    "update_resource",
                    &user("a"),
                    json!({"id": "board", "tags": [], "add_tags": ["x"]}),
                )
                .await;
                assert_eq!(e.code, "conflicting_tag_edit");
                assert_eq!(
                    e.details,
                    Some(json!({"reason": "replace_with_add_or_remove"}))
                );
            }
        }
    }

    mod grant_and_lease_views {
        use super::*;

        async fn tagged_rig(h: &EngineHandle) {
            create(
                h,
                &user("a"),
                "board",
                json!("user"),
                json!(["zigbee", "esp32"]),
            )
            .await;
            ok(
                h,
                "add_unit",
                &user("a"),
                json!({"resource": "board", "id": "u1",
                       "settings": {"type": "generic", "identity_key": "k1"}}),
            )
            .await;
        }

        mod on_a_tagged_resource {
            use super::*;

            #[tokio::test]
            async fn acquire_grant_exposes_resource_tags_sorted() {
                let (h, _clock) = spawn();
                tagged_rig(&h).await;
                let out = ok(
                    &h,
                    "acquire",
                    &user("a"),
                    json!({"target": {"resource": "board"}, "duration_ms": 60_000, "purpose": "t"}),
                )
                .await;
                assert_eq!(out["resource_tags"], json!(["esp32", "zigbee"]));
            }

            #[tokio::test]
            async fn get_lease_exposes_resource_tags_sorted() {
                let (h, _clock) = spawn();
                tagged_rig(&h).await;
                let out = ok(
                    &h,
                    "acquire",
                    &user("a"),
                    json!({"target": {"resource": "board"}, "duration_ms": 60_000, "purpose": "t"}),
                )
                .await;
                let view = ok(
                    &h,
                    "get_lease",
                    &user("a"),
                    json!({"lease_id": out["lease_id"]}),
                )
                .await;
                assert_eq!(view["resource_tags"], json!(["esp32", "zigbee"]));
            }

            #[tokio::test]
            async fn status_exposes_description_and_tags() {
                let (h, _clock) = spawn();
                tagged_rig(&h).await;
                let status = ok(&h, "status", &user("a"), json!({"view": "caller"})).await;
                assert_eq!(status["resources"][0]["tags"], json!(["esp32", "zigbee"]));
                assert!(status["resources"][0].get("description").is_some());
                assert!(
                    status["resources"][0]["units"][0]
                        .get("description")
                        .is_some()
                );
            }
        }
    }

    mod create_resource {
        use super::*;

        mod on_a_malformed_tag {
            use super::*;

            #[tokio::test]
            async fn returns_invalid_tag_naming_it() {
                let (h, _clock) = spawn();
                let e = err(
                    &h,
                    "create_resource",
                    &user("a"),
                    json!({"id": "board", "type": "generic", "scope": "user",
                           "tags": ["zigbee,thread"]}),
                )
                .await;
                assert_eq!(e.code, "invalid_tag");
                assert_eq!(e.details, Some(json!({"tag": "zigbee,thread"})));
            }
        }

        mod on_17_tags {
            use super::*;

            #[tokio::test]
            async fn returns_too_many_tags_with_details() {
                let (h, _clock) = spawn();
                let tags: Vec<String> = (0..17).map(|i| format!("t{i:02}")).collect();
                let e = err(
                    &h,
                    "create_resource",
                    &user("a"),
                    json!({"id": "board", "type": "generic", "scope": "user", "tags": tags}),
                )
                .await;
                assert_eq!(e.code, "too_many_tags");
                assert_eq!(e.details, Some(json!({"max": 16, "count": 17})));
            }
        }
    }

    mod list_resources {
        use super::*;

        async fn seeded(h: &EngineHandle) {
            create(
                h,
                &user("a"),
                "one",
                json!("user"),
                json!(["esp32", "thread"]),
            )
            .await;
            create(h, &user("a"), "two", json!("user"), json!(["esp32"])).await;
        }

        fn ids(list: &Value) -> Vec<&str> {
            list.as_array()
                .unwrap()
                .iter()
                .map(|r| r["id"].as_str().unwrap())
                .collect()
        }

        mod on_tags {
            use super::*;

            #[tokio::test]
            async fn one_tag_returns_the_resources_carrying_it() {
                let (h, _clock) = spawn();
                seeded(&h).await;
                let got = ok(&h, "list_resources", &user("a"), json!({"tags": ["esp32"]})).await;
                assert_eq!(ids(&got), ["one", "two"]);
            }

            #[tokio::test]
            async fn several_tags_return_the_resources_carrying_all_of_them() {
                let (h, _clock) = spawn();
                seeded(&h).await;
                let got = ok(
                    &h,
                    "list_resources",
                    &user("a"),
                    json!({"tags": ["esp32", "thread"]}),
                )
                .await;
                assert_eq!(ids(&got), ["one"]);
            }

            #[tokio::test]
            async fn view_all_filters_too() {
                let (h, _clock) = spawn();
                seeded(&h).await;
                let got = ok(
                    &h,
                    "list_resources",
                    &user("a"),
                    json!({"tags": ["thread"], "view": "all"}),
                )
                .await;
                assert_eq!(ids(&got), ["one"]);
            }
        }

        mod on_a_tag_in_another_project {
            use super::*;

            #[tokio::test]
            async fn the_other_projects_resource_is_not_returned() {
                let (h, _clock) = spawn();
                let (a, b) = (in_project("a", "/p/a"), in_project("b", "/p/b"));
                create(
                    &h,
                    &b,
                    "theirs",
                    json!({"project": "/p/b"}),
                    json!(["thread"]),
                )
                .await;
                create(
                    &h,
                    &a,
                    "mine",
                    json!({"project": "/p/a"}),
                    json!(["thread"]),
                )
                .await;
                let list = ok(&h, "list_resources", &a, json!({"tags": ["thread"]})).await;
                assert_eq!(ids(&list), ["mine"]);
            }
        }

        mod on_a_malformed_filter_tag {
            use super::*;

            #[tokio::test]
            async fn returns_invalid_tag() {
                let (h, _clock) = spawn();
                seeded(&h).await;
                let e = err(
                    &h,
                    "list_resources",
                    &user("a"),
                    json!({"tags": ["Thread"]}),
                )
                .await;
                assert_eq!(e.code, "invalid_tag");
                assert_eq!(e.details, Some(json!({"tag": "Thread"})));
            }
        }

        mod on_status_args {
            use super::*;

            #[tokio::test]
            async fn status_does_not_accept_tags() {
                let (h, _clock) = spawn();
                let e = err(&h, "status", &user("a"), json!({"tags": ["x"]})).await;
                assert_eq!(e.code, "invalid_request");
            }
        }
    }
}

/// The daemon holds agent sessions to the override rule, not only the CLI.
mod agent_policy {
    use super::*;

    fn agent(session: &str, reason: Option<&str>) -> Caller {
        Caller {
            holder: HolderRef::AgentSession {
                session_id: session.into(),
            },
            project: None,
            override_reason: reason.map(str::to_owned),
        }
    }

    async fn err(h: &EngineHandle, method: &str, who: &Caller, args: Value) -> ApiError {
        match rpc(h, method, who, args).await {
            Ok(v) => panic!("{method} unexpectedly succeeded: {v}"),
            Err(e) => e,
        }
    }

    /// The audit entries of `action`, as the user reads them.
    async fn audited(h: &EngineHandle, action: &str) -> Vec<Value> {
        let log = ok(h, "list_audit", &user("admin"), json!({"action": action})).await;
        log.as_array().expect("an array").clone()
    }

    /// The `admin_*` commands an agent needs an override for, with arguments
    /// that name `lease` (held by `agent("a", None)`).
    fn gated(lease: &Value) -> Vec<(&'static str, Value)> {
        vec![
            ("admin_release", json!({"lease_id": lease})),
            ("admin_evict", json!({"holder": "session:nobody"})),
            (
                "admin_import",
                json!({"doc": {"version": 1, "resources": []}}),
            ),
            (
                "admin_edit_lease",
                json!({"lease_id": lease, "priority": "high"}),
            ),
            ("admin_clean", json!({"resource": "board", "unit": "u1"})),
        ]
    }

    mod admin_commands {
        use super::*;

        mod on_no_override_reason {
            use super::*;

            #[tokio::test]
            async fn refuse_with_override_required() {
                let (h, _clock) = spawn();
                seed_board(&h, &["u1"]).await;
                let lease = acquire(&h, &agent("a", None), 600_000).await["lease_id"].clone();
                for (method, args) in gated(&lease) {
                    let e = err(&h, method, &agent("a", None), args).await;
                    assert_eq!(e.code, "override_required", "{method}");
                }
            }

            #[tokio::test]
            async fn refuse_a_blank_reason_too() {
                let (h, _clock) = spawn();
                let e = err(
                    &h,
                    "admin_evict",
                    &agent("a", Some("  ")),
                    json!({"holder": "session:x"}),
                )
                .await;
                assert_eq!(e.code, "override_required");
            }

            #[tokio::test]
            async fn change_nothing() {
                let (h, _clock) = spawn();
                seed_board(&h, &["u1"]).await;
                let lease = acquire(&h, &agent("a", None), 600_000).await["lease_id"].clone();
                err(
                    &h,
                    "admin_release",
                    &agent("a", None),
                    json!({"lease_id": lease}),
                )
                .await;
                let view = ok(
                    &h,
                    "get_lease",
                    &agent("a", None),
                    json!({"lease_id": lease}),
                )
                .await;
                assert_eq!(view["state"], "held");
            }

            #[tokio::test]
            async fn leave_export_and_a_read_only_doctor_open() {
                let (h, _clock) = spawn();
                ok(&h, "admin_export", &agent("a", None), json!({})).await;
                ok(&h, "admin_doctor", &agent("a", None), json!({})).await;
            }

            #[tokio::test]
            async fn refuse_a_doctor_that_fixes() {
                let (h, _clock) = spawn();
                let e = err(&h, "admin_doctor", &agent("a", None), json!({"fix": true})).await;
                assert_eq!(e.code, "override_required");
            }

            #[tokio::test]
            async fn name_the_command_in_the_message() {
                let (h, _clock) = spawn();
                let e = err(
                    &h,
                    "admin_clean",
                    &agent("a", None),
                    json!({"resource": "board", "unit": "u1"}),
                )
                .await;
                assert!(e.message.contains("--override"), "{}", e.message);
            }
        }

        mod on_an_override_reason {
            use super::*;

            #[tokio::test]
            async fn proceed_and_audit_the_reason() {
                let (h, _clock) = spawn();
                seed_board(&h, &["u1"]).await;
                let lease = acquire(&h, &agent("a", None), 600_000).await["lease_id"].clone();
                let asked = agent("a", Some("the user asked"));
                ok(
                    &h,
                    "admin_edit_lease",
                    &asked,
                    json!({"lease_id": lease, "priority": "high"}),
                )
                .await;
                ok(&h, "admin_release", &asked, json!({"lease_id": lease})).await;
                for action in ["admin_edit_lease", "admin_release"] {
                    let entries = audited(&h, action).await;
                    assert_eq!(entries.len(), 1, "{action}");
                    assert_eq!(entries[0]["override_reason"], "the user asked", "{action}");
                }
            }

            #[tokio::test]
            async fn let_import_and_evict_through() {
                let (h, _clock) = spawn();
                let asked = agent("a", Some("the user asked"));
                ok(
                    &h,
                    "admin_import",
                    &asked,
                    json!({"doc": {"version": 1, "resources": []}}),
                )
                .await;
                ok(&h, "admin_evict", &asked, json!({"holder": "session:x"})).await;
            }
        }
    }

    mod rehome_holder {
        use super::*;

        mod on_no_override_reason {
            use super::*;

            #[tokio::test]
            async fn refuses_with_override_required() {
                let (h, _clock) = spawn();
                seed_board(&h, &["u1"]).await;
                let lease = acquire(&h, &agent("a", None), 600_000).await["lease_id"].clone();
                let e = err(
                    &h,
                    "rehome_holder",
                    &agent("a", None),
                    json!({"lease_id": lease, "new_holder": {"kind": "user", "tag": "u"}}),
                )
                .await;
                assert_eq!(e.code, "override_required");
            }
        }

        mod on_an_override_reason {
            use super::*;

            #[tokio::test]
            async fn proceeds_and_audits_the_reason() {
                let (h, _clock) = spawn();
                seed_board(&h, &["u1"]).await;
                let lease = acquire(&h, &agent("a", None), 600_000).await["lease_id"].clone();
                ok(
                    &h,
                    "rehome_holder",
                    &agent("a", Some("the user asked")),
                    json!({"lease_id": lease, "new_holder": {"kind": "user", "tag": "u"}}),
                )
                .await;
                let entries = audited(&h, "rehomed").await;
                assert_eq!(entries[0]["override_reason"], "the user asked");
            }
        }

        mod for_a_cli_process {
            use super::*;

            #[tokio::test]
            async fn needs_no_override() {
                let (h, _clock) = spawn();
                seed_board(&h, &["u1"]).await;
                let lease = acquire(&h, &user("a"), 600_000).await["lease_id"].clone();
                ok(
                    &h,
                    "rehome_holder",
                    &user("a"),
                    json!({"lease_id": lease, "new_holder": {"kind": "user", "tag": "u"}}),
                )
                .await;
            }
        }
    }

    mod daemon_stop {
        use super::*;

        mod on_restart_false_and_no_override {
            use super::*;

            #[tokio::test]
            async fn refuses_with_override_required() {
                let (h, _clock) = spawn();
                let e = err(&h, "daemon_stop", &agent("a", None), json!({})).await;
                assert_eq!(e.code, "override_required");
            }

            #[tokio::test]
            async fn leaves_the_daemon_running() {
                let (h, _clock) = spawn();
                err(&h, "daemon_stop", &agent("a", None), json!({})).await;
                ok(&h, "status", &agent("a", None), json!({})).await;
            }
        }

        mod on_restart_true {
            use super::*;

            #[tokio::test]
            async fn proceeds() {
                let (h, _clock) = spawn();
                ok(
                    &h,
                    "daemon_stop",
                    &agent("a", None),
                    json!({"restart": true}),
                )
                .await;
                tokio::time::timeout(PATIENCE, h.stopped()).await.unwrap();
            }
        }

        mod on_an_override_reason {
            use super::*;

            #[tokio::test]
            async fn proceeds() {
                let (h, _clock) = spawn();
                ok(
                    &h,
                    "daemon_stop",
                    &agent("a", Some("the user asked")),
                    json!({}),
                )
                .await;
                tokio::time::timeout(PATIENCE, h.stopped()).await.unwrap();
            }
        }
    }

    mod release_of_another_holders_lease {
        use super::*;

        mod on_no_force_or_override {
            use super::*;

            #[tokio::test]
            async fn refuses_with_not_yours() {
                let (h, _clock) = spawn();
                seed_board(&h, &["u1"]).await;
                let lease = acquire(&h, &agent("a", None), 600_000).await["lease_id"].clone();
                let e = err(&h, "release", &agent("b", None), json!({"lease_id": lease})).await;
                assert_eq!(e.code, "not_yours");
            }

            #[tokio::test]
            async fn names_the_holder_kind() {
                let (h, _clock) = spawn();
                seed_board(&h, &["u1"]).await;
                let lease = acquire(&h, &user("a"), 600_000).await["lease_id"].clone();
                let e = err(&h, "release", &agent("b", None), json!({"lease_id": lease})).await;
                assert_eq!(e.details, Some(json!({"holder_kind": "user"})));
                assert!(e.message.contains("user"), "{}", e.message);
            }

            #[tokio::test]
            async fn names_the_failed_variant_too() {
                let (h, _clock) = spawn();
                seed_board(&h, &["u1"]).await;
                let lease = acquire(&h, &agent("a", None), 600_000).await["lease_id"].clone();
                let e = err(
                    &h,
                    "release",
                    &agent("b", None),
                    json!({"lease_id": lease, "failed": true}),
                )
                .await;
                assert_eq!(e.code, "not_yours");
            }

            #[tokio::test]
            async fn leaves_the_lease_held() {
                let (h, _clock) = spawn();
                seed_board(&h, &["u1"]).await;
                let lease = acquire(&h, &agent("a", None), 600_000).await["lease_id"].clone();
                err(&h, "release", &agent("b", None), json!({"lease_id": lease})).await;
                let view = ok(
                    &h,
                    "get_lease",
                    &agent("a", None),
                    json!({"lease_id": lease}),
                )
                .await;
                assert_eq!(view["state"], "held");
            }
        }

        mod on_an_unknown_lease {
            use super::*;

            #[tokio::test]
            async fn stays_not_found() {
                let (h, _clock) = spawn();
                let e = err(
                    &h,
                    "release",
                    &agent("b", None),
                    json!({"lease_id": "lse_01M73T4BRYS4EYTM4KSGD7GPKX"}),
                )
                .await;
                assert_eq!(e.code, "not_found");
            }
        }
    }
}

mod retention_sweep {
    use super::*;
    use rusqlite::Connection;

    const DAY: Duration = Duration::from_hours(24);
    /// Far enough from the epoch that "20 days ago" is a positive time.
    const START: i64 = 400 * 86_400_000;

    /// An engine over a file database, with a fast liveness probe so an idle
    /// engine looks at the clock often.
    struct Rig {
        _dir: tempfile::TempDir,
        db: std::path::PathBuf,
        clock: Arc<ManualClock>,
        _handle: EngineHandle,
    }

    impl Rig {
        /// Started, and past its start-up sweep: a marker notice the sweep
        /// takes is gone.
        fn started() -> Self {
            let rig = Self::start_with(|c| delivered_days_before_start(c, "marker", 20));
            rig.wait_for_notices(0);
            rig
        }

        /// `seed` runs on the database before the engine starts.
        fn start_with(seed: impl FnOnce(&Connection)) -> Self {
            let dir = tempfile::tempdir().unwrap();
            let db = dir.path().join("clerk.db");
            let store = Store::open(&db).unwrap();
            let conn = Connection::open(&db).unwrap();
            conn.busy_timeout(PATIENCE).unwrap();
            seed(&conn);
            let clock = Arc::new(ManualClock::new(START));
            let handle = Engine::spawn_with(
                store,
                clock.clone(),
                Config::default(),
                Arc::new(Healthy),
                EngineOptions {
                    liveness_interval: Duration::from_millis(20),
                },
            )
            .unwrap();
            Self {
                _dir: dir,
                db,
                clock,
                _handle: handle,
            }
        }

        fn conn(&self) -> Connection {
            let conn = Connection::open(&self.db).unwrap();
            conn.busy_timeout(PATIENCE).unwrap();
            conn
        }

        fn notices(&self) -> i64 {
            self.conn()
                .query_row("SELECT COUNT(*) FROM notices", [], |r| r.get(0))
                .unwrap()
        }

        /// Poll until the notice count is `want`.
        fn wait_for_notices(&self, want: i64) {
            let until = Instant::now() + PATIENCE;
            while self.notices() != want {
                assert!(
                    Instant::now() < until,
                    "notices stayed at {}",
                    self.notices()
                );
                std::thread::sleep(Duration::from_millis(10));
            }
        }
    }

    /// A notice delivered `days` days before `START`.
    fn delivered_days_before_start(conn: &Connection, id: &str, days: i64) {
        let at = START - days * 86_400_000;
        conn.execute(
            "INSERT INTO notices (notice_id, holder, kind, payload, created_at, delivered_at) \
             VALUES (?1, '{\"kind\":\"user\",\"tag\":\"a\"}', 'offered', '{}', ?2, ?2)",
            rusqlite::params![id, at],
        )
        .unwrap();
    }

    mod on_start {
        use super::*;

        #[test]
        fn sweeps_notices_delivered_long_ago() {
            let rig = Rig::start_with(|c| delivered_days_before_start(c, "n1", 20));
            rig.wait_for_notices(0);
        }
    }

    mod a_day_later {
        use super::*;

        #[test]
        fn sweeps_again() {
            let rig = Rig::started();
            delivered_days_before_start(&rig.conn(), "n2", 20);
            rig.clock.advance(DAY + Duration::from_secs(1));
            rig.wait_for_notices(0);
        }
    }

    mod before_a_day_has_passed {
        use super::*;

        #[test]
        fn does_not_sweep_again() {
            let rig = Rig::started();
            delivered_days_before_start(&rig.conn(), "n3", 20);
            rig.clock.advance(Duration::from_hours(23));
            // Many probe intervals pass: an engine that swept on every wake
            // would have taken it.
            std::thread::sleep(Duration::from_millis(300));
            assert_eq!(rig.notices(), 1);
        }
    }
}
