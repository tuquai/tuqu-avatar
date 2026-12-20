use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use digital_avatar_rust::claw::pi_client::{
    ExtensionUiHandler, ExtensionUiReply, PiError, PiEvent, PiRole, PiRoleConfig, PiRolePool,
    PiRolePoolConfig, PoolOverflowPolicy, SystemPromptMode,
};
use serde_json::{Value, json};
use tempfile::tempdir;
use tokio::time::sleep;

fn fake_pi_script() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests")
        .join("fixtures")
        .join("fake_pi.py")
}

fn fake_role_config(name: &str, role_dir: PathBuf) -> PiRoleConfig {
    let mut cfg = PiRoleConfig::new(name, role_dir);
    cfg.pi_bin = PathBuf::from("python3");
    cfg.prefix_args = vec![
        "-B".to_string(),
        "-u".to_string(),
        fake_pi_script().to_string_lossy().into_owned(),
    ];
    cfg.start_timeout = Duration::from_secs(5);
    cfg.default_ask_timeout = Duration::from_secs(5);
    cfg.stop_grace = Duration::from_millis(300);
    cfg
}

#[tokio::test]
async fn single_frame_split_into_three_writes() {
    let tmp = tempdir().unwrap();
    let role = PiRole::new(fake_role_config("split-role", tmp.path().join("split")));
    role.start().await.unwrap();
    assert!(role.alive());

    let res = role.ask("split3", Some(Duration::from_secs(5))).await.unwrap();
    assert_eq!(res.text, "三段分包中文测试-ABC-123");
    assert_eq!(res.delta_text, "三段分包中文测试-ABC-123");
    assert_eq!(res.deltas, vec!["三段分包中文测试-ABC-123"]);
    assert!(!res.aborted);

    role.stop().await;
    assert!(!role.alive());
}

#[tokio::test]
async fn unicode_line_and_paragraph_separators_stay_inside_json_string() {
    let tmp = tempdir().unwrap();
    let role = PiRole::new(fake_role_config("unicode-role", tmp.path().join("u")));
    role.start().await.unwrap();

    let expected = "line1\u{2028}line2\u{2029}line3";
    let res = role
        .ask("unicode_sep", Some(Duration::from_secs(5)))
        .await
        .unwrap();
    assert_eq!(res.text, expected);
    assert_eq!(res.delta_text, expected);
    assert!(res.text.contains('\u{2028}'));
    assert!(res.text.contains('\u{2029}'));

    role.stop().await;
}

#[tokio::test]
async fn multiple_text_deltas_concatenate_and_stream_in_order() {
    let tmp = tempdir().unwrap();
    let role = PiRole::new(fake_role_config("delta-role", tmp.path().join("d")));
    role.start().await.unwrap();

    // 1. Streaming interface receives each delta in order.
    let mut stream = role
        .stream("multi_delta", Some(Duration::from_secs(5)))
        .await
        .unwrap();
    let mut streamed_deltas = Vec::new();
    let mut settled = false;
    while let Some(ev) = stream.next().await {
        match ev.unwrap() {
            PiEvent::TextDelta { delta, .. } => streamed_deltas.push(delta),
            PiEvent::AgentSettled { aborted } => {
                assert!(!aborted);
                settled = true;
            }
            _ => {}
        }
    }
    assert!(settled);
    assert_eq!(streamed_deltas, vec!["你", "好，", "世界", "！"]);

    // 2. ask() concatenates deltas and falls back to delta_text when message_end is absent.
    let res = role
        .ask("multi_delta_no_end", Some(Duration::from_secs(5)))
        .await
        .unwrap();
    assert_eq!(res.deltas, vec!["你", "好，", "世界", "！"]);
    assert_eq!(res.delta_text, "你好，世界！");
    assert_eq!(res.text, "你好，世界！");

    role.stop().await;
}

