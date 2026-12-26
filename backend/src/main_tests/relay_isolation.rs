use super::*;

const CLIENT: &str = "default::relay-isolation";

async fn start_monitor(
    notifications: broadcast::Receiver<AppServerNotification>,
) -> (PathBuf, AppState) {
    let sandbox = unique_test_dir("relay-isolation");
    let workspace = sandbox.join("workspace");
    let codex_home = sandbox.join("codex-home");
    fs::create_dir_all(&workspace).unwrap();
    fs::create_dir_all(&codex_home).unwrap();
    let state = test_state(workspace.clone(), vec![workspace], codex_home.clone());
    let client = state
        .app_servers
        .get_or_create_with_key(
            CLIENT.to_string(),
            AppServerProfile {
                id: "default".to_string(),
                codex_home,
            },
        )
        .await;
    register_runtime_profile_monitor(
        &state,
        "default",
        CLIENT,
        client.instance_id(),
        notifications,
        client.subscribe_requests(),
        Vec::new(),
    );
    (sandbox, state)
}

async fn stop_monitor(sandbox: PathBuf, state: AppState) {
    for (_, monitor) in state.runtime_profile_monitors.lock().unwrap().drain() {
        monitor.abort();
    }
    state.app_servers.close_all().await.unwrap();
    let _ = fs::remove_dir_all(sandbox);
}

fn started(thread: &str) -> AppServerNotification {
    AppServerNotification {
        method: "turn/started".to_string(),
        params: json!({ "threadId": thread, "turnId": "turn-1" }),
    }
}

async fn next_event(receiver: &mut broadcast::Receiver<Value>) -> Value {
    tokio::time::timeout(Duration::from_secs(5), receiver.recv())
        .await
        .expect("the runtime monitor stalled")
        .unwrap()
}

#[tokio::test]
async fn a_locked_session_keeps_its_order_without_stalling_other_sessions() {
    let (tx, rx) = broadcast::channel(8);
    let (sandbox, state) = start_monitor(rx).await;
    let mut a = ensure_stream_relay(&state, "default", "a")
        .await
        .unwrap()
        .subscribe();
    let mut b = ensure_stream_relay(&state, "default", "b")
        .await
        .unwrap()
        .subscribe();
    let lock = session_operation_lock(&state, "default", "a").await;
    let guard = lock.lock().await;
    tx.send(started("a")).unwrap();
    // This delta would normally skip the lifecycle lock and overtake the start.
    tx.send(AppServerNotification {
        method: "item/agentMessage/delta".to_string(),
        params: json!({ "threadId": "a", "itemId": "item-1", "delta": "text" }),
    })
    .unwrap();
    tx.send(started("b")).unwrap();

    assert_eq!(next_event(&mut b).await["method"], "turn/started");
    assert!(a.is_empty());
    drop(guard);
    assert_eq!(next_event(&mut a).await["method"], "turn/started");
    assert_eq!(next_event(&mut a).await["params"]["delta"], "text");
    stop_monitor(sandbox, state).await;
}

#[tokio::test]
async fn replacing_the_client_fences_waiting_and_queued_notifications() {
    let (tx, rx) = broadcast::channel(8);
    let (sandbox, state) = start_monitor(rx).await;
    let a = ensure_stream_relay(&state, "default", "a")
        .await
        .unwrap()
        .subscribe();
    let mut b = ensure_stream_relay(&state, "default", "b")
        .await
        .unwrap()
        .subscribe();
    let lock = session_operation_lock(&state, "default", "a").await;
    let guard = lock.lock().await;
    tx.send(started("a")).unwrap();
    tx.send(started("a")).unwrap();
    tx.send(started("b")).unwrap();
    assert_eq!(next_event(&mut b).await["method"], "turn/started");

    let codex_home = sandbox.join("new-home");
    fs::create_dir_all(&codex_home).unwrap();
    state
        .app_servers
        .get_or_create_with_key(
            CLIENT.to_string(),
            AppServerProfile {
                id: "default".to_string(),
                codex_home,
            },
        )
        .await;
    drop(guard);
    tokio::time::timeout(Duration::from_secs(5), tx.closed())
        .await
        .expect("the replaced monitor must stop when it reaches queued work");
    assert!(a.is_empty());
    assert!(
        !state
            .active_turns
            .lock()
            .await
            .contains_key(&runtime_session_key("default", "a"))
    );
    stop_monitor(sandbox, state).await;
}

#[tokio::test]
async fn broadcast_gap_requests_resync_before_resuming_notifications() {
    let (tx, rx) = broadcast::channel(1);
    let (sandbox, state) = start_monitor(rx).await;
    let mut global = ensure_global_relay(&state, "default")
        .await
        .unwrap()
        .subscribe();
    // On this single-thread runtime the receiver cannot run between these sends.
    tx.send(started("skipped")).unwrap();
    tx.send(AppServerNotification {
        method: "account/updated".to_string(),
        params: json!({}),
    })
    .unwrap();
    assert_eq!(
        next_event(&mut global).await["method"],
        "codex-webui/resyncRequired"
    );
    assert_eq!(
        next_event(&mut global).await["method"],
        "codex-webui/accountUpdated"
    );
    stop_monitor(sandbox, state).await;
}
