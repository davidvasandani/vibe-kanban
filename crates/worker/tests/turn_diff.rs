#![cfg(unix)]

use std::{fs, path::Path, process::Stdio, time::Duration};

use cluster_protocol::WorkerDiffStats;
use tokio::{io::AsyncWriteExt, process::Command};

async fn scan(root: &Path, overrides: &[(&str, &str)]) -> Option<WorkerDiffStats> {
    let mut child = Command::new(env!("CARGO_BIN_EXE_vibe-kanban-worker"))
        .arg("--worker-turn-diff")
        .env_remove("GIT_CONFIG_PARAMETERS")
        .env_remove("GIT_CONFIG_COUNT")
        .envs(overrides.iter().copied())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    let input = serde_json::json!([{
        "shared_root": root,
        "workspace": root.join("workspace"),
        "targets": {"repo":"main"}
    }, Duration::from_secs(3)]);
    child
        .stdin
        .take()
        .unwrap()
        .write_all(input.to_string().as_bytes())
        .await
        .unwrap();
    let output = child.wait_with_output().await.unwrap();
    assert!(output.status.success());
    serde_json::from_slice(&output.stdout).unwrap()
}

#[tokio::test]
async fn isolated_worker_scan_recovers_from_blocked_refs_and_rejects_status_overrides() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().canonicalize().unwrap();
    let repo = root.join("workspace/repo");
    fs::create_dir_all(&repo).unwrap();
    git::GitService::new()
        .initialize_repo_with_main_branch(&repo)
        .unwrap();
    git::GitCli::new()
        .git(&repo, ["switch", "-c", "turn"])
        .unwrap();
    fs::write(repo.join("new.txt"), "new\n").unwrap();
    for env in [
        vec![
            ("GIT_CONFIG_COUNT", "1"),
            ("GIT_CONFIG_KEY_0", "status.showUntrackedFiles"),
            ("GIT_CONFIG_VALUE_0", "no"),
        ],
        vec![("GIT_CONFIG_PARAMETERS", "'status.showUntrackedFiles=no'")],
    ] {
        assert!(scan(&root, &env).await.is_none());
    }

    let target = repo.join(".git/refs/heads/main");
    let saved = fs::read(&target).unwrap();
    fs::remove_file(&target).unwrap();
    assert!(
        Command::new("mkfifo")
            .arg(&target)
            .status()
            .await
            .unwrap()
            .success()
    );
    let blocked = tokio::time::timeout(Duration::from_secs(1), scan(&root, &[])).await;
    assert!(blocked.is_err() || blocked.unwrap().is_none());
    fs::remove_file(&target).unwrap();
    fs::write(&target, saved).unwrap();

    let stats = scan(&root, &[]).await.unwrap();
    assert_eq!(stats.files_changed, 1);
    assert_eq!(stats.lines_added, 1);
    assert_eq!(stats.dirty_repos, ["repo"]);
}