#[tokio::test]
async fn tool_execution_start_and_end_events_collected() {
    let tmp = tempdir().unwrap();
    let role = PiRole::new(fake_role_config("tool-role", tmp.path().join("t")));
    role.start().await.unwrap();

    let res = role.ask("tools", Some(Duration::from_secs(5))).await.unwrap();
    assert_eq!(res.text, "tools done");
    assert_eq!(res.tools.len(), 2);

    assert_eq!(res.tools[0].tool_call_id, "call_bash_1");
    assert_eq!(res.tools[0].tool_name, "bash");
    assert_eq!(res.tools[0].args, json!({"command": "ls -la"}));
    assert!(!res.tools[0].is_error);
    assert_eq!(res.tools[0].duration_ms, Some(17));
    assert_eq!(
        res.tools[0].result,
        Some(json!({"content": [{"type": "text", "text": "Cargo.toml\nsrc"}]}))
    );

    assert_eq!(res.tools[1].tool_call_id, "call_search_2");
    assert_eq!(res.tools[1].tool_name, "web_search");
    assert!(res.tools[1].is_error);
    assert_eq!(res.tools[1].duration_ms, Some(250));

    role.stop().await;
}

#[tokio::test]
async fn extension_ui_confirm_callback_writes_extension_ui_response() {
    let tmp = tempdir().unwrap();
    let seen_notify = Arc::new(AtomicUsize::new(0));
    let seen_confirm = Arc::new(AtomicUsize::new(0));

    let notify_counter = Arc::clone(&seen_notify);
    let confirm_counter = Arc::clone(&seen_confirm);

    let mut cfg = fake_role_config("ui-confirm-role", tmp.path().join("ui1"));
    cfg.ui_handler = Some(ExtensionUiHandler::sync(move |req| match req.method.as_str() {
        "notify" => {
            notify_counter.fetch_add(1, Ordering::SeqCst);
            ExtensionUiReply::Ignore
        }
        "confirm" => {
            confirm_counter.fetch_add(1, Ordering::SeqCst);
            assert_eq!(req.id, "ui-confirm-1");
            assert_eq!(req.title(), Some("Allow dangerous bash command?"));
            assert_eq!(req.message(), Some("rm -rf /tmp/demo"));
            ExtensionUiReply::Confirmed(true)
        }
        other => panic!("unexpected UI method: {other}"),
    }));

    let role = PiRole::new(cfg);
    role.start().await.unwrap();

    let res = role
        .ask("ui_confirm", Some(Duration::from_secs(5)))
        .await
        .unwrap();
    assert_eq!(seen_notify.load(Ordering::SeqCst), 1);
    assert_eq!(seen_confirm.load(Ordering::SeqCst), 1);
    assert_eq!(res.ui_requests.len(), 2);

    let echoed: Value = serde_json::from_str(&res.text).unwrap();
    assert_eq!(echoed["matched_id"], json!(true));
    assert_eq!(echoed["type"], json!("extension_ui_response"));
    assert_eq!(echoed["confirmed"], json!(true));

    role.stop().await;
}

#[tokio::test]
async fn extension_ui_select_async_and_default_cancel_without_handler() {
    let tmp = tempdir().unwrap();

    // Case 1: async UI callback returning selected option.
    let mut cfg = fake_role_config("ui-select-role", tmp.path().join("ui2"));
    cfg.ui_handler = Some(ExtensionUiHandler::async_fn(|req| async move {
        if req.method == "select" {
            assert_eq!(req.options(), vec!["Allow", "Block"]);
            sleep(Duration::from_millis(10)).await;
            ExtensionUiReply::Value("Block".to_string())
        } else {
            ExtensionUiReply::Ignore
        }
    }));
    let role = PiRole::new(cfg);
    role.start().await.unwrap();
    let res = role
        .ask("ui_select", Some(Duration::from_secs(5)))
        .await
        .unwrap();
    let echoed: Value = serde_json::from_str(&res.text).unwrap();
    assert_eq!(echoed["matched_id"], json!(true));
    assert_eq!(echoed["value"], json!("Block"));
    role.stop().await;

    // Case 2: no UI handler configured -> client cancels dialog instead of deadlocking.
    let role_no_handler = PiRole::new(fake_role_config("ui-default-cancel", tmp.path().join("ui3")));
    role_no_handler.start().await.unwrap();
    let res2 = role_no_handler
        .ask("ui_confirm", Some(Duration::from_secs(5)))
        .await
        .unwrap();
    let echoed2: Value = serde_json::from_str(&res2.text).unwrap();
    assert_eq!(echoed2["matched_id"], json!(true));
    assert_eq!(echoed2["cancelled"], json!(true));
    role_no_handler.stop().await;
}

