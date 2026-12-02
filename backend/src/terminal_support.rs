use super::*;

pub(crate) async fn list_terminal_summaries(state: &AppState) -> Vec<TerminalSummaryState> {
    let terminals = {
        let current = state.terminals.lock().await;
        current.values().cloned().collect::<Vec<_>>()
    };

    let mut summaries = Vec::with_capacity(terminals.len());
    for terminal in terminals {
        summaries.push(terminal.summary().await);
    }
    summaries.sort_by(|left, right| right.last_activity_at.cmp(&left.last_activity_at));
    summaries
}

pub(crate) async fn emit_terminals_updated(state: &AppState) {
    emit_global_notification(
        state,
        json!({
            "kind": "notification",
            "method": "codex-webui/terminalsUpdated",
            "params": {
                "terminals": list_terminal_summaries(state).await
            }
        }),
    )
    .await;
}

pub(crate) async fn cleanup_terminal_sessions(state: AppState) {
    let now = now_unix_ms();
    let terminals = {
        let current = state.terminals.lock().await;
        current.values().cloned().collect::<Vec<_>>()
    };
    let mut expired = Vec::new();
    for terminal in terminals {
        let summary = terminal.summary().await;
        let age_ms = now.saturating_sub(summary.last_activity_at);
        if (summary.status == "exited" && age_ms > TERMINAL_EXITED_TTL_MS)
            || (summary.status == "running" && age_ms > TERMINAL_IDLE_TTL_MS)
        {
            expired.push((summary.id, terminal.pid, terminal.process_identity));
        }
    }

    if expired.is_empty() {
        return;
    }

    let mut removed = Vec::new();
    {
        let mut current = state.terminals.lock().await;
        for (terminal_id, pid, identity) in &expired {
            if current.remove(terminal_id).is_some() {
                removed.push((*pid, *identity));
            }
        }
    }

    for (pid, identity) in removed {
        if let Some(pid) = pid {
            let _ = terminate_terminal_process(pid, identity).await;
        }
    }
    emit_terminals_updated(&state).await;
}

pub(crate) fn spawn_terminal_cleanup_loop(
    state: AppState,
    interval: Duration,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let mut ticker = tokio::time::interval(interval);
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            ticker.tick().await;
            cleanup_terminal_sessions(state.clone()).await;
        }
    })
}

pub(crate) async fn get_terminal_session(
    state: &AppState,
    terminal_id: &str,
) -> Result<Arc<TerminalSession>> {
    state
        .terminals
        .lock()
        .await
        .get(terminal_id)
        .cloned()
        .ok_or_else(|| anyhow!("Terminal not found."))
}

async fn validate_terminal_cwd(state: &AppState, requested_cwd: Option<String>) -> Result<String> {
    let candidate = requested_cwd
        .map(PathBuf::from)
        .unwrap_or_else(|| state.config.project_root.clone());
    let resolved = fs::canonicalize(&candidate).with_context(|| {
        format!(
            "terminal working directory is invalid: {}",
            candidate.display()
        )
    })?;
    let metadata = fs::metadata(&resolved)
        .with_context(|| format!("failed to inspect {}", resolved.display()))?;
    if !metadata.is_dir() {
        anyhow::bail!("terminal working directory must be a directory.");
    }

    let allowed_roots = resolved_allowed_roots(&state.config).await;
    let allowed = allowed_roots
        .iter()
        .any(|root| path_is_within(root, &resolved));

    if !allowed {
        anyhow::bail!("terminal working directory must stay within allowed roots.");
    }

    Ok(resolved.display().to_string())
}

async fn spawn_terminal_process(cwd: &str) -> Result<Child> {
    #[cfg(windows)]
    {
        return Command::new("powershell.exe")
            .current_dir(cwd)
            .arg("-NoLogo")
            .arg("-NoExit")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .context("failed to start terminal process");
    }

    #[cfg(not(windows))]
    {
        let mut command = Command::new("script");
        command
            .current_dir(cwd)
            .args([
                "-q",
                "-f",
                "-c",
                "env TERM=xterm-256color bash --noprofile --norc -i",
                "/dev/null",
            ])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        command.process_group(0);
        command.spawn().context("failed to start terminal process")
    }
}

const TERMINAL_BATCH_BYTES: usize = 16 * 1024;
const TERMINAL_BATCH_DELAY: Duration = Duration::from_millis(50);

