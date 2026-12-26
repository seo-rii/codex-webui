use super::*;

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn queue_drain_retries_slow_idle_read_without_cached_turn() {
    assert_slow_idle_queue_drains(false).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn queue_drain_retries_slow_writer_read_after_explicit_resume() {
    assert_slow_idle_queue_drains(true).await;
}

async fn assert_slow_idle_queue_drains(waiting_for_writer: bool) {
    let sandbox = unique_test_dir("slow-queue-probe");
    let workspace = sandbox.join("workspace");
    let codex_home = sandbox.join("codex-home");
    fs::create_dir_all(&workspace).unwrap();
    fs::create_dir_all(&codex_home).unwrap();
    let state =
        test_state_with_fake_app_server(workspace.clone(), vec![workspace.clone()], codex_home);
    let session_id = "slow-idle-thread";
    let client = app_server_client(&state, "default").await.unwrap();
    client
        .request(
            "thread/seed",
            json!({"thread": {
                "id": session_id,
                "cwd": workspace.display().to_string(),
                "status": "idle",
                "readDelayMs": 900,
                "turns": []
            }}),
        )
        .await
        .unwrap();
    with_ui_state_write(&state, "default", |ui_state| {
        ui_state["queuesByThreadId"][session_id] = json!({
            "items": [{
                "id": "queue-1",
                "prompt": "send once after a slow idle read",
                "waitingForWriter": waiting_for_writer
            }],
            "resumePending": false,
            "updatedAt": now_unix_ms()
        });
        ui_state["runtimeStatusByThreadId"][session_id] = json!({
            "status": "completed",
            "updatedAt": now_unix_ms()
        });
        Ok(())
    })
    .await
    .unwrap();

    if waiting_for_writer {
        assert!(
            mark_queues_pending_resume_payload(&state, "default")
                .await
                .unwrap()
        );
    }
    maybe_drain_queue(&state, "default", session_id).await;
    let queue = get_session_queue_payload(&state, "default", session_id)
        .await
        .unwrap();
    assert_eq!(queue["items"][0]["id"], "queue-1");
    assert_eq!(queue["resumeRequired"], waiting_for_writer);
    if waiting_for_writer {
        let reads = client
            .request("debug/requestCount", json!({"target": "thread/read"}))
            .await
            .unwrap();
        assert_eq!(reads["count"], 0);
        resume_session_queue_payload(&state, "default", session_id)
            .await
            .unwrap();
    }

    tokio::time::timeout(Duration::from_secs(12), async {
        loop {
            let queue = get_session_queue_payload(&state, "default", session_id)
                .await
                .unwrap();
            assert_eq!(queue["resumeRequired"], false);
            if queue["items"].as_array().unwrap().is_empty() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .expect("a consistently slow idle read should not starve the queued message");
    let log = client.request("debug/requestLog", json!({})).await.unwrap();
    let methods = log["methods"].as_array().unwrap();
    let starts = methods
        .iter()
        .filter(|method| *method == "turn/start")
        .count();
    assert_eq!(starts, 1, "{log}");
    let probes = methods
        .iter()
        .take_while(|method| *method != "turn/start")
        .filter(|method| *method == "thread/read")
        .count();
    assert!(
        probes >= 2,
        "the first timeout must not start a turn: {log}"
    );
    let _ = fs::remove_dir_all(sandbox);
}