#[tokio::test]
async fn timeout_kills_process_and_poll_is_some() {
    let tmp = tempdir().unwrap();
    let role = PiRole::new(fake_role_config("timeout-role", tmp.path().join("to")));
    role.start().await.unwrap();
    assert!(role.alive());
    assert!(role.poll().is_none());

    let started = Instant::now();
    let err = role
        .ask("hang", Some(Duration::from_millis(200)))
        .await
        .unwrap_err();
    assert!(
        matches!(err, PiError::Timeout { .. }),
        "expected Timeout error, got: {err:?}"
    );
    assert!(
        started.elapsed() < Duration::from_secs(3),
        "timeout took too long: {:?}",
        started.elapsed()
    );
    assert!(
        role.poll().is_some(),
        "child process poll() must be Some after timeout kill"
    );
    assert!(!role.alive());
}

#[tokio::test]
async fn a_tool_start_gives_the_turn_its_timeout_again() {
    let tmp = tempdir().unwrap();
    let role = PiRole::new(fake_role_config("slow-tool-role", tmp.path().join("st")));
    role.start().await.unwrap();

    // 1.5 s in all with a 1 s timeout: the tool started at 0.6 s gives it until 1.6 s
    let res = role.ask("slow_tools", Some(Duration::from_secs(1))).await.unwrap();
    assert_eq!(res.text, "slow done");
    assert_eq!(res.tools.len(), 1);
    role.stop().await;
}

#[tokio::test]
async fn tools_extend_a_turn_to_three_timeouts_at_most() {
    let tmp = tempdir().unwrap();
    let role = PiRole::new(fake_role_config("endless-tool-role", tmp.path().join("et")));
    role.start().await.unwrap();

    let started = Instant::now();
    let err = role
        .ask("endless_tools", Some(Duration::from_millis(400)))
        .await
        .unwrap_err();
    let PiError::Timeout { timeout, .. } = err else {
        panic!("expected Timeout error, got: {err:?}");
    };
    assert_eq!(timeout, Duration::from_millis(1200), "the reported limit is the extended one");
    assert!(
        started.elapsed() < Duration::from_secs(2),
        "a tool every 0.3 s must not keep the turn alive: {:?}",
        started.elapsed()
    );
}

#[tokio::test]
async fn stream_timeout_kills_process_and_poll_is_some() {
    let tmp = tempdir().unwrap();
    let role = PiRole::new(fake_role_config("stream-to", tmp.path().join("sto")));
    role.start().await.unwrap();

    let mut stream = role
        .stream("hang", Some(Duration::from_millis(200)))
        .await
        .unwrap();
    let first = stream.next().await.unwrap().unwrap();
    assert!(matches!(
        first,
        PiEvent::TextDelta { ref delta, .. } if delta == "partial-before-hang"
    ));

    let second = stream.next().await.unwrap();
    assert!(matches!(second, Err(PiError::Timeout { .. })));
    assert!(role.poll().is_some());
    assert!(!role.alive());
}

#[tokio::test]
async fn prompt_disposition_handled_returns_without_agent_settled() {
    let tmp = tempdir().unwrap();
    let role = PiRole::new(fake_role_config("handled-role", tmp.path().join("h")));
    role.start().await.unwrap();

    let started = Instant::now();
    let res = role
        .ask("handled", Some(Duration::from_secs(5)))
        .await
        .unwrap();
    assert_eq!(res.disposition.as_deref(), Some("handled"));
    assert!(started.elapsed() < Duration::from_secs(2));
    assert!(role.alive());

    role.stop().await;
}

#[tokio::test]
async fn stop_orderly_and_forced_kill_plus_restart_yields_new_pid() {
    let tmp = tempdir().unwrap();

    // Orderly stop (stdin EOF) + restart yields a different PID.
    let role = PiRole::new(fake_role_config("restart-role", tmp.path().join("r1")));
    role.start().await.unwrap();
    let pid1 = role.pid().unwrap();
    assert!(role.alive());

    role.restart().await.unwrap();
    let pid2 = role.pid().unwrap();
    assert!(role.alive());
    assert_ne!(pid1, pid2);

    role.stop().await;
    assert!(!role.alive());
    assert_eq!(role.poll().and_then(|s| s.code()), Some(0));

    // Process that ignores stdin EOF is forcibly killed after stop_grace.
    let mut ignore_cfg = fake_role_config("ignore-eof", tmp.path().join("r2"));
    ignore_cfg.stop_grace = Duration::from_millis(150);
    ignore_cfg
        .extra_env
        .insert("FAKE_PI_IGNORE_EOF".to_string(), "1".to_string());
    let stubborn = PiRole::new(ignore_cfg);
    stubborn.start().await.unwrap();
    assert!(stubborn.alive());
    stubborn.stop().await;
    assert!(!stubborn.alive());
    assert!(stubborn.poll().is_some());
}