fn complete_terminal_utf8_len(bytes: &[u8]) -> usize {
    // A UTF-8 character can leave at most three incomplete bytes at the end.
    let start = bytes.len().saturating_sub(3);
    let tail = &bytes[start..];
    if let Some(lead) = tail.iter().rposition(|byte| byte & 0xc0 != 0x80)
        && std::str::from_utf8(&tail[lead..]).is_err_and(|error| error.error_len().is_none())
    {
        return start + lead;
    }
    bytes.len()
}

async fn forward_terminal_output(
    mut reader: impl tokio::io::AsyncRead + Unpin,
    session: &TerminalSession,
) -> std::io::Result<()> {
    let mut buffer = [0_u8; TERMINAL_BATCH_BYTES];
    let mut used = 0;
    loop {
        let mut read = reader.read(&mut buffer[used..]).await;
        let batch_delay = tokio::time::sleep(TERMINAL_BATCH_DELAY);
        tokio::pin!(batch_delay);
        while let Ok(count @ 1..) = read {
            used += count;
            if used == buffer.len() {
                break;
            }
            tokio::select! {
                biased;
                _ = &mut batch_delay => break,
                result = reader.read(&mut buffer[used..]) => read = result,
            }
        }

        let finished = !matches!(read, Ok(1..));
        let end = if finished {
            used
        } else {
            complete_terminal_utf8_len(&buffer[..used])
        };
        if end > 0 {
            session
                .append_output(&String::from_utf8_lossy(&buffer[..end]))
                .await;
        }
        if finished {
            return read.map(|_| ());
        }
        buffer.copy_within(end..used, 0);
        used -= end;
    }
}

pub(crate) async fn create_terminal(
    state: AppState,
    cwd: Option<String>,
    title: Option<String>,
) -> Result<Value> {
    let cwd = validate_terminal_cwd(&state, cwd).await?;
    cleanup_terminal_sessions(state.clone()).await;
    let existing_terminals = {
        let current = state.terminals.lock().await;
        current.values().cloned().collect::<Vec<_>>()
    };
    let mut running_count = 0;
    for terminal in existing_terminals {
        if terminal.summary().await.status == "running" {
            running_count += 1;
        }
    }
    if running_count >= MAX_TERMINAL_SESSIONS {
        anyhow::bail!("terminal session limit reached.");
    }

    let mut child = spawn_terminal_process(&cwd).await?;
    let pid = child.id();
    let process_identity = pid.and_then(read_terminal_process_identity);
    #[cfg(target_os = "linux")]
    if pid.is_some() && process_identity.is_none() {
        warn!("failed to capture terminal process identity");
    }
    let stdout = child
        .stdout
        .take()
        .ok_or_else(|| anyhow!("terminal stdout unavailable"))?;
    let stdin = child
        .stdin
        .take()
        .ok_or_else(|| anyhow!("terminal stdin unavailable"))?;
    let terminal_id = Uuid::new_v4().to_string();
    let created_at = now_unix_ms();
    let (relay, _) = broadcast::channel(256);
    let session = Arc::new(TerminalSession {
        summary: Mutex::new(TerminalSummaryState {
            id: terminal_id.clone(),
            title: title
                .map(|value| value.trim().to_string())
                .filter(|value| !value.is_empty())
                .unwrap_or_else(|| {
                    PathBuf::from(&cwd)
                        .file_name()
                        .and_then(|value| value.to_str())
                        .filter(|value| !value.is_empty())
                        .map(|value| format!("{value} shell"))
                        .unwrap_or_else(|| "Terminal".to_string())
                }),
            cwd: cwd.clone(),
            created_at,
            last_activity_at: created_at,
            status: "running".to_string(),
            exit_code: None,
        }),
        buffer: Mutex::new(String::new()),
        stdin: Mutex::new(Some(stdin)),
        relay,
        pid,
        process_identity,
    });

    state
        .terminals
        .lock()
        .await
        .insert(terminal_id.clone(), session.clone());

    let output_session = session.clone();
    tokio::spawn(async move {
        if let Err(error) = forward_terminal_output(stdout, &output_session).await {
            warn!("terminal output stream failed: {error:#}");
        }
    });

    let exit_session = session.clone();
    let exit_state = state.clone();
    tokio::spawn(async move {
        let exit_code = child.wait().await.ok().and_then(|status| status.code());
        exit_session.mark_exited(exit_code).await;
        emit_terminals_updated(&exit_state).await;
    });

    emit_terminals_updated(&state).await;

    let (summary, snapshot) = session.snapshot().await;
    Ok(json!({
        "terminal": summary,
        "snapshot": snapshot
    }))
}

