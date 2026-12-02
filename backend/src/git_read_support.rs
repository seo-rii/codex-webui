use super::*;

#[derive(Default)]
struct GitStatus {
    branch: Option<String>,
    unborn: bool,
    ahead: u64,
    behind: u64,
    files: Vec<Value>,
}

fn status_label(code: char) -> &'static str {
    match code {
        'M' | 'T' => "modified",
        'A' => "added",
        'D' => "deleted",
        'R' => "renamed",
        'C' => "copied",
        'U' => "unmerged",
        '?' => "untracked",
        '!' => "ignored",
        _ => "clean",
    }
}

async fn read_git_status(
    state: &AppState,
    repo_root: &str,
    selected_path: Option<&str>,
) -> ApiResult<GitStatus> {
    // A Git pathspec would hide the source of a staged rename to the selected path.
    let mut args = vec!["status".into(), "--porcelain=v2".into(), "-z".into()];
    if selected_path.is_none() {
        args.push("--branch".into());
    }
    let output = run_git_text_payload(state, repo_root, args).await?;
    let mut status = GitStatus::default();
    let mut records = output.split_terminator('\0');
    while let Some(record) = records.next() {
        if record.starts_with("# ") {
            if let Some(head) = record.strip_prefix("# branch.head ") {
                status.branch = (head != "(detached)").then(|| head.to_string());
            } else if record == "# branch.oid (initial)" {
                status.unborn = true;
            } else if let Some((ahead, behind)) = record
                .strip_prefix("# branch.ab +")
                .and_then(|counts| counts.split_once(" -"))
            {
                status.ahead = ahead.parse().unwrap_or_default();
                status.behind = behind.parse().unwrap_or_default();
            }
            continue;
        }

        // Porcelain v2 has a fixed number of fields before each verbatim pathname.
        let (xy, path, original_path) = match record.split_once(' ') {
            Some(("?", path)) => ("??", path, None),
            Some(("!", path)) => ("!!", path, None),
            Some((kind @ ("1" | "2" | "u"), rest)) => {
                let field_count = match kind {
                    "1" => 8,
                    "2" => 9,
                    _ => 10,
                };
                let mut fields = rest.splitn(field_count, ' ');
                let xy = fields.next().unwrap_or_default();
                let path = fields.last().unwrap_or_default();
                let original = if kind == "2" { records.next() } else { None };
                (xy, path, original)
            }
            _ => continue,
        };
        if selected_path.is_some_and(|selected| selected != path) {
            continue;
        }
        let mut codes = xy.chars().map(|code| if code == '.' { ' ' } else { code });
        let staged = codes.next().unwrap_or(' ');
        let unstaged = codes.next().unwrap_or(' ');
        status.files.push(json!({
            "path": path,
            "originalPath": original_path,
            "stagedCode": staged.to_string(),
            "unstagedCode": unstaged.to_string(),
            "stagedLabel": status_label(staged),
            "unstagedLabel": status_label(unstaged),
            "hasStagedChanges": staged != ' ' && staged != '?',
            "hasUnstagedChanges": unstaged != ' ' && unstaged != '?',
            "isUntracked": xy == "??"
        }));
        if selected_path.is_some() {
            break;
        }
    }
    Ok(status)
}

pub(crate) async fn get_git_status_payload(state: &AppState, repo_path: &str) -> ApiResult<Value> {
    let repo_root = resolve_git_repo_root(state, repo_path).await?;
    // GitHub checkout calls this while already holding the operation lock.
    get_git_status_payload_for_root(state, &repo_root).await
}