#[tokio::test]
async fn pool_get_reuses_same_pid_then_reaps_and_respawns_after_exit() {
    let tmp = tempdir().unwrap();
    let base = tmp.path().to_path_buf();
    let pool = PiRolePool::new(PiRolePoolConfig::default(), move |agent| {
        Ok(fake_role_config(agent, base.join(agent)))
    });

    // Two consecutive gets for the same role return the exact same PID.
    let r1 = pool.get("host-muyun").await.unwrap();
    let pid1 = r1.pid().unwrap();
    let r2 = pool.get("host-muyun").await.unwrap();
    let pid2 = r2.pid().unwrap();
    assert_eq!(pid1, pid2);
    assert!(Arc::ptr_eq(&r1, &r2));
    assert_eq!(pool.total_reaped(), 0);

    // Cause the child process to exit cleanly.
    let exit_res = r1
        .ask("self_exit", Some(Duration::from_secs(5)))
        .await
        .unwrap();
    assert!(exit_res.text.contains(&format!("pid={pid1}")));

    // Wait briefly for OS process exit to be observable.
    for _ in 0..50 {
        if !r1.alive() {
            break;
        }
        sleep(Duration::from_millis(10)).await;
    }
    assert!(!r1.alive());
    assert!(r1.poll().is_some());

    // Next get detects the dead process, reaps the old handle, and starts a new PID.
    let r3 = pool.get("host-muyun").await.unwrap();
    let pid3 = r3.pid().unwrap();
    assert_ne!(pid1, pid3);
    assert!(r3.alive());
    assert_eq!(pool.total_reaped(), 1);
    assert_eq!(pool.len().await, 1);

    // Verify the new process actually serves requests under the new PID.
    let check = r3
        .ask("ping", Some(Duration::from_secs(5)))
        .await
        .unwrap();
    assert_eq!(check.text, format!("echo:ping|pid={pid3}"));

    pool.stop_all().await;
}

#[tokio::test]
async fn pool_reap_cleans_up_dead_and_idle_roles() {
    let tmp = tempdir().unwrap();
    let base = tmp.path().to_path_buf();
    let pool = PiRolePool::new(
        PiRolePoolConfig {
            max_roles: 4,
            idle_timeout: Some(Duration::from_millis(120)),
            overflow_policy: PoolOverflowPolicy::Reject,
            max_concurrent_asks: None,
        },
        move |agent| Ok(fake_role_config(agent, base.join(agent))),
    );

    let r_dead = pool.get("role-dead").await.unwrap();
    let r_idle = pool.get("role-idle").await.unwrap();

    // Let role-dead exit.
    r_dead
        .ask("self_exit", Some(Duration::from_secs(5)))
        .await
        .unwrap();
    for _ in 0..50 {
        if !r_dead.alive() {
            break;
        }
        sleep(Duration::from_millis(10)).await;
    }

    // Wait past idle_timeout for role-idle.
    sleep(Duration::from_millis(150)).await;

    let report = pool.reap().await;
    assert_eq!(report.dead_reaped, 1);
    assert_eq!(report.idle_reaped, 1);
    assert_eq!(report.remaining, 0);
    assert!(!r_idle.alive());
    assert!(r_idle.poll().is_some());
}