pub(crate) async fn list_terminals(state: &AppState) -> Result<Value> {
    cleanup_terminal_sessions(state.clone()).await;
    Ok(json!({
        "terminals": list_terminal_summaries(state).await
    }))
}

pub(crate) async fn read_terminal(state: &AppState, terminal_id: &str) -> Result<Value> {
    let session = get_terminal_session(state, terminal_id).await?;
    let (summary, snapshot) = session.snapshot().await;
    Ok(json!({
        "terminal": summary,
        "snapshot": snapshot
    }))
}

pub(crate) async fn write_terminal_input(
    state: &AppState,
    terminal_id: &str,
    data: &str,
) -> Result<Value> {
    let session = get_terminal_session(state, terminal_id).await?;
    session.write_input(data).await?;
    Ok(json!({ "ok": true }))
}

pub(crate) async fn close_terminal(state: AppState, terminal_id: &str) -> Result<Value> {
    let session = state
        .terminals
        .lock()
        .await
        .remove(terminal_id)
        .ok_or_else(|| anyhow!("Terminal not found."))?;

    let _ = session.write_input("exit\r").await;
    if let Some(pid) = session.pid {
        let _ = terminate_terminal_process(pid, session.process_identity).await;
    }

    emit_terminals_updated(&state).await;
    Ok(json!({ "ok": true }))
}

#[cfg(test)]
mod output_tests {
    use super::*;
    use tokio::io::AsyncWriteExt;

    fn test_session() -> Arc<TerminalSession> {
        Arc::new(TerminalSession {
            summary: Mutex::new(TerminalSummaryState {
                id: "test".into(),
                title: "test".into(),
                cwd: ".".into(),
                status: "running".into(),
                created_at: 0,
                last_activity_at: 0,
                exit_code: None,
            }),
            stdin: Mutex::new(None),
            buffer: Mutex::new(String::new()),
            relay: broadcast::channel(16).0,
            pid: None,
            process_identity: None,
        })
    }

    #[tokio::test]
    async fn terminal_keeps_utf8_across_size_limit_and_replaces_incomplete_eof() {
        let prefix = "x".repeat(TERMINAL_BATCH_BYTES - 1);
        let mut data = prefix.as_bytes().to_vec();
        data.extend_from_slice("한🙂".as_bytes());
        data.extend_from_slice(&[0xff, 0xed, 0x95]);
        let session = test_session();
        let mut output = session.relay.subscribe();
        forward_terminal_output(&data[..], &session).await.unwrap();
        assert_eq!(output.try_recv().unwrap()["params"]["text"], prefix);
        assert_eq!(output.try_recv().unwrap()["params"]["text"], "한🙂��");
    }

    #[tokio::test]
    async fn terminal_timeout_keeps_incomplete_character_for_next_batch() {
        let (mut writer, reader) = tokio::io::duplex(128);
        let session = test_session();
        let mut output = session.relay.subscribe();
        let task =
            tokio::spawn(async move { forward_terminal_output(reader, &session).await.unwrap() });
        writer.write_all(b"ready:\xed\x95").await.unwrap();
        let prefix = tokio::time::timeout(Duration::from_secs(3), output.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(prefix["params"]["text"], "ready:");
        writer.write_all(&[0x9c]).await.unwrap();
        drop(writer);
        task.await.unwrap();
        assert_eq!(output.recv().await.unwrap()["params"]["text"], "한");
        assert!(matches!(
            output.try_recv(),
            Err(broadcast::error::TryRecvError::Closed)
        ));
    }

    #[tokio::test]
    async fn terminal_flushes_during_continuous_small_writes() {
        let (mut writer, reader) = tokio::io::duplex(128);
        let session = test_session();
        let mut output = session.relay.subscribe();
        let task_session = session.clone();
        let task = tokio::spawn(async move {
            forward_terminal_output(reader, &task_session)
                .await
                .unwrap()
        });
        let mut writes = 0;
        let mut ticker = tokio::time::interval(Duration::from_millis(5));
        let batch_len = tokio::time::timeout(Duration::from_secs(3), async {
            loop {
                tokio::select! {
                    event = output.recv() => break event.unwrap()["params"]["text"].as_str().unwrap().len(),
                    _ = ticker.tick() => {
                        writer.write_all(b".").await.unwrap();
                        writes += 1;
                    }
                }
            }
        }).await.expect("low-rate output should be visible while the stream is active");
        assert!(batch_len > 0 && batch_len < TERMINAL_BATCH_BYTES);
        drop(writer);
        task.await.unwrap();
        assert_eq!(session.buffer.lock().await.len(), writes);
    }
}