pub(crate) async fn get_git_status_payload_for_root(
    state: &AppState,
    repo_root: &str,
) -> ApiResult<Value> {
    let allowed_roots = resolved_allowed_roots(&state.config).await;
    let repository =
        build_git_repository_payload(state, Path::new(repo_root), &allowed_roots).await?;
    let GitStatus {
        branch,
        unborn,
        ahead,
        behind,
        files,
    } = read_git_status(state, repo_root, None).await?;

    let branches_output = run_git_text_payload(
        state,
        repo_root,
        vec![
            "for-each-ref".to_string(),
            "refs/heads".to_string(),
            "--format=%(refname:short)\t%(HEAD)\t%(upstream:short)".to_string(),
        ],
    )
    .await?;
    let branches = branches_output
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .map(|line| {
            let mut parts = line.split('\t');
            let name = parts.next().unwrap_or_default();
            let current = parts.next().unwrap_or_default();
            let upstream = parts.next().unwrap_or_default();
            json!({
                "name": name,
                "current": current == "*",
                "upstream": if upstream.trim().is_empty() { Value::Null } else { Value::String(upstream.to_string()) }
            })
        })
        .collect::<Vec<_>>();

    let commits_output = if unborn {
        String::new()
    } else {
        run_git_text_payload(
            state,
            repo_root,
            vec![
                "log".into(),
                "--max-count=12".into(),
                "--pretty=format:%H%x09%h%x09%an%x09%aI%x09%s".into(),
            ],
        )
        .await?
    };
    let commits = commits_output
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .map(|line| {
            let mut parts = line.split('\t');
            json!({
                "hash": parts.next().unwrap_or_default(),
                "shortHash": parts.next().unwrap_or_default(),
                "author": parts.next().unwrap_or_default(),
                "authoredAt": parts.next().unwrap_or_default(),
                "subject": parts.next().unwrap_or_default()
            })
        })
        .collect::<Vec<_>>();

    Ok(json!({
        "repo": {
            "path": repository.get("path").cloned().unwrap_or(Value::String(repo_root.to_string())),
            "name": repository.get("name").cloned().unwrap_or(Value::Null),
            "rootPath": repository.get("rootPath").cloned().unwrap_or(Value::Null),
            "relativePath": repository.get("relativePath").cloned().unwrap_or(Value::Null),
            "currentBranch": branch.clone()
        },
        "branch": branch,
        "ahead": ahead,
        "behind": behind,
        "clean": files.is_empty(),
        "files": files,
        "branches": branches,
        "commits": commits
    }))
}

pub(crate) async fn get_git_file_payload(
    state: &AppState,
    repo_path: &str,
    file_path: &str,
) -> ApiResult<Value> {
    let repo_root = resolve_git_repo_root(state, repo_path).await?;
    let repo_lock = git_operation_lock(state, &repo_root).await;
    let _repo_guard = repo_lock.lock().await;
    get_git_file_payload_for_root(state, &repo_root, file_path).await
}

pub(crate) async fn get_git_file_payload_for_root(
    state: &AppState,
    repo_root: &str,
    file_path: &str,
) -> ApiResult<Value> {
    let candidate_path = resolve_git_repository_file_path(repo_root, file_path).await?;
    let status = read_git_status(state, repo_root, Some(file_path))
        .await?
        .files
        .pop()
        .unwrap_or(Value::Null);

    let modified_bytes = match tokio_fs::File::open(&candidate_path).await {
        Ok(file) => {
            #[cfg(target_os = "linux")]
            {
                use std::os::fd::AsRawFd;
                let opened_path =
                    tokio_fs::canonicalize(format!("/proc/self/fd/{}", file.as_raw_fd()))
                        .await
                        .map_err(|error| {
                            api_error(
                                StatusCode::INTERNAL_SERVER_ERROR,
                                format!("Failed to validate the opened Git file: {error}"),
                            )
                        })?;
                let canonical_repo_root = tokio_fs::canonicalize(repo_root)
                    .await
                    .unwrap_or_else(|_| PathBuf::from(repo_root));
                ensure_not_sensitive_file_path(&opened_path)?;
                if !path_is_within(&canonical_repo_root, &opened_path) {
                    return Err(api_error(
                        StatusCode::FORBIDDEN,
                        "The opened file is outside the repository root.",
                    ));
                }
            }
            let mut bytes = Vec::new();
            file.take(TEXT_FILE_PREVIEW_LIMIT_BYTES.saturating_add(1))
                .read_to_end(&mut bytes)
                .await
                .map_err(|error| api_error(StatusCode::INTERNAL_SERVER_ERROR, error.to_string()))?;
            if bytes.len() as u64 > TEXT_FILE_PREVIEW_LIMIT_BYTES {
                return Err(api_error(
                    StatusCode::PAYLOAD_TOO_LARGE,
                    "The selected file is too large to preview.",
                ));
            }
            bytes
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Vec::new(),
        Err(error) => {
            return Err(api_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                error.to_string(),
            ));
        }
    };
    let modified_is_binary = modified_bytes.contains(&0);
    let modified_content = if modified_is_binary {
        String::new()
    } else {
        String::from_utf8_lossy(&modified_bytes).to_string()
    };

    let head_path = status
        .get("originalPath")
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
        .unwrap_or(file_path);
    #[cfg(windows)]
    let head_path = head_path.replace('\\', "/");
    let head_output = run_command_with_timeout(
        "git",
        vec![
            "-C".to_string(),
            repo_root.to_string(),
            "show".to_string(),
            format!("HEAD:{head_path}"),
        ],
        Duration::from_secs(20),
    )
    .await
    .ok();
    let (original_content, original_is_binary) = if let Some(output) = head_output {
        if output.status.success() {
            if output.stdout.len() as u64 > TEXT_FILE_PREVIEW_LIMIT_BYTES {
                return Err(api_error(
                    StatusCode::PAYLOAD_TOO_LARGE,
                    "The selected Git file is too large to preview.",
                ));
            }
            let is_binary = output.stdout.contains(&0);
            (
                if is_binary {
                    String::new()
                } else {
                    String::from_utf8_lossy(&output.stdout).to_string()
                },
                is_binary,
            )
        } else {
            (String::new(), false)
        }
    } else {
        (String::new(), false)
    };

    let language = match Path::new(file_path)
        .extension()
        .and_then(|value| value.to_str())
        .map(|value| value.to_ascii_lowercase())
        .as_deref()
    {
        Some("ts" | "tsx") => "typescript",
        Some("js" | "mjs" | "cjs" | "jsx") => "javascript",
        Some("svelte" | "html") => "html",
        Some("json") => "json",
        Some("css") => "css",
        Some("scss") => "scss",
        Some("md") => "markdown",
        Some("yml" | "yaml") => "yaml",
        Some("sh") => "shell",
        Some("rs") => "rust",
        Some("py") => "python",
        Some("go") => "go",
        Some("java") => "java",
        Some("kt") => "kotlin",
        Some("swift") => "swift",
        _ => "plaintext",
    };

    Ok(json!({
        "repoPath": repo_root,
        "filePath": file_path,
        "originalPath": status.get("originalPath").cloned().unwrap_or(Value::Null),
        "originalContent": original_content,
        "modifiedContent": modified_content,
        "language": language,
        "isBinary": original_is_binary || modified_is_binary,
        "status": status
    }))
}