#[tokio::test]
async fn pool_enforces_max_roles_and_evict_lru_policy() {
    let tmp = tempdir().unwrap();

    // Reject policy at max_roles = 2.
    let base1 = tmp.path().join("reject");
    let pool_reject = PiRolePool::new(
        PiRolePoolConfig {
            max_roles: 2,
            idle_timeout: None,
            overflow_policy: PoolOverflowPolicy::Reject,
            max_concurrent_asks: Some(2),
        },
        move |agent| Ok(fake_role_config(agent, base1.join(agent))),
    );

    let a = pool_reject.get("a").await.unwrap();
    let _b = pool_reject.get("b").await.unwrap();
    let err = pool_reject.get("c").await.unwrap_err();
    assert!(matches!(
        err,
        PiError::PoolLimitReached {
            max_roles: 2,
            active: 2
        }
    ));

    // Once 'a' exits, dead sweep frees the slot so 'c' succeeds.
    a.ask("self_exit", Some(Duration::from_secs(5)))
        .await
        .unwrap();
    for _ in 0..50 {
        if !a.alive() {
            break;
        }
        sleep(Duration::from_millis(10)).await;
    }
    let c = pool_reject.get("c").await.unwrap();
    assert!(c.alive());
    pool_reject.stop_all().await;

    // EvictLruIdle policy evicts the least recently used role.
    let base2 = tmp.path().join("evict");
    let pool_evict = PiRolePool::new(
        PiRolePoolConfig {
            max_roles: 2,
            idle_timeout: None,
            overflow_policy: PoolOverflowPolicy::EvictLruIdle,
            max_concurrent_asks: None,
        },
        move |agent| Ok(fake_role_config(agent, base2.join(agent))),
    );
    let r1 = pool_evict.get("first").await.unwrap();
    sleep(Duration::from_millis(15)).await;
    let r2 = pool_evict.get("second").await.unwrap();
    let r3 = pool_evict.get("third").await.unwrap();
    assert!(!r1.alive(), "LRU role should have been evicted and stopped");
    assert!(r2.alive());
    assert!(r3.alive());
    assert_eq!(pool_evict.len().await, 2);
    pool_evict.stop_all().await;
}

#[tokio::test]
async fn cli_args_and_loopback_no_proxy_env_passed_to_process() {
    let tmp = tempdir().unwrap();
    let role_dir = tmp.path().join("host-live");
    std::fs::create_dir_all(&role_dir).unwrap();
    let system_md = role_dir.join("SYSTEM.md");
    std::fs::write(&system_md, "You are a livestream host.").unwrap();

    let mut cfg = fake_role_config("host-live", role_dir.clone());
    cfg.system_prompt_mode = SystemPromptMode::Replace;
    cfg.provider = Some("mock".to_string());
    cfg.model = Some("mock-1".to_string());
    cfg.tools = Some(vec!["read".to_string(), "bash".to_string()]);
    cfg.extensions = vec![PathBuf::from("/tmp/ext-a.ts")];

    let role = PiRole::new(cfg);
    role.start().await.unwrap();

    let state = role.get_state(Some(Duration::from_secs(5))).await.unwrap();
    assert!(state.success);
    let argv: Vec<String> = state.data["argv"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(Value::as_str)
        .map(ToString::to_string)
        .collect();
    assert!(argv.windows(2).any(|w| w == ["--mode", "rpc"]));
    assert!(argv.windows(2).any(|w| w == ["--provider", "mock"]));
    assert!(argv.windows(2).any(|w| w == ["--model", "mock-1"]));
    assert!(argv.windows(2).any(|w| w == ["--tools", "read,bash"]));
    assert!(argv.windows(2).any(|w| w == ["-e", "/tmp/ext-a.ts"]));
    assert!(argv
        .windows(2)
        .any(|w| w == ["--system-prompt", &system_md.to_string_lossy()]));
    assert!(argv.iter().any(|a| a == "--offline"));

    let no_proxy = state.data["env"]["NO_PROXY"].as_str().unwrap();
    assert!(no_proxy.contains("127.0.0.1"), "NO_PROXY={no_proxy}");
    assert!(no_proxy.contains("localhost"), "NO_PROXY={no_proxy}");
    assert_eq!(state.data["env"]["PI_OFFLINE"].as_str(), Some("1"));

    role.stop().await;
}

#[tokio::test]
async fn startup_failure_reports_stderr_diagnostics() {
    let tmp = tempdir().unwrap();
    let mut cfg = fake_role_config("bad-start", tmp.path().join("bad"));
    cfg.extra_env
        .insert("FAKE_PI_FAIL_START".to_string(), "1".to_string());
    let role = PiRole::new(cfg);

    let err = role.start().await.unwrap_err();
    match err {
        PiError::ProcessExited {
            status, ref stderr, ..
        } => {
            assert_eq!(status.and_then(|s| s.code()), Some(7));
            assert!(
                stderr.contains("simulated startup error"),
                "stderr was: {stderr:?}"
            );
        }
        other => panic!("expected ProcessExited, got {other:?}"),
    }
    assert!(!role.alive());
    assert!(role.poll().is_some());
}

#[tokio::test]
async fn provider_error_in_message_end_surfaces_as_rpc_error() {
    let tmp = tempdir().unwrap();
    let role = PiRole::new(fake_role_config("err-role", tmp.path().join("err")));
    role.start().await.unwrap();

    let err = role
        .ask("provider_error", Some(Duration::from_secs(5)))
        .await
        .unwrap_err();
    match err {
        PiError::RpcError {
            command, ref error, ..
        } => {
            assert_eq!(command, "prompt");
            assert!(
                error.contains("ECONNREFUSED"),
                "unexpected error text: {error}"
            );
        }
        other => panic!("expected RpcError, got {other:?}"),
    }
    // Process itself remains healthy and reusable for subsequent requests.
    assert!(role.alive());
    let ok = role.ask("recover", Some(Duration::from_secs(5))).await.unwrap();
    assert!(ok.text.starts_with("echo:recover|pid="));

    role.stop().await;
}

#[tokio::test]
async fn dropping_stream_mid_turn_aborts_cleanly_on_same_pid() {
    let tmp = tempdir().unwrap();
    let role = PiRole::new(fake_role_config("abort-role", tmp.path().join("ab")));
    role.start().await.unwrap();
    let pid_before = role.pid().unwrap();

    {
        let mut s = role
            .stream("slow_abortable", Some(Duration::from_secs(5)))
            .await
            .unwrap();
        let first = s.next().await.unwrap().unwrap();
        assert!(matches!(
            first,
            PiEvent::TextDelta { ref delta, .. } if delta == "chunk-1"
        ));
        // Drop `s` mid-turn before `agent_settled`.
    }

    let next_res = role
        .ask("after_interrupt", Some(Duration::from_secs(5)))
        .await
        .unwrap();
    assert_eq!(role.pid(), Some(pid_before));
    assert_eq!(
        next_res.text,
        format!("echo:after_interrupt|pid={pid_before}")
    );

    role.stop().await;
}

#[tokio::test]
async fn pool_max_concurrent_asks_bounds_parallelism() {
    let tmp = tempdir().unwrap();
    let base = tmp.path().to_path_buf();
    let pool = Arc::new(PiRolePool::new(
        PiRolePoolConfig {
            max_roles: 8,
            idle_timeout: None,
            overflow_policy: PoolOverflowPolicy::Reject,
            max_concurrent_asks: Some(2),
        },
        move |agent| Ok(fake_role_config(agent, base.join(agent))),
    ));

    // Pre-warm 4 distinct roles so start time does not skew ask timing.
    for idx in 0..4 {
        pool.get(&format!("worker-{idx}")).await.unwrap();
    }

    let in_flight = Arc::new(AtomicUsize::new(0));
    let peak = Arc::new(AtomicUsize::new(0));
    let started = Instant::now();

    let mut handles = Vec::new();
    for idx in 0..4 {
        let pool_cl = Arc::clone(&pool);
        let in_flight_cl = Arc::clone(&in_flight);
        let peak_cl = Arc::clone(&peak);
        handles.push(tokio::spawn(async move {
            let role_name = format!("worker-{idx}");
            // Measure serialized entry around pool.ask (bounded to 2 permits).
            let res = pool_cl
                .ask(&role_name, "slow_50ms", Some(Duration::from_secs(5)))
                .await
                .unwrap();
            let cur = in_flight_cl.fetch_add(1, Ordering::SeqCst) + 1;
            peak_cl.fetch_max(cur, Ordering::SeqCst);
            in_flight_cl.fetch_sub(1, Ordering::SeqCst);
            assert!(res.text.starts_with("slow_ok|pid="));
        }));
    }

    for h in handles {
        h.await.unwrap();
    }
    // 4 calls x 50ms with max_concurrent_asks=2 must take at least ~95ms (2 waves).
    assert!(
        started.elapsed() >= Duration::from_millis(90),
        "expected >=90ms for 2 waves of 50ms asks, got {:?}",
        started.elapsed()
    );

    pool.stop_all().await;
}