pub(crate) async fn resolve_git_repository_file_path(
    repo_root: &str,
    file_path: &str,
) -> ApiResult<PathBuf> {
    let repo_root_path = tokio_fs::canonicalize(repo_root)
        .await
        .unwrap_or_else(|_| PathBuf::from(repo_root));
    let candidate_path = normalize_path(repo_root_path.join(file_path));
    ensure_not_sensitive_file_path(&candidate_path)?;
    let existing_path = tokio_fs::canonicalize(&candidate_path)
        .await
        .unwrap_or_else(|_| candidate_path.clone());
    ensure_not_sensitive_file_path(&existing_path)?;
    if !path_is_within(&repo_root_path, &existing_path) {
        return Err(api_error(
            StatusCode::FORBIDDEN,
            "The selected file is outside the repository root.",
        ));
    }
    Ok(candidate_path)
}

pub(crate) async fn get_git_commit_diff_payload(
    state: &AppState,
    repo_path: &str,
    commit_hash: &str,
) -> ApiResult<Value> {
    let repo_root = resolve_git_repo_root(state, repo_path).await?;
    let repo_lock = git_operation_lock(state, &repo_root).await;
    let _repo_guard = repo_lock.lock().await;
    let normalized_commit_hash = commit_hash.trim();
    if normalized_commit_hash.is_empty() {
        return Err(api_error(
            StatusCode::BAD_REQUEST,
            "commitHash is required.",
        ));
    }
    let changed_files = run_git_text_payload(
        state,
        &repo_root,
        vec![
            "show".to_string(),
            "--format=".to_string(),
            "--name-only".to_string(),
            normalized_commit_hash.to_string(),
        ],
    )
    .await?
    .lines()
    .map(str::trim)
    .filter(|line| !line.is_empty())
    .count();
    if changed_files > GIT_DIFF_PREVIEW_MAX_FILES {
        return Err(api_error(
            StatusCode::PAYLOAD_TOO_LARGE,
            format!(
                "The selected commit changes {changed_files} files, which exceeds the {GIT_DIFF_PREVIEW_MAX_FILES} file preview limit."
            ),
        ));
    }
    let diff = run_git_text_payload(
        state,
        &repo_root,
        vec![
            "show".to_string(),
            "--format=".to_string(),
            "--find-renames".to_string(),
            "--find-copies".to_string(),
            "--no-ext-diff".to_string(),
            normalized_commit_hash.to_string(),
        ],
    )
    .await?;
    if diff.len() > GIT_DIFF_PREVIEW_LIMIT_BYTES {
        return Err(api_error(
            StatusCode::PAYLOAD_TOO_LARGE,
            format!(
                "The selected commit diff exceeds the {} byte preview limit.",
                GIT_DIFF_PREVIEW_LIMIT_BYTES
            ),
        ));
    }
    Ok(json!({
        "repoPath": repo_root,
        "commitHash": normalized_commit_hash,
        "changedFileCount": changed_files,
        "diff": diff
    }))
}
