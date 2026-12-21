mod db;
mod deps;
mod errors;
mod execution;
mod git;
mod github;
mod kitchen;
mod models;
mod process;
mod registry;
mod stack;
mod state;
mod util;

use crate::deps::{execute_dependency_sync, plan_dependency_sync, protect_managed_kitchen_dependency_plan};
use crate::errors::{AppError, AppResult};
use crate::git::{
    apply_stash, apply_stash_keep, canonicalize_remote, checkout_paths, clean_untracked_paths,
    clone_repo, commits_between, diff_name_status, ensure_clean_or_apply_strategy, fetch_origin,
    fetch_refspec, force_fetch_refspec, inspect_repo, is_git_repo, join_custom_node_path,
    merge_abort, merge_no_ff, overlay_snapshot_matches_head, preview_sequential_merge,
    recover_overlay_snapshot_from_declared_base, ref_is_ancestor_of,
    remote_branches_pointing_at, reset_hard,
    remove_retired_submodule_checkouts, rev_parse, run_git_allow_fail, submodule_update, switch_branch, switch_detached,
    unmerged_paths, validate_custom_node_dir_name, RepoStatus, SequentialMergePreview,
};
use crate::models::*;
use crate::stack::{overlay_dependency_index, validate_overlay_stack};
use crate::state::AppState;
use crate::util::{detect_env_kind, infer_python};
use std::collections::{hash_map::Entry, HashMap, HashSet};
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;
use tauri::{AppHandle, Emitter, Manager, State};
use tokio::sync::Semaphore;
use tokio::task::JoinSet;

const STACK_TRACKING_VERSION: u32 = 1;
const STACK_BRANCH_NAME: &str = "patcher/stack";
const RECONCILE_SCAN_CONCURRENCY: usize = 8;

fn emit_operation(
    app: &AppHandle,
    operation_id: &str,
    phase: &str,
    level: &str,
    message: impl Into<String>,
) {
    let payload = OperationEvent {
        operation_id: operation_id.to_string(),
        phase: phase.to_string(),
        level: level.to_string(),
        message: message.into(),
        timestamp: crate::util::now_rfc3339(),
    };
    let _ = app.emit("operation-event", payload);
}

fn log_operation(
    state: &AppState,
    app: &AppHandle,
    operation_id: &str,
    phase: &str,
    level: &str,
    message: impl Into<String>,
) {
    let message = message.into();
    let _ = state.db.append_operation_log(
        operation_id,
        &format!("[{}] [{}] {}", phase, level, message),
    );
    emit_operation(app, operation_id, phase, level, message);
}

async fn is_tracking_managed_dir(path: &Path) -> bool {
    path.is_dir() && path.join(".tracking").is_file() && !is_git_repo(path).await
}

fn has_git_marker(path: &Path) -> bool {
    let dot_git = path.join(".git");
    dot_git.is_dir() || dot_git.is_file()
}

fn choose_tracking_backup_path(path: &Path, backup_root: &Path) -> PathBuf {
    let name = path
        .file_name()
        .and_then(|value| value.to_str())
        .unwrap_or("custom-node")
        .to_string();
    let parent = backup_root;
    let seconds = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|value| value.as_secs())
        .unwrap_or(0);
    for attempt in 0..1000usize {
        let suffix = if attempt == 0 {
            format!("{name}.tracking-backup-{seconds}")
        } else {
            format!("{name}.tracking-backup-{seconds}-{attempt}")
        };
        let candidate = parent.join(suffix);
        if !candidate.exists() {
            return candidate;
        }
    }
    parent.join(format!("{name}.tracking-backup"))
}

fn installation_retained_backup_root(installation: &Installation, kind: &str) -> PathBuf {
    let comfy_root = PathBuf::from(&installation.comfy_root);
    let backup_parent = comfy_root
        .parent()
        .map(Path::to_path_buf)
        .unwrap_or_else(|| comfy_root.clone());
    let installation_dir_name = comfy_root
        .file_name()
        .and_then(|value| value.to_str())
        .filter(|value| !value.is_empty())
        .unwrap_or("installation");
    backup_parent
        .join(".comfyui-patcher-backups")
        .join(installation_dir_name)
        .join(kind)
}

fn ensure_repo_lifecycle_supported(repo: &ManagedRepo, action: &str) -> AppResult<()> {
    if matches!(repo.kind, RepoKind::Core) {
        return Err(AppError::Conflict(format!(
            "{} is not supported for the primary ComfyUI checkout",
            action
        )));
    }
    Ok(())
}

fn checkpoint_label_and_reason(
    operation: &OperationRecord,
    repo: &ManagedRepo,
) -> (String, String) {
    let reason = operation
        .requested_input
        .clone()
        .unwrap_or_else(|| repo.display_name.clone());
    let label = match operation.kind {
        OperationKind::PatchCore
        | OperationKind::PatchFrontend
        | OperationKind::PatchKitchen
        | OperationKind::PatchCustomNode
        | OperationKind::ManageRepoStack => format!("Before applying {}", reason),
        OperationKind::InstallFrontend
        | OperationKind::InstallKitchen
        | OperationKind::InstallCustomNode => {
            format!("Before installing {}", reason)
        }
        OperationKind::RestoreComfyManagedKitchen => {
            format!(
                "Before restoring {} to the ComfyUI requirement",
                repo.display_name
            )
        }
        OperationKind::UpdateRepo
        | OperationKind::UpdateAll
        | OperationKind::RematerializeTrackedRepos => {
            format!("Before updating {}", repo.display_name)
        }
        OperationKind::RollbackRepo | OperationKind::RestoreCheckpoint => {
            format!("Before restoring {}", repo.display_name)
        }
        OperationKind::DisableRepo => format!("Before disabling {}", repo.display_name),
        OperationKind::UninstallRepo => format!("Before uninstalling {}", repo.display_name),
        OperationKind::UntrackRepo => format!("Before untracking {}", repo.display_name),
        OperationKind::StartInstallation
        | OperationKind::StopInstallation
        | OperationKind::RestartInstallation => {
            format!("Before lifecycle action on {}", repo.display_name)
        }
    };
    (label, reason)
}

#[derive(Debug, Clone)]
struct DiscoveredRepoState {
    repo: ManagedRepo,
    status: RepoStatus,
}

fn repo_has_tracked_local_changes(status: &RepoStatus) -> bool {
    !status.tracked_changed_files.is_empty()
}

fn installation_repo_priority(kind: &RepoKind) -> u8 {
    match kind {
        RepoKind::Core => 0,
        RepoKind::Frontend => 1,
        RepoKind::CustomNode => 2,
        RepoKind::Kitchen => 3,
    }
}

fn collect_installation_repos(detail: InstallationDetail) -> Vec<ManagedRepo> {
    let mut repos = Vec::new();
    if let Some(core) = detail.core_repo {
        repos.push(core);
    }
    if let Some(frontend) = detail.frontend_repo {
        repos.push(frontend);
    }
    repos.extend(detail.custom_node_repos);
    if let Some(kitchen) = detail.kitchen_repo {
        repos.push(kitchen);
    }
    repos.sort_by_key(|repo| installation_repo_priority(&repo.kind));
    repos
}

async fn ensure_repo_clean_after_patcher_mutation(path: &Path, context: &str) -> AppResult<()> {
    let status = inspect_repo(path).await?;
    if status.tracked_changed_files.is_empty() {
        return Ok(());
    }

    Err(AppError::Conflict(format!(
        "{} left tracked worktree changes: {}. This usually means dependency sync or repository-defined scripts modified tracked files; the operation should be rolled back instead of persisting a dirty managed state.",
        context,
        status.tracked_changed_files.join(", ")
    )))
}

fn is_frontend_lockfile_path(path: &str) -> bool {
    let normalized = path.replace('\\', "/");
    let trimmed = normalized.trim_start_matches("./");
    matches!(
        trimmed,
        "package-lock.json" | "pnpm-lock.yaml" | "yarn.lock"
    )
}

async fn restore_frontend_lockfile_artifacts(path: &Path) -> AppResult<Vec<String>> {
    let status = inspect_repo(path).await?;
    if status.changed_files.is_empty() {
        return Ok(Vec::new());
    }
    if status
        .changed_files
        .iter()
        .any(|changed| !is_frontend_lockfile_path(changed))
    {
        return Ok(Vec::new());
    }

    let tracked = status
        .tracked_changed_files
        .iter()
        .filter(|changed| is_frontend_lockfile_path(changed))
        .cloned()
        .collect::<Vec<_>>();
    let untracked = status
        .untracked_files
        .iter()
        .filter(|changed| is_frontend_lockfile_path(changed))
        .cloned()
        .collect::<Vec<_>>();

    if tracked.is_empty() && untracked.is_empty() {
        return Ok(Vec::new());
    }

    if !tracked.is_empty() {
        checkout_paths(path, &tracked).await?;
    }
    if !untracked.is_empty() {
        clean_untracked_paths(path, &untracked).await?;
    }

    let mut restored = tracked;
    restored.extend(untracked);
    restored.sort();
    restored.dedup();
    Ok(restored)
}

async fn cleanup_frontend_dependency_artifacts(
    state: &AppState,
    app: &AppHandle,
    operation_id: &str,
    repo: &ManagedRepo,
    path: &Path,
    did_sync_dependencies: bool,
) -> AppResult<()> {
    if repo.kind != RepoKind::Frontend || !did_sync_dependencies {
        return Ok(());
    }

    let restored = restore_frontend_lockfile_artifacts(path).await?;
    if restored.is_empty() {
        return Ok(());
    }

    log_operation(
        state,
        app,
        operation_id,
        "dependency_sync",
        "info",
        format!(
            "restored generated frontend lockfile changes after dependency sync: {}",
            restored.join(", ")
        ),
    );
    Ok(())
}

// Finish generated-lockfile cleanup before attempting checkpoint rollback,
// including when the dependency install or build failed.
async fn finish_dependency_sync_with_cleanup(
    dependency_result: AppResult<()>,
    cleanup: impl std::future::Future<Output = AppResult<()>>,
) -> AppResult<()> {
    match (dependency_result, cleanup.await) {
        (Ok(()), result) => result,
        (Err(error), Ok(())) => Err(error),
        (Err(error), Err(cleanup_error)) => Err(AppError::Dependency(format!(
            "{error}; additionally failed to clean up frontend dependency artifacts: {cleanup_error}"
        ))),
    }
}

async fn discover_repositories_for_installation(
    state: &AppState,
    installation: &Installation,
    prune_missing_custom_nodes: bool,
) -> AppResult<(
    Option<DiscoveredRepoState>,
    Option<DiscoveredRepoState>,
    Option<DiscoveredRepoState>,
    Vec<DiscoveredRepoState>,
)> {
    let root = PathBuf::from(&installation.comfy_root);
    let mut core_repo = None;
    let mut frontend_repo = None;
    let mut kitchen_repo = None;
    let mut custom_node_repos = Vec::new();
    let ignored_paths: HashSet<String> = state
        .db
        .list_ignored_repo_paths(&installation.id)?
        .into_iter()
        .collect();
    let root_string = root.to_string_lossy().to_string();

    if !ignored_paths.contains(&root_string) && has_git_marker(&root) && is_git_repo(&root).await {
        let status = inspect_repo(&root).await?;
        let repo = state.db.upsert_repo(
            &installation.id,
            RepoKind::Core,
            "ComfyUI",
            &root_string,
            status.origin_url.as_deref(),
            status.head_sha.as_deref(),
            status.branch.as_deref(),
            status.is_detached,
            repo_has_tracked_local_changes(&status),
        )?;
        core_repo = Some(DiscoveredRepoState { repo, status });
    }

    if let Some(frontend_settings) = installation.frontend_settings.as_ref() {
        let frontend_root = PathBuf::from(&frontend_settings.repo_root);
        let frontend_root_string = frontend_root.to_string_lossy().to_string();
        if !ignored_paths.contains(&frontend_root_string)
            && has_git_marker(&frontend_root)
            && is_git_repo(&frontend_root).await
        {
            let status = inspect_repo(&frontend_root).await?;
            let repo = state.db.upsert_repo(
                &installation.id,
                RepoKind::Frontend,
                "ComfyUI Frontend",
                &frontend_root_string,
                status.origin_url.as_deref(),
                status.head_sha.as_deref(),
                status.branch.as_deref(),
                status.is_detached,
                repo_has_tracked_local_changes(&status),
            )?;
            frontend_repo = Some(DiscoveredRepoState { repo, status });
        }
    }

    let kitchen_root = kitchen::default_kitchen_path(installation);
    let kitchen_root_string = kitchen_root.to_string_lossy().to_string();
    if !ignored_paths.contains(&kitchen_root_string)
        && has_git_marker(&kitchen_root)
        && is_git_repo(&kitchen_root).await
    {
        let status = inspect_repo(&kitchen_root).await?;
        let expected_remote =
            canonicalize_remote(kitchen::DEFAULT_KITCHEN_REPO_URL).ok_or_else(|| {
                AppError::InvalidInput("invalid built-in Comfy Kitchen repository URL".to_string())
            })?;
        if status.origin_url.as_deref() == Some(expected_remote.as_str()) {
            let repo = state.db.upsert_repo(
                &installation.id,
                RepoKind::Kitchen,
                "Comfy Kitchen",
                &kitchen_root_string,
                status.origin_url.as_deref(),
                status.head_sha.as_deref(),
                status.branch.as_deref(),
                status.is_detached,
                repo_has_tracked_local_changes(&status),
            )?;
            kitchen_repo = Some(DiscoveredRepoState { repo, status });
        }
    }

    let custom_nodes_dir = PathBuf::from(&installation.custom_nodes_dir);
    if custom_nodes_dir.exists() {
        let mut candidates = Vec::new();
        for entry in std::fs::read_dir(&custom_nodes_dir)? {
            let entry = entry?;
            let path = entry.path();
            let path_string = path.to_string_lossy().to_string();
            if ignored_paths.contains(&path_string) || !path.is_dir() || !has_git_marker(&path) {
                continue;
            }
            candidates.push(path);
        }

        let semaphore = Arc::new(Semaphore::new(RECONCILE_SCAN_CONCURRENCY));
        let mut tasks = JoinSet::new();
        for path in candidates {
            let semaphore = semaphore.clone();
            tasks.spawn(async move {
                let _permit = semaphore.acquire_owned().await.map_err(|error| {
                    AppError::Io(format!("reconcile scan semaphore closed: {error}"))
                })?;
                if !is_git_repo(&path).await {
                    return Ok::<Option<(PathBuf, RepoStatus)>, AppError>(None);
                }
                let status = inspect_repo(&path).await?;
                Ok(Some((path, status)))
            });
        }

        let mut inspected_repos = Vec::new();
        while let Some(result) = tasks.join_next().await {
            if let Some(discovered) = result
                .map_err(|error| AppError::Io(format!("reconcile scan task failed: {error}")))??
            {
                inspected_repos.push(discovered);
            }
        }
        inspected_repos.sort_by(|(left, _), (right, _)| left.cmp(right));

        for (path, status) in inspected_repos {
            let path_string = path.to_string_lossy().to_string();
            let display_name = path
                .file_name()
                .and_then(|v| v.to_str())
                .unwrap_or("custom-node")
                .to_string();
            let repo = state.db.upsert_repo(
                &installation.id,
                RepoKind::CustomNode,
                &display_name,
                &path_string,
                status.origin_url.as_deref(),
                status.head_sha.as_deref(),
                status.branch.as_deref(),
                status.is_detached,
                repo_has_tracked_local_changes(&status),
            )?;
            custom_node_repos.push(DiscoveredRepoState { repo, status });
        }
    }

    let mut discovered_paths: HashSet<String> = HashSet::new();
    if let Some(repo) = core_repo.as_ref() {
        discovered_paths.insert(repo.repo.local_path.clone());
    }
    if let Some(repo) = frontend_repo.as_ref() {
        discovered_paths.insert(repo.repo.local_path.clone());
    }
    if let Some(repo) = kitchen_repo.as_ref() {
        discovered_paths.insert(repo.repo.local_path.clone());
    }
    for repo in &custom_node_repos {
        discovered_paths.insert(repo.repo.local_path.clone());
    }

    if prune_missing_custom_nodes {
        for repo in state.db.list_repos_by_installation(&installation.id)? {
            if repo.kind == RepoKind::CustomNode
                && !discovered_paths.contains(&repo.local_path)
                && !Path::new(&repo.local_path).exists()
            {
                state.db.delete_repo(&repo.id)?;
            }
        }
    }

    Ok((core_repo, frontend_repo, kitchen_repo, custom_node_repos))
}

async fn discover_custom_node_repos_best_effort(
    state: &AppState,
    installation: &Installation,
) -> AppResult<Vec<ManagedRepo>> {
    let mut custom_node_repos = Vec::new();
    let ignored_paths: HashSet<String> = state
        .db
        .list_ignored_repo_paths(&installation.id)?
        .into_iter()
        .collect();
    let custom_nodes_dir = PathBuf::from(&installation.custom_nodes_dir);
    if !custom_nodes_dir.exists() {
        return Ok(custom_node_repos);
    }

    let entries = match std::fs::read_dir(&custom_nodes_dir) {
        Ok(entries) => entries,
        Err(err) => {
            eprintln!(
                "failed to scan custom_nodes directory {} during registry browsing: {}",
                custom_nodes_dir.to_string_lossy(),
                err
            );
            return Ok(custom_node_repos);
        }
    };

    for entry in entries {
        let entry = match entry {
            Ok(entry) => entry,
            Err(err) => {
                eprintln!(
                    "failed to read an entry under {} during registry browsing: {}",
                    custom_nodes_dir.to_string_lossy(),
                    err
                );
                continue;
            }
        };
        let path = entry.path();
        let path_string = path.to_string_lossy().to_string();
        if ignored_paths.contains(&path_string)
            || !path.is_dir()
            || !has_git_marker(&path)
            || !is_git_repo(&path).await
        {
            continue;
        }

        let display_name = path
            .file_name()
            .and_then(|value| value.to_str())
            .unwrap_or("custom-node")
            .to_string();

        let status = match inspect_repo(&path).await {
            Ok(status) => status,
            Err(err) => {
                eprintln!(
                    "skipping unreadable custom node repo {} during registry browsing: {}",
                    path.to_string_lossy(),
                    err
                );
                continue;
            }
        };

        let repo = state.db.upsert_repo(
            &installation.id,
            RepoKind::CustomNode,
            &display_name,
            &path_string,
            status.origin_url.as_deref(),
            status.head_sha.as_deref(),
            status.branch.as_deref(),
            status.is_detached,
            repo_has_tracked_local_changes(&status),
        )?;
        custom_node_repos.push(repo);
    }

    Ok(custom_node_repos)
}

fn dependency_manifest_files(repo: &ManagedRepo, repo_path: &Path) -> Vec<String> {
    dependency_manifest_candidates(&repo.kind)
        .iter()
        .filter_map(|relative| {
            let candidate = repo_path.join(relative);
            candidate
                .exists()
                .then(|| candidate.to_string_lossy().to_string())
        })
        .collect()
}

fn dependency_manifest_candidates(repo_kind: &RepoKind) -> &'static [&'static str] {
    match repo_kind {
        RepoKind::Core | RepoKind::CustomNode => &["requirements.txt", "pyproject.toml"],
        RepoKind::Kitchen => &["pyproject.toml", "setup.py", ".gitmodules"],
        RepoKind::Frontend => &[
            "package.json",
            "package-lock.json",
            "pnpm-lock.yaml",
            "yarn.lock",
        ],
    }
}

fn relevant_dependency_changes(repo: &ManagedRepo, changed_files: &[String]) -> Vec<String> {
    let manifest_candidates = dependency_manifest_candidates(&repo.kind);
    changed_files
        .iter()
        .filter_map(|path| {
            let normalized = path.replace('\\', "/");
            let trimmed = normalized.trim_start_matches("./");
            manifest_candidates
                .iter()
                .any(|candidate| trimmed.eq_ignore_ascii_case(candidate))
                .then(|| path.clone())
        })
        .collect()
}

fn build_repo_dependency_state(
    installation: &Installation,
    repo: &ManagedRepo,
    repo_path: &Path,
    changed_files: &[String],
) -> Option<RepoDependencyState> {
    let manifest_files = dependency_manifest_files(repo, repo_path);
    let relevant_changed_files = relevant_dependency_changes(repo, changed_files);
    match plan_dependency_sync(installation, repo, repo_path) {
        Ok(plan) => Some(RepoDependencyState {
            plan: Some(plan),
            error: None,
            manifest_files,
            relevant_changed_files,
        }),
        Err(error) => {
            if manifest_files.is_empty() && relevant_changed_files.is_empty() {
                None
            } else {
                Some(RepoDependencyState {
                    plan: None,
                    error: Some(error.to_string()),
                    manifest_files,
                    relevant_changed_files,
                })
            }
        }
    }
}

async fn enrich_managed_repo(
    state: &AppState,
    installation: &Installation,
    repo: &ManagedRepo,
    precomputed_status: Option<RepoStatus>,
) -> AppResult<ManagedRepo> {
    let mut repo = repo.clone();
    let path = PathBuf::from(&repo.local_path);
    repo.last_scanned_at = Some(crate::util::now_rfc3339());
    repo.live_warnings.clear();

    if !path.exists() {
        repo.current_head_sha = None;
        repo.current_branch = None;
        repo.is_detached = false;
        repo.is_dirty = false;
        repo.changed_files.clear();
        repo.dependency_state = None;
        repo.live_status = RepoLiveStatus::Missing;
        repo.live_warnings
            .push("Repository path no longer exists on disk.".to_string());
        state.db.update_repo_reconciliation_state(&mut repo)?;
        return Ok(repo);
    }

    let status = if let Some(status) = precomputed_status {
        status
    } else {
        if !has_git_marker(&path) || !is_git_repo(&path).await {
            repo.current_head_sha = None;
            repo.current_branch = None;
            repo.is_detached = false;
            repo.is_dirty = false;
            repo.changed_files.clear();
            repo.dependency_state = None;
            repo.live_status = RepoLiveStatus::NotGit;
            repo.live_warnings
                .push("Tracked path is no longer a git repository.".to_string());
            state.db.update_repo_reconciliation_state(&mut repo)?;
            return Ok(repo);
        }
        inspect_repo(&path).await?
    };

    let tracked_dirty = repo_has_tracked_local_changes(&status);

    repo.canonical_remote = status.origin_url.clone();
    repo.current_head_sha = status.head_sha.clone();
    repo.current_branch = status.branch.clone();
    repo.is_detached = status.is_detached;
    repo.is_dirty = tracked_dirty;
    repo.changed_files = status.changed_files.clone();
    repo.dependency_state =
        build_repo_dependency_state(installation, &repo, &path, &status.changed_files);

    let mut live_status = if tracked_dirty {
        RepoLiveStatus::Dirty
    } else {
        RepoLiveStatus::Clean
    };

    if tracked_dirty {
        repo.live_warnings
            .push("Worktree has local tracked changes outside ComfyUI Patcher.".to_string());
    }

    if let Some(expected_sha) = repo.tracked_target_resolved_sha.as_deref() {
        if status.head_sha.as_deref() != Some(expected_sha) {
            live_status = RepoLiveStatus::Drifted;
            repo.live_warnings.push(format!(
                "Tracked state no longer matches disk: expected HEAD {}, found {}.",
                expected_sha,
                status.head_sha.as_deref().unwrap_or("unknown")
            ));
        }
    }

    if let Some(tracked_state) = repo.tracked_state.as_ref() {
        if let Some(expected_remote) = canonicalize_remote(&tracked_state.base.canonical_repo_url) {
            if status.origin_url.as_deref() != Some(expected_remote.as_str()) {
                live_status = RepoLiveStatus::Drifted;
                repo.live_warnings.push(format!(
                    "Tracked remote {} no longer matches the repo remote on disk.",
                    expected_remote
                ));
            }
        }

        if let Some(materialized_branch) = tracked_state.materialized_branch.as_deref() {
            if status.branch.as_deref() != Some(materialized_branch) {
                live_status = RepoLiveStatus::Drifted;
                repo.live_warnings.push(format!(
                    "Overlay stack expects branch {}, but disk is on {}.",
                    materialized_branch,
                    status.branch.as_deref().unwrap_or("detached HEAD")
                ));
            }
        } else {
            match tracked_state.base.target_kind {
                TargetKind::Branch | TargetKind::DefaultBranch | TargetKind::NamedRef => {
                    if status.branch.as_deref() != Some(tracked_state.base.checkout_ref.as_str()) {
                        live_status = RepoLiveStatus::Drifted;
                        repo.live_warnings.push(format!(
                            "Tracked base expects branch {}, but disk is on {}.",
                            tracked_state.base.checkout_ref,
                            status.branch.as_deref().unwrap_or("detached HEAD")
                        ));
                    }
                }
                TargetKind::Tag | TargetKind::Commit => {
                    if !status.is_detached {
                        live_status = RepoLiveStatus::Drifted;
                        repo.live_warnings.push(
                            "Tracked base expects a detached checkout, but disk is on a branch."
                                .to_string(),
                        );
                    }
                }
                TargetKind::Pr => {}
            }
        }
    }

    if let Some(dependency_state) = repo.dependency_state.as_ref() {
        if !dependency_state.relevant_changed_files.is_empty() {
            live_status = RepoLiveStatus::Drifted;
            repo.live_warnings.push(format!(
                "Dependency manifests changed outside the app: {}.",
                dependency_state.relevant_changed_files.join(", ")
            ));
        }
    }

    repo.live_status = live_status;
    state.db.update_repo_reconciliation_state(&mut repo)?;
    Ok(repo)
}

async fn hydrate_installation_detail(
    state: &AppState,
    installation_id: &str,
    prune_missing_custom_nodes: bool,
) -> AppResult<InstallationDetail> {
    let installation = state
        .db
        .get_installation(installation_id)?
        .ok_or_else(|| AppError::NotFound("installation not found".to_string()))?;
    let (core_repo, frontend_repo, kitchen_repo, discovered_custom_nodes) =
        discover_repositories_for_installation(state, &installation, prune_missing_custom_nodes)
            .await?;
    let mut discovered_statuses = HashMap::new();
    if let Some(repo) = core_repo {
        discovered_statuses.insert(repo.repo.id.clone(), repo.status);
    }
    if let Some(repo) = frontend_repo {
        discovered_statuses.insert(repo.repo.id.clone(), repo.status);
    }
    if let Some(repo) = kitchen_repo {
        discovered_statuses.insert(repo.repo.id.clone(), repo.status);
    }
    for repo in discovered_custom_nodes {
        discovered_statuses.insert(repo.repo.id.clone(), repo.status);
    }
    let mut detail = state.db.get_installation_detail(installation_id)?;
    // Cached warnings belong to the fast detail-read path. A full hydration
    // rebuilds them from the freshly inspected repository state below.
    detail.warnings.clear();
    let kitchen_runtime = kitchen::probe_kitchen_runtime(&installation).await?;
    state
        .db
        .set_kitchen_runtime(installation_id, &kitchen_runtime)?;
    detail.kitchen_runtime = Some(kitchen_runtime.clone());

    if let Some(repo) = detail.core_repo.take() {
        let repo = enrich_managed_repo(
            state,
            &installation,
            &repo,
            discovered_statuses.get(&repo.id).cloned(),
        )
        .await?;
        for warning in &repo.live_warnings {
            detail
                .warnings
                .push(format!("{}: {}", repo.display_name, warning));
        }
        detail.core_repo = Some(repo);
    }

    if let Some(repo) = detail.frontend_repo.take() {
        let repo = enrich_managed_repo(
            state,
            &installation,
            &repo,
            discovered_statuses.get(&repo.id).cloned(),
        )
        .await?;
        for warning in &repo.live_warnings {
            detail
                .warnings
                .push(format!("{}: {}", repo.display_name, warning));
        }
        detail.frontend_repo = Some(repo);
    }

    if let Some(repo) = detail.kitchen_repo.take() {
        let mut repo = enrich_managed_repo(
            state,
            &installation,
            &repo,
            discovered_statuses.get(&repo.id).cloned(),
        )
        .await?;
        if repo.materialization_state.is_some() {
            let materialization = kitchen::evaluate_materialization(&repo, &kitchen_runtime);
            if let Some(warning) = kitchen::materialization_warning(&materialization) {
                repo.live_warnings.push(warning);
            }
            repo.materialization_state = Some(materialization);
            state.db.update_repo_reconciliation_state(&mut repo)?;
        }
        for warning in &repo.live_warnings {
            detail
                .warnings
                .push(format!("{}: {}", repo.display_name, warning));
        }
        detail.kitchen_repo = Some(repo);
    }

    let mut enriched_custom_nodes = Vec::with_capacity(detail.custom_node_repos.len());
    for repo in detail.custom_node_repos.drain(..) {
        let repo = enrich_managed_repo(
            state,
            &installation,
            &repo,
            discovered_statuses.get(&repo.id).cloned(),
        )
        .await?;
        for warning in &repo.live_warnings {
            detail
                .warnings
                .push(format!("{}: {}", repo.display_name, warning));
        }
        enriched_custom_nodes.push(repo);
    }
    detail.custom_node_repos = enriched_custom_nodes;
    Ok(detail)
}

async fn refresh_repo_state(state: &AppState, repo_id: &str) -> AppResult<()> {
    let repo = state
        .db
        .get_repo(repo_id)?
        .ok_or_else(|| AppError::NotFound("managed repo not found".to_string()))?;
    let installation = state
        .db
        .get_installation(&repo.installation_id)?
        .ok_or_else(|| AppError::NotFound("installation not found".to_string()))?;
    let status = inspect_repo(Path::new(&repo.local_path)).await?;
    enrich_managed_repo(state, &installation, &repo, Some(status)).await?;
    Ok(())
}

fn stack_preview_items(tracked_state: &TrackedRepoState) -> Vec<RepoStackPreviewItem> {
    let mut items = vec![RepoStackPreviewItem {
        kind: "base".to_string(),
        label: tracked_state.base.summary_label.clone(),
        enabled: true,
        status: None,
    }];
    items.extend(tracked_state.overlays.iter().map(|overlay| {
        RepoStackPreviewItem {
            kind: "overlay".to_string(),
            label: overlay.summary_label.clone(),
            enabled: overlay.enabled,
            status: overlay
                .last_apply_status
                .as_ref()
                .map(|status| serde_json::to_string(status).unwrap_or_default())
                .map(|value| value.trim_matches('"').to_string()),
        }
    }));
    items
}

fn preview_ref_name(prefix: &str, suffix: &str) -> String {
    let sanitized: String = suffix
        .chars()
        .map(|char| {
            if char.is_ascii_alphanumeric() || matches!(char, '-' | '_' | '.') {
                char
            } else {
                '-'
            }
        })
        .collect();
    format!("refs/patcher/previews/{prefix}-{sanitized}")
}

async fn ensure_preview_target_available(
    path: &Path,
    resolved: &ResolvedTarget,
) -> AppResult<String> {
    match resolved.target_kind {
        TargetKind::Pr => {
            let pr_number = resolved
                .pr_number
                .ok_or_else(|| AppError::Github("missing PR number".to_string()))?;
            let local_ref = preview_ref_name("pr", &pr_number.to_string());
            let refspec = format!("pull/{pr_number}/head:{local_ref}");
            force_fetch_refspec(path, "origin", &refspec).await?;
            Ok(local_ref)
        }
        TargetKind::Branch | TargetKind::DefaultBranch | TargetKind::NamedRef => {
            fetch_origin(path).await?;
            Ok(format!("origin/{}", resolved.checkout_ref))
        }
        TargetKind::Tag => {
            fetch_origin(path).await?;
            Ok(resolved.checkout_ref.clone())
        }
        TargetKind::Commit => {
            fetch_origin(path).await?;
            let resolved_sha = resolved
                .resolved_sha
                .clone()
                .unwrap_or_else(|| resolved.checkout_ref.clone());
            if rev_parse(path, &resolved_sha).await?.is_some() {
                return Ok(resolved_sha);
            }
            let local_ref = preview_ref_name("commit", &resolved_sha);
            let refspec = format!("{resolved_sha}:{local_ref}");
            fetch_refspec(path, "origin", &refspec).await?;
            Ok(local_ref)
        }
    }
}

#[cfg(windows)]
fn normalize_repo_relative_path(path: &str) -> String {
    path.replace('\\', "/")
        .trim_start_matches("./")
        .trim_matches('/')
        .to_ascii_lowercase()
        .to_string()
}

#[cfg(not(windows))]
fn normalize_repo_relative_path(path: &str) -> String {
    path.replace('\\', "/")
        .trim_start_matches("./")
        .trim_matches('/')
        .to_string()
}

fn file_change_writes_path(status: &str) -> bool {
    !matches!(status.chars().next(), Some('D'))
}

fn repo_relative_paths_collide(left: &str, right: &str) -> bool {
    let left = normalize_repo_relative_path(left);
    let right = normalize_repo_relative_path(right);
    if left.is_empty() || right.is_empty() {
        return false;
    }
    left == right
        || left.strip_prefix(&(right.clone() + "/")).is_some()
        || right.strip_prefix(&(left + "/")).is_some()
}

async fn incoming_write_paths_for_tracked_state(
    state: &AppState,
    installation: &Installation,
    repo: &ManagedRepo,
    tracked_state: &TrackedRepoState,
    current_head: &str,
) -> AppResult<HashSet<String>> {
    let path = Path::new(&repo.local_path);
    let base_resolved =
        resolve_existing_base_target(state, installation, repo, tracked_state).await?;
    let base_ref = ensure_preview_target_available(path, &base_resolved).await?;
    let mut write_paths = HashSet::new();

    for file_change in diff_name_status(path, current_head, &base_ref).await? {
        if file_change_writes_path(&file_change.status) {
            write_paths.insert(normalize_repo_relative_path(&file_change.path));
        }
    }

    validate_overlay_stack(tracked_state)?;
    for (index, overlay) in tracked_state
        .overlays
        .iter()
        .enumerate()
        .filter(|(_, overlay)| overlay.enabled)
    {
        let overlay_resolved = resolve_stored_overlay_target(overlay);

        if !matches!(overlay_resolved.target_kind, TargetKind::Pr) {
            return Err(AppError::Conflict(format!(
                "overlay '{}' no longer resolves to a pull request",
                overlay.source_input
            )));
        }

        ensure_remote_matches(repo.canonical_remote.as_deref(), &overlay_resolved)?;

        let overlay_ref = ensure_preview_target_available(path, &overlay_resolved).await?;
        // For a merged child PR, its old parent branch can be behind main.
        // Check integration against the selected stack base before asking for
        // the historical PR delta or treating untracked paths as collisions.
        if ref_is_ancestor_of(path, &overlay_ref, &base_ref).await? {
            continue;
        }
        refresh_stale_overlay_snapshot(state, path, overlay, &overlay_ref, &base_ref).await?;

        let declared_base_ref = match overlay_dependency_index(tracked_state, index)? {
            Some(parent_index) => {
                let parent = &tracked_state.overlays[parent_index];
                let parent_resolved = resolve_stored_overlay_target(parent);
                ensure_preview_target_available(path, &parent_resolved).await?
            }
            None => base_ref.clone(),
        };
        for file_change in diff_name_status(path, &declared_base_ref, &overlay_ref).await? {
            if file_change_writes_path(&file_change.status) {
                write_paths.insert(normalize_repo_relative_path(&file_change.path));
            }
        }
    }

    Ok(write_paths)
}

async fn preflight_abort_strategy_for_tracked_state(
    state: &AppState,
    installation: &Installation,
    repo: &ManagedRepo,
    tracked_state: &TrackedRepoState,
    status: &crate::git::RepoStatus,
) -> AppResult<()> {
    if !status.is_dirty {
        return Ok(());
    }

    if !status.tracked_changed_files.is_empty() {
        return Err(AppError::Conflict(format!(
            "repository has tracked local changes: {}",
            status.tracked_changed_files.join(", ")
        )));
    }

    if status.untracked_files.is_empty() {
        return Ok(());
    }

    let current_head = status
        .head_sha
        .as_deref()
        .ok_or_else(|| AppError::Git("repository has no HEAD".to_string()))?;
    let incoming_write_paths = incoming_write_paths_for_tracked_state(
        state,
        installation,
        repo,
        tracked_state,
        current_head,
    )
    .await?;

    let mut colliding_paths = status
        .untracked_files
        .iter()
        .filter(|untracked| {
            incoming_write_paths
                .iter()
                .any(|incoming| repo_relative_paths_collide(untracked, incoming))
        })
        .map(|path| normalize_repo_relative_path(path))
        .collect::<Vec<_>>();
    colliding_paths.sort();
    colliding_paths.dedup();

    if colliding_paths.is_empty() {
        return Ok(());
    }

    Err(AppError::Conflict(format!(
        "repository has untracked local paths that would be overwritten by the incoming update: {}",
        colliding_paths.join(", ")
    )))
}

#[derive(Debug, Clone)]
struct SequentialStackConflict {
    pr_number: u64,
    prior_prs: Vec<u64>,
    files: Vec<String>,
}

fn sequential_stack_conflict_message(conflict: &SequentialStackConflict) -> String {
    let prior = if conflict.prior_prs.is_empty() {
        "the tracked base".to_string()
    } else {
        format!(
            "earlier overlay{} {}",
            if conflict.prior_prs.len() == 1 {
                ""
            } else {
                "s"
            },
            conflict
                .prior_prs
                .iter()
                .map(|pr| format!("#{pr}"))
                .collect::<Vec<_>>()
                .join(", ")
        )
    };
    if conflict.files.is_empty() {
        format!(
            "PR #{} cannot be applied after {} because git reported a sequential stack merge conflict",
            conflict.pr_number, prior
        )
    } else {
        format!(
            "PR #{} cannot be applied after {} because the sequential stack merge conflicts in: {}",
            conflict.pr_number,
            prior,
            conflict.files.join(", ")
        )
    }
}


async fn refresh_stale_overlay_snapshot(
    state: &AppState,
    path: &Path,
    overlay: &TrackedPrOverlay,
    incoming_head: &str,
    current_stack_head: &str,
) -> AppResult<()> {
    // An integrated PR is redundant even if GitHub has retired its test-merge
    // ref and the old parent branch was deleted.
    if ref_is_ancestor_of(path, incoming_head, current_stack_head).await? {
        return Ok(());
    }
    if !overlay_snapshot_matches_head(path, overlay.pr_number, incoming_head).await? {
        // A stored branch name can become obsolete when a PR is retargeted.
        // Verify current GitHub metadata before reconstructing from a remote
        // branch: the wrong branch can include unrelated upstream changes.
        let fresh = state
            .github
            .resolve_target(&overlay.source_input, Some(&overlay.pr_base_repo_url), Some(path))
            .await
            .map_err(|error| AppError::Conflict(format!(
                "cannot verify the current declared base of PR #{} before recovering its stale snapshot: {error}",
                overlay.pr_number
            )))?;
        let actual_head = rev_parse(path, incoming_head).await?;
        if fresh.pr_number != Some(overlay.pr_number)
            || fresh.resolved_sha != actual_head
            || fresh.pr_base_ref.as_deref() != Some(overlay.pr_base_ref.as_str())
            || fresh
                .pr_base_repo_url
                .as_deref()
                .and_then(canonicalize_remote)
                != canonicalize_remote(&overlay.pr_base_repo_url)
        {
            return Err(AppError::Conflict(format!(
                "PR #{} head or declared base has changed during overlay recovery; refresh its metadata and revalidate stack dependencies",
                overlay.pr_number
            )));
        }
    }
    recover_overlay_snapshot_from_declared_base(
        path,
        "origin",
        overlay.pr_number,
        incoming_head,
        &overlay.pr_base_ref,
    )
    .await
}

async fn probe_sequential_stack_conflicts(
    state: &AppState,
    installation: &Installation,
    repo: &ManagedRepo,
    tracked_state: &TrackedRepoState,
    progress: &(dyn Fn(String) + Send + Sync),
) -> AppResult<Option<SequentialStackConflict>> {
    validate_overlay_stack(tracked_state)?;
    let path = Path::new(&repo.local_path);
    progress(format!(
        "resolving tracked target {}",
        tracked_state.base.source_input
    ));
    let base_resolved =
        resolve_existing_base_target(state, installation, repo, tracked_state).await?;
    progress(format!("fetching {}", base_resolved.summary_label));
    let mut accumulated_head = ensure_preview_target_available(path, &base_resolved).await?;
    let mut prior_prs = Vec::new();

    for overlay in tracked_state
        .overlays
        .iter()
        .filter(|overlay| overlay.enabled)
    {
        progress(format!("fetching and checking PR #{}", overlay.pr_number));
        let overlay_resolved = resolve_stored_overlay_target(overlay);
        let incoming_head = ensure_preview_target_available(path, &overlay_resolved).await?;
        refresh_stale_overlay_snapshot(state, path, overlay, &incoming_head, &accumulated_head)
            .await?;
        match preview_sequential_merge(path, &accumulated_head, &incoming_head).await? {
            SequentialMergePreview::Clean { synthetic_commit } => {
                accumulated_head = synthetic_commit;
                prior_prs.push(overlay.pr_number);
            }
            SequentialMergePreview::Conflicts { files } => {
                return Ok(Some(SequentialStackConflict {
                    pr_number: overlay.pr_number,
                    prior_prs,
                    files,
                }));
            }
        }
    }

    Ok(None)
}

async fn preview_tracked_state_application(
    state: &AppState,
    installation: &Installation,
    repo: &ManagedRepo,
    tracked_state: &TrackedRepoState,
    action: &str,
) -> AppResult<RepoActionPreview> {
    let live_repo = enrich_managed_repo(state, installation, repo, None).await?;
    let path = Path::new(&repo.local_path);
    let base_resolved =
        resolve_existing_base_target(state, installation, repo, tracked_state).await?;
    let enabled_overlays: Vec<&TrackedPrOverlay> = tracked_state
        .overlays
        .iter()
        .filter(|overlay| overlay.enabled)
        .collect();
    let has_enabled_overlays = !enabled_overlays.is_empty();
    let target_head_sha = if has_enabled_overlays {
        None
    } else {
        base_resolved.resolved_sha.clone()
    };
    let target_summary = if enabled_overlays.is_empty() {
        tracked_state.base.summary_label.clone()
    } else {
        format!(
            "{} + {} overlay{}",
            tracked_state.base.summary_label,
            enabled_overlays.len(),
            if enabled_overlays.len() == 1 { "" } else { "s" }
        )
    };
    let target_ref = tracked_state
        .materialized_branch
        .clone()
        .or_else(|| Some(base_resolved.checkout_ref.clone()));
    let mut warnings = live_repo.live_warnings.clone();
    if matches!(
        live_repo.live_status,
        RepoLiveStatus::Missing | RepoLiveStatus::NotGit
    ) {
        return Ok(RepoActionPreview {
            action: action.to_string(),
            repo_id: Some(repo.id.clone()),
            repo_display_name: repo.display_name.clone(),
            current_head_sha: None,
            target_head_sha,
            target_summary,
            target_ref,
            commits: Vec::new(),
            file_changes: Vec::new(),
            warnings,
            conflict_files: Vec::new(),
            stack_preview: stack_preview_items(tracked_state),
            dependency_state: None,
        });
    }

    let mut commits = Vec::new();
    let mut file_changes = Vec::new();
    if has_enabled_overlays {
        warnings.push(
            "Full commit/file preview is unavailable for overlay stacks because the final merged stack state is not synthesized during preview."
                .to_string(),
        );
    } else if let (Some(current_head), Some(_target_head)) = (
        live_repo.current_head_sha.as_deref(),
        target_head_sha.as_deref(),
    ) {
        match ensure_preview_target_available(path, &base_resolved).await {
            Ok(base_ref) => {
                match commits_between(path, current_head, &base_ref, 20).await {
                    Ok(next_commits) => commits = next_commits,
                    Err(error) => warnings.push(format!(
                        "Unable to inspect commits for this preview target: {}",
                        error
                    )),
                }
                match diff_name_status(path, current_head, &base_ref).await {
                    Ok(next_file_changes) => file_changes = next_file_changes,
                    Err(error) => warnings.push(format!(
                        "Unable to inspect changed files for this preview target: {}",
                        error
                    )),
                }
            }
            Err(error) => warnings.push(format!(
                "Unable to fetch the preview base into the local repo; commit and file previews are incomplete: {}",
                error
            )),
        }
    }

    if !has_enabled_overlays && live_repo.current_head_sha == target_head_sha {
        warnings.push("Current HEAD already matches this preview target.".to_string());
    }

    let mut conflict_files = Vec::new();
    if !enabled_overlays.is_empty() {
        match probe_sequential_stack_conflicts(state, installation, repo, tracked_state, &|_| {}).await {
            Ok(Some(conflict)) => {
                conflict_files.extend(conflict.files.clone());
                warnings.push(sequential_stack_conflict_message(&conflict));
            }
            Ok(None) => {
                if enabled_overlays.len() > 1 {
                    warnings.push(
                        "Sequential conflict probing synthesized the same overlay order used by materialization and found no merge conflicts."
                            .to_string(),
                    );
                }
            }
            Err(error) => warnings.push(format!(
                "Unable to complete exact sequential stack conflict probing: {}",
                error
            )),
        }
    }
    conflict_files.sort();
    conflict_files.dedup();

    Ok(RepoActionPreview {
        action: action.to_string(),
        repo_id: Some(repo.id.clone()),
        repo_display_name: repo.display_name.clone(),
        current_head_sha: live_repo.current_head_sha.clone(),
        target_head_sha,
        target_summary,
        target_ref,
        commits,
        file_changes,
        warnings,
        conflict_files,
        stack_preview: stack_preview_items(tracked_state),
        dependency_state: live_repo.dependency_state.clone(),
    })
}

async fn preview_resolved_install_target(
    state: &AppState,
    installation: &Installation,
    kind: RepoKind,
    input: &str,
) -> AppResult<RepoActionPreview> {
    let resolved = resolve_target_for_context(state, installation, &kind, None, input).await?;
    let stack_preview = if matches!(resolved.target_kind, TargetKind::Pr) {
        vec![
            RepoStackPreviewItem {
                kind: "base".to_string(),
                label: resolved
                    .pr_base_ref
                    .clone()
                    .map(|base| format!("branch {base}"))
                    .unwrap_or_else(|| "base branch".to_string()),
                enabled: true,
                status: None,
            },
            RepoStackPreviewItem {
                kind: "overlay".to_string(),
                label: resolved.summary_label.clone(),
                enabled: true,
                status: Some("pending".to_string()),
            },
        ]
    } else {
        vec![RepoStackPreviewItem {
            kind: "base".to_string(),
            label: resolved.summary_label.clone(),
            enabled: true,
            status: None,
        }]
    };
    Ok(RepoActionPreview {
        action: "Preview target".to_string(),
        repo_id: None,
        repo_display_name: match kind {
            RepoKind::Core => "ComfyUI".to_string(),
            RepoKind::Frontend => "ComfyUI Frontend".to_string(),
            RepoKind::Kitchen => "Comfy Kitchen".to_string(),
            RepoKind::CustomNode => resolved.suggested_local_dir_name.clone(),
        },
        current_head_sha: None,
        target_head_sha: resolved.resolved_sha.clone(),
        target_summary: resolved.summary_label.clone(),
        target_ref: Some(resolved.checkout_ref.clone()),
        commits: Vec::new(),
        file_changes: Vec::new(),
        warnings: vec![
            "No local checkout exists yet, so this preview only shows the resolved target."
                .to_string(),
        ],
        conflict_files: Vec::new(),
        stack_preview,
        dependency_state: None,
    })
}

fn parse_github_pr_url_same_repo(input: &str) -> Option<(String, u64)> {
    let parsed = url::Url::parse(input.trim()).ok()?;
    if !parsed.host_str()?.eq_ignore_ascii_case("github.com") {
        return None;
    }
    let segments: Vec<_> = parsed
        .path_segments()?
        .filter(|segment| !segment.is_empty())
        .collect();
    if segments.len() < 4 || segments[2] != "pull" {
        return None;
    }
    let owner = segments[0].to_ascii_lowercase();
    let repo = segments[1].trim_end_matches(".git").to_ascii_lowercase();
    let pr_number = segments[3].parse().ok()?;
    Some((format!("https://github.com/{owner}/{repo}"), pr_number))
}

async fn infer_overlay_base_ref(repo: &ManagedRepo) -> Option<String> {
    if let Some(base_ref) = repo.tracked_state.as_ref().and_then(|state| {
        if matches!(
            state.base.target_kind,
            TargetKind::Branch | TargetKind::NamedRef
        ) {
            Some(state.base.checkout_ref.clone())
        } else {
            None
        }
    }) {
        return Some(base_ref);
    }

    let path = Path::new(&repo.local_path);
    let status = inspect_repo(path).await.ok()?;
    if status.is_detached {
        return None;
    }
    let branch = status.branch?;
    if branch == STACK_BRANCH_NAME {
        return None;
    }
    let upstream = run_git_allow_fail(
        path,
        &[
            "rev-parse",
            "--abbrev-ref",
            "--symbolic-full-name",
            "@{upstream}",
        ],
    )
    .await
    .ok()
    .flatten()?;
    let (_, upstream_branch) = upstream.split_once('/')?;
    if upstream_branch.is_empty() {
        return None;
    }
    Some(upstream_branch.to_string())
}

const SAME_REPO_GIT_ATTEMPTS: usize = 3;

async fn fetch_origin_with_retry(path: &Path) -> AppResult<()> {
    let mut last_error = None;
    for attempt in 1..=SAME_REPO_GIT_ATTEMPTS {
        match fetch_origin(path).await {
            Ok(()) => return Ok(()),
            Err(error) => {
                last_error = Some(error);
                if attempt < SAME_REPO_GIT_ATTEMPTS {
                    tokio::time::sleep(std::time::Duration::from_millis(250 * attempt as u64))
                        .await;
                }
            }
        }
    }
    Err(last_error.expect("same-repo git retry loop must capture an error"))
}

async fn force_fetch_refspec_with_retry(path: &Path, remote: &str, refspec: &str) -> AppResult<()> {
    let mut last_error = None;
    for attempt in 1..=SAME_REPO_GIT_ATTEMPTS {
        match force_fetch_refspec(path, remote, refspec).await {
            Ok(()) => return Ok(()),
            Err(error) => {
                last_error = Some(error);
                if attempt < SAME_REPO_GIT_ATTEMPTS {
                    tokio::time::sleep(std::time::Duration::from_millis(250 * attempt as u64))
                        .await;
                }
            }
        }
    }
    Err(last_error.expect("same-repo git retry loop must capture an error"))
}

async fn try_resolve_same_repo_pr_without_github_api(
    repo: Option<&ManagedRepo>,
    input: &str,
) -> AppResult<Option<ResolvedTarget>> {
    let Some(repo) = repo else {
        return Ok(None);
    };
    let path = Path::new(&repo.local_path);
    let Some((pr_repo_url, pr_number)) = parse_github_pr_url_same_repo(input) else {
        return Ok(None);
    };
    let Some(current_remote) = inspect_repo(path)
        .await
        .ok()
        .and_then(|status| status.origin_url)
        .as_deref()
        .and_then(canonicalize_remote)
    else {
        return Ok(None);
    };
    let Some(pr_remote) = canonicalize_remote(&pr_repo_url) else {
        return Ok(None);
    };
    if current_remote != pr_remote {
        return Ok(None);
    }
    let Some(base_ref) = infer_overlay_base_ref(repo).await else {
        return Ok(None);
    };

    let overlay_ref = format!("patcher/pr-{pr_number}");
    let has_existing_stack = repo
        .tracked_state
        .as_ref()
        .is_some_and(|tracked| !tracked.overlays.is_empty());

    if has_existing_stack {
        // For a non-empty stack we must distinguish a PR based on the tracked
        // repo branch from one based on an earlier PR branch. The pull head and
        // test-merge refs provide the required commit topology without requiring
        // GitHub REST metadata. Refresh only the refs needed for that topology;
        // a broad origin fetch is best-effort branch-name enrichment and must not
        // make otherwise resolvable same-repo PRs depend on a second network path.
        let Some(tracked_state) = repo.tracked_state.as_ref() else {
            return Ok(None);
        };
        if tracked_state.overlays.is_empty() {
            return Ok(None);
        }

        let tracked_base_refspec = format!(
            "refs/heads/{0}:refs/remotes/origin/{0}",
            tracked_state.base.checkout_ref
        );
        let _ = force_fetch_refspec_with_retry(path, "origin", &tracked_base_refspec).await;

        let head_refspec = format!("pull/{pr_number}/head:{overlay_ref}");
        force_fetch_refspec_with_retry(path, "origin", &head_refspec)
            .await
            .map_err(|error| {
                AppError::Git(format!(
                    "same-repo PR #{pr_number} head fetch failed after retries: {error}"
                ))
            })?;
        let Some(head_sha) = rev_parse(path, &overlay_ref).await? else {
            return Ok(None);
        };

        let merge_ref = preview_ref_name("pr-merge", &pr_number.to_string());
        let merge_refspec = format!("pull/{pr_number}/merge:{merge_ref}");
        force_fetch_refspec_with_retry(path, "origin", &merge_refspec)
            .await
            .map_err(|error| {
                AppError::Git(format!(
                    "same-repo PR #{pr_number} merge-ref fetch failed after retries: {error}"
                ))
            })?;
        let Some(merge_base_sha) = rev_parse(path, &format!("{merge_ref}^1")).await? else {
            return Ok(None);
        };
        let Some(merge_head_sha) = rev_parse(path, &format!("{merge_ref}^2")).await? else {
            return Ok(None);
        };
        if merge_head_sha != head_sha {
            return Ok(None);
        }

        let tracked_base_remote_ref = format!("origin/{}", tracked_state.base.checkout_ref);
        let local_base_ref = if rev_parse(path, &tracked_base_remote_ref).await?.as_deref()
            == Some(merge_base_sha.as_str())
        {
            tracked_state.base.checkout_ref.clone()
        } else {
            // A stacked child can be identified directly from the immutable PR
            // head SHA already stored for an earlier overlay. This avoids needing
            // a complete origin branch refresh just to recover its branch name.
            let mut overlay_sha_candidates = tracked_state
                .overlays
                .iter()
                .filter(|overlay| overlay.resolved_sha.as_deref() == Some(merge_base_sha.as_str()))
                .filter_map(|overlay| {
                    let head_repo = overlay
                        .pr_head_repo_url
                        .as_deref()
                        .and_then(canonicalize_remote)?;
                    if head_repo != current_remote {
                        return None;
                    }
                    overlay.pr_head_ref.clone()
                })
                .collect::<Vec<_>>();
            overlay_sha_candidates.sort();
            overlay_sha_candidates.dedup();
            if overlay_sha_candidates.len() == 1 {
                overlay_sha_candidates[0].clone()
            } else {
                let _ = fetch_origin_with_retry(path).await;
                let candidates =
                    remote_branches_pointing_at(path, "origin", &merge_base_sha).await?;
                let known_overlay_candidates = tracked_state
                    .overlays
                    .iter()
                    .filter_map(|overlay| overlay.pr_head_ref.as_deref())
                    .filter(|head_ref| {
                        candidates
                            .iter()
                            .any(|candidate| candidate.as_str() == *head_ref)
                    })
                    .collect::<Vec<_>>();
                if known_overlay_candidates.len() == 1 {
                    known_overlay_candidates[0].to_string()
                } else if candidates.len() == 1 {
                    candidates[0].clone()
                } else {
                    return Ok(None);
                }
            }
        };

        // Branch-name enrichment is useful for making this PR a dependency
        // provider for a later child, but it is not required to add an
        // independent/base-targeting PR. Keep it best-effort and fail closed
        // later if a child actually needs unavailable identity metadata.
        let _ = fetch_origin_with_retry(path).await;
        let head_candidates = remote_branches_pointing_at(path, "origin", &head_sha).await?;
        let local_head_ref = (head_candidates.len() == 1).then(|| head_candidates[0].clone());
        return Ok(Some(ResolvedTarget {
            source_input: input.trim().to_string(),
            target_kind: TargetKind::Pr,
            canonical_repo_url: current_remote.clone(),
            fetch_url: format!("{current_remote}.git"),
            checkout_ref: overlay_ref,
            resolved_sha: Some(head_sha.clone()),
            pr_number: Some(pr_number),
            pr_base_repo_url: Some(current_remote.clone()),
            pr_base_ref: Some(local_base_ref),
            pr_head_repo_url: local_head_ref.as_ref().map(|_| current_remote.clone()),
            pr_head_ref: local_head_ref,
            summary_label: format!(
                "PR #{pr_number} @ {}",
                head_sha.chars().take(7).collect::<String>()
            ),
            suggested_local_dir_name: String::new(),
        }));
    }

    let resolved_sha = rev_parse(path, &overlay_ref).await.ok().flatten();
    let summary_label = resolved_sha
        .as_deref()
        .map(|sha| {
            format!(
                "PR #{pr_number} @ {}",
                sha.chars().take(7).collect::<String>()
            )
        })
        .unwrap_or_else(|| format!("PR #{pr_number}"));

    Ok(Some(ResolvedTarget {
        source_input: input.trim().to_string(),
        target_kind: TargetKind::Pr,
        canonical_repo_url: current_remote.clone(),
        fetch_url: format!("{current_remote}.git"),
        checkout_ref: overlay_ref,
        resolved_sha,
        pr_number: Some(pr_number),
        pr_base_repo_url: Some(current_remote),
        pr_base_ref: Some(base_ref),
        pr_head_repo_url: None,
        pr_head_ref: None,
        summary_label,
        suggested_local_dir_name: String::new(),
    }))
}

fn default_remote_for_repo_kind(kind: &RepoKind) -> Option<&'static str> {
    match kind {
        RepoKind::Kitchen => Some(kitchen::DEFAULT_KITCHEN_REPO_URL),
        _ => None,
    }
}

async fn resolve_target_for_context(
    state: &AppState,
    installation: &Installation,
    kind: &RepoKind,
    repo_id: Option<&str>,
    input: &str,
) -> AppResult<ResolvedTarget> {
    let repo = match repo_id {
        Some(id) => state.db.get_repo(id)?,
        None => match kind {
            RepoKind::Core => {
                state
                    .db
                    .get_installation_detail(&installation.id)?
                    .core_repo
            }
            RepoKind::Frontend => {
                state
                    .db
                    .get_installation_detail(&installation.id)?
                    .frontend_repo
            }
            RepoKind::Kitchen => {
                state
                    .db
                    .get_installation_detail(&installation.id)?
                    .kitchen_repo
            }
            RepoKind::CustomNode => None,
        },
    };
    let local_resolution = try_resolve_same_repo_pr_without_github_api(repo.as_ref(), input).await;
    if let Ok(Some(resolved)) = local_resolution.as_ref() {
        return Ok(resolved.clone());
    }

    let current_remote = repo
        .as_ref()
        .and_then(|r| r.canonical_remote.as_deref())
        .or_else(|| {
            if repo.is_none() {
                default_remote_for_repo_kind(kind)
            } else {
                None
            }
        });
    let current_repo_path = repo.as_ref().map(|r| Path::new(&r.local_path));
    match state
        .github
        .resolve_target(input, current_remote, current_repo_path)
        .await
    {
        Ok(resolved) => Ok(resolved),
        Err(api_error) => match local_resolution {
            Err(local_error) => Err(AppError::Github(format!(
                "same-repo git resolution failed ({local_error}); GitHub API fallback also failed ({api_error})"
            ))),
            _ => Err(api_error),
        },
    }
}

fn ensure_remote_matches(current: Option<&str>, target: &ResolvedTarget) -> AppResult<()> {
    let current = current.ok_or_else(|| {
        AppError::Conflict(
            "managed repository has no canonical remote; cannot validate resolved target repo"
                .to_string(),
        )
    })?;
    let current = canonicalize_remote(current).ok_or_else(|| {
        AppError::Conflict(format!(
            "managed repository remote '{}' could not be canonicalized for validation",
            current
        ))
    })?;
    let target_remote = canonicalize_remote(&target.canonical_repo_url).ok_or_else(|| {
        AppError::Conflict(format!(
            "resolved target repo '{}' could not be canonicalized for validation",
            target.canonical_repo_url
        ))
    })?;
    if current != target_remote {
        return Err(AppError::Conflict(format!(
            "resolved target repo {} does not match managed repo remote {}",
            target_remote, current
        )));
    }
    Ok(())
}

fn canonical_target_remote(resolved: &ResolvedTarget) -> AppResult<String> {
    canonicalize_remote(&resolved.canonical_repo_url).ok_or_else(|| {
        AppError::Conflict(format!(
            "resolved target repo '{}' could not be canonicalized",
            resolved.canonical_repo_url
        ))
    })
}

fn make_tracked_base_target(resolved: &ResolvedTarget) -> AppResult<TrackedBaseTarget> {
    if matches!(resolved.target_kind, TargetKind::Pr) {
        return Err(AppError::Conflict(
            "pull requests cannot be stored as a repo base target".to_string(),
        ));
    }
    Ok(TrackedBaseTarget {
        source_input: resolved.source_input.clone(),
        target_kind: resolved.target_kind.clone(),
        canonical_repo_url: canonical_target_remote(resolved)?,
        checkout_ref: resolved.checkout_ref.clone(),
        resolved_sha: resolved.resolved_sha.clone(),
        summary_label: resolved.summary_label.clone(),
    })
}

fn make_overlay_id(pr_number: u64) -> String {
    format!("pr-{pr_number}")
}

fn resolve_stored_overlay_target(overlay: &TrackedPrOverlay) -> ResolvedTarget {
    let canonical_repo_url = canonicalize_remote(&overlay.pr_base_repo_url)
        .or_else(|| canonicalize_remote(&overlay.canonical_repo_url))
        .unwrap_or_else(|| overlay.pr_base_repo_url.clone());
    ResolvedTarget {
        source_input: overlay.source_input.clone(),
        target_kind: TargetKind::Pr,
        canonical_repo_url: canonical_repo_url.clone(),
        fetch_url: format!("{canonical_repo_url}.git"),
        checkout_ref: format!("patcher/pr-{}", overlay.pr_number),
        resolved_sha: overlay.resolved_sha.clone(),
        pr_number: Some(overlay.pr_number),
        pr_base_repo_url: Some(overlay.pr_base_repo_url.clone()),
        pr_base_ref: Some(overlay.pr_base_ref.clone()),
        pr_head_repo_url: overlay.pr_head_repo_url.clone(),
        pr_head_ref: overlay.pr_head_ref.clone(),
        summary_label: overlay.summary_label.clone(),
        suggested_local_dir_name: String::new(),
    }
}

fn make_tracked_overlay(resolved: &ResolvedTarget, position: usize) -> AppResult<TrackedPrOverlay> {
    let pr_number = resolved
        .pr_number
        .ok_or_else(|| AppError::Github("missing PR number".to_string()))?;
    let pr_base_repo_url = resolved
        .pr_base_repo_url
        .as_deref()
        .and_then(canonicalize_remote)
        .ok_or_else(|| AppError::Github("missing PR base repository".to_string()))?;
    let pr_base_ref = resolved
        .pr_base_ref
        .clone()
        .ok_or_else(|| AppError::Github("missing PR base ref".to_string()))?;
    Ok(TrackedPrOverlay {
        id: make_overlay_id(pr_number),
        source_input: resolved.source_input.clone(),
        canonical_repo_url: canonical_target_remote(resolved)?,
        pr_number,
        pr_base_repo_url,
        pr_base_ref,
        pr_head_repo_url: resolved
            .pr_head_repo_url
            .as_deref()
            .and_then(canonicalize_remote),
        pr_head_ref: resolved.pr_head_ref.clone(),
        resolved_sha: resolved.resolved_sha.clone(),
        summary_label: resolved.summary_label.clone(),
        position,
        enabled: true,
        last_apply_status: None,
        last_error: None,
    })
}

fn normalize_overlay_positions(tracked_state: &mut TrackedRepoState) {
    for (index, overlay) in tracked_state.overlays.iter_mut().enumerate() {
        overlay.position = index;
    }
}

fn branch_like_target_kind(kind: &TargetKind) -> bool {
    matches!(
        kind,
        TargetKind::Branch | TargetKind::DefaultBranch | TargetKind::NamedRef
    )
}

async fn load_repo_tracked_state(
    state: &AppState,
    installation: &Installation,
    repo: &ManagedRepo,
) -> AppResult<Option<TrackedRepoState>> {
    if let Some(tracked_state) = repo.tracked_state.clone() {
        return Ok(Some(tracked_state));
    }

    let Some(raw_input) = repo.tracked_target_input.as_deref().map(str::trim) else {
        return Ok(None);
    };
    if raw_input.is_empty() {
        return Ok(None);
    }

    let Some(target_kind) = repo.tracked_target_kind.as_ref() else {
        return Err(AppError::InvalidInput(
            "repo has tracked input but no tracked target kind".to_string(),
        ));
    };

    if !matches!(target_kind, TargetKind::Pr) {
        let canonical_repo_url = repo
            .canonical_remote
            .as_deref()
            .and_then(canonicalize_remote)
            .ok_or_else(|| {
                AppError::Conflict(
                    "tracked base target cannot be reconstructed because the repo remote is missing"
                        .to_string(),
                )
            })?;
        return Ok(Some(TrackedRepoState {
            version: STACK_TRACKING_VERSION,
            base: TrackedBaseTarget {
                source_input: raw_input.to_string(),
                target_kind: target_kind.clone(),
                canonical_repo_url,
                checkout_ref: raw_input.to_string(),
                resolved_sha: repo.tracked_target_resolved_sha.clone(),
                summary_label: raw_input.to_string(),
            },
            overlays: Vec::new(),
            materialized_branch: None,
        }));
    }

    let resolved =
        resolve_target_for_context(state, installation, &repo.kind, Some(&repo.id), raw_input)
            .await?;
    ensure_remote_matches(repo.canonical_remote.as_deref(), &resolved)?;
    let base_ref = resolved
        .pr_base_ref
        .clone()
        .ok_or_else(|| AppError::Github("tracked PR is missing a base ref".to_string()))?;
    let canonical_repo_url = resolved
        .pr_base_repo_url
        .as_deref()
        .and_then(canonicalize_remote)
        .or_else(|| canonicalize_remote(&resolved.canonical_repo_url))
        .ok_or_else(|| {
            AppError::Github("tracked PR base repo could not be canonicalized".to_string())
        })?;
    Ok(Some(TrackedRepoState {
        version: STACK_TRACKING_VERSION,
        base: TrackedBaseTarget {
            source_input: base_ref.clone(),
            target_kind: TargetKind::Branch,
            canonical_repo_url,
            checkout_ref: base_ref.clone(),
            resolved_sha: None,
            summary_label: format!("branch {base_ref}"),
        },
        overlays: vec![make_tracked_overlay(&resolved, 0)?],
        materialized_branch: Some(STACK_BRANCH_NAME.to_string()),
    }))
}

async fn resolve_existing_base_target(
    state: &AppState,
    installation: &Installation,
    repo: &ManagedRepo,
    tracked_state: &TrackedRepoState,
) -> AppResult<ResolvedTarget> {
    let resolved = resolve_target_for_context(
        state,
        installation,
        &repo.kind,
        Some(&repo.id),
        &tracked_state.base.source_input,
    )
    .await?;
    if matches!(resolved.target_kind, TargetKind::Pr) {
        return Err(AppError::Conflict(
            "tracked repo base resolved to a pull request; base targets must be branch-like, tag, or commit targets"
                .to_string(),
        ));
    }
    ensure_remote_matches(repo.canonical_remote.as_deref(), &resolved)?;
    Ok(resolved)
}

fn restore_checkpoint_error(primary: AppError, restore_error: AppError) -> AppError {
    AppError::Git(format!(
        "{}; additionally failed to restore the previous checkout: {}",
        primary, restore_error
    ))
}

async fn restore_checkpoint_state(
    state: &AppState,
    path: &Path,
    repo_id: &str,
    checkpoint: &RepoCheckpoint,
    restore_stash: bool,
) -> AppResult<()> {
    let mut restore_errors = Vec::new();

    if checkpoint.old_is_detached {
        if let Err(err) = switch_detached(path, &checkpoint.old_head_sha).await {
            restore_errors.push(format!("failed to restore detached HEAD: {err}"));
        }
    } else if let Some(branch) = checkpoint.old_branch.as_deref() {
        if let Err(err) = switch_branch(path, branch, Some(&checkpoint.old_head_sha)).await {
            restore_errors.push(format!("failed to restore branch '{}': {err}", branch));
        }
    } else {
        if let Err(err) = switch_detached(path, &checkpoint.old_head_sha).await {
            restore_errors.push(format!("failed to restore detached HEAD: {err}"));
        }
    }
    if let Err(err) = reset_hard(path, &checkpoint.old_head_sha).await {
        restore_errors.push(format!(
            "failed to reset HEAD {}: {err}",
            checkpoint.old_head_sha
        ));
    }

    if restore_stash && checkpoint.stash_created {
        let Some(stash_ref) = checkpoint.stash_ref.as_deref() else {
            restore_errors.push(
                "checkpoint indicates a stash was created but no stash reference was stored"
                    .to_string(),
            );
            if checkpoint.has_tracked_target_snapshot {
                state.db.restore_repo_tracked_target(
                    repo_id,
                    checkpoint.old_tracked_target_kind.as_ref(),
                    checkpoint.old_tracked_target_input.as_deref(),
                    checkpoint.old_tracked_target_resolved_sha.as_deref(),
                )?;
            }
            return Err(AppError::Git(restore_errors.join("; ")));
        };
        if let Err(err) = apply_stash(path, stash_ref).await {
            restore_errors.push(format!("failed to restore stash: {err}"));
        }
    }

    if checkpoint.has_tracked_target_snapshot {
        if let Err(err) = state.db.restore_repo_tracked_target(
            repo_id,
            checkpoint.old_tracked_target_kind.as_ref(),
            checkpoint.old_tracked_target_input.as_deref(),
            checkpoint.old_tracked_target_resolved_sha.as_deref(),
        ) {
            restore_errors.push(format!("failed to restore tracked target metadata: {err}"));
        }
    }

    if let Err(err) = state
        .db
        .set_repo_materialization_state(repo_id, checkpoint.materialization_state.as_ref())
    {
        restore_errors.push(format!(
            "failed to restore project materialization metadata: {err}"
        ));
    }

    if restore_errors.is_empty() {
        Ok(())
    } else {
        Err(AppError::Git(restore_errors.join("; ")))
    }
}

fn update_overlay_from_resolved(
    overlay: &mut TrackedPrOverlay,
    resolved: &ResolvedTarget,
    position: usize,
    status: OverlayApplyStatus,
    last_error: Option<String>,
) -> AppResult<()> {
    let pr_number = resolved
        .pr_number
        .ok_or_else(|| AppError::Github("missing PR number".to_string()))?;
    let pr_base_repo_url = resolved
        .pr_base_repo_url
        .as_deref()
        .and_then(canonicalize_remote)
        .ok_or_else(|| AppError::Github("missing PR base repository".to_string()))?;
    let pr_base_ref = resolved
        .pr_base_ref
        .clone()
        .ok_or_else(|| AppError::Github("missing PR base ref".to_string()))?;
    overlay.id = make_overlay_id(pr_number);
    overlay.source_input = resolved.source_input.clone();
    overlay.canonical_repo_url = canonical_target_remote(resolved)?;
    overlay.pr_number = pr_number;
    overlay.pr_base_repo_url = pr_base_repo_url;
    overlay.pr_base_ref = pr_base_ref;
    overlay.pr_head_repo_url = resolved
        .pr_head_repo_url
        .as_deref()
        .and_then(canonicalize_remote);
    overlay.pr_head_ref = resolved.pr_head_ref.clone();
    overlay.resolved_sha = resolved.resolved_sha.clone();
    overlay.summary_label = resolved.summary_label.clone();
    overlay.position = position;
    overlay.last_apply_status = Some(status);
    overlay.last_error = last_error;
    Ok(())
}

async fn hydrate_overlay_dependency_metadata(
    state: &AppState,
    repo: &ManagedRepo,
    tracked_state: &mut TrackedRepoState,
    enabled_only: bool,
) -> AppResult<()> {
    let path = Path::new(&repo.local_path);
    let canonical_remote = repo
        .canonical_remote
        .as_deref()
        .and_then(canonicalize_remote);
    let _ = fetch_origin_with_retry(path).await;

    for (position, overlay) in tracked_state.overlays.iter_mut().enumerate() {
        if (enabled_only && !overlay.enabled)
            || (overlay.pr_head_ref.is_some() && overlay.pr_head_repo_url.is_some())
        {
            continue;
        }

        let overlay_ref = format!("patcher/pr-{}", overlay.pr_number);
        let refspec = format!("pull/{}/head:{overlay_ref}", overlay.pr_number);
        let mut local_error = None;
        match force_fetch_refspec_with_retry(path, "origin", &refspec).await {
            Ok(()) => {
                if let Some(head_sha) = rev_parse(path, &overlay_ref).await? {
                    let candidates = remote_branches_pointing_at(path, "origin", &head_sha).await?;
                    if candidates.len() == 1 {
                        if let Some(head_repo_url) = canonical_remote.clone() {
                            overlay.pr_head_ref = Some(candidates[0].clone());
                            overlay.pr_head_repo_url = Some(head_repo_url);
                            overlay.resolved_sha = Some(head_sha.clone());
                            overlay.summary_label = format!(
                                "PR #{} @ {}",
                                overlay.pr_number,
                                head_sha.chars().take(7).collect::<String>()
                            );
                            continue;
                        }
                    }
                }
            }
            Err(error) => local_error = Some(error),
        }

        let previous_status = overlay
            .last_apply_status
            .clone()
            .unwrap_or(if overlay.enabled {
                OverlayApplyStatus::Pending
            } else {
                OverlayApplyStatus::Disabled
            });
        let previous_error = overlay.last_error.clone();
        let resolved = match state
            .github
            .resolve_target(
                &overlay.source_input,
                repo.canonical_remote.as_deref(),
                Some(path),
            )
            .await
        {
            Ok(resolved) => resolved,
            Err(api_error) => {
                if let Some(local_error) = local_error {
                    return Err(AppError::Github(format!(
                        "could not hydrate stored PR #{} via local git ({local_error}) or GitHub API ({api_error})",
                        overlay.pr_number
                    )));
                }
                return Err(api_error);
            }
        };
        if !matches!(resolved.target_kind, TargetKind::Pr) {
            return Err(AppError::Conflict(format!(
                "stored overlay '{}' no longer resolves to a pull request",
                overlay.source_input
            )));
        }
        ensure_remote_matches(repo.canonical_remote.as_deref(), &resolved)?;
        update_overlay_from_resolved(
            overlay,
            &resolved,
            position,
            previous_status,
            previous_error,
        )?;
    }
    Ok(())
}

async fn materialize_tracked_state(
    state: &AppState,
    app: &AppHandle,
    operation_id: &str,
    installation: &Installation,
    repo: &ManagedRepo,
    tracked_state: &TrackedRepoState,
) -> Result<TrackedRepoState, (TrackedRepoState, AppError)> {
    let path = Path::new(&repo.local_path);
    let mut next_state = tracked_state.clone();
    next_state.version = STACK_TRACKING_VERSION;
    normalize_overlay_positions(&mut next_state);
    for overlay in &mut next_state.overlays {
        overlay.last_error = None;
        overlay.last_apply_status = Some(if overlay.enabled {
            OverlayApplyStatus::Pending
        } else {
            OverlayApplyStatus::Disabled
        });
    }

    let base_resolved =
        match resolve_existing_base_target(state, installation, repo, &next_state).await {
            Ok(resolved) => resolved,
            Err(err) => return Err((next_state, err)),
        };
    next_state.base = match make_tracked_base_target(&base_resolved) {
        Ok(base) => base,
        Err(err) => return Err((next_state, err)),
    };

    if next_state.overlays.is_empty() {
        next_state.materialized_branch = None;
        if let Err(err) =
            apply_resolved_target(state, app, operation_id, repo, &base_resolved).await
        {
            return Err((next_state, err));
        }
        return Ok(next_state);
    }

    if !branch_like_target_kind(&base_resolved.target_kind) {
        return Err((
            next_state,
            AppError::Conflict("PR overlay stacks require a branch-like base target".to_string()),
        ));
    }
    if let Err(err) = validate_overlay_stack(&next_state) {
        return Err((next_state, err));
    }

    log_operation(
        state,
        app,
        operation_id,
        "fetch",
        "info",
        format!("materializing stack from {}", next_state.base.summary_label),
    );
    if let Err(err) = fetch_origin(path).await {
        return Err((next_state, err));
    }
    let remote_ref = format!("origin/{}", base_resolved.checkout_ref);
    log_operation(
        state,
        app,
        operation_id,
        "checkout",
        "info",
        format!("resetting {} from {}", STACK_BRANCH_NAME, remote_ref),
    );
    if let Err(err) = switch_branch(path, STACK_BRANCH_NAME, Some(&remote_ref)).await {
        return Err((next_state, err));
    }
    if let Err(err) = reset_hard(path, &remote_ref).await {
        return Err((next_state, err));
    }
    next_state.materialized_branch = Some(STACK_BRANCH_NAME.to_string());

    for (position, overlay) in next_state.overlays.iter_mut().enumerate() {
        overlay.position = position;
        if !overlay.enabled {
            overlay.last_apply_status = Some(OverlayApplyStatus::Disabled);
            overlay.last_error = None;
            continue;
        }

        let overlay_resolved = resolve_stored_overlay_target(overlay);

        if !matches!(overlay_resolved.target_kind, TargetKind::Pr) {
            let err = AppError::Conflict(format!(
                "overlay '{}' no longer resolves to a pull request",
                overlay.source_input
            ));
            overlay.last_apply_status = Some(OverlayApplyStatus::Error);
            overlay.last_error = Some(err.to_string());
            return Err((next_state, err));
        }

        if let Err(err) = ensure_remote_matches(repo.canonical_remote.as_deref(), &overlay_resolved)
        {
            overlay.last_apply_status = Some(OverlayApplyStatus::Error);
            overlay.last_error = Some(err.to_string());
            return Err((next_state, err));
        }

        if let Err(err) = update_overlay_from_resolved(
            overlay,
            &overlay_resolved,
            position,
            OverlayApplyStatus::Pending,
            None,
        ) {
            overlay.last_apply_status = Some(OverlayApplyStatus::Error);
            overlay.last_error = Some(err.to_string());
            return Err((next_state, err));
        }

        let pr_number = overlay.pr_number;
        let overlay_ref = format!("patcher/pr-{pr_number}");
        let refspec = format!("pull/{pr_number}/head:{overlay_ref}");
        log_operation(
            state,
            app,
            operation_id,
            "fetch",
            "info",
            format!("fetching PR #{pr_number}"),
        );
        if let Err(err) = force_fetch_refspec(path, "origin", &refspec).await {
            overlay.last_apply_status = Some(OverlayApplyStatus::Error);
            overlay.last_error = Some(err.to_string());
            return Err((next_state, err));
        }
        if let Err(err) = refresh_stale_overlay_snapshot(state, path, overlay, &overlay_ref, "HEAD").await {
            overlay.last_apply_status = Some(OverlayApplyStatus::Conflict);
            overlay.last_error = Some(err.to_string());
            return Err((next_state, err));
        }
        let current_head_sha = match rev_parse(path, &overlay_ref).await {
            Ok(Some(sha)) => sha,
            Ok(None) => {
                let err = AppError::Conflict(format!("PR #{pr_number} head disappeared after fetch"));
                overlay.last_apply_status = Some(OverlayApplyStatus::Error);
                overlay.last_error = Some(err.to_string());
                return Err((next_state, err));
            }
            Err(err) => return Err((next_state, err)),
        };
        overlay.resolved_sha = Some(current_head_sha.clone());
        overlay.summary_label = format!("PR #{pr_number} @ {}", &current_head_sha[..7]);
        log_operation(
            state,
            app,
            operation_id,
            "checkout",
            "info",
            format!("merging PR #{pr_number} into {}", STACK_BRANCH_NAME),
        );
        if let Err(err) = merge_no_ff(
            path,
            &overlay_ref,
            &format!("patcher stack: merge PR #{pr_number}"),
        )
        .await
        {
            let conflict_files = unmerged_paths(path).await.unwrap_or_default();
            let primary_error = if conflict_files.is_empty() {
                err
            } else {
                AppError::Conflict(format!(
                    "PR #{pr_number} produced merge conflicts during stack materialization in: {}",
                    conflict_files.join(", ")
                ))
            };
            let merge_in_progress = match run_git_allow_fail(
                path,
                &["rev-parse", "-q", "--verify", "MERGE_HEAD"],
            )
            .await
            {
                Ok(result) => result.is_some(),
                Err(probe_err) => {
                    let merge_error = restore_checkpoint_error(primary_error, probe_err);
                    overlay.last_apply_status = Some(OverlayApplyStatus::Conflict);
                    overlay.last_error = Some(merge_error.to_string());
                    return Err((next_state, merge_error));
                }
            };
            let merge_error = if merge_in_progress {
                match merge_abort(path).await {
                    Ok(()) => primary_error,
                    Err(abort_err) => restore_checkpoint_error(primary_error, abort_err),
                }
            } else {
                primary_error
            };
            overlay.last_apply_status = Some(OverlayApplyStatus::Conflict);
            overlay.last_error = Some(merge_error.to_string());
            return Err((next_state, merge_error));
        }
        overlay.last_apply_status = Some(OverlayApplyStatus::Applied);
        overlay.last_error = None;
    }

    log_operation(
        state,
        app,
        operation_id,
        "submodules",
        "info",
        "updating submodules",
    );
    let _ = submodule_update(path).await;
    Ok(next_state)
}

async fn apply_repo_tracking_state(
    state: &AppState,
    app: &AppHandle,
    operation_id: &str,
    installation: &Installation,
    repo: &ManagedRepo,
    tracked_state: &TrackedRepoState,
    dirty_repo_strategy: &DirtyRepoStrategy,
    sync_dependencies: bool,
    write_tracked_target: bool,
) -> AppResult<RepoCheckpoint> {
    apply_repo_tracking_state_with_override_mode(
        state,
        app,
        operation_id,
        installation,
        repo,
        tracked_state,
        dirty_repo_strategy,
        sync_dependencies,
        write_tracked_target,
        ManagedPythonOverrideMode::Immediate,
    )
    .await
}

async fn apply_repo_tracking_state_with_override_mode(
    state: &AppState,
    app: &AppHandle,
    operation_id: &str,
    installation: &Installation,
    repo: &ManagedRepo,
    tracked_state: &TrackedRepoState,
    dirty_repo_strategy: &DirtyRepoStrategy,
    sync_dependencies: bool,
    write_tracked_target: bool,
    override_mode: ManagedPythonOverrideMode,
) -> AppResult<RepoCheckpoint> {
    validate_overlay_stack(tracked_state)?;
    let log_preflight =
        |message: String| log_operation(state, app, operation_id, "preflight", "info", message);
    if let Some(conflict) = probe_sequential_stack_conflicts(
        state,
        installation,
        repo,
        tracked_state,
        &log_preflight,
    )
    .await?
    {
        return Err(AppError::Conflict(sequential_stack_conflict_message(
            &conflict,
        )));
    }
    let previous_kitchen_runtime = if repo.kind == RepoKind::Kitchen {
        log_preflight("inspecting the installed Comfy Kitchen runtime".to_string());
        match kitchen::probe_kitchen_runtime(installation).await {
            Ok(runtime) => Some(runtime),
            Err(error) => {
                log_operation(
                    state,
                    app,
                    operation_id,
                    "materialization",
                    "warn",
                    format!(
                        "could not snapshot the pre-operation Kitchen runtime; failed forward recovery may need to fall back to the current ComfyUI requirement: {error}"
                    ),
                );
                None
            }
        }
    } else {
        None
    };
    log_preflight("inspecting the checkout and creating a checkpoint".to_string());
    let checkpoint = create_checkpoint_if_needed(
        state,
        installation,
        repo,
        Some(tracked_state),
        operation_id,
        dirty_repo_strategy,
    )
    .await?;
    log_operation(
        state,
        app,
        operation_id,
        "checkpoint",
        "info",
        format!("checkpoint {} created", checkpoint.id),
    );

    let path = Path::new(&repo.local_path);
    let result = async {
        let final_state = materialize_tracked_state(
            state,
            app,
            operation_id,
            installation,
            repo,
            tracked_state,
        )
        .await
        .map_err(|(_, err)| err)?;

        if repo.kind == RepoKind::Kitchen {
            materialize_kitchen_override(
                state,
                app,
                operation_id,
                installation,
                repo,
            )
            .await?;
        } else {
            let dependency_result = maybe_sync_dependencies_with_override_mode(
                state,
                app,
                operation_id,
                installation,
                repo,
                path,
                sync_dependencies,
                override_mode,
            )
            .await;
            finish_dependency_sync_with_cleanup(
                dependency_result,
                cleanup_frontend_dependency_artifacts(
                    state,
                    app,
                    operation_id,
                    repo,
                    path,
                    sync_dependencies,
                ),
            )
            .await?;
        }
        ensure_repo_clean_after_patcher_mutation(path, "patcher-controlled checkout materialization")
            .await?;

        let reapplied_stash_commit = match checkpoint.stash_ref.as_deref() {
            Some(stash_id) if checkpoint.stash_created => {
                let stash_commit = apply_stash_keep(path, stash_id).await?;
                log_operation(
                    state,
                    app,
                    operation_id,
                    "stash",
                    "info",
                    "reapplied pre-existing local worktree changes",
                );
                Some(stash_commit)
            }
            _ => None,
        };

        match remove_retired_submodule_checkouts(path).await {
            Ok(cleanup) => {
                for submodule in cleanup.removed {
                    log_operation(
                        state,
                        app,
                        operation_id,
                        "submodules",
                        "info",
                        format!("removed the checkout of retired submodule {submodule}"),
                    );
                }
                for submodule in cleanup.kept_with_local_files {
                    log_operation(
                        state,
                        app,
                        operation_id,
                        "submodules",
                        "warn",
                        format!(
                            "kept retired submodule {submodule} because it contains local files; the repository stays dirty until they are moved or removed"
                        ),
                    );
                }
            }
            Err(error) => log_operation(
                state,
                app,
                operation_id,
                "submodules",
                "warn",
                format!("could not clean up retired submodule checkouts: {error}"),
            ),
        }

        let status = inspect_repo(path).await?;
        if write_tracked_target {
            state.db.set_repo_tracked_state(
                &repo.id,
                Some(&final_state),
                status.head_sha.as_deref(),
            )?;
        }
        let refreshed_repo = state.db.get_repo(&repo.id)?.ok_or_else(|| {
            AppError::NotFound("managed repo not found after stack apply".to_string())
        })?;
        enrich_managed_repo(state, installation, &refreshed_repo, Some(status)).await?;

        if let Some(stash_commit) = reapplied_stash_commit {
            state
                .db
                .update_checkpoint_stash(&checkpoint.id, false, None)?;
            log_operation(
                state,
                app,
                operation_id,
                "stash",
                "info",
                format!(
                    "retained recovery stash {stash_commit}; automatic deletion is skipped because stash positions are mutable"
                ),
            );
        }

        Ok::<(), AppError>(())
    }
    .await;

    match result {
        Ok(()) => Ok(checkpoint),
        Err(err) => {
            let restore_result = restore_checkpoint_with_kitchen_runtime(
                state,
                app,
                operation_id,
                installation,
                repo,
                &checkpoint,
                true,
                false,
                previous_kitchen_runtime.as_ref(),
            )
            .await;
            if let Err(refresh_err) = refresh_repo_state(state, &repo.id).await {
                log_operation(
                    state,
                    app,
                    operation_id,
                    "error",
                    "warn",
                    format!("failed to refresh repo state after stack error: {refresh_err}"),
                );
            }
            match restore_result {
                Ok(()) => Err(err),
                Err(restore_err) => Err(restore_checkpoint_error(err, restore_err)),
            }
        }
    }
}

async fn build_requested_tracked_state_for_input(
    state: &AppState,
    installation: &Installation,
    repo: &ManagedRepo,
    input: &str,
    clear_overlays_on_base_change: bool,
) -> AppResult<TrackedRepoState> {
    let resolved =
        resolve_target_for_context(state, installation, &repo.kind, Some(&repo.id), input).await?;
    ensure_remote_matches(repo.canonical_remote.as_deref(), &resolved)?;

    if matches!(resolved.target_kind, TargetKind::Pr) {
        let Some(base_ref) = resolved.pr_base_ref.clone() else {
            return Err(AppError::Github(
                "resolved PR is missing a base ref".to_string(),
            ));
        };
        let canonical_repo_url = resolved
            .pr_base_repo_url
            .as_deref()
            .and_then(canonicalize_remote)
            .or_else(|| canonicalize_remote(&resolved.canonical_repo_url))
            .ok_or_else(|| {
                AppError::Github("resolved PR base repo could not be canonicalized".to_string())
            })?;
        let mut tracked_state = match load_repo_tracked_state(state, installation, repo).await? {
            Some(mut existing) => {
                let existing_base =
                    resolve_existing_base_target(state, installation, repo, &existing).await?;
                existing.base = make_tracked_base_target(&existing_base)?;
                if !branch_like_target_kind(&existing.base.target_kind) {
                    return Err(AppError::Conflict(
                        "PR overlays require a branch-like base target".to_string(),
                    ));
                }
                if existing.base.checkout_ref != base_ref {
                    hydrate_overlay_dependency_metadata(state, repo, &mut existing, false).await?;
                }
                existing
            }
            None => TrackedRepoState {
                version: STACK_TRACKING_VERSION,
                base: TrackedBaseTarget {
                    source_input: base_ref.clone(),
                    target_kind: TargetKind::Branch,
                    canonical_repo_url,
                    checkout_ref: base_ref.clone(),
                    resolved_sha: None,
                    summary_label: format!("branch {base_ref}"),
                },
                overlays: Vec::new(),
                materialized_branch: Some(STACK_BRANCH_NAME.to_string()),
            },
        };
        let overlay = make_tracked_overlay(&resolved, tracked_state.overlays.len())?;
        if tracked_state
            .overlays
            .iter()
            .any(|existing| existing.pr_number == overlay.pr_number)
        {
            return Ok(tracked_state);
        }
        tracked_state.overlays.push(overlay);
        normalize_overlay_positions(&mut tracked_state);
        validate_overlay_stack(&tracked_state)?;
        tracked_state.materialized_branch = Some(STACK_BRANCH_NAME.to_string());
        return Ok(tracked_state);
    }

    build_base_tracked_state_for_input(
        state,
        installation,
        repo,
        &resolved,
        clear_overlays_on_base_change,
    )
    .await
}

async fn build_base_tracked_state_for_input(
    state: &AppState,
    installation: &Installation,
    repo: &ManagedRepo,
    resolved: &ResolvedTarget,
    clear_overlays_on_base_change: bool,
) -> AppResult<TrackedRepoState> {
    if matches!(resolved.target_kind, TargetKind::Pr) {
        return Err(AppError::Conflict(
            "pull requests cannot be applied through the base-target flow".to_string(),
        ));
    }

    let existing_state = load_repo_tracked_state(state, installation, repo).await?;
    if existing_state
        .as_ref()
        .is_some_and(|tracked| !tracked.overlays.is_empty() && !clear_overlays_on_base_change)
    {
        return Err(AppError::Conflict(
            "repo already tracks PR overlays; use the explicit base replacement flow to clear them before changing the base target"
                .to_string(),
        ));
    }

    Ok(TrackedRepoState {
        version: STACK_TRACKING_VERSION,
        base: make_tracked_base_target(resolved)?,
        overlays: Vec::new(),
        materialized_branch: None,
    })
}

fn overlay_index(tracked_state: &TrackedRepoState, overlay_id: &str) -> AppResult<usize> {
    tracked_state
        .overlays
        .iter()
        .position(|overlay| overlay.id == overlay_id)
        .ok_or_else(|| AppError::NotFound(format!("overlay '{}' not found", overlay_id)))
}

fn stack_operation_summary(action: &str, repo: &ManagedRepo) -> String {
    format!("{action} for {}", repo.display_name)
}

async fn find_existing_custom_node_repo_by_remote(
    state: &AppState,
    installation: &Installation,
    resolved: &ResolvedTarget,
) -> AppResult<Option<ManagedRepo>> {
    let target_remote = canonical_target_remote(resolved)?;
    let mut matches: Vec<ManagedRepo> = Vec::new();

    let custom_nodes_dir = PathBuf::from(&installation.custom_nodes_dir);
    if custom_nodes_dir.exists() {
        let entries = match std::fs::read_dir(&custom_nodes_dir) {
            Ok(entries) => entries,
            Err(err) => {
                eprintln!(
                    "failed to scan custom_nodes directory {} during custom node remote-match probe: {}",
                    custom_nodes_dir.to_string_lossy(),
                    err
                );
                return Ok(None);
            }
        };
        for entry in entries {
            let entry = match entry {
                Ok(entry) => entry,
                Err(err) => {
                    eprintln!(
                        "failed to read an entry under {} during custom node remote-match probe: {}",
                        custom_nodes_dir.to_string_lossy(),
                        err
                    );
                    continue;
                }
            };
            let path = entry.path();
            if !path.is_dir() || !is_git_repo(&path).await {
                continue;
            }
            let status = match inspect_repo(&path).await {
                Ok(status) => status,
                Err(err) => {
                    eprintln!(
                        "skipping unreadable custom node repo {} during custom node remote-match probe: {}",
                        path.to_string_lossy(),
                        err
                    );
                    continue;
                }
            };
            let Some(live_remote) = status.origin_url.as_deref().and_then(canonicalize_remote)
            else {
                continue;
            };
            let remote_aliases = if live_remote == target_remote {
                vec![live_remote.clone()]
            } else {
                state.manager_registry.remote_aliases(&live_remote).await
            };
            if !remote_aliases.iter().any(|value| value == &target_remote) {
                continue;
            }
            let repo = state.db.upsert_repo(
                &installation.id,
                RepoKind::CustomNode,
                path.file_name()
                    .and_then(|value| value.to_str())
                    .unwrap_or("custom-node"),
                &path.to_string_lossy(),
                status.origin_url.as_deref(),
                status.head_sha.as_deref(),
                status.branch.as_deref(),
                status.is_detached,
                repo_has_tracked_local_changes(&status),
            )?;
            if !matches.iter().any(|existing| existing.id == repo.id) {
                matches.push(repo);
            }
        }
    }

    match matches.len() {
        0 => Ok(None),
        1 => Ok(matches.into_iter().next()),
        _ => Err(AppError::Conflict(format!(
            "multiple custom node directories match remote {}; resolve duplicates manually",
            target_remote
        ))),
    }
}

async fn preferred_custom_node_dir_name(state: &AppState, resolved: &ResolvedTarget) -> String {
    match state
        .manager_registry
        .preferred_dir_name_for_target(resolved)
        .await
    {
        Ok(Some(value)) => value,
        _ => resolved.suggested_local_dir_name.clone(),
    }
}

fn absolutize_path_against(root: &Path, value: &str) -> AppResult<PathBuf> {
    let path = PathBuf::from(value);
    let absolute = if path.is_absolute() {
        path
    } else {
        root.join(path)
    };
    if absolute.exists() {
        Ok(absolute.canonicalize()?)
    } else {
        Ok(absolute)
    }
}

fn normalize_path_components(path: &Path) -> PathBuf {
    let mut normalized = PathBuf::new();
    let mut has_root = false;

    for component in path.components() {
        match component {
            Component::Prefix(_) | Component::RootDir => {
                normalized.push(component.as_os_str());
                has_root = true;
            }
            Component::CurDir => {}
            Component::ParentDir => {
                if normalized.file_name().is_some() {
                    normalized.pop();
                } else if !has_root {
                    normalized.push(component.as_os_str());
                }
            }
            Component::Normal(_) => normalized.push(component.as_os_str()),
        }
    }

    normalized
}

fn normalize_frontend_settings(
    root: &Path,
    custom_nodes_dir: &Path,
    frontend_settings: Option<FrontendSettings>,
) -> AppResult<Option<FrontendSettings>> {
    let Some(frontend_settings) = frontend_settings else {
        return Ok(None);
    };

    let repo_root_input = frontend_settings.repo_root.trim();
    if repo_root_input.is_empty() {
        return Ok(None);
    }

    let repo_root = normalize_path_components(&absolutize_path_against(root, repo_root_input)?);
    let normalized_root = normalize_path_components(root);
    let normalized_custom_nodes_dir = normalize_path_components(custom_nodes_dir);
    if repo_root == normalized_root {
        return Err(AppError::InvalidInput(
            "managed frontend repo root cannot be the ComfyUI root".to_string(),
        ));
    }
    if repo_root.starts_with(&normalized_custom_nodes_dir) {
        return Err(AppError::InvalidInput(
            "managed frontend repo root cannot be inside custom_nodes".to_string(),
        ));
    }

    let dist_input = frontend_settings.dist_path.trim();
    let dist_path = if dist_input.is_empty() {
        repo_root.join("dist")
    } else {
        normalize_path_components(&absolutize_path_against(&repo_root, dist_input)?)
    };

    Ok(Some(FrontendSettings {
        repo_root: repo_root.to_string_lossy().to_string(),
        dist_path: dist_path.to_string_lossy().to_string(),
        package_manager: frontend_settings.package_manager,
    }))
}

fn default_frontend_settings_for_installation(
    installation: &Installation,
    repo_root_override: Option<&Path>,
) -> AppResult<FrontendSettings> {
    let root = PathBuf::from(&installation.comfy_root);
    let custom_nodes_dir = PathBuf::from(&installation.custom_nodes_dir);
    let existing_settings = installation.frontend_settings.as_ref();
    let package_manager = existing_settings
        .map(|settings| settings.package_manager.clone())
        .unwrap_or(FrontendPackageManager::Auto);
    let repo_root = repo_root_override
        .map(Path::to_path_buf)
        .unwrap_or_else(|| {
            root.parent()
                .map(Path::to_path_buf)
                .unwrap_or_else(|| root.clone())
                .join("ComfyUI_frontend")
        });
    normalize_frontend_settings(
        &root,
        &custom_nodes_dir,
        Some(FrontendSettings {
            repo_root: repo_root.to_string_lossy().to_string(),
            dist_path: existing_settings
                .map(|settings| settings.dist_path.trim().to_string())
                .filter(|dist_path| !dist_path.is_empty())
                .unwrap_or_default(),
            package_manager,
        }),
    )?
    .ok_or_else(|| AppError::InvalidInput("failed to derive managed frontend settings".to_string()))
}

fn strip_frontend_root_args(args: &[String]) -> Vec<String> {
    let mut stripped = Vec::with_capacity(args.len());
    let mut index = 0usize;
    while index < args.len() {
        let current = &args[index];
        if current == "--front-end-root" {
            index += 1;
            if index < args.len() {
                index += 1;
            }
            continue;
        }
        if current.starts_with("--front-end-root=") {
            index += 1;
            continue;
        }
        stripped.push(current.clone());
        index += 1;
    }
    stripped
}

fn apply_managed_frontend_root(profile: &mut LaunchProfile, dist_path: &str) {
    profile.args = strip_frontend_root_args(&profile.args);
    profile.extra_args = Some({
        let mut extra = strip_frontend_root_args(profile.extra_args.as_deref().unwrap_or(&[]));
        extra.push("--front-end-root".to_string());
        extra.push(dist_path.to_string());
        extra
    });
    if let Some(restart_args) = profile.restart_args.as_ref() {
        profile.restart_args = Some(strip_frontend_root_args(restart_args));
    }
}

fn effective_launch_profile(
    installation: &Installation,
    require_managed_frontend_dist: bool,
) -> AppResult<LaunchProfile> {
    let mut profile = installation
        .launch_profile
        .clone()
        .ok_or_else(|| AppError::Process("installation has no launch profile".to_string()))?;
    let Some(frontend_settings) = installation.frontend_settings.as_ref() else {
        return Ok(profile);
    };
    let dist_path = PathBuf::from(&frontend_settings.dist_path);
    if !dist_path.exists() {
        if require_managed_frontend_dist {
            return Err(AppError::Process(format!(
                "managed frontend dist does not exist: {}",
                dist_path.to_string_lossy()
            )));
        }
        return Ok(profile);
    }
    apply_managed_frontend_root(&mut profile, &frontend_settings.dist_path);
    Ok(profile)
}

async fn acquire_installation_repo_locks(
    state: &AppState,
    installation_id: &str,
) -> AppResult<Vec<tokio::sync::OwnedMutexGuard<()>>> {
    let mut repos = state.db.list_repos_by_installation(installation_id)?;
    repos.sort_by(|left, right| left.id.cmp(&right.id));

    let mut guards = Vec::with_capacity(repos.len());
    for repo in repos {
        let repo_lock = state.repo_lock(&repo.id).await;
        guards.push(repo_lock.lock_owned().await);
    }

    Ok(guards)
}

fn normalize_python_executable(root: &Path, python_exe: Option<&str>) -> AppResult<PathBuf> {
    match python_exe.map(str::trim) {
        Some(value) if !value.is_empty() => {
            let candidate = PathBuf::from(value);
            if candidate.is_absolute() {
                if !candidate.is_file() {
                    return Err(AppError::InvalidInput(format!(
                        "python executable is not a file: {}",
                        candidate.to_string_lossy()
                    )));
                }
                return Ok(candidate.canonicalize()?);
            }
            if candidate.components().count() > 1 || value.contains(std::path::MAIN_SEPARATOR) {
                let resolved = absolutize_path_against(root, value)?;
                if !resolved.is_file() {
                    return Err(AppError::InvalidInput(format!(
                        "python executable is not a file: {}",
                        resolved.to_string_lossy()
                    )));
                }
                return Ok(resolved.canonicalize()?);
            }
            Ok(candidate)
        }
        _ => Ok(infer_python(root).unwrap_or_else(|| PathBuf::from("python"))),
    }
}

fn normalize_launch_profile(
    root: &Path,
    launch_profile: Option<LaunchProfile>,
) -> AppResult<Option<LaunchProfile>> {
    launch_profile
        .map(|mut profile| {
            profile.cwd = match profile.cwd.as_deref().map(str::trim) {
                None | Some("") => None,
                Some(cwd) => Some(
                    absolutize_path_against(root, cwd)?
                        .to_string_lossy()
                        .to_string(),
                ),
            };
            Ok::<LaunchProfile, AppError>(profile)
        })
        .transpose()
}

fn is_default_register_launcher(root: &Path, launch_profile: &LaunchProfile) -> bool {
    launch_profile.command == "python"
        && launch_profile.args.as_slice() == ["main.py"]
        && match launch_profile.cwd.as_deref() {
            None => true,
            Some(cwd) => Path::new(cwd) == root,
        }
}

fn merge_launch_profile_overrides(
    root: &Path,
    existing: Option<&LaunchProfile>,
    launch_profile: Option<LaunchProfile>,
) -> Option<LaunchProfile> {
    match (existing, launch_profile) {
        (Some(existing), Some(mut launch_profile)) => {
            if is_default_register_launcher(root, &launch_profile) {
                launch_profile.command = existing.command.clone();
                launch_profile.args = existing.args.clone();
                launch_profile.cwd = existing.cwd.clone();
            }
            launch_profile.mode = existing.mode.clone();
            if launch_profile
                .env
                .as_ref()
                .is_none_or(|values| values.is_empty())
            {
                launch_profile.env = existing.env.clone();
            }
            if launch_profile.extra_args.is_none() {
                launch_profile.extra_args = existing.extra_args.clone();
            }
            if launch_profile.stop_command.is_none() {
                launch_profile.stop_command = existing.stop_command.clone();
            }
            if launch_profile.stop_args.is_none() {
                launch_profile.stop_args = existing.stop_args.clone();
            }
            if launch_profile.restart_command.is_none() {
                launch_profile.restart_command = existing.restart_command.clone();
            }
            if launch_profile.restart_args.is_none() {
                launch_profile.restart_args = existing.restart_args.clone();
            }
            Some(launch_profile)
        }
        (_, launch_profile) => launch_profile,
    }
}

async fn create_checkpoint_if_needed(
    state: &AppState,
    installation: &Installation,
    repo: &ManagedRepo,
    tracked_state: Option<&TrackedRepoState>,
    operation_id: &str,
    strategy: &DirtyRepoStrategy,
) -> AppResult<RepoCheckpoint> {
    let path = Path::new(&repo.local_path);
    let status = inspect_repo(path).await?;
    let head = status
        .head_sha
        .clone()
        .ok_or_else(|| AppError::Git("repository has no HEAD".to_string()))?;

    if status.is_dirty && matches!(strategy, DirtyRepoStrategy::Abort) {
        let tracked_state = tracked_state.ok_or_else(|| {
            AppError::Conflict(
                "tracked target state is required for abort-strategy dirtiness preflight"
                    .to_string(),
            )
        })?;
        preflight_abort_strategy_for_tracked_state(
            state,
            installation,
            repo,
            tracked_state,
            &status,
        )
        .await?;
    }

    let operation = state
        .db
        .get_operation(operation_id)?
        .ok_or_else(|| AppError::NotFound("operation not found".to_string()))?;
    let (label, reason) = checkpoint_label_and_reason(&operation, repo);
    let dependency_state =
        build_repo_dependency_state(installation, repo, path, &status.changed_files);

    let checkpoint = state.db.create_checkpoint(
        &repo.id,
        operation_id,
        &head,
        status.branch.as_deref(),
        status.is_detached,
        true,
        repo.tracked_target_kind.as_ref(),
        repo.tracked_target_input.as_deref(),
        repo.tracked_target_resolved_sha.as_deref(),
        false,
        None,
        Some(&label),
        Some(&reason),
        dependency_state.as_ref(),
    )?;

    let stash_ref = if matches!(strategy, DirtyRepoStrategy::Abort) {
        None
    } else {
        ensure_clean_or_apply_strategy(path, strategy).await?
    };
    if let Some(stash_ref) = stash_ref {
        if let Err(db_err) =
            state
                .db
                .update_checkpoint_stash(&checkpoint.id, true, Some(&stash_ref))
        {
            let compensation = apply_stash(path, &stash_ref).await;
            return match compensation {
                Ok(()) => Err(db_err),
                Err(stash_err) => Err(AppError::Db(format!(
                    "{}; additionally failed to restore stashed worktree: {}",
                    db_err, stash_err
                ))),
            };
        }
    }

    state
        .db
        .get_checkpoint(&checkpoint.id)?
        .ok_or_else(|| AppError::Db("failed to reload checkpoint".to_string()))
}

async fn apply_resolved_target(
    state: &AppState,
    app: &AppHandle,
    operation_id: &str,
    repo: &ManagedRepo,
    resolved: &ResolvedTarget,
) -> AppResult<()> {
    let path = Path::new(&repo.local_path);
    log_operation(
        state,
        app,
        operation_id,
        "fetch",
        "info",
        format!("fetching {}", resolved.summary_label),
    );
    match resolved.target_kind {
        TargetKind::Pr => {
            let pr_number = resolved
                .pr_number
                .ok_or_else(|| AppError::Github("missing PR number".to_string()))?;
            // Fetch into FETCH_HEAD first. The generated checkout branch may
            // already be checked out, and PR heads may be force-pushed.
            let refspec = format!("pull/{pr_number}/head");
            fetch_refspec(path, "origin", &refspec).await?;
            log_operation(
                state,
                app,
                operation_id,
                "checkout",
                "info",
                format!("switching to {}", resolved.checkout_ref),
            );
            switch_branch(path, &resolved.checkout_ref, Some("FETCH_HEAD")).await?;
            reset_hard(path, "FETCH_HEAD").await?;
        }
        TargetKind::Branch | TargetKind::DefaultBranch => {
            fetch_origin(path).await?;
            let remote_ref = format!("origin/{}", resolved.checkout_ref);
            log_operation(
                state,
                app,
                operation_id,
                "checkout",
                "info",
                format!("switching to {remote_ref}"),
            );
            switch_branch(path, &resolved.checkout_ref, Some(&remote_ref)).await?;
            reset_hard(path, &remote_ref).await?;
        }
        TargetKind::Tag | TargetKind::Commit => {
            fetch_origin(path).await?;
            log_operation(
                state,
                app,
                operation_id,
                "checkout",
                "info",
                format!("detaching at {}", resolved.checkout_ref),
            );
            switch_detached(path, &resolved.checkout_ref).await?;
            reset_hard(path, &resolved.checkout_ref).await?;
        }
        TargetKind::NamedRef => {
            fetch_origin(path).await?;
            let remote_ref = format!("origin/{}", resolved.checkout_ref);
            switch_branch(path, &resolved.checkout_ref, Some(&remote_ref)).await?;
            reset_hard(path, &remote_ref).await?;
        }
    }
    log_operation(
        state,
        app,
        operation_id,
        "submodules",
        "info",
        "updating submodules",
    );
    let _ = submodule_update(path).await;
    Ok(())
}

async fn materialize_kitchen_override(
    state: &AppState,
    app: &AppHandle,
    operation_id: &str,
    installation: &Installation,
    repo: &ManagedRepo,
) -> AppResult<RepoMaterializationState> {
    materialize_kitchen_override_with_recovery(state, app, operation_id, installation, repo, false).await
}

async fn materialize_kitchen_override_with_recovery(
    state: &AppState,
    app: &AppHandle,
    operation_id: &str,
    installation: &Installation,
    repo: &ManagedRepo,
    restore_checkpoint: bool,
) -> AppResult<RepoMaterializationState> {
    if repo.kind != RepoKind::Kitchen {
        return Err(AppError::InvalidInput(
            "Kitchen materialization requires a Kitchen repository".to_string(),
        ));
    }
    let path = Path::new(&repo.local_path);
    log_operation(
        state,
        app,
        operation_id,
        "submodules",
        "info",
        "initializing required Comfy Kitchen submodules",
    );
    submodule_update(path).await.map_err(|error| {
        AppError::Dependency(format!(
            "Comfy Kitchen submodule initialization failed; source materialization was not attempted: {error}"
        ))
    })?;
    log_operation(
        state,
        app,
        operation_id,
        "materialization",
        "info",
        "building Comfy Kitchen from the managed source checkout before installation",
    );
    let settings = state.db.get_kitchen_build_settings(&installation.id)?;
    let result = kitchen::materialize_kitchen_project(installation, repo, &settings, restore_checkpoint, |message| {
        log_operation(state, app, operation_id, "materialization", "info", message);
    })
    .await;
    match result {
        Ok((materialization, runtime)) => {
            state.db.commit_kitchen_materialization(&repo.id, &installation.id, &materialization, &runtime)?;
            log_operation(
                state,
                app,
                operation_id,
                "materialization",
                "info",
                format!(
                    "Comfy Kitchen source materialized at {}",
                    materialization
                        .materialized_head_sha
                        .as_deref()
                        .unwrap_or("unknown HEAD")
                ),
            );
            Ok(materialization)
        }
        Err(error) => {
            let failed = kitchen::failed_materialization_state(
                repo.materialization_state.as_ref(),
                &error.to_string(),
            );
            let _ = state
                .db
                .set_repo_materialization_state(&repo.id, Some(&failed));
            Err(error)
        }
    }
}

async fn restore_comfy_requirement_for_repo(
    state: &AppState,
    app: &AppHandle,
    operation_id: &str,
    installation: &Installation,
    repo: &ManagedRepo,
) -> AppResult<()> {
    if repo.kind != RepoKind::Kitchen {
        return Err(AppError::InvalidInput(
            "ComfyUI-managed Kitchen restore requires a Kitchen repository".to_string(),
        ));
    }
    log_operation(
        state,
        app,
        operation_id,
        "materialization",
        "info",
        "restoring the comfy-kitchen requirement declared by the current ComfyUI checkout",
    );
    let runtime = kitchen::restore_comfy_managed_kitchen(installation).await?;
    state.db.set_kitchen_runtime(&installation.id, &runtime)?;
    state.db.set_repo_materialization_state(&repo.id, None)?;
    Ok(())
}

async fn reassert_managed_kitchen_override_if_needed(
    state: &AppState,
    app: &AppHandle,
    operation_id: &str,
    installation: &Installation,
) -> AppResult<()> {
    let detail = state.db.get_installation_detail(&installation.id)?;
    let Some(mut kitchen_repo) = detail.kitchen_repo else {
        return Ok(());
    };
    let Some(saved_materialization) = kitchen_repo.materialization_state.clone() else {
        return Ok(());
    };
    let path = Path::new(&kitchen_repo.local_path);
    if !path.exists() || !has_git_marker(path) || !is_git_repo(path).await {
        return Err(AppError::Conflict(
            "Patcher-managed Comfy Kitchen override is active, but its source checkout is missing or is no longer a git repository"
                .to_string(),
        ));
    }
    let status = inspect_repo(path).await?;
    if status.is_dirty {
        return Err(AppError::Conflict(
            "Patcher-managed Comfy Kitchen override was replaced by another dependency operation, but the Kitchen source checkout is dirty; refusing to rebuild from uncommitted source"
                .to_string(),
        ));
    }
    kitchen_repo.current_head_sha = status.head_sha.clone();
    kitchen_repo.current_branch = status.branch.clone();
    kitchen_repo.is_detached = status.is_detached;
    kitchen_repo.is_dirty = false;
    let runtime = kitchen::probe_kitchen_runtime(installation).await?;
    state.db.set_kitchen_runtime(&installation.id, &runtime)?;
    let evaluated = kitchen::evaluate_materialization(&kitchen_repo, &runtime);
    match evaluated.status {
        MaterializationStatus::Current => Ok(()),
        MaterializationStatus::Replaced
        | MaterializationStatus::Missing
        | MaterializationStatus::ImportFailed => {
            if status.head_sha.as_deref()
                != saved_materialization.materialized_head_sha.as_deref()
            {
                return Err(AppError::Conflict(
                    "Comfy Kitchen runtime was replaced, but the Kitchen source checkout has also moved since the last successful materialization; update or repair Kitchen explicitly before continuing"
                        .to_string(),
                ));
            }
            log_operation(
                state,
                app,
                operation_id,
                "materialization",
                "warn",
                "another Patcher-controlled dependency install replaced the active Comfy Kitchen source build; reasserting the managed source override",
            );
            materialize_kitchen_override(
                state,
                app,
                operation_id,
                installation,
                &kitchen_repo,
            )
            .await?;
            Ok(())
        }
        MaterializationStatus::Stale | MaterializationStatus::Failed => Err(AppError::Conflict(
            "Patcher-managed Comfy Kitchen runtime is not coherent with its source checkout; repair or update Kitchen explicitly before continuing"
                .to_string(),
        )),
    }
}

async fn ensure_kitchen_runtime_ready_for_launch(
    state: &AppState,
    installation: &Installation,
) -> AppResult<()> {
    let detail = state.db.get_installation_detail(&installation.id)?;
    let Some(mut kitchen_repo) = detail.kitchen_repo else {
        return Ok(());
    };
    if kitchen_repo.materialization_state.is_none() {
        return Ok(());
    }
    let path = Path::new(&kitchen_repo.local_path);
    if !path.exists() || !has_git_marker(path) || !is_git_repo(path).await {
        return Err(AppError::Process(
            "cannot start ComfyUI: the active Patcher-managed Comfy Kitchen source checkout is missing or invalid"
                .to_string(),
        ));
    }
    let status = inspect_repo(path).await?;
    kitchen_repo.current_head_sha = status.head_sha;
    kitchen_repo.current_branch = status.branch;
    kitchen_repo.is_detached = status.is_detached;
    kitchen_repo.is_dirty = !status.tracked_changed_files.is_empty();
    let runtime = kitchen::probe_kitchen_runtime(installation).await.map_err(|error| {
        AppError::Process(format!(
            "cannot start ComfyUI: failed to inspect active Patcher-managed Comfy Kitchen runtime: {error}"
        ))
    })?;
    state.db.set_kitchen_runtime(&installation.id, &runtime)?;
    let evaluated = kitchen::evaluate_materialization(&kitchen_repo, &runtime);
    if evaluated.status != MaterializationStatus::Current {
        return Err(AppError::Process(format!(
            "cannot start ComfyUI: active Patcher-managed Comfy Kitchen runtime is {}",
            serde_json::to_string(&evaluated.status)
                .unwrap_or_else(|_| "inconsistent".to_string())
                .trim_matches('"')
        )));
    }
    Ok(())
}

fn should_preserve_kitchen_runtime(
    force_restore: bool,
    previous: Option<&KitchenRuntimeProbe>,
    current: &KitchenRuntimeProbe,
) -> bool {
    !force_restore
        && previous.is_some_and(|expected| kitchen::runtime_identity_matches(expected, current))
}

async fn restore_checkpoint_with_kitchen_runtime(
    state: &AppState,
    app: &AppHandle,
    operation_id: &str,
    installation: &Installation,
    repo: &ManagedRepo,
    checkpoint: &RepoCheckpoint,
    restore_stash: bool,
    force_kitchen_runtime_rebuild: bool,
    previous_runtime: Option<&KitchenRuntimeProbe>,
) -> AppResult<()> {
    let path = Path::new(&repo.local_path);
    if repo.kind != RepoKind::Kitchen {
        return restore_checkpoint_state(state, path, &repo.id, checkpoint, restore_stash).await;
    }

    // A Restore ComfyUI Kitchen checkpoint can intentionally retain a stash
    // while leaving the user's worktree dirty. When that checkpoint is restored,
    // its stash is the recovery copy for those untracked paths, so remove only
    // those currently visible untracked files before resetting/rebuilding source.
    if restore_stash && checkpoint.stash_created {
        let current_status = inspect_repo(path).await?;
        if !current_status.untracked_files.is_empty() {
            clean_untracked_paths(path, &current_status.untracked_files).await?;
        }
    }

    restore_checkpoint_state(state, path, &repo.id, checkpoint, false).await?;
    if let Some(saved_materialization) = checkpoint.materialization_state.as_ref() {
        let status = inspect_repo(path).await?;
        if status.head_sha.as_deref() != saved_materialization.materialized_head_sha.as_deref() {
            let current_runtime = match previous_runtime {
                Some(_) if !force_kitchen_runtime_rebuild => {
                    kitchen::probe_kitchen_runtime(installation).await.ok()
                }
                _ => None,
            };
            if let Some(runtime) = current_runtime.filter(|runtime| {
                should_preserve_kitchen_runtime(
                    force_kitchen_runtime_rebuild,
                    previous_runtime,
                    runtime,
                )
            }) {
                state.db.set_kitchen_runtime(&installation.id, &runtime)?;
                log_operation(
                    state,
                    app,
                    operation_id,
                    "rollback",
                    "warn",
                    "restored the previous Kitchen source and left the unchanged installed runtime in place; they already came from different revisions before this operation",
                );
                return reapply_checkpoint_stash(path, checkpoint, restore_stash).await;
            }
            return Err(AppError::Conflict(format!(
                "cannot restore Comfy Kitchen runtime provenance exactly: checkpoint source HEAD {} differs from saved materialized HEAD {}",
                status.head_sha.as_deref().unwrap_or("unknown"),
                saved_materialization
                    .materialized_head_sha
                    .as_deref()
                    .unwrap_or("none")
            )));
        }
        if status.is_dirty {
            return Err(AppError::Conflict(
                "cannot restore Comfy Kitchen runtime from a dirty checkpoint worktree before stash reapplication"
                    .to_string(),
            ));
        }
        let mut restored_repo = repo.clone();
        restored_repo.current_head_sha = status.head_sha;
        restored_repo.current_branch = status.branch;
        restored_repo.is_detached = status.is_detached;
        restored_repo.is_dirty = false;
        restored_repo.materialization_state = Some(saved_materialization.clone());
        let runtime_is_current = if force_kitchen_runtime_rebuild {
            false
        } else {
            match kitchen::probe_kitchen_runtime(installation).await {
                Ok(runtime) => {
                    state.db.set_kitchen_runtime(&installation.id, &runtime)?;
                    kitchen::evaluate_materialization(&restored_repo, &runtime).status
                        == MaterializationStatus::Current
                }
                Err(error) => {
                    log_operation(
                        state,
                        app,
                        operation_id,
                        "rollback",
                        "warn",
                        format!(
                            "failed to verify whether the previous Kitchen runtime survived unchanged; rebuilding checkpointed source: {error}"
                        ),
                    );
                    false
                }
            }
        };
        if runtime_is_current {
            log_operation(
                state,
                app,
                operation_id,
                "rollback",
                "info",
                "previous Comfy Kitchen runtime still matches the restored checkpoint; skipping an unnecessary rebuild",
            );
        } else {
            materialize_kitchen_override_with_recovery(state, app, operation_id, installation, &restored_repo, true)
                .await?;
        }
    } else {
        let preserved_unmanaged_runtime = if force_kitchen_runtime_rebuild {
            false
        } else if let Some(previous_runtime) = previous_runtime {
            match kitchen::probe_kitchen_runtime(installation).await {
                Ok(current_runtime) => {
                    let unchanged = should_preserve_kitchen_runtime(
                        false,
                        Some(previous_runtime),
                        &current_runtime,
                    );
                    if unchanged {
                        state
                            .db
                            .set_kitchen_runtime(&installation.id, &current_runtime)?;
                        log_operation(
                            state,
                            app,
                            operation_id,
                            "rollback",
                            "info",
                            "failed Kitchen source application did not change the pre-existing unmanaged runtime; leaving that runtime untouched",
                        );
                    }
                    unchanged
                }
                Err(error) => {
                    log_operation(
                        state,
                        app,
                        operation_id,
                        "rollback",
                        "warn",
                        format!(
                            "could not verify whether the pre-existing unmanaged Kitchen runtime survived unchanged; restoring the current ComfyUI requirement: {error}"
                        ),
                    );
                    false
                }
            }
        } else {
            false
        };

        if !preserved_unmanaged_runtime {
            if !force_kitchen_runtime_rebuild {
                log_operation(
                    state,
                    app,
                    operation_id,
                    "rollback",
                    "warn",
                    "failed Kitchen source application changed or could not verify the pre-existing unmanaged runtime; restoring the requirement declared by the current ComfyUI checkout",
                );
            }
            restore_comfy_requirement_for_repo(state, app, operation_id, installation, repo)
                .await?;
        }
    }

    reapply_checkpoint_stash(path, checkpoint, restore_stash).await
}

async fn reapply_checkpoint_stash(
    path: &Path,
    checkpoint: &RepoCheckpoint,
    restore_stash: bool,
) -> AppResult<()> {
    if restore_stash && checkpoint.stash_created {
        let stash_ref = checkpoint.stash_ref.as_deref().ok_or_else(|| {
            AppError::Git(
                "checkpoint indicates a stash was created but no stash reference was stored"
                    .to_string(),
            )
        })?;
        apply_stash(path, stash_ref).await?;
    }
    Ok(())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ManagedPythonOverrideMode {
    Immediate,
    Deferred,
}

fn should_reassert_managed_kitchen_override(
    repo_kind: &RepoKind,
    mode: ManagedPythonOverrideMode,
) -> bool {
    mode == ManagedPythonOverrideMode::Immediate
        && matches!(repo_kind, RepoKind::Core | RepoKind::CustomNode)
}

fn combine_dependency_and_override_errors(
    dependency_error: AppError,
    override_error: AppError,
) -> AppError {
    AppError::Dependency(format!(
        "{dependency_error}; additionally failed to reassert the managed Comfy Kitchen source override: {override_error}"
    ))
}

async fn maybe_sync_dependencies_with_override_mode(
    state: &AppState,
    app: &AppHandle,
    operation_id: &str,
    installation: &Installation,
    repo: &ManagedRepo,
    repo_path: &Path,
    enabled: bool,
    override_mode: ManagedPythonOverrideMode,
) -> AppResult<()> {
    if !enabled {
        return Ok(());
    }
    let plan = plan_dependency_sync(installation, repo, repo_path)?;
    log_operation(
        state,
        app,
        operation_id,
        "dependency_plan",
        "info",
        format!("dependency plan: {} ({})", plan.strategy, plan.reason),
    );
    for step in &plan.steps {
        log_operation(
            state,
            app,
            operation_id,
            "dependency_sync",
            "info",
            format!("{} step: {} ({})", step.phase, step.strategy, step.reason),
        );
    }

    // ComfyUI and custom-node requirements are not permitted to replace a
    // source-managed Kitchen wheel. Filter explicit requirements in the selected
    // Python and constrain transitive resolution to the materialized version.
    // The existing post-sync provenance check remains a recovery safeguard.
    let protected_plan = if matches!(repo.kind, RepoKind::Core | RepoKind::CustomNode) {
        let detail = state.db.get_installation_detail(&installation.id)?;
        if let Some(materialization) = detail
            .kitchen_repo
            .as_ref()
            .and_then(|repo| repo.materialization_state.as_ref())
        {
            let version = materialization.installed_version.as_deref().ok_or_else(|| {
                AppError::Dependency(
                    "managed Comfy Kitchen has no recorded distribution version; refusing an unprotected Python dependency install"
                        .to_string(),
                )
            })?;
            protect_managed_kitchen_dependency_plan(&plan, version)?
        } else {
            plan.clone()
        }
    } else {
        plan.clone()
    };

    let dependency_result = if protected_plan.steps.is_empty() {
        Ok(())
    } else {
        execute_dependency_sync(&protected_plan).await
    };
    let override_result = if should_reassert_managed_kitchen_override(&repo.kind, override_mode) {
        reassert_managed_kitchen_override_if_needed(state, app, operation_id, installation).await
    } else {
        Ok(())
    };

    match (dependency_result, override_result) {
        (Ok(()), Ok(())) => Ok(()),
        (Err(error), Ok(())) => Err(error),
        (Ok(()), Err(error)) => Err(error),
        (Err(dependency_error), Err(override_error)) => Err(
            combine_dependency_and_override_errors(dependency_error, override_error),
        ),
    }
}

async fn maybe_sync_dependencies(
    state: &AppState,
    app: &AppHandle,
    operation_id: &str,
    installation: &Installation,
    repo: &ManagedRepo,
    repo_path: &Path,
    enabled: bool,
) -> AppResult<()> {
    maybe_sync_dependencies_with_override_mode(
        state,
        app,
        operation_id,
        installation,
        repo,
        repo_path,
        enabled,
        ManagedPythonOverrideMode::Immediate,
    )
    .await
}

async fn maybe_restart_installation(
    state: &AppState,
    app: &AppHandle,
    operation_id: &str,
    installation: &Installation,
    enabled: bool,
) -> AppResult<()> {
    if !enabled {
        return Ok(());
    }
    let lifecycle_lock = state.lifecycle_lock();
    let _lifecycle_guard = lifecycle_lock.lock().await;
    if !state.processes.is_running(&installation.id).await? {
        log_operation(
            state,
            app,
            operation_id,
            "restart",
            "info",
            "restart skipped because installation is not running",
        );
        return Ok(());
    }
    ensure_kitchen_runtime_ready_for_launch(state, installation).await?;
    let require_managed_frontend_dist = state
        .db
        .get_installation_detail(&installation.id)?
        .frontend_repo
        .is_some();
    let profile = effective_launch_profile(installation, require_managed_frontend_dist)?;
    log_operation(
        state,
        app,
        operation_id,
        "restart",
        "info",
        "restarting installation",
    );
    state.processes.restart(&installation.id, &profile).await?;
    Ok(())
}

async fn acquire_background_work_guard(state: &AppState) -> tokio::sync::OwnedMutexGuard<()> {
    state.background_work_lock().lock_owned().await
}

fn validate_frontend_restart_preconditions(
    frontend_settings: &FrontendSettings,
    is_running: bool,
    sync_dependencies: bool,
    restart_after_success: bool,
) -> AppResult<()> {
    if restart_after_success
        && is_running
        && !sync_dependencies
        && !Path::new(&frontend_settings.dist_path).exists()
    {
        return Err(AppError::Conflict(
            "restart_after_success on a running installation requires an existing managed frontend dist; enable dependency sync or build the frontend first".to_string(),
        ));
    }
    Ok(())
}

async fn apply_repo_target_update(
    state: &AppState,
    app: &AppHandle,
    operation_id: &str,
    installation: &Installation,
    repo: &ManagedRepo,
    target_input: &str,
    dirty_repo_strategy: &DirtyRepoStrategy,
    sync_dependencies: bool,
    write_tracked_target: bool,
) -> AppResult<RepoCheckpoint> {
    let tracked_state =
        build_requested_tracked_state_for_input(state, installation, repo, target_input, false)
            .await?;
    apply_repo_tracking_state(
        state,
        app,
        operation_id,
        installation,
        repo,
        &tracked_state,
        dirty_repo_strategy,
        sync_dependencies,
        write_tracked_target,
    )
    .await
}

#[tauri::command]
async fn register_installation(
    app: AppHandle,
    state: State<'_, AppState>,
    input: RegisterInstallationInput,
) -> Result<RegisterInstallationResult, String> {
    let _ = app;
    register_installation_impl(&state, input)
        .await
        .map_err(|e| e.to_string())
}

async fn register_installation_impl(
    state: &AppState,
    input: RegisterInstallationInput,
) -> AppResult<RegisterInstallationResult> {
    let requested_root = PathBuf::from(&input.comfy_root);
    if !requested_root.exists() || !requested_root.is_dir() {
        return Err(AppError::InvalidInput(
            "ComfyUI root does not exist or is not a directory".to_string(),
        ));
    }
    let root = requested_root.canonicalize()?;
    let root_string = root.to_string_lossy().to_string();
    let existing_installation = state.db.get_installation_by_root(&root_string)?;
    let installation_lock = match existing_installation.as_ref() {
        Some(existing) => Some(state.installation_lock(&existing.id).await),
        None => None,
    };
    let _installation_guard = match installation_lock.as_ref() {
        Some(lock) => Some(lock.lock().await),
        None => None,
    };
    let existing_installation = match existing_installation {
        Some(existing) => state.db.get_installation(&existing.id)?,
        None => None,
    };

    let python = if input.python_exe.is_some() || existing_installation.is_none() {
        Some(normalize_python_executable(
            &root,
            input.python_exe.as_deref(),
        )?)
    } else {
        None
    };

    let custom_nodes_dir = root.join("custom_nodes");
    std::fs::create_dir_all(&custom_nodes_dir)?;

    let launch_profile = if input.launch_profile.is_some() || existing_installation.is_none() {
        let launch_profile = normalize_launch_profile(&root, input.launch_profile.clone())?;
        merge_launch_profile_overrides(
            &root,
            existing_installation
                .as_ref()
                .and_then(|installation| installation.launch_profile.as_ref()),
            launch_profile,
        )
    } else {
        None
    };
    let frontend_settings = if input.frontend_settings.is_some() || existing_installation.is_none()
    {
        normalize_frontend_settings(&root, &custom_nodes_dir, input.frontend_settings.clone())?
    } else {
        existing_installation
            .as_ref()
            .and_then(|installation| installation.frontend_settings.clone())
    };
    let detected_env_kind = python.as_ref().map(|value| detect_env_kind(value));
    let python_string = python
        .as_ref()
        .map(|value| value.to_string_lossy().to_string());
    let custom_nodes_dir_string = custom_nodes_dir.to_string_lossy().to_string();
    let is_root_git_repo = is_git_repo(&root).await;

    let installation = state.db.upsert_installation_by_root(
        &input.name,
        &root_string,
        python_string.as_deref(),
        &custom_nodes_dir_string,
        launch_profile.as_ref(),
        frontend_settings.as_ref(),
        detected_env_kind.as_deref(),
        is_root_git_repo,
    )?;
    let _repo_guards = if existing_installation.is_some() {
        acquire_installation_repo_locks(state, &installation.id).await?
    } else {
        Vec::new()
    };
    let (core_repo, frontend_repo, kitchen_repo, discovered_custom_nodes) =
        discover_repositories_for_installation(state, &installation, true).await?;
    let kitchen_runtime = kitchen::probe_kitchen_runtime(&installation).await?;
    state
        .db
        .set_kitchen_runtime(&installation.id, &kitchen_runtime)?;
    Ok(RegisterInstallationResult {
        installation,
        core_repo: core_repo.map(|repo| repo.repo),
        frontend_repo: frontend_repo.map(|repo| repo.repo),
        kitchen_repo: kitchen_repo.map(|repo| repo.repo),
        kitchen_runtime: Some(kitchen_runtime),
        discovered_custom_nodes: discovered_custom_nodes
            .into_iter()
            .map(|repo| repo.repo)
            .collect(),
        warnings: Vec::new(),
    })
}

#[tauri::command]
fn list_installations(state: State<'_, AppState>) -> Result<Vec<Installation>, String> {
    state.db.list_installations().map_err(|e| e.to_string())
}

async fn load_cached_installation_detail_response(
    state: &AppState,
    installation_id: &str,
) -> Result<InstallationDetail, String> {
    let mut detail = state
        .db
        .get_installation_detail(installation_id)
        .map_err(|e| e.to_string())?;
    detail.last_reconciled_at = detail.installation.last_reconciled_at.clone();
    detail.is_running = state
        .processes
        .is_running(installation_id)
        .await
        .map_err(|e| e.to_string())?;
    Ok(detail)
}

#[tauri::command]
async fn get_installation_detail(
    state: State<'_, AppState>,
    installation_id: String,
) -> Result<InstallationDetail, String> {
    load_cached_installation_detail_response(&state, &installation_id).await
}

#[tauri::command]
async fn reconcile_installation(
    state: State<'_, AppState>,
    installation_id: String,
) -> Result<InstallationDetail, String> {
    let background_work_lock = state.background_work_lock();
    let _background_work_guard = background_work_lock
        .try_lock()
        .map_err(|_| "cannot reconcile while repository operations are running".to_string())?;
    let mut detail = hydrate_installation_detail(&state, &installation_id, true)
        .await
        .map_err(|e| e.to_string())?;
    let reconciled_at = crate::util::now_rfc3339();
    state
        .db
        .mark_installation_reconciled(&installation_id, &reconciled_at)
        .map_err(|e| e.to_string())?;
    detail.installation.last_reconciled_at = Some(reconciled_at.clone());
    detail.last_reconciled_at = Some(reconciled_at);
    detail.is_running = state
        .processes
        .is_running(&installation_id)
        .await
        .map_err(|e| e.to_string())?;
    Ok(detail)
}

#[tauri::command]
async fn save_installation(
    state: State<'_, AppState>,
    input: SaveInstallationInput,
) -> Result<Installation, String> {
    let installation_lock = state.installation_lock(&input.installation_id).await;
    let _installation_guard = installation_lock.lock().await;
    let existing = state
        .db
        .get_installation(&input.installation_id)
        .map_err(|e| e.to_string())?
        .ok_or_else(|| "installation not found".to_string())?;
    let root = PathBuf::from(&existing.comfy_root);
    if !root.exists() || !root.is_dir() {
        return Err("installation root no longer exists".to_string());
    }
    let root = root.canonicalize().map_err(|e| e.to_string())?;
    let (python_string, detected_env_kind) = if let Some(python_input) = input.python_exe.as_deref()
    {
        let python =
            normalize_python_executable(&root, Some(python_input)).map_err(|e| e.to_string())?;
        (
            python.to_string_lossy().to_string(),
            detect_env_kind(&python),
        )
    } else {
        (
            existing.python_exe.clone(),
            existing.detected_env_kind.clone(),
        )
    };
    let launch_profile = if input.launch_profile.is_some() {
        normalize_launch_profile(&root, input.launch_profile).map_err(|e| e.to_string())?
    } else {
        existing.launch_profile.clone()
    };
    let custom_nodes_dir = PathBuf::from(&existing.custom_nodes_dir);
    let frontend_settings = if input.frontend_settings.is_some() {
        normalize_frontend_settings(&root, &custom_nodes_dir, input.frontend_settings)
            .map_err(|e| e.to_string())?
    } else {
        existing.frontend_settings.clone()
    };
    let installation = state
        .db
        .update_installation(
            &existing.id,
            &input.name,
            &python_string,
            launch_profile.as_ref(),
            frontend_settings.as_ref(),
            &detected_env_kind,
            is_git_repo(&root).await,
        )
        .map_err(|e| e.to_string())?;
    let _repo_guards = acquire_installation_repo_locks(&state, &installation.id)
        .await
        .map_err(|e| e.to_string())?;
    let _ = discover_repositories_for_installation(&state, &installation, true)
        .await
        .map_err(|e| e.to_string())?;
    let installation = state
        .db
        .get_installation(&installation.id)
        .map_err(|e| e.to_string())?
        .ok_or_else(|| "installation not found after save".to_string())?;
    Ok(installation)
}

#[tauri::command]
async fn delete_installation(
    state: State<'_, AppState>,
    input: DeleteInstallationInput,
) -> Result<(), String> {
    let installation = state
        .db
        .get_installation(&input.installation_id)
        .map_err(|e| e.to_string())?
        .ok_or_else(|| "installation not found".to_string())?;
    let lock = state.installation_lock(&installation.id).await;
    let _guard = lock.lock().await;
    let _repo_guards = acquire_installation_repo_locks(&state, &installation.id)
        .await
        .map_err(|e| e.to_string())?;
    if let Some(profile) = installation.launch_profile.as_ref() {
        match state.processes.stop(&installation.id, profile).await {
            Ok(_) => {}
            Err(_) => {
                state
                    .processes
                    .force_stop(&installation.id)
                    .await
                    .map_err(|e| e.to_string())?;
            }
        }
    } else {
        state
            .processes
            .force_stop(&installation.id)
            .await
            .map_err(|e| e.to_string())?;
    }
    state
        .db
        .delete_installation(&installation.id)
        .map_err(|e| e.to_string())
}

fn collect_local_dir_matches(
    expected_dir_names: &[String],
    dirs_by_name: &HashMap<String, Vec<String>>,
) -> Vec<String> {
    let mut matches = Vec::new();
    for expected_dir_name in expected_dir_names {
        if let Some(paths) = dirs_by_name.get(&expected_dir_name.to_ascii_lowercase()) {
            for path in paths {
                if !matches.iter().any(|existing| existing == path) {
                    matches.push(path.clone());
                }
            }
        }
    }
    matches
}

async fn collect_manager_custom_node_items(
    state: &AppState,
    installation: &Installation,
    query: Option<&str>,
    limit: usize,
) -> AppResult<Vec<ManagerRegistryCustomNode>> {
    let discovered_custom_nodes =
        discover_custom_node_repos_best_effort(state, installation).await?;

    let mut tracking_managed_dirs: HashMap<String, Vec<String>> = HashMap::new();
    let mut present_non_git_dirs: HashMap<String, Vec<String>> = HashMap::new();
    let custom_nodes_dir = PathBuf::from(&installation.custom_nodes_dir);
    if custom_nodes_dir.exists() {
        match std::fs::read_dir(&custom_nodes_dir) {
            Ok(entries) => {
                for entry in entries {
                    let entry = match entry {
                        Ok(entry) => entry,
                        Err(err) => {
                            eprintln!(
                                "failed to read an entry under {} during registry browsing: {}",
                                custom_nodes_dir.to_string_lossy(),
                                err
                            );
                            continue;
                        }
                    };
                    let path = entry.path();
                    if !path.is_dir() {
                        continue;
                    }
                    let Some(dir_name) = path.file_name().and_then(|value| value.to_str()) else {
                        continue;
                    };
                    let has_tracking = path.join(".tracking").is_file();
                    let has_git = has_git_marker(&path);
                    let key = dir_name.to_ascii_lowercase();
                    if has_git && is_git_repo(&path).await {
                        continue;
                    }
                    let path_string = path.to_string_lossy().to_string();
                    if has_tracking {
                        tracking_managed_dirs
                            .entry(key)
                            .or_default()
                            .push(path_string);
                    } else if !has_git {
                        present_non_git_dirs
                            .entry(key)
                            .or_default()
                            .push(path_string);
                    }
                }
            }
            Err(err) => {
                eprintln!(
                    "failed to scan custom_nodes directory {} during registry browsing: {}",
                    custom_nodes_dir.to_string_lossy(),
                    err
                );
            }
        }
    }

    let mut installed_by_remote: HashMap<String, Option<ManagedRepo>> = HashMap::new();
    for repo in discovered_custom_nodes {
        if let Some(remote) = repo
            .canonical_remote
            .as_deref()
            .and_then(canonicalize_remote)
        {
            let remote_aliases = state.manager_registry.remote_aliases(&remote).await;
            for alias in remote_aliases {
                match installed_by_remote.entry(alias) {
                    Entry::Vacant(slot) => {
                        slot.insert(Some(repo.clone()));
                    }
                    Entry::Occupied(mut slot) => {
                        let same_repo = slot
                            .get()
                            .as_ref()
                            .is_some_and(|existing| existing.id == repo.id);
                        if !same_repo {
                            slot.insert(None);
                        }
                    }
                }
            }
        }
    }

    let limit = limit.clamp(1, 10000);
    let entries = state
        .manager_registry
        .search_entries(query, usize::MAX)
        .await?;
    let mut items = Vec::with_capacity(entries.len());
    for entry in entries {
        let install_type = entry.install_type_label();
        let canonical_repo_url = entry.canonical_git_remote();
        let is_installable = install_type == "git-clone" && canonical_repo_url.is_some();
        let source_input = if is_installable {
            canonical_repo_url.clone()
        } else {
            entry.source_input()
        };
        let installed_state = canonical_repo_url
            .as_ref()
            .and_then(|remote| installed_by_remote.get(remote));
        let expected_dir_names = state.manager_registry.expected_dir_names_for_entry(&entry);
        let tracking_local_matches =
            collect_local_dir_matches(&expected_dir_names, &tracking_managed_dirs);
        let present_local_matches =
            collect_local_dir_matches(&expected_dir_names, &present_non_git_dirs);
        let (tracking_local_path, has_ambiguous_tracking_local_path) =
            match tracking_local_matches.len() {
                0 => (None, false),
                1 => (tracking_local_matches.into_iter().next(), false),
                _ => (None, true),
            };
        let (present_local_path, has_ambiguous_present_local_path) =
            match present_local_matches.len() {
                0 => (None, false),
                1 => (present_local_matches.into_iter().next(), false),
                _ => (None, true),
            };
        let installed = installed_state.and_then(|state| state.as_ref());
        let has_ambiguous_installation = matches!(installed_state, Some(None))
            || has_ambiguous_tracking_local_path
            || has_ambiguous_present_local_path;
        items.push(ManagerRegistryCustomNode {
            registry_id: entry.registry_id(),
            title: entry.title(),
            author: entry.author(),
            description: entry.description(),
            install_type: install_type.clone(),
            source_input,
            canonical_repo_url,
            is_installable,
            is_installed: installed_state.is_some() || tracking_local_path.is_some(),
            is_tracking_managed: tracking_local_path.is_some(),
            tracking_local_path,
            is_present_non_git: present_local_path.is_some(),
            present_local_path,
            has_ambiguous_installation,
            installed_repo_id: installed.map(|repo| repo.id.clone()),
            installed_display_name: installed.map(|repo| repo.display_name.clone()),
            installed_local_path: installed.map(|repo| repo.local_path.clone()),
        });
    }

    items.sort_by(|left, right| {
        right
            .is_installed
            .cmp(&left.is_installed)
            .then_with(|| {
                left.title
                    .to_ascii_lowercase()
                    .cmp(&right.title.to_ascii_lowercase())
            })
            .then_with(|| left.registry_id.cmp(&right.registry_id))
    });
    items.truncate(limit);
    Ok(items)
}

#[tauri::command]
async fn list_manager_custom_nodes(
    state: State<'_, AppState>,
    input: ListManagerCustomNodesInput,
) -> Result<Vec<ManagerRegistryCustomNode>, String> {
    let installation = state
        .db
        .get_installation(&input.installation_id)
        .map_err(|e| e.to_string())?
        .ok_or_else(|| "installation not found".to_string())?;

    collect_manager_custom_node_items(
        &state,
        &installation,
        input.query.as_deref(),
        input.limit.unwrap_or(1000),
    )
    .await
    .map_err(|e| e.to_string())
}

#[tauri::command]
async fn resolve_target(
    state: State<'_, AppState>,
    input: ResolveTargetInput,
) -> Result<ResolvedTarget, String> {
    let installation = state
        .db
        .get_installation(&input.installation_id)
        .map_err(|e| e.to_string())?
        .ok_or_else(|| "installation not found".to_string())?;
    resolve_target_for_context(
        &state,
        &installation,
        &input.kind,
        input.repo_id.as_deref(),
        &input.input,
    )
    .await
    .map_err(|e| e.to_string())
}

#[tauri::command]
async fn preview_repo_target(
    state: State<'_, AppState>,
    input: PreviewRepoTargetInput,
) -> Result<RepoActionPreview, String> {
    let installation = state
        .db
        .get_installation(&input.installation_id)
        .map_err(|e| e.to_string())?
        .ok_or_else(|| "installation not found".to_string())?;
    if let Some(repo_id) = input.repo_id.as_deref() {
        let repo = state
            .db
            .get_repo(repo_id)
            .map_err(|e| e.to_string())?
            .ok_or_else(|| "repo not found".to_string())?;
        if repo.installation_id != installation.id {
            return Err("repo does not belong to the selected installation".to_string());
        }
        let tracked_state = build_requested_tracked_state_for_input(
            &state,
            &installation,
            &repo,
            &input.input,
            input.clear_overlays.unwrap_or(false),
        )
        .await
        .map_err(|e| e.to_string())?;
        let repo_lock = state.repo_lock(&repo.id).await;
        let _guard = repo_lock.lock().await;
        preview_tracked_state_application(
            &state,
            &installation,
            &repo,
            &tracked_state,
            "Preview target",
        )
        .await
        .map_err(|e| e.to_string())
    } else {
        preview_resolved_install_target(&state, &installation, input.kind, &input.input)
            .await
            .map_err(|e| e.to_string())
    }
}

#[tauri::command]
async fn preview_tracked_repo_update(
    state: State<'_, AppState>,
    repo_id: String,
) -> Result<RepoActionPreview, String> {
    let repo = state
        .db
        .get_repo(&repo_id)
        .map_err(|e| e.to_string())?
        .ok_or_else(|| "repo not found".to_string())?;
    let installation = state
        .db
        .get_installation(&repo.installation_id)
        .map_err(|e| e.to_string())?
        .ok_or_else(|| "installation not found".to_string())?;
    let tracked_state = load_repo_tracked_state(&state, &installation, &repo)
        .await
        .map_err(|e| e.to_string())?
        .ok_or_else(|| "repo has no tracked target".to_string())?;
    let repo_lock = state.repo_lock(&repo.id).await;
    let _guard = repo_lock.lock().await;
    preview_tracked_state_application(
        &state,
        &installation,
        &repo,
        &tracked_state,
        "Preview update",
    )
    .await
    .map_err(|e| e.to_string())
}

#[tauri::command]
async fn patch_core(
    app: AppHandle,
    state: State<'_, AppState>,
    input: PatchCoreInput,
) -> Result<OperationStart, String> {
    let installation = state
        .db
        .get_installation(&input.installation_id)
        .map_err(|e| e.to_string())?
        .ok_or_else(|| "installation not found".to_string())?;
    let detail = state
        .db
        .get_installation_detail(&installation.id)
        .map_err(|e| e.to_string())?;
    let repo = detail
        .core_repo
        .ok_or_else(|| "core repository is not registered".to_string())?;
    let background_work_lock = state.background_work_lock();
    let _background_work_accept_guard = background_work_lock.lock().await;
    let op = state
        .db
        .create_operation(
            &installation.id,
            Some(&repo.id),
            OperationKind::PatchCore,
            Some(&input.input),
        )
        .map_err(|e| e.to_string())?;
    let op_id = op.id.clone();
    let state_handle = app.state::<AppState>().inner().clone();
    tauri::async_runtime::spawn(async move {
        let _ = run_patch_core(app, state_handle, installation, repo, input, op_id).await;
    });
    Ok(OperationStart {
        operation_id: op.id,
    })
}

async fn run_patch_core(
    app: AppHandle,
    state: AppState,
    installation: Installation,
    repo: ManagedRepo,
    input: PatchCoreInput,
    operation_id: String,
) -> AppResult<()> {
    let _background_work_guard = acquire_background_work_guard(&state).await;
    state.db.set_operation_running(&operation_id)?;
    let repo_lock = state.repo_lock(&repo.id).await;
    let _guard = repo_lock.lock().await;
    log_operation(
        &state,
        &app,
        &operation_id,
        "preflight",
        "info",
        "patching core repository",
    );
    let result = async {
        let checkpoint = apply_repo_target_update(
            &state,
            &app,
            &operation_id,
            &installation,
            &repo,
            &input.input,
            &input.dirty_repo_strategy,
            input.sync_dependencies,
            input.set_tracked_target,
        )
        .await?;
        maybe_restart_installation(
            &state,
            &app,
            &operation_id,
            &installation,
            input.restart_after_success,
        )
        .await?;
        state.db.finish_operation(
            &operation_id,
            OperationStatus::Succeeded,
            None,
            Some(&checkpoint.id),
        )?;
        log_operation(
            &state,
            &app,
            &operation_id,
            "done",
            "info",
            "core patch completed",
        );
        Ok::<(), AppError>(())
    }
    .await;
    if let Err(err) = result {
        state.db.finish_operation(
            &operation_id,
            OperationStatus::Failed,
            Some(&err.to_string()),
            None,
        )?;
        log_operation(
            &state,
            &app,
            &operation_id,
            "error",
            "error",
            err.to_string(),
        );
        return Err(err);
    }
    Ok(())
}

#[tauri::command]
async fn install_or_patch_frontend(
    app: AppHandle,
    state: State<'_, AppState>,
    input: PatchFrontendInput,
) -> Result<OperationStart, String> {
    let installation_lock = state.installation_lock(&input.installation_id).await;
    let _installation_guard = installation_lock.lock().await;
    let mut installation = state
        .db
        .get_installation(&input.installation_id)
        .map_err(|e| e.to_string())?
        .ok_or_else(|| "installation not found".to_string())?;
    let mut detail = state
        .db
        .get_installation_detail(&installation.id)
        .map_err(|e| e.to_string())?;
    let frontend_settings_missing = installation
        .frontend_settings
        .as_ref()
        .map_or(true, |settings| settings.repo_root.trim().is_empty());
    if frontend_settings_missing {
        let frontend_settings = default_frontend_settings_for_installation(
            &installation,
            detail
                .frontend_repo
                .as_ref()
                .map(|repo| Path::new(&repo.local_path)),
        )
        .map_err(|e| e.to_string())?;
        installation = state
            .db
            .update_installation(
                &installation.id,
                &installation.name,
                &installation.python_exe,
                installation.launch_profile.as_ref(),
                Some(&frontend_settings),
                &installation.detected_env_kind,
                installation.is_git_repo,
            )
            .map_err(|e| e.to_string())?;
        detail = state
            .db
            .get_installation_detail(&installation.id)
            .map_err(|e| e.to_string())?;
    }
    let repo_id = detail.frontend_repo.as_ref().map(|repo| repo.id.as_str());
    let operation_kind = if detail.frontend_repo.is_some() {
        OperationKind::PatchFrontend
    } else {
        OperationKind::InstallFrontend
    };
    let background_work_lock = state.background_work_lock();
    let _background_work_accept_guard = background_work_lock.lock().await;
    let op = state
        .db
        .create_operation(
            &installation.id,
            repo_id,
            operation_kind,
            Some(&input.input),
        )
        .map_err(|e| e.to_string())?;
    let op_id = op.id.clone();
    let state_handle = app.state::<AppState>().inner().clone();
    tauri::async_runtime::spawn(async move {
        let _ = run_install_or_patch_frontend(app, state_handle, installation, input, op_id).await;
    });
    Ok(OperationStart {
        operation_id: op.id,
    })
}

async fn run_install_or_patch_frontend(
    app: AppHandle,
    state: AppState,
    installation: Installation,
    input: PatchFrontendInput,
    operation_id: String,
) -> AppResult<()> {
    let _background_work_guard = acquire_background_work_guard(&state).await;
    state.db.set_operation_running(&operation_id)?;
    let installation_lock = state.installation_lock(&installation.id).await;
    let _installation_guard = installation_lock.lock().await;
    log_operation(
        &state,
        &app,
        &operation_id,
        "preflight",
        "info",
        "installing or patching managed frontend",
    );
    let result = async {
        let restore_replaced_path = |backup_path: &Path, target_path: &Path| -> AppResult<()> {
            if target_path.exists() {
                if target_path.is_dir() {
                    std::fs::remove_dir_all(target_path)?;
                } else {
                    std::fs::remove_file(target_path)?;
                }
            }
            std::fs::rename(backup_path, target_path)?;
            Ok(())
        };
        let frontend_settings = installation.frontend_settings.as_ref().ok_or_else(|| {
            AppError::InvalidInput(
                "configure a managed frontend repo root in installation settings first"
                    .to_string(),
            )
        })?;
        let target_path = PathBuf::from(&frontend_settings.repo_root);
        let detail = state.db.get_installation_detail(&installation.id)?;
        validate_frontend_restart_preconditions(
            frontend_settings,
            state.processes.is_running(&installation.id).await?,
            input.sync_dependencies,
            input.restart_after_success,
        )?;
        let mut replaced_backup_path: Option<PathBuf> = None;
        let mut rollback_repo_id: Option<String> = None;
        let mut rollback_checkpoint_id: Option<String> = None;

        let result = async {
            let resolved = resolve_target_for_context(
                &state,
                &installation,
                &RepoKind::Frontend,
                detail.frontend_repo.as_ref().map(|repo| repo.id.as_str()),
                &input.input,
            )
            .await?;
            let resolved_remote = canonical_target_remote(&resolved)?;

            if target_path.exists() {
                let mut existing_git_repo = false;
                if is_git_repo(&target_path).await {
                    let status = inspect_repo(&target_path).await?;
                    let existing_remote = status.origin_url.as_deref().and_then(canonicalize_remote);
                    if existing_remote.as_deref() == Some(resolved_remote.as_str()) {
                        log_operation(
                            &state,
                            &app,
                            &operation_id,
                            "preflight",
                            "info",
                            format!(
                                "reusing managed frontend directory {}",
                                target_path.to_string_lossy()
                            ),
                        );
                        state.db.unignore_repo_path(
                            &installation.id,
                            &target_path.to_string_lossy(),
                        )?;
                        let repo = state.db.upsert_repo(
                            &installation.id,
                            RepoKind::Frontend,
                            "ComfyUI Frontend",
                            &target_path.to_string_lossy(),
                            status.origin_url.as_deref(),
                            status.head_sha.as_deref(),
                            status.branch.as_deref(),
                            status.is_detached,
                            repo_has_tracked_local_changes(&status),
                        )?;
                        let repo_lock = state.repo_lock(&repo.id).await;
                        let _guard = repo_lock.lock().await;
                        let tracked_state = build_requested_tracked_state_for_input(
                            &state,
                            &installation,
                            &repo,
                            &input.input,
                            false,
                        )
                        .await?;
                        let checkpoint = apply_repo_tracking_state(
                            &state,
                            &app,
                            &operation_id,
                            &installation,
                            &repo,
                            &tracked_state,
                            &input.dirty_repo_strategy,
                            input.sync_dependencies,
                            input.set_tracked_target,
                        )
                        .await?;
                        maybe_restart_installation(
                            &state,
                            &app,
                            &operation_id,
                            &installation,
                            input.restart_after_success,
                        )
                        .await?;
                        state.db.finish_operation(
                            &operation_id,
                            OperationStatus::Succeeded,
                            None,
                            Some(&checkpoint.id),
                        )?;
                        log_operation(
                            &state,
                            &app,
                            &operation_id,
                            "done",
                            "info",
                            "frontend patch completed",
                        );
                        return Ok::<(), AppError>(());
                    }
                    existing_git_repo = true;
                }

                match input.existing_repo_conflict_strategy {
                    ExistingRepoConflictStrategy::Abort => {
                        return Err(AppError::Conflict(
                            if existing_git_repo {
                                "managed frontend repo root already contains a different git repository"
                                    .to_string()
                            } else {
                                "managed frontend repo root already exists and is not a git repository"
                                    .to_string()
                            },
                        ));
                    }
                    ExistingRepoConflictStrategy::InstallWithSuffix => {
                        return Err(AppError::Conflict(
                            "managed frontend repo root is fixed; choose Replace or configure a different frontend repo root in installation settings"
                                .to_string(),
                        ));
                    }
                    ExistingRepoConflictStrategy::Replace => {
                        let backup_root = installation_retained_backup_root(&installation, "frontend");
                        std::fs::create_dir_all(&backup_root)?;
                        let backup_path = choose_tracking_backup_path(&target_path, &backup_root);
                        log_operation(
                            &state,
                            &app,
                            &operation_id,
                            "preflight",
                            "info",
                            format!(
                                "creating retained backup of existing frontend path {} at {} before replacement",
                                target_path.to_string_lossy(),
                                backup_path.to_string_lossy()
                            ),
                        );
                        std::fs::rename(&target_path, &backup_path)?;
                        replaced_backup_path = Some(backup_path);
                    }
                }
            } else {
                log_operation(
                    &state,
                    &app,
                    &operation_id,
                    "preflight",
                    "info",
                    format!(
                        "selected managed frontend directory {}",
                        target_path.to_string_lossy()
                    ),
                );
            }

            log_operation(
                &state,
                &app,
                &operation_id,
                "clone",
                "info",
                format!("cloning {}", resolved.canonical_repo_url),
            );
            clone_repo(&resolved.fetch_url, &target_path).await?;
            let status = inspect_repo(&target_path).await?;
            state.db.unignore_repo_path(
                &installation.id,
                &target_path.to_string_lossy(),
            )?;
            let repo = state.db.upsert_repo(
                &installation.id,
                RepoKind::Frontend,
                "ComfyUI Frontend",
                &target_path.to_string_lossy(),
                status.origin_url.as_deref(),
                status.head_sha.as_deref(),
                status.branch.as_deref(),
                status.is_detached,
                repo_has_tracked_local_changes(&status),
            )?;
            if replaced_backup_path.is_some() {
                rollback_repo_id = Some(repo.id.clone());
            }
            let repo_lock = state.repo_lock(&repo.id).await;
            let _guard = repo_lock.lock().await;
            let tracked_state = build_requested_tracked_state_for_input(
                &state,
                &installation,
                &repo,
                &input.input,
                false,
            )
            .await?;
            let checkpoint = apply_repo_tracking_state(
                &state,
                &app,
                &operation_id,
                &installation,
                &repo,
                &tracked_state,
                &DirtyRepoStrategy::Abort,
                input.sync_dependencies,
                input.set_tracked_target,
            )
            .await?;
            if replaced_backup_path.is_some() {
                rollback_checkpoint_id = Some(checkpoint.id.clone());
            }
            maybe_restart_installation(
                &state,
                &app,
                &operation_id,
                &installation,
                input.restart_after_success,
            )
            .await?;
            state.db.finish_operation(
                &operation_id,
                OperationStatus::Succeeded,
                None,
                Some(&checkpoint.id),
            )?;
            log_operation(
                &state,
                &app,
                &operation_id,
                "done",
                "info",
                "frontend install completed",
            );
            if let Some(backup_path) = replaced_backup_path.as_ref() {
                log_operation(
                    &state,
                    &app,
                    &operation_id,
                    "done",
                    "info",
                    format!(
                        "replaced frontend source was preserved at {}. Review and manually migrate any local data from that backup before deleting it.",
                        backup_path.to_string_lossy()
                    ),
                );
            }
            Ok::<(), AppError>(())
        }
        .await;

        if let Err(err) = result {
            if let Some(backup_path) = replaced_backup_path.as_ref() {
                if let Err(restore_err) = restore_replaced_path(backup_path, &target_path) {
                    log_operation(
                        &state,
                        &app,
                        &operation_id,
                        "error",
                        "error",
                        format!(
                            "failed to restore frontend backup {} after install error: {}",
                            backup_path.to_string_lossy(),
                            restore_err
                        ),
                    );
                } else {
                    log_operation(
                        &state,
                        &app,
                        &operation_id,
                        "preflight",
                        "warn",
                        format!(
                            "restored frontend backup {} after install error",
                            backup_path.to_string_lossy()
                        ),
                    );
                }
            }
            if let Some(checkpoint_id) = rollback_checkpoint_id.as_ref() {
                if let Err(db_err) = state.db.delete_checkpoint(checkpoint_id) {
                    log_operation(
                        &state,
                        &app,
                        &operation_id,
                        "error",
                        "error",
                        format!(
                            "failed to delete rollback checkpoint {}: {}",
                            checkpoint_id, db_err
                        ),
                    );
                }
            }
            if let Some(repo_id) = rollback_repo_id.as_ref() {
                if let Err(db_err) = state.db.delete_repo(repo_id) {
                    log_operation(
                        &state,
                        &app,
                        &operation_id,
                        "error",
                        "error",
                        format!("failed to delete rollback repo {}: {}", repo_id, db_err),
                    );
                }
            }
            return Err(err);
        }

        Ok::<(), AppError>(())
    }
    .await;

    if let Err(err) = result {
        state.db.finish_operation(
            &operation_id,
            OperationStatus::Failed,
            Some(&err.to_string()),
            None,
        )?;
        log_operation(
            &state,
            &app,
            &operation_id,
            "error",
            "error",
            err.to_string(),
        );
        return Err(err);
    }
    Ok(())
}

#[tauri::command]
fn get_kitchen_build_settings(
    state: State<'_, AppState>,
    installation_id: String,
) -> Result<KitchenBuildSettings, String> {
    state.db.get_kitchen_build_settings(&installation_id).map_err(|error| error.to_string())
}

#[tauri::command]
async fn save_kitchen_build_settings(
    state: State<'_, AppState>,
    installation_id: String,
    settings: KitchenBuildSettings,
) -> Result<(), String> {
    settings.validate()?;
    let lock = state.installation_lock(&installation_id).await;
    let _guard = lock.try_lock().map_err(|_| "a repository operation is running for this installation".to_string())?;
    state.db.get_installation(&installation_id).map_err(|error| error.to_string())?
        .ok_or_else(|| "installation not found".to_string())?;
    state.db.set_kitchen_build_settings(&installation_id, &settings).map_err(|error| error.to_string())
}

#[tauri::command]
async fn manage_kitchen_build_cache(
    state: State<'_, AppState>,
    installation_id: String,
    action: String,
) -> Result<serde_json::Value, String> {
    if !matches!(action.as_str(), "status" | "clear-wheels" | "clear-compiler" | "install-compiler") {
        return Err("unknown Kitchen cache action".to_string());
    }
    let lock = state.installation_lock(&installation_id).await;
    let _guard = lock.try_lock().map_err(|_| "a repository operation is running for this installation".to_string())?;
    let installation = state.db.get_installation(&installation_id).map_err(|error| error.to_string())?
        .ok_or_else(|| "installation not found".to_string())?;
    kitchen::manage_build_cache(&installation, &action).await.map_err(|error| error.to_string())
}

#[tauri::command]
async fn install_or_patch_kitchen(
    app: AppHandle,
    state: State<'_, AppState>,
    input: PatchKitchenInput,
) -> Result<OperationStart, String> {
    let installation = state
        .db
        .get_installation(&input.installation_id)
        .map_err(|e| e.to_string())?
        .ok_or_else(|| "installation not found".to_string())?;
    let detail = state
        .db
        .get_installation_detail(&installation.id)
        .map_err(|e| e.to_string())?;
    let operation_kind = if detail.kitchen_repo.is_some() {
        OperationKind::PatchKitchen
    } else {
        OperationKind::InstallKitchen
    };
    let background_work_lock = state.background_work_lock();
    let _background_work_accept_guard = background_work_lock.lock().await;
    let op = state
        .db
        .create_operation(
            &installation.id,
            detail.kitchen_repo.as_ref().map(|repo| repo.id.as_str()),
            operation_kind,
            Some(&input.input),
        )
        .map_err(|e| e.to_string())?;
    let op_id = op.id.clone();
    let state_handle = app.state::<AppState>().inner().clone();
    tauri::async_runtime::spawn(async move {
        let _ = run_install_or_patch_kitchen(app, state_handle, installation, input, op_id).await;
    });
    Ok(OperationStart {
        operation_id: op.id,
    })
}

async fn run_install_or_patch_kitchen(
    app: AppHandle,
    state: AppState,
    installation: Installation,
    input: PatchKitchenInput,
    operation_id: String,
) -> AppResult<()> {
    let _background_work_guard = acquire_background_work_guard(&state).await;
    state.db.set_operation_running(&operation_id)?;
    let installation_lock = state.installation_lock(&installation.id).await;
    let _installation_guard = installation_lock.lock().await;
    let mut replaced_backup_path: Option<PathBuf> = None;
    let mut created_repo_id: Option<String> = None;
    let mut created_target_path = false;
    let mut source_apply_completed = false;
    let result = async {
        let target_path = kitchen::default_kitchen_path(&installation);
        let detail = state.db.get_installation_detail(&installation.id)?;
        let resolved = resolve_target_for_context(
            &state,
            &installation,
            &RepoKind::Kitchen,
            detail.kitchen_repo.as_ref().map(|repo| repo.id.as_str()),
            &input.input,
        )
        .await?;
        let resolved_remote = canonical_target_remote(&resolved)?;
        let expected_remote = canonicalize_remote(kitchen::DEFAULT_KITCHEN_REPO_URL)
            .ok_or_else(|| AppError::InvalidInput("invalid built-in Comfy Kitchen repository URL".to_string()))?;
        if resolved_remote != expected_remote {
            return Err(AppError::Conflict(format!(
                "Comfy Kitchen source management only accepts targets from {}; resolved target belongs to {}",
                expected_remote, resolved_remote
            )));
        }

        let apply_existing = async {
            if !target_path.exists() || !is_git_repo(&target_path).await {
                return Ok::<Option<RepoCheckpoint>, AppError>(None);
            }
            let status = inspect_repo(&target_path).await?;
            let existing_remote = status.origin_url.as_deref().and_then(canonicalize_remote);
            if existing_remote.as_deref() != Some(expected_remote.as_str()) {
                return Ok(None);
            }
            state
                .db
                .unignore_repo_path(&installation.id, &target_path.to_string_lossy())?;
            let repo = state.db.upsert_repo(
                &installation.id,
                RepoKind::Kitchen,
                "Comfy Kitchen",
                &target_path.to_string_lossy(),
                status.origin_url.as_deref(),
                status.head_sha.as_deref(),
                status.branch.as_deref(),
                status.is_detached,
                repo_has_tracked_local_changes(&status),
            )?;
            let repo_lock = state.repo_lock(&repo.id).await;
            let _guard = repo_lock.lock().await;
            let tracked_state = build_requested_tracked_state_for_input(
                &state,
                &installation,
                &repo,
                &input.input,
                false,
            )
            .await?;
            let checkpoint = apply_repo_tracking_state(
                &state,
                &app,
                &operation_id,
                &installation,
                &repo,
                &tracked_state,
                &input.dirty_repo_strategy,
                false,
                input.set_tracked_target,
            )
            .await?;
            Ok(Some(checkpoint))
        }
        .await?;

        let checkpoint = if let Some(checkpoint) = apply_existing {
            checkpoint
        } else {
            if target_path.exists() {
                if detail
                    .kitchen_repo
                    .as_ref()
                    .is_some_and(|repo| repo.local_path == target_path.to_string_lossy().as_ref())
                {
                    return Err(AppError::Conflict(
                        "the configured Kitchen source path is already tracked but does not match the official Comfy Kitchen remote; repair or untrack it before replacement"
                            .to_string(),
                    ));
                }
                match input.existing_repo_conflict_strategy {
                    ExistingRepoConflictStrategy::Abort => {
                        return Err(AppError::Conflict(
                            "the managed Comfy Kitchen source path already exists and is not the expected repository"
                                .to_string(),
                        ));
                    }
                    ExistingRepoConflictStrategy::InstallWithSuffix => {
                        return Err(AppError::Conflict(
                            "the managed Comfy Kitchen source path is fixed; Install with suffix is not supported"
                                .to_string(),
                        ));
                    }
                    ExistingRepoConflictStrategy::Replace => {
                        let backup_root = installation_retained_backup_root(&installation, "kitchen");
                        std::fs::create_dir_all(&backup_root)?;
                        let backup_path = choose_tracking_backup_path(&target_path, &backup_root);
                        std::fs::rename(&target_path, &backup_path)?;
                        replaced_backup_path = Some(backup_path);
                    }
                }
            }
            log_operation(
                &state,
                &app,
                &operation_id,
                "clone",
                "info",
                format!("cloning {}", resolved.canonical_repo_url),
            );
            // The target did not exist when this operation reached clone (or was
            // moved to the retained backup above), so cleanup may safely remove
            // anything clone creates here if source application fails.
            created_target_path = true;
            clone_repo(&resolved.fetch_url, &target_path).await?;
            let status = inspect_repo(&target_path).await?;
            state
                .db
                .unignore_repo_path(&installation.id, &target_path.to_string_lossy())?;
            let repo = state.db.upsert_repo(
                &installation.id,
                RepoKind::Kitchen,
                "Comfy Kitchen",
                &target_path.to_string_lossy(),
                status.origin_url.as_deref(),
                status.head_sha.as_deref(),
                status.branch.as_deref(),
                status.is_detached,
                repo_has_tracked_local_changes(&status),
            )?;
            created_repo_id = Some(repo.id.clone());
            let repo_lock = state.repo_lock(&repo.id).await;
            let _guard = repo_lock.lock().await;
            let tracked_state = build_requested_tracked_state_for_input(
                &state,
                &installation,
                &repo,
                &input.input,
                false,
            )
            .await?;
            let checkpoint = apply_repo_tracking_state(
                &state,
                &app,
                &operation_id,
                &installation,
                &repo,
                &tracked_state,
                &DirtyRepoStrategy::Abort,
                false,
                input.set_tracked_target,
            )
            .await?;
            source_apply_completed = true;
            checkpoint
        };

        maybe_restart_installation(
            &state,
            &app,
            &operation_id,
            &installation,
            input.restart_after_success,
        )
        .await?;
        state.db.finish_operation(
            &operation_id,
            OperationStatus::Succeeded,
            None,
            Some(&checkpoint.id),
        )?;
        if let Some(backup) = replaced_backup_path.as_ref() {
            log_operation(
                &state,
                &app,
                &operation_id,
                "done",
                "info",
                format!(
                    "replaced path was preserved at {}; review it before deleting the backup",
                    backup.to_string_lossy()
                ),
            );
        }
        log_operation(
            &state,
            &app,
            &operation_id,
            "done",
            "info",
            "Comfy Kitchen source install/patch completed",
        );
        Ok::<(), AppError>(())
    }
    .await;

    if let Err(err) = result {
        let mut cleanup_errors = Vec::new();
        if created_target_path && !source_apply_completed {
            if let Some(repo_id) = created_repo_id.as_deref() {
                match state.db.list_checkpoints(repo_id) {
                    Ok(checkpoints) => {
                        for checkpoint in checkpoints
                            .into_iter()
                            .filter(|checkpoint| checkpoint.operation_id == operation_id)
                        {
                            if let Err(cleanup_error) = state.db.delete_checkpoint(&checkpoint.id) {
                                cleanup_errors.push(format!(
                                    "failed to delete failed Kitchen checkpoint {}: {}",
                                    checkpoint.id, cleanup_error
                                ));
                            }
                        }
                    }
                    Err(cleanup_error) => cleanup_errors.push(format!(
                        "failed to enumerate failed Kitchen checkpoints: {}",
                        cleanup_error
                    )),
                }
                if let Err(cleanup_error) = state.db.delete_repo(repo_id) {
                    cleanup_errors.push(format!(
                        "failed to delete failed Kitchen repo state {}: {}",
                        repo_id, cleanup_error
                    ));
                }
            }
            let target_path = kitchen::default_kitchen_path(&installation);
            if target_path.exists() {
                if let Err(cleanup_error) = remove_path_with_retries(&target_path).await {
                    cleanup_errors.push(format!(
                        "failed to remove Kitchen checkout created by the failed operation: {}",
                        cleanup_error
                    ));
                }
            }
            if let Some(backup_path) = replaced_backup_path.as_ref() {
                if !target_path.exists() {
                    if let Err(cleanup_error) = std::fs::rename(backup_path, &target_path) {
                        cleanup_errors.push(format!(
                            "failed to restore retained Kitchen path {}: {}",
                            backup_path.to_string_lossy(),
                            cleanup_error
                        ));
                    } else {
                        log_operation(
                            &state,
                            &app,
                            &operation_id,
                            "rollback",
                            "warn",
                            format!(
                                "restored retained Kitchen path {} after failed source installation",
                                backup_path.to_string_lossy()
                            ),
                        );
                    }
                }
            }
        }

        let final_error = if cleanup_errors.is_empty() {
            err
        } else {
            AppError::Io(format!(
                "{}; additionally failed to clean up the failed Kitchen installation: {}",
                err,
                cleanup_errors.join("; ")
            ))
        };
        state.db.finish_operation(
            &operation_id,
            OperationStatus::Failed,
            Some(&final_error.to_string()),
            None,
        )?;
        log_operation(
            &state,
            &app,
            &operation_id,
            "error",
            "error",
            final_error.to_string(),
        );
        return Err(final_error);
    }
    Ok(())
}

async fn create_kitchen_runtime_checkpoint(
    state: &AppState,
    installation: &Installation,
    repo: &ManagedRepo,
    operation_id: &str,
) -> AppResult<RepoCheckpoint> {
    if repo.kind != RepoKind::Kitchen {
        return Err(AppError::InvalidInput(
            "Kitchen runtime checkpoint requires a Kitchen repository".to_string(),
        ));
    }
    let path = Path::new(&repo.local_path);
    let checkpoint = create_checkpoint_if_needed(
        state,
        installation,
        repo,
        None,
        operation_id,
        &DirtyRepoStrategy::Stash,
    )
    .await?;

    // Restore ComfyUI Kitchen does not mutate the source checkout. If the user
    // has local work, retain an immutable recovery stash in the checkpoint but
    // immediately put the worktree back exactly where the user left it.
    if checkpoint.stash_created {
        let stash_ref = checkpoint.stash_ref.as_deref().ok_or_else(|| {
            AppError::Git(
                "Kitchen runtime checkpoint recorded a stash without its recovery reference"
                    .to_string(),
            )
        })?;
        if let Err(apply_error) = apply_stash_keep(path, stash_ref).await {
            let compensation = async {
                reset_hard(path, &checkpoint.old_head_sha).await?;
                let status = inspect_repo(path).await?;
                if !status.untracked_files.is_empty() {
                    clean_untracked_paths(path, &status.untracked_files).await?;
                }
                apply_stash_keep(path, stash_ref).await?;
                Ok::<(), AppError>(())
            }
            .await;
            return match compensation {
                Ok(()) => Err(apply_error),
                Err(compensation_error) => Err(AppError::Git(format!(
                    "{apply_error}; additionally failed to restore the Kitchen worktree from its retained checkpoint stash: {compensation_error}"
                ))),
            };
        }
    }
    Ok(checkpoint)
}

#[tauri::command]
async fn restore_comfy_managed_kitchen(
    app: AppHandle,
    state: State<'_, AppState>,
    input: RestoreComfyManagedKitchenInput,
) -> Result<OperationStart, String> {
    let repo = state
        .db
        .get_repo(&input.repo_id)
        .map_err(|e| e.to_string())?
        .ok_or_else(|| "repo not found".to_string())?;
    if repo.kind != RepoKind::Kitchen {
        return Err("selected repo is not Comfy Kitchen".to_string());
    }
    let installation = state
        .db
        .get_installation(&repo.installation_id)
        .map_err(|e| e.to_string())?
        .ok_or_else(|| "installation not found".to_string())?;
    let background_work_lock = state.background_work_lock();
    let _background_work_accept_guard = background_work_lock.lock().await;
    let op = state
        .db
        .create_operation(
            &installation.id,
            Some(&repo.id),
            OperationKind::RestoreComfyManagedKitchen,
            None,
        )
        .map_err(|e| e.to_string())?;
    let op_id = op.id.clone();
    let state_handle = app.state::<AppState>().inner().clone();
    tauri::async_runtime::spawn(async move {
        let _ =
            run_restore_comfy_managed_kitchen(app, state_handle, installation, repo, input, op_id)
                .await;
    });
    Ok(OperationStart {
        operation_id: op.id,
    })
}

async fn run_restore_comfy_managed_kitchen(
    app: AppHandle,
    state: AppState,
    installation: Installation,
    repo: ManagedRepo,
    input: RestoreComfyManagedKitchenInput,
    operation_id: String,
) -> AppResult<()> {
    let _background_work_guard = acquire_background_work_guard(&state).await;
    state.db.set_operation_running(&operation_id)?;
    let repo_lock = state.repo_lock(&repo.id).await;
    let _guard = repo_lock.lock().await;
    let result = async {
        let checkpoint = create_kitchen_runtime_checkpoint(
            &state,
            &installation,
            &repo,
            &operation_id,
        )
        .await?;
        log_operation(
            &state,
            &app,
            &operation_id,
            "checkpoint",
            "info",
            format!(
                "checkpoint {} created before returning Kitchen runtime ownership to ComfyUI",
                checkpoint.id
            ),
        );

        let mutation = async {
            restore_comfy_requirement_for_repo(
                &state,
                &app,
                &operation_id,
                &installation,
                &repo,
            )
            .await?;
            // Returning runtime ownership to ComfyUI is a durable state transition.
            // Clear the tracked source target as well as materialization provenance so
            // Update all cannot silently reactivate the source override later. The
            // checkout remains on disk and can be explicitly adopted again through
            // Install / Patch source.
            state.db.set_repo_tracked_state(&repo.id, None, None)?;
            refresh_repo_state(&state, &repo.id).await?;
            Ok::<(), AppError>(())
        }
        .await;

        if let Err(error) = mutation {
            let restore_result = restore_checkpoint_with_kitchen_runtime(
                &state,
                &app,
                &operation_id,
                &installation,
                &repo,
                &checkpoint,
                true,
                true,
                None,
            )
            .await;
            return match restore_result {
                Ok(()) => Err(error),
                Err(restore_error) => Err(restore_checkpoint_error(error, restore_error)),
            };
        }

        maybe_restart_installation(
            &state,
            &app,
            &operation_id,
            &installation,
            input.restart_after_success,
        )
        .await?;
        state.db.finish_operation(
            &operation_id,
            OperationStatus::Succeeded,
            None,
            Some(&checkpoint.id),
        )?;
        log_operation(
            &state,
            &app,
            &operation_id,
            "done",
            "info",
            "restored the ComfyUI-managed comfy-kitchen requirement and deactivated tracked source override management",
        );
        Ok::<(), AppError>(())
    }
    .await;
    if let Err(err) = result {
        state.db.finish_operation(
            &operation_id,
            OperationStatus::Failed,
            Some(&err.to_string()),
            None,
        )?;
        log_operation(
            &state,
            &app,
            &operation_id,
            "error",
            "error",
            err.to_string(),
        );
        return Err(err);
    }
    Ok(())
}

struct CustomNodeInstallRunResult {
    checkpoint_id: String,
    done_message: &'static str,
}

async fn execute_install_or_patch_custom_node(
    app: &AppHandle,
    state: &AppState,
    installation: &Installation,
    input: &PatchCustomNodeInput,
    operation_id: &str,
) -> AppResult<CustomNodeInstallRunResult> {
    let restore_tracking_backup = |backup_path: &Path, target_path: &Path| -> AppResult<()> {
        if target_path.exists() {
            std::fs::remove_dir_all(target_path)?;
        }
        std::fs::rename(backup_path, target_path)?;
        Ok(())
    };
    let mut tracking_backup_path: Option<PathBuf> = None;
    let mut tracking_target_path: Option<PathBuf> = None;
    let mut rollback_repo_id: Option<String> = None;
    let mut rollback_checkpoint_id: Option<String> = None;
    let result = async {
        let resolved = resolve_target_for_context(
            state,
            installation,
            &RepoKind::CustomNode,
            None,
            &input.input,
        )
        .await?;
        let custom_nodes_dir = PathBuf::from(&installation.custom_nodes_dir);
        let existing_repo_match =
            find_existing_custom_node_repo_by_remote(state, installation, &resolved).await?;
        if let (Some(requested), Some(repo)) = (
            input
                .target_local_dir_name
                .as_deref()
                .map(str::trim)
                .filter(|value| !value.is_empty()),
            existing_repo_match.as_ref(),
        ) {
            let existing_name = Path::new(&repo.local_path)
                .file_name()
                .and_then(|value| value.to_str());
            if existing_name != Some(requested) {
                return Err(AppError::Conflict(format!(
                    "matching repo already exists at {}; refusing to ignore requested directory {}",
                    repo.local_path, requested
                )));
            }
        }
        let requested_dir_name = match input
            .target_local_dir_name
            .clone()
            .filter(|value| !value.trim().is_empty())
        {
            Some(value) => value,
            None => match existing_repo_match.as_ref() {
                Some(repo) => Path::new(&repo.local_path)
                    .file_name()
                    .and_then(|value| value.to_str())
                    .unwrap_or(&resolved.suggested_local_dir_name)
                    .to_string(),
                None => preferred_custom_node_dir_name(state, &resolved).await,
            },
        };
        let base_dir_name = validate_custom_node_dir_name(&requested_dir_name)?;
        let mut target_path = existing_repo_match
            .as_ref()
            .map(|repo| PathBuf::from(&repo.local_path))
            .unwrap_or_else(|| join_custom_node_path(&custom_nodes_dir, &base_dir_name));

        if let Some(repo) = existing_repo_match.as_ref() {
            log_operation(
                state,
                app,
                operation_id,
                "preflight",
                "info",
                format!("reusing existing custom node directory {}", repo.local_path),
            );
        } else {
            log_operation(
                state,
                app,
                operation_id,
                "preflight",
                "info",
                format!("selected custom node directory {}", target_path.to_string_lossy()),
            );
        }

        if target_path.exists() {
            if is_git_repo(&target_path).await {
                let status = inspect_repo(&target_path).await?;
                ensure_remote_matches(status.origin_url.as_deref(), &resolved)?;
                state.db.unignore_repo_path(
                    &installation.id,
                    &target_path.to_string_lossy(),
                )?;
                let repo = state.db.upsert_repo(
                    &installation.id,
                    RepoKind::CustomNode,
                    target_path
                        .file_name()
                        .and_then(|v| v.to_str())
                        .unwrap_or("custom-node"),
                    &target_path.to_string_lossy(),
                    status.origin_url.as_deref(),
                    status.head_sha.as_deref(),
                    status.branch.as_deref(),
                    status.is_detached,
                    repo_has_tracked_local_changes(&status),
                )?;
                let repo_lock = state.repo_lock(&repo.id).await;
                let _guard = repo_lock.lock().await;
                let tracked_state = build_requested_tracked_state_for_input(
                    state,
                    installation,
                    &repo,
                    &input.input,
                    false,
                )
                .await?;
                let checkpoint = apply_repo_tracking_state(
                    state,
                    app,
                    operation_id,
                    installation,
                    &repo,
                    &tracked_state,
                    &input.dirty_repo_strategy,
                    input.sync_dependencies,
                    input.set_tracked_target,
                )
                .await?;
                maybe_restart_installation(
                    state,
                    app,
                    operation_id,
                    installation,
                    input.restart_after_success,
                )
                .await?;
                return Ok::<CustomNodeInstallRunResult, AppError>(CustomNodeInstallRunResult {
                    checkpoint_id: checkpoint.id.clone(),
                    done_message: "custom node patch completed",
                });
            }

            if is_tracking_managed_dir(&target_path).await {
                if !input.adopt_tracking_install {
                    return Err(AppError::Conflict(
                        "target custom node directory is a tracking-managed install; enable tracking adoption to replace it with a managed git clone"
                            .to_string(),
                    ));
                }
                let backup_root = installation_retained_backup_root(installation, "custom_nodes");
                std::fs::create_dir_all(&backup_root)?;
                let backup_path = choose_tracking_backup_path(&target_path, &backup_root);
                log_operation(
                    state,
                    app,
                    operation_id,
                    "preflight",
                    "info",
                    format!(
                        "creating retained backup of tracking-managed install {} at {} before adopting it as a git repo",
                        target_path.to_string_lossy(),
                        backup_path.to_string_lossy()
                    ),
                );
                std::fs::rename(&target_path, &backup_path)?;
                tracking_target_path = Some(target_path.clone());
                tracking_backup_path = Some(backup_path);
            } else {
                match input.existing_repo_conflict_strategy {
                    ExistingRepoConflictStrategy::Abort => {
                        return Err(AppError::Conflict(
                            "target custom node directory already exists and is not a git repo"
                                .to_string(),
                        ));
                    }
                    ExistingRepoConflictStrategy::Replace => {
                        std::fs::remove_dir_all(&target_path)?;
                    }
                    ExistingRepoConflictStrategy::InstallWithSuffix => {
                        let mut idx = 2usize;
                        loop {
                            let candidate = join_custom_node_path(
                                &custom_nodes_dir,
                                &format!("{base_dir_name}-{idx}"),
                            );
                            if !candidate.exists() {
                                target_path = candidate;
                                break;
                            }
                            idx += 1;
                        }
                    }
                }
            }
        }

        log_operation(
            state,
            app,
            operation_id,
            "clone",
            "info",
            format!("cloning {}", resolved.canonical_repo_url),
        );
        clone_repo(&resolved.fetch_url, &target_path).await?;
        let status = inspect_repo(&target_path).await?;
        state.db.unignore_repo_path(
            &installation.id,
            &target_path.to_string_lossy(),
        )?;
        let repo = state.db.upsert_repo(
            &installation.id,
            RepoKind::CustomNode,
            target_path
                .file_name()
                .and_then(|v| v.to_str())
                .unwrap_or("custom-node"),
            &target_path.to_string_lossy(),
            status.origin_url.as_deref(),
            status.head_sha.as_deref(),
            status.branch.as_deref(),
            status.is_detached,
            repo_has_tracked_local_changes(&status),
        )?;
        if tracking_backup_path.is_some() {
            rollback_repo_id = Some(repo.id.clone());
        }
        let repo_lock = state.repo_lock(&repo.id).await;
        let _guard = repo_lock.lock().await;
        let tracked_state = build_requested_tracked_state_for_input(
            state,
            installation,
            &repo,
            &input.input,
            false,
        )
        .await?;
        let checkpoint = apply_repo_tracking_state(
            state,
            app,
            operation_id,
            installation,
            &repo,
            &tracked_state,
            &DirtyRepoStrategy::Abort,
            input.sync_dependencies,
            input.set_tracked_target,
        )
        .await?;
        if tracking_backup_path.is_some() {
            rollback_checkpoint_id = Some(checkpoint.id.clone());
        }
        maybe_restart_installation(
            state,
            app,
            operation_id,
            installation,
            input.restart_after_success,
        )
        .await?;
        if let Some(backup_path) = tracking_backup_path.as_ref() {
            log_operation(
                state,
                app,
                operation_id,
                "done",
                "info",
                format!(
                    "tracking-managed source was preserved at {}. Review and manually migrate any user data from that backup before deleting it.",
                    backup_path.to_string_lossy()
                ),
            );
        }
        Ok::<CustomNodeInstallRunResult, AppError>(CustomNodeInstallRunResult {
            checkpoint_id: checkpoint.id.clone(),
            done_message: "custom node install completed",
        })
    }
    .await;

    match result {
        Ok(outcome) => Ok(outcome),
        Err(err) => {
            if let (Some(backup_path), Some(target_path)) =
                (tracking_backup_path.as_ref(), tracking_target_path.as_ref())
            {
                if let Err(restore_err) = restore_tracking_backup(backup_path, target_path) {
                    log_operation(
                        state,
                        app,
                        operation_id,
                        "error",
                        "error",
                        format!(
                            "failed to restore tracking-managed backup {} after install error: {}",
                            backup_path.to_string_lossy(),
                            restore_err
                        ),
                    );
                } else {
                    log_operation(
                        state,
                        app,
                        operation_id,
                        "preflight",
                        "warn",
                        format!(
                            "restored tracking-managed backup {} after install error",
                            backup_path.to_string_lossy()
                        ),
                    );
                }
            }
            if let Some(checkpoint_id) = rollback_checkpoint_id.as_ref() {
                if let Err(db_err) = state.db.delete_checkpoint(checkpoint_id) {
                    log_operation(
                        state,
                        app,
                        operation_id,
                        "error",
                        "error",
                        format!(
                            "failed to delete rollback checkpoint {}: {}",
                            checkpoint_id, db_err
                        ),
                    );
                }
            }
            if let Some(repo_id) = rollback_repo_id.as_ref() {
                if let Err(db_err) = state.db.delete_repo(repo_id) {
                    log_operation(
                        state,
                        app,
                        operation_id,
                        "error",
                        "error",
                        format!("failed to delete rollback repo {}: {}", repo_id, db_err),
                    );
                }
            }
            Err(err)
        }
    }
}

#[tauri::command]
async fn install_or_patch_custom_node(
    app: AppHandle,
    state: State<'_, AppState>,
    input: PatchCustomNodeInput,
) -> Result<OperationStart, String> {
    let installation = state
        .db
        .get_installation(&input.installation_id)
        .map_err(|e| e.to_string())?
        .ok_or_else(|| "installation not found".to_string())?;
    let background_work_lock = state.background_work_lock();
    let _background_work_accept_guard = background_work_lock.lock().await;
    let op = state
        .db
        .create_operation(
            &installation.id,
            None,
            OperationKind::InstallCustomNode,
            Some(&input.input),
        )
        .map_err(|e| e.to_string())?;
    let op_id = op.id.clone();
    let state_handle = app.state::<AppState>().inner().clone();
    tauri::async_runtime::spawn(async move {
        let _ =
            run_install_or_patch_custom_node(app, state_handle, installation, input, op_id).await;
    });
    Ok(OperationStart {
        operation_id: op.id,
    })
}

async fn run_install_or_patch_custom_node(
    app: AppHandle,
    state: AppState,
    installation: Installation,
    input: PatchCustomNodeInput,
    operation_id: String,
) -> AppResult<()> {
    let _background_work_guard = acquire_background_work_guard(&state).await;
    state.db.set_operation_running(&operation_id)?;
    let installation_lock = state.installation_lock(&installation.id).await;
    let _installation_guard = installation_lock.lock().await;
    log_operation(
        &state,
        &app,
        &operation_id,
        "preflight",
        "info",
        "installing or patching custom node",
    );

    match execute_install_or_patch_custom_node(&app, &state, &installation, &input, &operation_id)
        .await
    {
        Ok(outcome) => {
            state.db.finish_operation(
                &operation_id,
                OperationStatus::Succeeded,
                None,
                Some(&outcome.checkpoint_id),
            )?;
            log_operation(
                &state,
                &app,
                &operation_id,
                "done",
                "info",
                outcome.done_message,
            );
            Ok(())
        }
        Err(err) => {
            state.db.finish_operation(
                &operation_id,
                OperationStatus::Failed,
                Some(&err.to_string()),
                None,
            )?;
            log_operation(
                &state,
                &app,
                &operation_id,
                "error",
                "error",
                err.to_string(),
            );
            Err(err)
        }
    }
}

#[tauri::command]
async fn adopt_tracked_custom_nodes(
    app: AppHandle,
    state: State<'_, AppState>,
    input: AdoptTrackedCustomNodesInput,
) -> Result<OperationStart, String> {
    let installation = state
        .db
        .get_installation(&input.installation_id)
        .map_err(|e| e.to_string())?
        .ok_or_else(|| "installation not found".to_string())?;
    let background_work_lock = state.background_work_lock();
    let _background_work_accept_guard = background_work_lock.lock().await;
    let op = state
        .db
        .create_operation(
            &installation.id,
            None,
            OperationKind::InstallCustomNode,
            Some("adopt all tracked installs"),
        )
        .map_err(|e| e.to_string())?;
    let op_id = op.id.clone();
    let state_handle = app.state::<AppState>().inner().clone();
    tauri::async_runtime::spawn(async move {
        let _ = run_adopt_tracked_custom_nodes(app, state_handle, installation, op_id).await;
    });
    Ok(OperationStart {
        operation_id: op.id,
    })
}

async fn run_adopt_tracked_custom_nodes(
    app: AppHandle,
    state: AppState,
    installation: Installation,
    operation_id: String,
) -> AppResult<()> {
    let _background_work_guard = acquire_background_work_guard(&state).await;
    state.db.set_operation_running(&operation_id)?;
    let installation_lock = state.installation_lock(&installation.id).await;
    let _installation_guard = installation_lock.lock().await;
    log_operation(
        &state,
        &app,
        &operation_id,
        "preflight",
        "info",
        "adopting all tracked custom node installs",
    );

    let result = async {
        let items = collect_manager_custom_node_items(&state, &installation, None, 10_000).await?;
        let mut candidates_by_path: HashMap<String, Vec<ManagerRegistryCustomNode>> = HashMap::new();
        for entry in items {
            let has_git_install = entry.installed_repo_id.is_some() || entry.installed_local_path.is_some();
            let source_input = entry
                .source_input
                .as_deref()
                .map(str::trim)
                .filter(|value| !value.is_empty());
            let tracking_local_path = entry
                .tracking_local_path
                .as_deref()
                .map(str::trim)
                .filter(|value| !value.is_empty());
            if !entry.is_tracking_managed
                || has_git_install
                || !entry.is_installable
                || entry.has_ambiguous_installation
                || source_input.is_none()
                || tracking_local_path.is_none()
            {
                continue;
            }
            candidates_by_path
                .entry(tracking_local_path.unwrap().to_ascii_lowercase())
                .or_default()
                .push(entry);
        }

        let mut ambiguous_path_count = 0usize;
        let mut candidates = Vec::new();
        for mut entries in candidates_by_path.into_values() {
            if entries.len() > 1 {
                ambiguous_path_count += 1;
                let tracking_local_path = entries
                    .first()
                    .and_then(|entry| entry.tracking_local_path.as_deref())
                    .unwrap_or("unknown path")
                    .to_string();
                let titles = entries
                    .iter()
                    .map(|entry| entry.title.clone())
                    .collect::<Vec<_>>()
                    .join(", ");
                log_operation(
                    &state,
                    &app,
                    &operation_id,
                    "preflight",
                    "warn",
                    format!(
                        "skipping tracking-managed install at {} because multiple registry entries matched it: {}",
                        tracking_local_path, titles
                    ),
                );
                continue;
            }
            if let Some(entry) = entries.pop() {
                candidates.push(entry);
            }
        }

        candidates.sort_by(|left, right| {
            left.title
                .to_ascii_lowercase()
                .cmp(&right.title.to_ascii_lowercase())
                .then_with(|| left.registry_id.cmp(&right.registry_id))
        });

        if candidates.is_empty() {
            if ambiguous_path_count == 0 {
                return Ok::<String, AppError>("no adoptable tracked installs found".to_string());
            }
            return Err(AppError::Conflict(format!(
                "found no uniquely mappable tracked installs to adopt; skipped {} ambiguous path(s)",
                ambiguous_path_count
            )));
        }

        let total = candidates.len();
        let mut adopted_count = 0usize;
        let mut failure_count = 0usize;

        for (index, entry) in candidates.into_iter().enumerate() {
            let source_input = match entry
                .source_input
                .as_deref()
                .map(str::trim)
                .filter(|value| !value.is_empty())
            {
                Some(value) => value.to_string(),
                None => {
                    failure_count += 1;
                    log_operation(
                        &state,
                        &app,
                        &operation_id,
                        "preflight",
                        "warn",
                        format!(
                            "skipping tracked install {} because no source URL was available",
                            entry.title
                        ),
                    );
                    continue;
                }
            };
            let target_local_dir_name = match entry
                .tracking_local_path
                .as_deref()
                .and_then(|value| Path::new(value).file_name().and_then(|name| name.to_str()))
                .map(str::to_string)
            {
                Some(value) => value,
                None => {
                    failure_count += 1;
                    log_operation(
                        &state,
                        &app,
                        &operation_id,
                        "preflight",
                        "warn",
                        format!(
                            "skipping tracked install {} because its local directory name could not be determined",
                            entry.title
                        ),
                    );
                    continue;
                }
            };

            log_operation(
                &state,
                &app,
                &operation_id,
                "preflight",
                "info",
                format!(
                    "adopting tracked install {}/{}: {}",
                    index + 1,
                    total,
                    entry.title
                ),
            );

            let patch_input = PatchCustomNodeInput {
                installation_id: installation.id.clone(),
                input: source_input,
                target_local_dir_name: Some(target_local_dir_name),
                existing_repo_conflict_strategy: ExistingRepoConflictStrategy::InstallWithSuffix,
                dirty_repo_strategy: DirtyRepoStrategy::Stash,
                set_tracked_target: true,
                sync_dependencies: true,
                restart_after_success: false,
                adopt_tracking_install: true,
            };

            match execute_install_or_patch_custom_node(
                &app,
                &state,
                &installation,
                &patch_input,
                &operation_id,
            )
            .await
            {
                Ok(outcome) => {
                    adopted_count += 1;
                    log_operation(
                        &state,
                        &app,
                        &operation_id,
                        "preflight",
                        "info",
                        format!("{} ({})", outcome.done_message, entry.title),
                    );
                }
                Err(err) => {
                    failure_count += 1;
                    log_operation(
                        &state,
                        &app,
                        &operation_id,
                        "preflight",
                        "warn",
                        format!("failed to adopt tracked install {}: {}", entry.title, err),
                    );
                }
            }
        }

        let mut summary = format!("adopted {} of {} tracked install(s)", adopted_count, total);
        if ambiguous_path_count > 0 {
            summary.push_str(&format!("; skipped {} ambiguous path(s)", ambiguous_path_count));
        }
        if failure_count > 0 {
            summary.push_str(&format!("; {} failed", failure_count));
            return Err(AppError::Conflict(summary));
        }
        Ok::<String, AppError>(summary)
    }
    .await;

    match result {
        Ok(summary) => {
            state
                .db
                .finish_operation(&operation_id, OperationStatus::Succeeded, None, None)?;
            log_operation(&state, &app, &operation_id, "done", "info", summary);
            Ok(())
        }
        Err(err) => {
            state.db.finish_operation(
                &operation_id,
                OperationStatus::Failed,
                Some(&err.to_string()),
                None,
            )?;
            log_operation(
                &state,
                &app,
                &operation_id,
                "error",
                "error",
                err.to_string(),
            );
            Err(err)
        }
    }
}

#[tauri::command]
async fn set_repo_base_target(
    app: AppHandle,
    state: State<'_, AppState>,
    input: SetRepoBaseTargetInput,
) -> Result<OperationStart, String> {
    let repo = state
        .db
        .get_repo(&input.repo_id)
        .map_err(|e| e.to_string())?
        .ok_or_else(|| "repo not found".to_string())?;
    let installation = state
        .db
        .get_installation(&repo.installation_id)
        .map_err(|e| e.to_string())?
        .ok_or_else(|| "installation not found".to_string())?;
    let background_work_lock = state.background_work_lock();
    let _background_work_accept_guard = background_work_lock.lock().await;
    let op = state
        .db
        .create_operation(
            &installation.id,
            Some(&repo.id),
            OperationKind::ManageRepoStack,
            Some(&input.input),
        )
        .map_err(|e| e.to_string())?;
    let op_id = op.id.clone();
    let state_handle = app.state::<AppState>().inner().clone();
    tauri::async_runtime::spawn(async move {
        let _ = run_set_repo_base_target(app, state_handle, installation, repo, input, op_id).await;
    });
    Ok(OperationStart {
        operation_id: op.id,
    })
}

async fn run_set_repo_base_target(
    app: AppHandle,
    state: AppState,
    installation: Installation,
    repo: ManagedRepo,
    input: SetRepoBaseTargetInput,
    operation_id: String,
) -> AppResult<()> {
    let _background_work_guard = acquire_background_work_guard(&state).await;
    state.db.set_operation_running(&operation_id)?;
    let repo_lock = state.repo_lock(&repo.id).await;
    let _guard = repo_lock.lock().await;
    log_operation(
        &state,
        &app,
        &operation_id,
        "preflight",
        "info",
        stack_operation_summary("setting repo base target", &repo),
    );
    let result = async {
        let resolved = resolve_target_for_context(
            &state,
            &installation,
            &repo.kind,
            Some(&repo.id),
            &input.input,
        )
        .await?;
        ensure_remote_matches(repo.canonical_remote.as_deref(), &resolved)?;
        let tracked_state = build_base_tracked_state_for_input(
            &state,
            &installation,
            &repo,
            &resolved,
            input.clear_overlays,
        )
        .await?;
        let checkpoint = apply_repo_tracking_state(
            &state,
            &app,
            &operation_id,
            &installation,
            &repo,
            &tracked_state,
            &input.dirty_repo_strategy,
            input.sync_dependencies,
            true,
        )
        .await?;
        state.db.finish_operation(
            &operation_id,
            OperationStatus::Succeeded,
            None,
            Some(&checkpoint.id),
        )?;
        log_operation(
            &state,
            &app,
            &operation_id,
            "done",
            "info",
            "repo base target updated",
        );
        Ok::<(), AppError>(())
    }
    .await;
    if let Err(err) = result {
        state.db.finish_operation(
            &operation_id,
            OperationStatus::Failed,
            Some(&err.to_string()),
            None,
        )?;
        log_operation(
            &state,
            &app,
            &operation_id,
            "error",
            "error",
            err.to_string(),
        );
        return Err(err);
    }
    Ok(())
}

#[tauri::command]
async fn add_repo_overlay(
    app: AppHandle,
    state: State<'_, AppState>,
    input: AddRepoOverlayInput,
) -> Result<OperationStart, String> {
    let repo = state
        .db
        .get_repo(&input.repo_id)
        .map_err(|e| e.to_string())?
        .ok_or_else(|| "repo not found".to_string())?;
    let installation = state
        .db
        .get_installation(&repo.installation_id)
        .map_err(|e| e.to_string())?
        .ok_or_else(|| "installation not found".to_string())?;
    let background_work_lock = state.background_work_lock();
    let _background_work_accept_guard = background_work_lock.lock().await;
    let op = state
        .db
        .create_operation(
            &installation.id,
            Some(&repo.id),
            OperationKind::ManageRepoStack,
            Some(&input.input),
        )
        .map_err(|e| e.to_string())?;
    let op_id = op.id.clone();
    let state_handle = app.state::<AppState>().inner().clone();
    tauri::async_runtime::spawn(async move {
        let _ = run_add_repo_overlay(app, state_handle, installation, repo, input, op_id).await;
    });
    Ok(OperationStart {
        operation_id: op.id,
    })
}

async fn run_add_repo_overlay(
    app: AppHandle,
    state: AppState,
    installation: Installation,
    repo: ManagedRepo,
    input: AddRepoOverlayInput,
    operation_id: String,
) -> AppResult<()> {
    let _background_work_guard = acquire_background_work_guard(&state).await;
    state.db.set_operation_running(&operation_id)?;
    let repo_lock = state.repo_lock(&repo.id).await;
    let _guard = repo_lock.lock().await;
    log_operation(
        &state,
        &app,
        &operation_id,
        "preflight",
        "info",
        stack_operation_summary("adding repo overlay", &repo),
    );
    let result = async {
        let tracked_state = build_requested_tracked_state_for_input(
            &state,
            &installation,
            &repo,
            &input.input,
            false,
        )
        .await?;
        let checkpoint = apply_repo_tracking_state(
            &state,
            &app,
            &operation_id,
            &installation,
            &repo,
            &tracked_state,
            &input.dirty_repo_strategy,
            input.sync_dependencies,
            true,
        )
        .await?;
        state.db.finish_operation(
            &operation_id,
            OperationStatus::Succeeded,
            None,
            Some(&checkpoint.id),
        )?;
        log_operation(
            &state,
            &app,
            &operation_id,
            "done",
            "info",
            "repo overlay added",
        );
        Ok::<(), AppError>(())
    }
    .await;
    if let Err(err) = result {
        state.db.finish_operation(
            &operation_id,
            OperationStatus::Failed,
            Some(&err.to_string()),
            None,
        )?;
        log_operation(
            &state,
            &app,
            &operation_id,
            "error",
            "error",
            err.to_string(),
        );
        return Err(err);
    }
    Ok(())
}

fn ensure_overlay_selection_is_current(
    current: &TrackedRepoState,
    input: &ApplyRepoOverlaySelectionInput,
) -> AppResult<()> {
    let matches = current.base.source_input == input.expected_base_input
        && current.overlays.len() == input.expected_overlays.len()
        && current.overlays.iter().zip(&input.expected_overlays).all(|(overlay, expected)| {
            overlay.id == expected.overlay_id && overlay.enabled == expected.enabled
        });
    if matches {
        Ok(())
    } else {
        Err(AppError::Conflict(
            "the tracked overlay selection has changed; discard the draft and refresh the repository"
                .to_string(),
        ))
    }
}

fn select_existing_repo_overlays(
    current: &TrackedRepoState,
    requested: &[SelectedRepoOverlay],
) -> AppResult<Vec<Option<TrackedPrOverlay>>> {
    let mut seen_ids = HashSet::new();
    requested.iter().map(|choice| {
        match (&choice.overlay_id, &choice.source_input) {
            (Some(id), None) if !id.is_empty() => {
                if !seen_ids.insert(id.clone()) {
                    return Err(AppError::InvalidInput(format!(
                        "overlay '{id}' occurs more than once in the selected stack"
                    )));
                }
                let mut overlay = current.overlays.iter().find(|overlay| overlay.id == *id)
                    .cloned().ok_or_else(|| AppError::NotFound(format!(
                        "overlay '{id}' is no longer tracked"
                    )))?;
                overlay.enabled = choice.enabled;
                Ok(Some(overlay))
            }
            (None, Some(source)) if !source.trim().is_empty() => Ok(None),
            _ => Err(AppError::InvalidInput(
                "each selected overlay needs either an existing overlay ID or a new PR URL"
                    .to_string(),
            )),
        }
    }).collect()
}

async fn build_repo_overlay_selection(
    state: &AppState,
    installation: &Installation,
    repo: &ManagedRepo,
    current: &TrackedRepoState,
    input: &ApplyRepoOverlaySelectionInput,
) -> AppResult<TrackedRepoState> {
    ensure_overlay_selection_is_current(current, input)?;
    let existing = select_existing_repo_overlays(current, &input.overlays)?;
    let mut next = current.clone();
    next.overlays.clear();
    let mut seen_prs = HashSet::new();

    for (choice, previous) in input.overlays.iter().zip(existing) {
        let mut overlay = if let Some(overlay) = previous {
            overlay
        } else {
            let source = choice.source_input.as_deref().expect("validated PR URL");
            // New PRs must retain their GitHub-declared base. The ordinary same-repo
            // shortcut infers the tracked base for an empty persisted stack,
            // which is wrong when a parent and child are staged together.
            let resolved = state.github.resolve_target(
                source.trim(),
                repo.canonical_remote.as_deref(),
                Some(Path::new(&repo.local_path)),
            ).await?;
            if !matches!(resolved.target_kind, TargetKind::Pr) {
                return Err(AppError::InvalidInput(
                    "new overlays must be GitHub pull request URLs".to_string(),
                ));
            }
            ensure_remote_matches(repo.canonical_remote.as_deref(), &resolved)?;
            let mut overlay = make_tracked_overlay(&resolved, next.overlays.len())?;
            overlay.enabled = choice.enabled;
            overlay
        };
        if !seen_prs.insert(overlay.pr_number) {
            return Err(AppError::InvalidInput(format!(
                "PR #{} occurs more than once in the selected stack",
                overlay.pr_number
            )));
        }
        overlay.position = next.overlays.len();
        next.overlays.push(overlay);
    }
    next.materialized_branch = (!next.overlays.is_empty()).then(|| STACK_BRANCH_NAME.to_string());
    // Legacy parent metadata is hydrated only for enabled overlays. Unrelated
    // disabled entries must not require GitHub access to apply a valid stack.
    if next.overlays.iter().any(|overlay| {
        overlay.enabled && overlay.pr_base_ref != next.base.checkout_ref
    }) {
        hydrate_overlay_dependency_metadata(state, repo, &mut next, true).await?;
    }
    validate_overlay_stack(&next)?;
    Ok(next)
}

#[tauri::command]
async fn apply_repo_overlay_selection(
    app: AppHandle,
    state: State<'_, AppState>,
    input: ApplyRepoOverlaySelectionInput,
) -> Result<OperationStart, String> {
    let repo = state.db.get_repo(&input.repo_id)
        .map_err(|e| e.to_string())?
        .ok_or_else(|| "repo not found".to_string())?;
    let installation = state.db.get_installation(&repo.installation_id)
        .map_err(|e| e.to_string())?
        .ok_or_else(|| "installation not found".to_string())?;
    let background_work_lock = state.background_work_lock();
    let _background_work_accept_guard = background_work_lock.lock().await;
    let op = state.db.create_operation(
        &installation.id, Some(&repo.id), OperationKind::ManageRepoStack,
        Some("apply selected overlays"),
    ).map_err(|e| e.to_string())?;
    let op_id = op.id.clone();
    let state_handle = app.state::<AppState>().inner().clone();
    tauri::async_runtime::spawn(async move {
        let _ = run_apply_repo_overlay_selection(
            app, state_handle, installation, repo, input, op_id,
        ).await;
    });
    Ok(OperationStart { operation_id: op.id })
}

async fn run_apply_repo_overlay_selection(
    app: AppHandle,
    state: AppState,
    installation: Installation,
    repo: ManagedRepo,
    input: ApplyRepoOverlaySelectionInput,
    operation_id: String,
) -> AppResult<()> {
    let _background_work_guard = acquire_background_work_guard(&state).await;
    state.db.set_operation_running(&operation_id)?;
    let repo_lock = state.repo_lock(&repo.id).await;
    let _guard = repo_lock.lock().await;
    log_operation(
        &state, &app, &operation_id, "preflight", "info",
        stack_operation_summary("applying selected repo overlays", &repo),
    );
    let result = async {
        // Take the snapshot after the repo lock: queued mutations may have finished.
        let latest_repo = state.db.get_repo(&repo.id)?
            .ok_or_else(|| AppError::NotFound("repo no longer exists".to_string()))?;
        let current = load_repo_tracked_state(&state, &installation, &latest_repo)
            .await?
            .ok_or_else(|| AppError::InvalidInput("repo has no tracked stack".to_string()))?;
        let requested = build_repo_overlay_selection(
            &state, &installation, &latest_repo, &current, &input,
        ).await?;
        let checkpoint = apply_repo_tracking_state(
            &state, &app, &operation_id, &installation, &latest_repo, &requested,
            &input.dirty_repo_strategy, input.sync_dependencies, true,
        ).await?;
        state.db.finish_operation(
            &operation_id, OperationStatus::Succeeded, None, Some(&checkpoint.id),
        )?;
        log_operation(
            &state, &app, &operation_id, "done", "info", "overlay selection applied",
        );
        Ok::<(), AppError>(())
    }.await;
    if let Err(err) = result {
        state.db.finish_operation(
            &operation_id, OperationStatus::Failed, Some(&err.to_string()), None,
        )?;
        log_operation(&state, &app, &operation_id, "error", "error", err.to_string());
        return Err(err);
    }
    Ok(())
}

#[tauri::command]
async fn set_repo_overlay_enabled(
    app: AppHandle,
    state: State<'_, AppState>,
    input: SetRepoOverlayEnabledInput,
) -> Result<OperationStart, String> {
    let repo = state
        .db
        .get_repo(&input.repo_id)
        .map_err(|e| e.to_string())?
        .ok_or_else(|| "repo not found".to_string())?;
    let installation = state
        .db
        .get_installation(&repo.installation_id)
        .map_err(|e| e.to_string())?
        .ok_or_else(|| "installation not found".to_string())?;
    let background_work_lock = state.background_work_lock();
    let _background_work_accept_guard = background_work_lock.lock().await;
    let op = state
        .db
        .create_operation(
            &installation.id,
            Some(&repo.id),
            OperationKind::ManageRepoStack,
            Some(&input.overlay_id),
        )
        .map_err(|e| e.to_string())?;
    let op_id = op.id.clone();
    let state_handle = app.state::<AppState>().inner().clone();
    tauri::async_runtime::spawn(async move {
        let _ =
            run_set_repo_overlay_enabled(app, state_handle, installation, repo, input, op_id).await;
    });
    Ok(OperationStart {
        operation_id: op.id,
    })
}

async fn run_set_repo_overlay_enabled(
    app: AppHandle,
    state: AppState,
    installation: Installation,
    repo: ManagedRepo,
    input: SetRepoOverlayEnabledInput,
    operation_id: String,
) -> AppResult<()> {
    let _background_work_guard = acquire_background_work_guard(&state).await;
    state.db.set_operation_running(&operation_id)?;
    let repo_lock = state.repo_lock(&repo.id).await;
    let _guard = repo_lock.lock().await;
    log_operation(
        &state,
        &app,
        &operation_id,
        "preflight",
        "info",
        stack_operation_summary("updating overlay activation", &repo),
    );
    let result = async {
        let mut tracked_state = load_repo_tracked_state(&state, &installation, &repo)
            .await?
            .ok_or_else(|| AppError::InvalidInput("repo has no tracked stack".to_string()))?;
        let index = overlay_index(&tracked_state, &input.overlay_id)?;
        tracked_state.overlays[index].enabled = input.enabled;
        let checkpoint = apply_repo_tracking_state(
            &state,
            &app,
            &operation_id,
            &installation,
            &repo,
            &tracked_state,
            &input.dirty_repo_strategy,
            input.sync_dependencies,
            true,
        )
        .await?;
        state.db.finish_operation(
            &operation_id,
            OperationStatus::Succeeded,
            None,
            Some(&checkpoint.id),
        )?;
        log_operation(
            &state,
            &app,
            &operation_id,
            "done",
            "info",
            "overlay activation updated",
        );
        Ok::<(), AppError>(())
    }
    .await;
    if let Err(err) = result {
        state.db.finish_operation(
            &operation_id,
            OperationStatus::Failed,
            Some(&err.to_string()),
            None,
        )?;
        log_operation(
            &state,
            &app,
            &operation_id,
            "error",
            "error",
            err.to_string(),
        );
        return Err(err);
    }
    Ok(())
}

#[tauri::command]
async fn remove_repo_overlay(
    app: AppHandle,
    state: State<'_, AppState>,
    input: RemoveRepoOverlayInput,
) -> Result<OperationStart, String> {
    let repo = state
        .db
        .get_repo(&input.repo_id)
        .map_err(|e| e.to_string())?
        .ok_or_else(|| "repo not found".to_string())?;
    let installation = state
        .db
        .get_installation(&repo.installation_id)
        .map_err(|e| e.to_string())?
        .ok_or_else(|| "installation not found".to_string())?;
    let background_work_lock = state.background_work_lock();
    let _background_work_accept_guard = background_work_lock.lock().await;
    let op = state
        .db
        .create_operation(
            &installation.id,
            Some(&repo.id),
            OperationKind::ManageRepoStack,
            Some(&input.overlay_id),
        )
        .map_err(|e| e.to_string())?;
    let op_id = op.id.clone();
    let state_handle = app.state::<AppState>().inner().clone();
    tauri::async_runtime::spawn(async move {
        let _ = run_remove_repo_overlay(app, state_handle, installation, repo, input, op_id).await;
    });
    Ok(OperationStart {
        operation_id: op.id,
    })
}

async fn run_remove_repo_overlay(
    app: AppHandle,
    state: AppState,
    installation: Installation,
    repo: ManagedRepo,
    input: RemoveRepoOverlayInput,
    operation_id: String,
) -> AppResult<()> {
    let _background_work_guard = acquire_background_work_guard(&state).await;
    state.db.set_operation_running(&operation_id)?;
    let repo_lock = state.repo_lock(&repo.id).await;
    let _guard = repo_lock.lock().await;
    log_operation(
        &state,
        &app,
        &operation_id,
        "preflight",
        "info",
        stack_operation_summary("removing repo overlay", &repo),
    );
    let result = async {
        let mut tracked_state = load_repo_tracked_state(&state, &installation, &repo)
            .await?
            .ok_or_else(|| AppError::InvalidInput("repo has no tracked stack".to_string()))?;
        let index = overlay_index(&tracked_state, &input.overlay_id)?;
        tracked_state.overlays.remove(index);
        normalize_overlay_positions(&mut tracked_state);
        tracked_state.materialized_branch =
            (!tracked_state.overlays.is_empty()).then(|| STACK_BRANCH_NAME.to_string());
        let checkpoint = apply_repo_tracking_state(
            &state,
            &app,
            &operation_id,
            &installation,
            &repo,
            &tracked_state,
            &input.dirty_repo_strategy,
            input.sync_dependencies,
            true,
        )
        .await?;
        state.db.finish_operation(
            &operation_id,
            OperationStatus::Succeeded,
            None,
            Some(&checkpoint.id),
        )?;
        log_operation(
            &state,
            &app,
            &operation_id,
            "done",
            "info",
            "repo overlay removed",
        );
        Ok::<(), AppError>(())
    }
    .await;
    if let Err(err) = result {
        state.db.finish_operation(
            &operation_id,
            OperationStatus::Failed,
            Some(&err.to_string()),
            None,
        )?;
        log_operation(
            &state,
            &app,
            &operation_id,
            "error",
            "error",
            err.to_string(),
        );
        return Err(err);
    }
    Ok(())
}

#[tauri::command]
async fn move_repo_overlay(
    app: AppHandle,
    state: State<'_, AppState>,
    input: MoveRepoOverlayInput,
) -> Result<OperationStart, String> {
    let repo = state
        .db
        .get_repo(&input.repo_id)
        .map_err(|e| e.to_string())?
        .ok_or_else(|| "repo not found".to_string())?;
    let installation = state
        .db
        .get_installation(&repo.installation_id)
        .map_err(|e| e.to_string())?
        .ok_or_else(|| "installation not found".to_string())?;
    let background_work_lock = state.background_work_lock();
    let _background_work_accept_guard = background_work_lock.lock().await;
    let op = state
        .db
        .create_operation(
            &installation.id,
            Some(&repo.id),
            OperationKind::ManageRepoStack,
            Some(&input.overlay_id),
        )
        .map_err(|e| e.to_string())?;
    let op_id = op.id.clone();
    let state_handle = app.state::<AppState>().inner().clone();
    tauri::async_runtime::spawn(async move {
        let _ = run_move_repo_overlay(app, state_handle, installation, repo, input, op_id).await;
    });
    Ok(OperationStart {
        operation_id: op.id,
    })
}

async fn run_move_repo_overlay(
    app: AppHandle,
    state: AppState,
    installation: Installation,
    repo: ManagedRepo,
    input: MoveRepoOverlayInput,
    operation_id: String,
) -> AppResult<()> {
    let _background_work_guard = acquire_background_work_guard(&state).await;
    state.db.set_operation_running(&operation_id)?;
    let repo_lock = state.repo_lock(&repo.id).await;
    let _guard = repo_lock.lock().await;
    log_operation(
        &state,
        &app,
        &operation_id,
        "preflight",
        "info",
        stack_operation_summary("reordering repo overlay", &repo),
    );
    let result = async {
        let mut tracked_state = load_repo_tracked_state(&state, &installation, &repo)
            .await?
            .ok_or_else(|| AppError::InvalidInput("repo has no tracked stack".to_string()))?;
        let index = overlay_index(&tracked_state, &input.overlay_id)?;
        let target_index = match input.direction {
            OverlayMoveDirection::Up if index > 0 => index - 1,
            OverlayMoveDirection::Down if index + 1 < tracked_state.overlays.len() => index + 1,
            _ => index,
        };
        if target_index != index {
            tracked_state.overlays.swap(index, target_index);
            normalize_overlay_positions(&mut tracked_state);
        }
        let checkpoint = apply_repo_tracking_state(
            &state,
            &app,
            &operation_id,
            &installation,
            &repo,
            &tracked_state,
            &input.dirty_repo_strategy,
            input.sync_dependencies,
            true,
        )
        .await?;
        state.db.finish_operation(
            &operation_id,
            OperationStatus::Succeeded,
            None,
            Some(&checkpoint.id),
        )?;
        log_operation(
            &state,
            &app,
            &operation_id,
            "done",
            "info",
            "repo overlay order updated",
        );
        Ok::<(), AppError>(())
    }
    .await;
    if let Err(err) = result {
        state.db.finish_operation(
            &operation_id,
            OperationStatus::Failed,
            Some(&err.to_string()),
            None,
        )?;
        log_operation(
            &state,
            &app,
            &operation_id,
            "error",
            "error",
            err.to_string(),
        );
        return Err(err);
    }
    Ok(())
}

#[tauri::command]
async fn update_repo(
    app: AppHandle,
    state: State<'_, AppState>,
    input: UpdateRepoInput,
) -> Result<OperationStart, String> {
    let repo = state
        .db
        .get_repo(&input.repo_id)
        .map_err(|e| e.to_string())?
        .ok_or_else(|| "repo not found".to_string())?;
    let installation = state
        .db
        .get_installation(&repo.installation_id)
        .map_err(|e| e.to_string())?
        .ok_or_else(|| "installation not found".to_string())?;
    let background_work_lock = state.background_work_lock();
    let _background_work_accept_guard = background_work_lock.lock().await;
    let op = state
        .db
        .create_operation(
            &installation.id,
            Some(&repo.id),
            OperationKind::UpdateRepo,
            repo.tracked_state
                .as_ref()
                .map(|tracked| tracked.base.source_input.as_str())
                .or(repo.tracked_target_input.as_deref()),
        )
        .map_err(|e| e.to_string())?;
    let op_id = op.id.clone();
    let state_handle = app.state::<AppState>().inner().clone();
    tauri::async_runtime::spawn(async move {
        let _ = run_update_repo(app, state_handle, installation, repo, input, op_id).await;
    });
    Ok(OperationStart {
        operation_id: op.id,
    })
}

async fn run_update_repo(
    app: AppHandle,
    state: AppState,
    installation: Installation,
    repo: ManagedRepo,
    input: UpdateRepoInput,
    operation_id: String,
) -> AppResult<()> {
    let _background_work_guard = acquire_background_work_guard(&state).await;
    state.db.set_operation_running(&operation_id)?;
    let repo_lock = state.repo_lock(&repo.id).await;
    let _guard = repo_lock.lock().await;
    log_operation(
        &state,
        &app,
        &operation_id,
        "preflight",
        "info",
        format!("updating {}", repo.display_name),
    );
    let result = async {
        let tracked_state = load_repo_tracked_state(&state, &installation, &repo)
            .await?
            .ok_or_else(|| AppError::InvalidInput("repo has no tracked target".to_string()))?;
        let checkpoint = apply_repo_tracking_state(
            &state,
            &app,
            &operation_id,
            &installation,
            &repo,
            &tracked_state,
            &input.dirty_repo_strategy,
            input.sync_dependencies,
            true,
        )
        .await?;
        state.db.finish_operation(
            &operation_id,
            OperationStatus::Succeeded,
            None,
            Some(&checkpoint.id),
        )?;
        log_operation(
            &state,
            &app,
            &operation_id,
            "done",
            "info",
            "repo update completed",
        );
        Ok::<(), AppError>(())
    }
    .await;
    if let Err(err) = result {
        state.db.finish_operation(
            &operation_id,
            OperationStatus::Failed,
            Some(&err.to_string()),
            None,
        )?;
        log_operation(
            &state,
            &app,
            &operation_id,
            "error",
            "error",
            err.to_string(),
        );
        return Err(err);
    }
    Ok(())
}

#[tauri::command]
async fn update_all(
    app: AppHandle,
    state: State<'_, AppState>,
    input: UpdateAllInput,
) -> Result<OperationStart, String> {
    let installation = state
        .db
        .get_installation(&input.installation_id)
        .map_err(|e| e.to_string())?
        .ok_or_else(|| "installation not found".to_string())?;
    let background_work_lock = state.background_work_lock();
    let _background_work_accept_guard = background_work_lock.lock().await;
    let op = state
        .db
        .create_operation(&installation.id, None, OperationKind::UpdateAll, None)
        .map_err(|e| e.to_string())?;
    let op_id = op.id.clone();
    let state_handle = app.state::<AppState>().inner().clone();
    tauri::async_runtime::spawn(async move {
        let _ = run_update_all(app, state_handle, installation, input, op_id).await;
    });
    Ok(OperationStart {
        operation_id: op.id,
    })
}

/// A tracked Kitchen stack must not be replayed by Update all when every
/// selected upstream revision and its installed source runtime are unchanged.
///
/// In particular, replaying a stack creates fresh no-ff merge commits even if
/// all PR heads are identical, falsely changing HEAD and forcing a CUDA rebuild.
/// This check does not apply to an explicit Kitchen update/repair operation.
async fn kitchen_update_all_is_unchanged(
    state: &AppState,
    installation: &Installation,
    repo: &ManagedRepo,
    tracked_state: &TrackedRepoState,
) -> AppResult<bool> {
    if repo.kind != RepoKind::Kitchen || repo.materialization_state.is_none() {
        return Ok(false);
    }
    if state.db.get_kitchen_build_settings(&installation.id)?.clean_rebuild {
        return Ok(false);
    }
    let path = Path::new(&repo.local_path);
    if !path.exists() || !has_git_marker(path) || !is_git_repo(path).await {
        return Ok(false);
    }
    let status = inspect_repo(path).await?;
    if status.is_dirty {
        return Ok(false);
    }
    let mut current_repo = repo.clone();
    current_repo.current_head_sha = status.head_sha;
    let runtime = kitchen::probe_kitchen_runtime(installation).await?;
    if kitchen::evaluate_materialization(&current_repo, &runtime).status
        != MaterializationStatus::Current
    {
        return Ok(false);
    }
    let base = resolve_existing_base_target(state, installation, repo, tracked_state).await?;
    // Branch and default-branch targets resolve without a commit SHA in the
    // GitHub resolver. Compare the freshly fetched base ref against the actual
    // first-parent base commit of the installed stack instead of comparing
    // two absent stored SHAs.
    let resolved_base_sha = match base.target_kind {
        TargetKind::Branch | TargetKind::DefaultBranch => {
            fetch_origin(path).await?;
            rev_parse(path, &format!("origin/{}", base.checkout_ref)).await?
        }
        TargetKind::Tag => {
            fetch_origin(path).await?;
            rev_parse(path, &format!("refs/tags/{}", base.checkout_ref)).await?
        }
        TargetKind::Commit => base.resolved_sha.clone(),
        _ => return Ok(false),
    };
    let applied_overlay_count = tracked_state
        .overlays
        .iter()
        .filter(|overlay| overlay.enabled
            && overlay.last_apply_status == Some(OverlayApplyStatus::Applied))
        .count();
    if applied_overlay_count != tracked_state.overlays.iter().filter(|overlay| overlay.enabled).count() {
        return Ok(false);
    }
    let materialized_base_ref = if applied_overlay_count == 0 {
        "HEAD".to_string()
    } else {
        format!("HEAD~{applied_overlay_count}")
    };
    let materialized_base_sha = rev_parse(path, &materialized_base_ref).await?;
    if resolved_base_sha.is_none() || resolved_base_sha != materialized_base_sha {
        return Ok(false);
    }
    for overlay in &tracked_state.overlays {
        if !overlay.enabled {
            continue;
        }
        if overlay.last_apply_status != Some(OverlayApplyStatus::Applied) {
            return Ok(false);
        }
        let resolved = resolve_target_for_context(
            state,
            installation,
            &repo.kind,
            Some(&repo.id),
            &overlay.source_input,
        )
        .await?;
        if resolved.target_kind != TargetKind::Pr
            || resolved.pr_number != Some(overlay.pr_number)
            || resolved.resolved_sha.is_none()
            || resolved.resolved_sha != overlay.resolved_sha
            || resolved.pr_base_repo_url.as_deref() != Some(overlay.pr_base_repo_url.as_str())
            || resolved.pr_base_ref.as_deref() != Some(overlay.pr_base_ref.as_str())
        {
            return Ok(false);
        }
    }
    Ok(true)
}

async fn run_update_all(
    app: AppHandle,
    state: AppState,
    installation: Installation,
    input: UpdateAllInput,
    operation_id: String,
) -> AppResult<()> {
    let _background_work_guard = acquire_background_work_guard(&state).await;
    state.db.set_operation_running(&operation_id)?;
    log_operation(
        &state,
        &app,
        &operation_id,
        "preflight",
        "info",
        "updating all tracked repositories",
    );
    let result = async {
        let detail = state.db.get_installation_detail(&installation.id)?;
        let repos = collect_installation_repos(detail);
        let mut checkpoints = Vec::new();
        let mut failures = Vec::new();

        for repo in repos {
            if let Some(tracked_state) =
                load_repo_tracked_state(&state, &installation, &repo).await?
            {
                let repo_lock = state.repo_lock(&repo.id).await;
                let _guard = repo_lock.lock().await;
                let kitchen_unchanged = match kitchen_update_all_is_unchanged(
                    &state,
                    &installation,
                    &repo,
                    &tracked_state,
                )
                .await
                {
                    Ok(unchanged) => unchanged,
                    Err(error) => {
                        log_operation(
                            &state,
                            &app,
                            &operation_id,
                            "materialization",
                            "warn",
                            format!(
                                "could not verify that Comfy Kitchen is unchanged; proceeding with its normal update: {error}"
                            ),
                        );
                        false
                    }
                };
                if kitchen_unchanged {
                    log_operation(
                        &state,
                        &app,
                        &operation_id,
                        "materialization",
                        "info",
                        "Comfy Kitchen source refs and installed wheel are unchanged; keeping the verified managed build",
                    );
                    continue;
                }
                log_operation(
                    &state,
                    &app,
                    &operation_id,
                    "preflight",
                    "info",
                    format!("updating {}", repo.display_name),
                );
                match apply_repo_tracking_state_with_override_mode(
                    &state,
                    &app,
                    &operation_id,
                    &installation,
                    &repo,
                    &tracked_state,
                    &input.dirty_repo_strategy,
                    input.sync_dependencies,
                    true,
                    ManagedPythonOverrideMode::Deferred,
                )
                .await
                {
                    Ok(checkpoint) => checkpoints.push(checkpoint.id),
                    Err(err) => failures.push(format!("{}: {}", repo.display_name, err)),
                }
            } else {
                log_operation(
                    &state,
                    &app,
                    &operation_id,
                    "preflight",
                    "warn",
                    format!("skipping {}: no tracked target", repo.display_name),
                );
            }
        }

        if input.sync_dependencies {
            if let Err(error) = reassert_managed_kitchen_override_if_needed(
                &state,
                &app,
                &operation_id,
                &installation,
            )
            .await
            {
                failures.push(format!("Comfy Kitchen finalization: {error}"));
            }
        }

        if failures.is_empty() {
            maybe_restart_installation(
                &state,
                &app,
                &operation_id,
                &installation,
                input.restart_after_success,
            )
            .await?;
            let checkpoint_ref = checkpoints.last().map(|v| v.as_str());
            state.db.finish_operation(
                &operation_id,
                OperationStatus::Succeeded,
                None,
                checkpoint_ref,
            )?;
            log_operation(
                &state,
                &app,
                &operation_id,
                "done",
                "info",
                "update all completed",
            );
            Ok::<(), AppError>(())
        } else {
            let message = failures.join("\n");
            let checkpoint_ref = checkpoints.last().map(|v| v.as_str());
            state.db.finish_operation(
                &operation_id,
                OperationStatus::Failed,
                Some(&message),
                checkpoint_ref,
            )?;
            log_operation(
                &state,
                &app,
                &operation_id,
                "error",
                "error",
                message.clone(),
            );
            Err(AppError::Git(message))
        }
    }
    .await;
    if let Err(err) = result {
        if let Some(op) = state.db.get_operation(&operation_id)? {
            if matches!(op.status, OperationStatus::Running) {
                state.db.finish_operation(
                    &operation_id,
                    OperationStatus::Failed,
                    Some(&err.to_string()),
                    op.checkpoint_id.as_deref(),
                )?;
                log_operation(
                    &state,
                    &app,
                    &operation_id,
                    "error",
                    "error",
                    err.to_string(),
                );
            }
        }
        return Err(err);
    }
    Ok(())
}

#[tauri::command]
async fn rematerialize_tracked_repos(
    app: AppHandle,
    state: State<'_, AppState>,
    input: RematerializeTrackedReposInput,
) -> Result<OperationStart, String> {
    let installation = state
        .db
        .get_installation(&input.installation_id)
        .map_err(|e| e.to_string())?
        .ok_or_else(|| "installation not found".to_string())?;
    let background_work_lock = state.background_work_lock();
    let _background_work_accept_guard = background_work_lock.lock().await;
    let op = state
        .db
        .create_operation(
            &installation.id,
            None,
            OperationKind::RematerializeTrackedRepos,
            Some("repair tracked repos"),
        )
        .map_err(|e| e.to_string())?;
    let op_id = op.id.clone();
    let state_handle = app.state::<AppState>().inner().clone();
    tauri::async_runtime::spawn(async move {
        let _ =
            run_rematerialize_tracked_repos(app, state_handle, installation, input, op_id).await;
    });
    Ok(OperationStart {
        operation_id: op.id,
    })
}

async fn run_rematerialize_tracked_repos(
    app: AppHandle,
    state: AppState,
    installation: Installation,
    input: RematerializeTrackedReposInput,
    operation_id: String,
) -> AppResult<()> {
    let _background_work_guard = acquire_background_work_guard(&state).await;
    state.db.set_operation_running(&operation_id)?;
    log_operation(
        &state,
        &app,
        &operation_id,
        "preflight",
        "info",
        "re-materializing tracked repositories with hard reset",
    );
    let result = async {
        let detail = state.db.get_installation_detail(&installation.id)?;
        let repos = collect_installation_repos(detail);
        let mut checkpoints = Vec::new();
        let mut failures = Vec::new();
        let mut repaired = 0usize;
        let mut skipped = 0usize;

        for repo in repos {
            let path = Path::new(&repo.local_path);
            if !path.exists() {
                skipped += 1;
                log_operation(
                    &state,
                    &app,
                    &operation_id,
                    "preflight",
                    "warn",
                    format!(
                        "skipping {}: repository path no longer exists",
                        repo.display_name
                    ),
                );
                continue;
            }
            if !has_git_marker(path) || !is_git_repo(path).await {
                skipped += 1;
                log_operation(
                    &state,
                    &app,
                    &operation_id,
                    "preflight",
                    "warn",
                    format!(
                        "skipping {}: tracked path is no longer a git repository",
                        repo.display_name
                    ),
                );
                continue;
            }
            let Some(tracked_state) = load_repo_tracked_state(&state, &installation, &repo).await?
            else {
                skipped += 1;
                log_operation(
                    &state,
                    &app,
                    &operation_id,
                    "preflight",
                    "warn",
                    format!("skipping {}: no tracked target", repo.display_name),
                );
                continue;
            };

            let repo_lock = state.repo_lock(&repo.id).await;
            let _guard = repo_lock.lock().await;
            log_operation(
                &state,
                &app,
                &operation_id,
                "preflight",
                "info",
                format!("re-materializing {} with hard reset", repo.display_name),
            );

            match apply_repo_tracking_state_with_override_mode(
                &state,
                &app,
                &operation_id,
                &installation,
                &repo,
                &tracked_state,
                &DirtyRepoStrategy::HardReset,
                input.sync_dependencies,
                true,
                ManagedPythonOverrideMode::Deferred,
            )
            .await
            {
                Ok(checkpoint) => {
                    repaired += 1;
                    checkpoints.push(checkpoint.id);
                }
                Err(err) => failures.push(format!("{}: {}", repo.display_name, err)),
            }
        }

        if input.sync_dependencies {
            if let Err(error) = reassert_managed_kitchen_override_if_needed(
                &state,
                &app,
                &operation_id,
                &installation,
            )
            .await
            {
                failures.push(format!("Comfy Kitchen finalization: {error}"));
            }
        }

        if failures.is_empty() {
            maybe_restart_installation(
                &state,
                &app,
                &operation_id,
                &installation,
                input.restart_after_success,
            )
            .await?;
            let checkpoint_ref = checkpoints.last().map(|v| v.as_str());
            state.db.finish_operation(
                &operation_id,
                OperationStatus::Succeeded,
                None,
                checkpoint_ref,
            )?;
            log_operation(
                &state,
                &app,
                &operation_id,
                "done",
                "info",
                format!(
                    "tracked repo recovery completed (re-materialized {}, skipped {})",
                    repaired, skipped
                ),
            );
            Ok::<(), AppError>(())
        } else {
            let message = failures.join("\n");
            let checkpoint_ref = checkpoints.last().map(|v| v.as_str());
            state.db.finish_operation(
                &operation_id,
                OperationStatus::Failed,
                Some(&message),
                checkpoint_ref,
            )?;
            log_operation(
                &state,
                &app,
                &operation_id,
                "error",
                "error",
                message.clone(),
            );
            Err(AppError::Conflict(message))
        }
    }
    .await;

    if let Err(err) = result {
        if let Some(op) = state.db.get_operation(&operation_id)? {
            if matches!(op.status, OperationStatus::Running) {
                state.db.finish_operation(
                    &operation_id,
                    OperationStatus::Failed,
                    Some(&err.to_string()),
                    op.checkpoint_id.as_deref(),
                )?;
                log_operation(
                    &state,
                    &app,
                    &operation_id,
                    "error",
                    "error",
                    err.to_string(),
                );
            }
        }
        return Err(err);
    }
    Ok(())
}

#[tauri::command]
async fn rollback_repo(
    app: AppHandle,
    state: State<'_, AppState>,
    input: RollbackRepoInput,
) -> Result<OperationStart, String> {
    let repo = state
        .db
        .get_repo(&input.repo_id)
        .map_err(|e| e.to_string())?
        .ok_or_else(|| "repo not found".to_string())?;
    let installation = state
        .db
        .get_installation(&repo.installation_id)
        .map_err(|e| e.to_string())?
        .ok_or_else(|| "installation not found".to_string())?;
    let background_work_lock = state.background_work_lock();
    let _background_work_accept_guard = background_work_lock.lock().await;
    let op = state
        .db
        .create_operation(
            &installation.id,
            Some(&repo.id),
            OperationKind::RollbackRepo,
            None,
        )
        .map_err(|e| e.to_string())?;
    let op_id = op.id.clone();
    let state_handle = app.state::<AppState>().inner().clone();
    tauri::async_runtime::spawn(async move {
        let _ = run_rollback_repo(app, state_handle, installation, repo, input, op_id).await;
    });
    Ok(OperationStart {
        operation_id: op.id,
    })
}

async fn run_rollback_repo(
    app: AppHandle,
    state: AppState,
    installation: Installation,
    repo: ManagedRepo,
    input: RollbackRepoInput,
    operation_id: String,
) -> AppResult<()> {
    let _background_work_guard = acquire_background_work_guard(&state).await;
    state.db.set_operation_running(&operation_id)?;
    let repo_lock = state.repo_lock(&repo.id).await;
    let _guard = repo_lock.lock().await;
    let result = async {
        let checkpoint = state
            .db
            .latest_checkpoint(&repo.id)?
            .ok_or_else(|| AppError::NotFound("no checkpoint available for repo".to_string()))?;
        let safety_checkpoint = create_checkpoint_if_needed(
            &state,
            &installation,
            &repo,
            None,
            &operation_id,
            &DirtyRepoStrategy::Stash,
        )
        .await?;
        log_operation(
            &state,
            &app,
            &operation_id,
            "checkpoint",
            "info",
            format!(
                "created safety checkpoint {} ({}) before restore",
                safety_checkpoint
                    .label
                    .as_deref()
                    .unwrap_or(&safety_checkpoint.id),
                safety_checkpoint.old_head_sha
            ),
        );
        log_operation(
            &state,
            &app,
            &operation_id,
            "checkpoint",
            "info",
            format!("restoring {}", checkpoint.old_head_sha),
        );
        let path = Path::new(&repo.local_path);
        restore_checkpoint_with_kitchen_runtime(
            &state,
            &app,
            &operation_id,
            &installation,
            &repo,
            &checkpoint,
            input.restore_stash,
            true,
            None,
        )
        .await?;
        if repo.kind != RepoKind::Kitchen {
            let _ = submodule_update(path).await;
            maybe_sync_dependencies(
                &state,
                &app,
                &operation_id,
                &installation,
                &repo,
                path,
                input.sync_dependencies,
            )
            .await?;
            cleanup_frontend_dependency_artifacts(
                &state,
                &app,
                &operation_id,
                &repo,
                path,
                input.sync_dependencies,
            )
            .await?;
        }
        if !(input.restore_stash && checkpoint.stash_created) {
            ensure_repo_clean_after_patcher_mutation(path, "patcher-controlled rollback restore")
                .await?;
        }
        refresh_repo_state(&state, &repo.id).await?;
        maybe_restart_installation(
            &state,
            &app,
            &operation_id,
            &installation,
            input.restart_after_success,
        )
        .await?;
        state.db.finish_operation(
            &operation_id,
            OperationStatus::Succeeded,
            None,
            Some(&checkpoint.id),
        )?;
        log_operation(
            &state,
            &app,
            &operation_id,
            "done",
            "info",
            "rollback completed",
        );
        Ok::<(), AppError>(())
    }
    .await;
    if let Err(err) = result {
        state.db.finish_operation(
            &operation_id,
            OperationStatus::Failed,
            Some(&err.to_string()),
            None,
        )?;
        log_operation(
            &state,
            &app,
            &operation_id,
            "error",
            "error",
            err.to_string(),
        );
        return Err(err);
    }
    Ok(())
}

#[tauri::command]
async fn restore_checkpoint(
    app: AppHandle,
    state: State<'_, AppState>,
    input: RestoreCheckpointInput,
) -> Result<OperationStart, String> {
    let repo = state
        .db
        .get_repo(&input.repo_id)
        .map_err(|e| e.to_string())?
        .ok_or_else(|| "repo not found".to_string())?;
    let installation = state
        .db
        .get_installation(&repo.installation_id)
        .map_err(|e| e.to_string())?
        .ok_or_else(|| "installation not found".to_string())?;
    let background_work_lock = state.background_work_lock();
    let _background_work_accept_guard = background_work_lock.lock().await;
    let op = state
        .db
        .create_operation(
            &installation.id,
            Some(&repo.id),
            OperationKind::RestoreCheckpoint,
            Some(&input.checkpoint_id),
        )
        .map_err(|e| e.to_string())?;
    let op_id = op.id.clone();
    let state_handle = app.state::<AppState>().inner().clone();
    tauri::async_runtime::spawn(async move {
        let _ = run_restore_checkpoint(app, state_handle, installation, repo, input, op_id).await;
    });
    Ok(OperationStart {
        operation_id: op.id,
    })
}

async fn run_restore_checkpoint(
    app: AppHandle,
    state: AppState,
    installation: Installation,
    repo: ManagedRepo,
    input: RestoreCheckpointInput,
    operation_id: String,
) -> AppResult<()> {
    let _background_work_guard = acquire_background_work_guard(&state).await;
    state.db.set_operation_running(&operation_id)?;
    let repo_lock = state.repo_lock(&repo.id).await;
    let _guard = repo_lock.lock().await;
    let result = async {
        let checkpoint = state
            .db
            .get_checkpoint(&input.checkpoint_id)?
            .ok_or_else(|| AppError::NotFound("checkpoint not found".to_string()))?;
        if checkpoint.repo_id != repo.id {
            return Err(AppError::Conflict(
                "checkpoint does not belong to the selected repo".to_string(),
            ));
        }
        let path = Path::new(&repo.local_path);
        let safety_checkpoint = create_checkpoint_if_needed(
            &state,
            &installation,
            &repo,
            None,
            &operation_id,
            &DirtyRepoStrategy::Stash,
        )
        .await?;
        log_operation(
            &state,
            &app,
            &operation_id,
            "checkpoint",
            "info",
            format!(
                "created safety checkpoint {} ({}) before restore",
                safety_checkpoint
                    .label
                    .as_deref()
                    .unwrap_or(&safety_checkpoint.id),
                safety_checkpoint.old_head_sha
            ),
        );
        log_operation(
            &state,
            &app,
            &operation_id,
            "checkpoint",
            "info",
            format!(
                "restoring checkpoint {} ({})",
                checkpoint.label.as_deref().unwrap_or(&checkpoint.id),
                checkpoint.old_head_sha
            ),
        );
        restore_checkpoint_with_kitchen_runtime(
            &state,
            &app,
            &operation_id,
            &installation,
            &repo,
            &checkpoint,
            input.restore_stash,
            true,
            None,
        )
        .await?;
        if repo.kind != RepoKind::Kitchen {
            let _ = submodule_update(path).await;
            maybe_sync_dependencies(
                &state,
                &app,
                &operation_id,
                &installation,
                &repo,
                path,
                input.sync_dependencies,
            )
            .await?;
            cleanup_frontend_dependency_artifacts(
                &state,
                &app,
                &operation_id,
                &repo,
                path,
                input.sync_dependencies,
            )
            .await?;
        }
        if !(input.restore_stash && checkpoint.stash_created) {
            ensure_repo_clean_after_patcher_mutation(path, "patcher-controlled checkpoint restore")
                .await?;
        }
        refresh_repo_state(&state, &repo.id).await?;
        maybe_restart_installation(
            &state,
            &app,
            &operation_id,
            &installation,
            input.restart_after_success,
        )
        .await?;
        state.db.finish_operation(
            &operation_id,
            OperationStatus::Succeeded,
            None,
            Some(&checkpoint.id),
        )?;
        log_operation(
            &state,
            &app,
            &operation_id,
            "done",
            "info",
            "checkpoint restore completed",
        );
        Ok::<(), AppError>(())
    }
    .await;
    if let Err(err) = result {
        state.db.finish_operation(
            &operation_id,
            OperationStatus::Failed,
            Some(&err.to_string()),
            None,
        )?;
        log_operation(
            &state,
            &app,
            &operation_id,
            "error",
            "error",
            err.to_string(),
        );
        return Err(err);
    }
    Ok(())
}

#[tauri::command]
async fn compare_checkpoint(
    state: State<'_, AppState>,
    repo_id: String,
    checkpoint_id: String,
) -> Result<RepoCheckpointComparison, String> {
    let repo = state
        .db
        .get_repo(&repo_id)
        .map_err(|e| e.to_string())?
        .ok_or_else(|| "repo not found".to_string())?;
    let installation = state
        .db
        .get_installation(&repo.installation_id)
        .map_err(|e| e.to_string())?
        .ok_or_else(|| "installation not found".to_string())?;
    let checkpoint = state
        .db
        .get_checkpoint(&checkpoint_id)
        .map_err(|e| e.to_string())?
        .ok_or_else(|| "checkpoint not found".to_string())?;
    if checkpoint.repo_id != repo.id {
        return Err("checkpoint does not belong to the selected repo".to_string());
    }
    let repo_lock = state.repo_lock(&repo.id).await;
    let _guard = repo_lock.lock().await;
    let live_repo = enrich_managed_repo(&state, &installation, &repo, None)
        .await
        .map_err(|e| e.to_string())?;
    let mut commits = Vec::new();
    let mut file_changes = Vec::new();
    let mut warnings = live_repo.live_warnings.clone();
    if matches!(
        live_repo.live_status,
        RepoLiveStatus::Missing | RepoLiveStatus::NotGit
    ) {
        warnings.push(
            "Checkpoint comparison is unavailable because this repo is not currently a valid git worktree."
                .to_string(),
        );
    } else if let Some(current_head) = live_repo.current_head_sha.as_deref() {
        let path = Path::new(&repo.local_path);
        match commits_between(path, &checkpoint.old_head_sha, current_head, 20).await {
            Ok(next_commits) => commits = next_commits,
            Err(error) => warnings.push(format!(
                "Unable to inspect commits from this checkpoint; the saved commit may no longer exist locally: {}",
                error
            )),
        }
        match diff_name_status(path, &checkpoint.old_head_sha, current_head).await {
            Ok(next_file_changes) => file_changes = next_file_changes,
            Err(error) => warnings.push(format!(
                "Unable to inspect changed files from this checkpoint; the saved commit may no longer exist locally: {}",
                error
            )),
        }
    }
    if live_repo.current_head_sha.as_deref() == Some(checkpoint.old_head_sha.as_str()) {
        warnings.push("Current disk state already matches this checkpoint.".to_string());
    }
    Ok(RepoCheckpointComparison {
        checkpoint,
        current_head_sha: live_repo.current_head_sha.clone(),
        commits,
        file_changes,
        warnings,
        current_dependency_state: live_repo.dependency_state.clone(),
    })
}

fn unique_delete_staging_path(path: &Path) -> PathBuf {
    let parent = path.parent().unwrap_or_else(|| Path::new("."));
    let name = path
        .file_name()
        .and_then(|value| value.to_str())
        .unwrap_or("repo");
    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_millis())
        .unwrap_or_default();
    parent.join(format!(".{name}.patcher-delete-{stamp}"))
}

async fn remove_path_with_retries(path: &Path) -> AppResult<()> {
    if !path.exists() {
        return Ok(());
    }

    async fn attempt_remove(path: &Path) -> AppResult<()> {
        if !path.exists() {
            return Ok(());
        }
        if path.is_dir() {
            std::fs::remove_dir_all(path)?;
        } else {
            std::fs::remove_file(path)?;
        }
        Ok(())
    }

    let mut last_error: Option<AppError> = None;
    for _ in 0..3 {
        match attempt_remove(path).await {
            Ok(()) => return Ok(()),
            Err(err) => {
                last_error = Some(err);
                tokio::time::sleep(std::time::Duration::from_millis(200)).await;
            }
        }
    }

    let staged_path = unique_delete_staging_path(path);
    if let Err(err) = std::fs::rename(path, &staged_path) {
        return Err(last_error.unwrap_or_else(|| AppError::Io(err.to_string())));
    }

    for _ in 0..3 {
        match attempt_remove(&staged_path).await {
            Ok(()) => return Ok(()),
            Err(err) => {
                last_error = Some(err);
                tokio::time::sleep(std::time::Duration::from_millis(200)).await;
            }
        }
    }

    if staged_path.exists() {
        if let Err(restore_err) = std::fs::rename(&staged_path, path) {
            let base = last_error.unwrap_or_else(|| {
                AppError::Io(format!("failed to remove {}", path.to_string_lossy()))
            });
            return Err(AppError::Io(format!(
                "{base}; also failed to restore staged path {} back to {}: {}",
                staged_path.to_string_lossy(),
                path.to_string_lossy(),
                restore_err
            )));
        }
    }
    Err(last_error
        .unwrap_or_else(|| AppError::Io(format!("failed to remove {}", path.to_string_lossy()))))
}

fn kitchen_lifecycle_requires_comfy_restore(
    kind: &RepoKind,
    has_materialization: bool,
    operation_kind: &OperationKind,
) -> bool {
    *kind == RepoKind::Kitchen
        && has_materialization
        && matches!(
            operation_kind,
            OperationKind::UninstallRepo | OperationKind::DisableRepo
        )
}

async fn ensure_kitchen_lifecycle_source_recoverable(repo: &ManagedRepo) -> AppResult<()> {
    let saved_materialization = repo.materialization_state.as_ref().ok_or_else(|| {
        AppError::Conflict(
            "Kitchen source recovery requires saved materialization state".to_string(),
        )
    })?;
    let path = Path::new(&repo.local_path);
    if !path.exists() || !has_git_marker(path) || !is_git_repo(path).await {
        return Err(AppError::Conflict(
            "cannot Disable/Uninstall an active Comfy Kitchen source override because its checkout is missing or invalid; use Restore ComfyUI Kitchen after repairing the checkout, or Untrack to leave the current runtime untouched"
                .to_string(),
        ));
    }
    let status = inspect_repo(path).await?;
    if status.head_sha.as_deref() != saved_materialization.materialized_head_sha.as_deref() {
        return Err(AppError::Conflict(
            "cannot Disable/Uninstall an active Comfy Kitchen source override while the checkout HEAD differs from the deployed source revision; update/repair Kitchen or use Restore ComfyUI Kitchen first"
                .to_string(),
        ));
    }
    if status.is_dirty {
        return Err(AppError::Conflict(
            "cannot Disable/Uninstall an active Comfy Kitchen source override from a dirty checkout because a failed lifecycle transition could not safely rebuild the previous runtime; clean/stash the checkout or Untrack instead"
                .to_string(),
        ));
    }
    Ok(())
}

fn combine_kitchen_lifecycle_recovery_error(original: AppError, recovery: AppError) -> AppError {
    AppError::Process(format!(
        "{original}; additionally failed to restore the previous managed Comfy Kitchen source runtime after the lifecycle failure: {recovery}"
    ))
}

async fn recover_kitchen_source_after_lifecycle_failure(
    state: &AppState,
    app: &AppHandle,
    operation_id: &str,
    installation: &Installation,
    repo: &ManagedRepo,
) -> AppResult<()> {
    let saved_materialization = repo.materialization_state.clone().ok_or_else(|| {
        AppError::Conflict(
            "Kitchen lifecycle recovery has no saved source materialization".to_string(),
        )
    })?;
    let path = Path::new(&repo.local_path);
    if !path.exists() || !has_git_marker(path) || !is_git_repo(path).await {
        return Err(AppError::Conflict(
            "Kitchen lifecycle recovery cannot find the original managed source checkout"
                .to_string(),
        ));
    }
    let status = inspect_repo(path).await?;
    if status.head_sha.as_deref() != saved_materialization.materialized_head_sha.as_deref() {
        return Err(AppError::Conflict(format!(
            "Kitchen lifecycle recovery source HEAD {} differs from the previous materialized HEAD {}",
            status.head_sha.as_deref().unwrap_or("unknown"),
            saved_materialization
                .materialized_head_sha
                .as_deref()
                .unwrap_or("unknown")
        )));
    }

    let mut recovered_repo = repo.clone();
    recovered_repo.current_head_sha = status.head_sha;
    recovered_repo.current_branch = status.branch;
    recovered_repo.is_detached = status.is_detached;
    recovered_repo.is_dirty = status.is_dirty;
    recovered_repo.materialization_state = Some(saved_materialization.clone());

    let runtime = kitchen::probe_kitchen_runtime(installation).await?;
    state.db.set_kitchen_runtime(&installation.id, &runtime)?;
    if kitchen::evaluate_materialization(&recovered_repo, &runtime).status
        == MaterializationStatus::Current
    {
        state
            .db
            .set_repo_materialization_state(&repo.id, Some(&saved_materialization))?;
        log_operation(
            state,
            app,
            operation_id,
            "rollback",
            "info",
            "Kitchen lifecycle mutation failed before changing the source runtime; restored its materialization ownership without rebuilding",
        );
        return Ok(());
    }

    if status.is_dirty {
        return Err(AppError::Conflict(
            "Kitchen lifecycle mutation changed the runtime, but the restored source checkout is dirty and cannot be rebuilt safely"
                .to_string(),
        ));
    }
    log_operation(
        state,
        app,
        operation_id,
        "rollback",
        "warn",
        "Kitchen lifecycle mutation failed after changing runtime ownership; rebuilding the previous managed source revision",
    );
    materialize_kitchen_override_with_recovery(state, app, operation_id, installation, &recovered_repo, true)
        .await
        .map(|_| ())
}

fn restore_moved_kitchen_checkout(original: &Path, moved: &Path) -> AppResult<()> {
    if !moved.exists() {
        return Ok(());
    }
    if original.exists() {
        return Err(AppError::Conflict(format!(
            "cannot restore retained Kitchen checkout {} because the original path {} is already occupied",
            moved.to_string_lossy(),
            original.to_string_lossy()
        )));
    }
    std::fs::rename(moved, original)?;
    Ok(())
}

#[tauri::command]
async fn uninstall_repo(
    app: AppHandle,
    state: State<'_, AppState>,
    input: RepoLifecycleInput,
) -> Result<OperationStart, String> {
    let repo = state
        .db
        .get_repo(&input.repo_id)
        .map_err(|e| e.to_string())?
        .ok_or_else(|| "repo not found".to_string())?;
    ensure_repo_lifecycle_supported(&repo, "Uninstall").map_err(|e| e.to_string())?;
    let installation = state
        .db
        .get_installation(&repo.installation_id)
        .map_err(|e| e.to_string())?
        .ok_or_else(|| "installation not found".to_string())?;
    let background_work_lock = state.background_work_lock();
    let _background_work_accept_guard = background_work_lock.lock().await;
    let op = state
        .db
        .create_operation(
            &installation.id,
            Some(&repo.id),
            OperationKind::UninstallRepo,
            Some(&repo.local_path),
        )
        .map_err(|e| e.to_string())?;
    let op_id = op.id.clone();
    let state_handle = app.state::<AppState>().inner().clone();
    tauri::async_runtime::spawn(async move {
        let _ = run_uninstall_repo(app, state_handle, installation, repo, op_id).await;
    });
    Ok(OperationStart {
        operation_id: op.id,
    })
}

async fn run_uninstall_repo(
    app: AppHandle,
    state: AppState,
    installation: Installation,
    repo: ManagedRepo,
    operation_id: String,
) -> AppResult<()> {
    let _background_work_guard = acquire_background_work_guard(&state).await;
    state.db.set_operation_running(&operation_id)?;
    let repo_lock = state.repo_lock(&repo.id).await;
    let _guard = repo_lock.lock().await;
    let result = async {
        let path = PathBuf::from(&repo.local_path);
        let source_active = kitchen_lifecycle_requires_comfy_restore(
            &repo.kind,
            repo.materialization_state.is_some(),
            &OperationKind::UninstallRepo,
        );
        log_operation(
            &state,
            &app,
            &operation_id,
            "preflight",
            "info",
            format!("uninstalling {}", repo.display_name),
        );

        if source_active {
            ensure_kitchen_lifecycle_source_recoverable(&repo).await?;
            let retained_root = installation_retained_backup_root(&installation, "uninstalling");
            std::fs::create_dir_all(&retained_root)?;
            let retained_path = choose_tracking_backup_path(&path, &retained_root);
            let mutation_result = async {
                restore_comfy_requirement_for_repo(
                    &state,
                    &app,
                    &operation_id,
                    &installation,
                    &repo,
                )
                .await?;
                if path.exists() {
                    std::fs::rename(&path, &retained_path)?;
                }
                state.db.delete_repo(&repo.id)?;
                Ok::<(), AppError>(())
            }
            .await;

            if let Err(original_error) = mutation_result {
                let recovery_result = async {
                    restore_moved_kitchen_checkout(&path, &retained_path)?;
                    recover_kitchen_source_after_lifecycle_failure(
                        &state,
                        &app,
                        &operation_id,
                        &installation,
                        &repo,
                    )
                    .await
                }
                .await;
                return Err(match recovery_result {
                    Ok(()) => original_error,
                    Err(recovery_error) => combine_kitchen_lifecycle_recovery_error(
                        original_error,
                        recovery_error,
                    ),
                });
            }

            if retained_path.exists() {
                if let Err(cleanup_error) = remove_path_with_retries(&retained_path).await {
                    return Err(AppError::Io(format!(
                        "Kitchen runtime was restored to ComfyUI ownership and Patcher source management was removed, but the retained source checkout could not be deleted from {}: {cleanup_error}",
                        retained_path.to_string_lossy()
                    )));
                }
            }
        } else {
            if path.exists() {
                remove_path_with_retries(&path).await?;
            }
            state.db.delete_repo(&repo.id)?;
        }

        state
            .db
            .finish_operation(&operation_id, OperationStatus::Succeeded, None, None)?;
        log_operation(
            &state,
            &app,
            &operation_id,
            "done",
            "info",
            "repo uninstall completed",
        );
        Ok::<(), AppError>(())
    }
    .await;
    if let Err(err) = result {
        state.db.finish_operation(
            &operation_id,
            OperationStatus::Failed,
            Some(&err.to_string()),
            None,
        )?;
        log_operation(
            &state,
            &app,
            &operation_id,
            "error",
            "error",
            err.to_string(),
        );
        return Err(err);
    }
    Ok(())
}

#[tauri::command]
async fn disable_repo(
    app: AppHandle,
    state: State<'_, AppState>,
    input: RepoLifecycleInput,
) -> Result<OperationStart, String> {
    let repo = state
        .db
        .get_repo(&input.repo_id)
        .map_err(|e| e.to_string())?
        .ok_or_else(|| "repo not found".to_string())?;
    ensure_repo_lifecycle_supported(&repo, "Disable").map_err(|e| e.to_string())?;
    let installation = state
        .db
        .get_installation(&repo.installation_id)
        .map_err(|e| e.to_string())?
        .ok_or_else(|| "installation not found".to_string())?;
    let background_work_lock = state.background_work_lock();
    let _background_work_accept_guard = background_work_lock.lock().await;
    let op = state
        .db
        .create_operation(
            &installation.id,
            Some(&repo.id),
            OperationKind::DisableRepo,
            Some(&repo.local_path),
        )
        .map_err(|e| e.to_string())?;
    let op_id = op.id.clone();
    let state_handle = app.state::<AppState>().inner().clone();
    tauri::async_runtime::spawn(async move {
        let _ = run_disable_repo(app, state_handle, installation, repo, op_id).await;
    });
    Ok(OperationStart {
        operation_id: op.id,
    })
}

async fn run_disable_repo(
    app: AppHandle,
    state: AppState,
    installation: Installation,
    repo: ManagedRepo,
    operation_id: String,
) -> AppResult<()> {
    let _background_work_guard = acquire_background_work_guard(&state).await;
    state.db.set_operation_running(&operation_id)?;
    let repo_lock = state.repo_lock(&repo.id).await;
    let _guard = repo_lock.lock().await;
    let result = async {
        let path = PathBuf::from(&repo.local_path);
        let disabled_root = installation_retained_backup_root(&installation, "disabled");
        std::fs::create_dir_all(&disabled_root)?;
        let disabled_path = choose_tracking_backup_path(&path, &disabled_root);
        let source_active = kitchen_lifecycle_requires_comfy_restore(
            &repo.kind,
            repo.materialization_state.is_some(),
            &OperationKind::DisableRepo,
        );
        log_operation(
            &state,
            &app,
            &operation_id,
            "preflight",
            "info",
            format!(
                "moving {} to disabled location {}",
                repo.display_name,
                disabled_path.to_string_lossy()
            ),
        );

        if source_active {
            ensure_kitchen_lifecycle_source_recoverable(&repo).await?;
            let mutation_result = async {
                restore_comfy_requirement_for_repo(
                    &state,
                    &app,
                    &operation_id,
                    &installation,
                    &repo,
                )
                .await?;
                if path.exists() {
                    std::fs::rename(&path, &disabled_path)?;
                }
                state.db.delete_repo(&repo.id)?;
                Ok::<(), AppError>(())
            }
            .await;

            if let Err(original_error) = mutation_result {
                let recovery_result = async {
                    restore_moved_kitchen_checkout(&path, &disabled_path)?;
                    recover_kitchen_source_after_lifecycle_failure(
                        &state,
                        &app,
                        &operation_id,
                        &installation,
                        &repo,
                    )
                    .await
                }
                .await;
                return Err(match recovery_result {
                    Ok(()) => original_error,
                    Err(recovery_error) => {
                        combine_kitchen_lifecycle_recovery_error(original_error, recovery_error)
                    }
                });
            }
        } else {
            if path.exists() {
                std::fs::rename(&path, &disabled_path)?;
            }
            state.db.delete_repo(&repo.id)?;
        }

        state
            .db
            .finish_operation(&operation_id, OperationStatus::Succeeded, None, None)?;
        log_operation(
            &state,
            &app,
            &operation_id,
            "done",
            "info",
            "repo disable completed",
        );
        Ok::<(), AppError>(())
    }
    .await;
    if let Err(err) = result {
        state.db.finish_operation(
            &operation_id,
            OperationStatus::Failed,
            Some(&err.to_string()),
            None,
        )?;
        log_operation(
            &state,
            &app,
            &operation_id,
            "error",
            "error",
            err.to_string(),
        );
        return Err(err);
    }
    Ok(())
}

#[tauri::command]
async fn untrack_repo(
    app: AppHandle,
    state: State<'_, AppState>,
    input: RepoLifecycleInput,
) -> Result<OperationStart, String> {
    let repo = state
        .db
        .get_repo(&input.repo_id)
        .map_err(|e| e.to_string())?
        .ok_or_else(|| "repo not found".to_string())?;
    ensure_repo_lifecycle_supported(&repo, "Untrack").map_err(|e| e.to_string())?;
    let installation = state
        .db
        .get_installation(&repo.installation_id)
        .map_err(|e| e.to_string())?
        .ok_or_else(|| "installation not found".to_string())?;
    let background_work_lock = state.background_work_lock();
    let _background_work_accept_guard = background_work_lock.lock().await;
    let op = state
        .db
        .create_operation(
            &installation.id,
            Some(&repo.id),
            OperationKind::UntrackRepo,
            Some(&repo.local_path),
        )
        .map_err(|e| e.to_string())?;
    let op_id = op.id.clone();
    let state_handle = app.state::<AppState>().inner().clone();
    tauri::async_runtime::spawn(async move {
        let _ = run_untrack_repo(app, state_handle, repo, op_id).await;
    });
    Ok(OperationStart {
        operation_id: op.id,
    })
}

async fn run_untrack_repo(
    app: AppHandle,
    state: AppState,
    repo: ManagedRepo,
    operation_id: String,
) -> AppResult<()> {
    let _background_work_guard = acquire_background_work_guard(&state).await;
    state.db.set_operation_running(&operation_id)?;
    let repo_lock = state.repo_lock(&repo.id).await;
    let _guard = repo_lock.lock().await;
    let result = async {
        log_operation(
            &state,
            &app,
            &operation_id,
            "preflight",
            "info",
            format!("stopping management for {}", repo.display_name),
        );
        if repo.kind == RepoKind::Kitchen && repo.materialization_state.is_some() {
            log_operation(
                &state,
                &app,
                &operation_id,
                "materialization",
                "warn",
                "stopping Kitchen source management without changing the currently installed comfy-kitchen runtime; Patcher will no longer reassert this source build",
            );
        }
        state
            .db
            .ignore_repo_path(&repo.installation_id, &repo.kind, &repo.local_path)?;
        state.db.delete_repo(&repo.id)?;
        state.db.finish_operation(&operation_id, OperationStatus::Succeeded, None, None)?;
        log_operation(
            &state,
            &app,
            &operation_id,
            "done",
            "info",
            "repo untrack completed",
        );
        Ok::<(), AppError>(())
    }
    .await;
    if let Err(err) = result {
        state.db.finish_operation(
            &operation_id,
            OperationStatus::Failed,
            Some(&err.to_string()),
            None,
        )?;
        log_operation(
            &state,
            &app,
            &operation_id,
            "error",
            "error",
            err.to_string(),
        );
        return Err(err);
    }
    Ok(())
}

#[tauri::command]
async fn start_installation(
    app: AppHandle,
    state: State<'_, AppState>,
    input: StartInstallationInput,
) -> Result<OperationStart, String> {
    let lifecycle_lock = state.lifecycle_lock();
    let _lifecycle_accept_guard = lifecycle_lock.lock().await;
    let installation = state
        .db
        .get_installation(&input.installation_id)
        .map_err(|e| e.to_string())?
        .ok_or_else(|| "installation not found".to_string())?;
    let op = state
        .db
        .create_operation(
            &installation.id,
            None,
            OperationKind::StartInstallation,
            None,
        )
        .map_err(|e| e.to_string())?;
    let op_id = op.id.clone();
    let state_handle = app.state::<AppState>().inner().clone();
    tauri::async_runtime::spawn(async move {
        let _ = run_start_installation(app, state_handle, installation, op_id).await;
    });
    Ok(OperationStart {
        operation_id: op.id,
    })
}

async fn run_start_installation(
    app: AppHandle,
    state: AppState,
    installation: Installation,
    operation_id: String,
) -> AppResult<()> {
    let _background_work_guard = acquire_background_work_guard(&state).await;
    state.db.set_operation_running(&operation_id)?;
    let lock = state.installation_lock(&installation.id).await;
    let _guard = lock.lock().await;
    let lifecycle_lock = state.lifecycle_lock();
    let _lifecycle_guard = lifecycle_lock.lock().await;
    let result = async {
        ensure_kitchen_runtime_ready_for_launch(&state, &installation).await?;
        let require_managed_frontend_dist = state
            .db
            .get_installation_detail(&installation.id)?
            .frontend_repo
            .is_some();
        let profile = effective_launch_profile(&installation, require_managed_frontend_dist)?;
        log_operation(
            &state,
            &app,
            &operation_id,
            "start",
            "info",
            "starting installation",
        );
        state.processes.start(&installation.id, &profile).await?;
        state
            .db
            .finish_operation(&operation_id, OperationStatus::Succeeded, None, None)?;
        log_operation(
            &state,
            &app,
            &operation_id,
            "done",
            "info",
            "start completed",
        );
        Ok::<(), AppError>(())
    }
    .await;
    if let Err(err) = result {
        state.db.finish_operation(
            &operation_id,
            OperationStatus::Failed,
            Some(&err.to_string()),
            None,
        )?;
        log_operation(
            &state,
            &app,
            &operation_id,
            "error",
            "error",
            err.to_string(),
        );
        return Err(err);
    }
    Ok(())
}

#[tauri::command]
async fn stop_installation(
    app: AppHandle,
    state: State<'_, AppState>,
    input: StopInstallationInput,
) -> Result<OperationStart, String> {
    let lifecycle_lock = state.lifecycle_lock();
    let _lifecycle_accept_guard = lifecycle_lock.lock().await;
    let installation = state
        .db
        .get_installation(&input.installation_id)
        .map_err(|e| e.to_string())?
        .ok_or_else(|| "installation not found".to_string())?;
    let op = state
        .db
        .create_operation(
            &installation.id,
            None,
            OperationKind::StopInstallation,
            None,
        )
        .map_err(|e| e.to_string())?;
    let op_id = op.id.clone();
    let state_handle = app.state::<AppState>().inner().clone();
    tauri::async_runtime::spawn(async move {
        let _ = run_stop_installation(app, state_handle, installation, op_id).await;
    });
    Ok(OperationStart {
        operation_id: op.id,
    })
}

async fn run_stop_installation(
    app: AppHandle,
    state: AppState,
    installation: Installation,
    operation_id: String,
) -> AppResult<()> {
    state.db.set_operation_running(&operation_id)?;
    let lock = state.installation_lock(&installation.id).await;
    let _guard = lock.lock().await;
    let lifecycle_lock = state.lifecycle_lock();
    let _lifecycle_guard = lifecycle_lock.lock().await;
    let result = async {
        let profile = installation
            .launch_profile
            .clone()
            .ok_or_else(|| AppError::Process("installation has no launch profile".to_string()))?;
        log_operation(
            &state,
            &app,
            &operation_id,
            "stop",
            "info",
            "stopping installation",
        );
        let stopped = state.processes.stop(&installation.id, &profile).await?;
        if !stopped {
            log_operation(
                &state,
                &app,
                &operation_id,
                "stop",
                "info",
                "installation was already stopped",
            );
        }
        state
            .db
            .finish_operation(&operation_id, OperationStatus::Succeeded, None, None)?;
        log_operation(
            &state,
            &app,
            &operation_id,
            "done",
            "info",
            "stop completed",
        );
        Ok::<(), AppError>(())
    }
    .await;
    if let Err(err) = result {
        state.db.finish_operation(
            &operation_id,
            OperationStatus::Failed,
            Some(&err.to_string()),
            None,
        )?;
        log_operation(
            &state,
            &app,
            &operation_id,
            "error",
            "error",
            err.to_string(),
        );
        return Err(err);
    }
    Ok(())
}

#[tauri::command]
async fn restart_installation(
    app: AppHandle,
    state: State<'_, AppState>,
    input: RestartInstallationInput,
) -> Result<OperationStart, String> {
    let lifecycle_lock = state.lifecycle_lock();
    let _lifecycle_accept_guard = lifecycle_lock.lock().await;
    let installation = state
        .db
        .get_installation(&input.installation_id)
        .map_err(|e| e.to_string())?
        .ok_or_else(|| "installation not found".to_string())?;
    let op = state
        .db
        .create_operation(
            &installation.id,
            None,
            OperationKind::RestartInstallation,
            None,
        )
        .map_err(|e| e.to_string())?;
    let op_id = op.id.clone();
    let state_handle = app.state::<AppState>().inner().clone();
    tauri::async_runtime::spawn(async move {
        let _ = run_restart_installation(app, state_handle, installation, op_id).await;
    });
    Ok(OperationStart {
        operation_id: op.id,
    })
}

async fn run_restart_installation(
    app: AppHandle,
    state: AppState,
    installation: Installation,
    operation_id: String,
) -> AppResult<()> {
    let _background_work_guard = acquire_background_work_guard(&state).await;
    state.db.set_operation_running(&operation_id)?;
    let lock = state.installation_lock(&installation.id).await;
    let _guard = lock.lock().await;
    let lifecycle_lock = state.lifecycle_lock();
    let _lifecycle_guard = lifecycle_lock.lock().await;
    let result = async {
        ensure_kitchen_runtime_ready_for_launch(&state, &installation).await?;
        let require_managed_frontend_dist = state
            .db
            .get_installation_detail(&installation.id)?
            .frontend_repo
            .is_some();
        let profile = effective_launch_profile(&installation, require_managed_frontend_dist)?;
        log_operation(
            &state,
            &app,
            &operation_id,
            "restart",
            "info",
            "restarting installation",
        );
        state.processes.restart(&installation.id, &profile).await?;
        state
            .db
            .finish_operation(&operation_id, OperationStatus::Succeeded, None, None)?;
        log_operation(
            &state,
            &app,
            &operation_id,
            "done",
            "info",
            "restart completed",
        );
        Ok::<(), AppError>(())
    }
    .await;
    if let Err(err) = result {
        state.db.finish_operation(
            &operation_id,
            OperationStatus::Failed,
            Some(&err.to_string()),
            None,
        )?;
        log_operation(
            &state,
            &app,
            &operation_id,
            "error",
            "error",
            err.to_string(),
        );
        return Err(err);
    }
    Ok(())
}

#[tauri::command]
fn list_operations(
    state: State<'_, AppState>,
    installation_id: Option<String>,
) -> Result<Vec<OperationRecord>, String> {
    state
        .db
        .list_operations(installation_id.as_deref())
        .map_err(|e| e.to_string())
}

#[tauri::command]
fn get_operation_log(state: State<'_, AppState>, operation_id: String) -> Result<String, String> {
    state
        .db
        .get_operation_log(&operation_id)
        .map_err(|e| e.to_string())
}

#[tauri::command]
fn list_checkpoints(
    state: State<'_, AppState>,
    repo_id: String,
) -> Result<Vec<RepoCheckpoint>, String> {
    state
        .db
        .list_checkpoints(&repo_id)
        .map_err(|e| e.to_string())
}

#[cfg(desktop)]
mod app_updates {
    use super::shutdown_managed_installations;
    use crate::state::AppState;
    use serde::Serialize;
    use tauri::{AppHandle, Emitter, State};
    use tauri_plugin_updater::{Update, UpdaterExt};

    const APP_UPDATE_EVENT: &str = "app-update-event";
    const UPDATE_ENDPOINT: &str =
        "https://github.com/xmarre/ComfyUI-Patcher/releases/latest/download/latest.json";

    #[derive(Default)]
    pub struct PendingUpdate(pub tokio::sync::Mutex<Option<Update>>);

    #[derive(Serialize)]
    #[serde(rename_all = "camelCase")]
    pub struct UpdateMetadata {
        version: String,
        current_version: String,
    }

    #[derive(Serialize)]
    #[serde(rename_all = "camelCase")]
    pub struct UpdateCheckResult {
        enabled: bool,
        disabled_reason: Option<String>,
        update: Option<UpdateMetadata>,
    }

    #[derive(Clone, Serialize)]
    #[serde(rename_all = "camelCase")]
    pub struct UpdateEvent {
        kind: String,
        chunk_length: Option<usize>,
        content_length: Option<u64>,
    }

    fn updater_pubkey(app: &AppHandle) -> Option<String> {
        let updater = app.config().plugins.0.get("updater")?;
        let pubkey = updater.get("pubkey")?.as_str()?.trim();
        (!pubkey.is_empty()).then(|| pubkey.to_owned())
    }

    fn emit_update_event(app: &AppHandle, event: UpdateEvent) {
        let _ = app.emit(APP_UPDATE_EVENT, event);
    }

    #[tauri::command]
    pub async fn fetch_app_update(
        app: AppHandle,
        pending_update: State<'_, PendingUpdate>,
    ) -> Result<UpdateCheckResult, String> {
        {
            let mut pending = pending_update.0.lock().await;
            pending.take();
        }

        let pubkey = updater_pubkey(&app)
            .ok_or_else(|| "updater configuration is missing plugins.updater.pubkey".to_string())?;

        let update = app
            .updater_builder()
            .pubkey(&pubkey)
            .endpoints(vec![UPDATE_ENDPOINT
                .parse()
                .map_err(|e: url::ParseError| e.to_string())?])
            .map_err(|e| e.to_string())?
            .build()
            .map_err(|e| e.to_string())?
            .check()
            .await
            .map_err(|e| e.to_string())?;

        let metadata = update.as_ref().map(|update| UpdateMetadata {
            version: update.version.clone(),
            current_version: app.package_info().version.to_string(),
        });

        let mut pending = pending_update.0.lock().await;
        *pending = update;

        Ok(UpdateCheckResult {
            enabled: true,
            disabled_reason: None,
            update: metadata,
        })
    }

    #[tauri::command]
    pub async fn install_app_update(
        app: AppHandle,
        state: State<'_, AppState>,
        pending_update: State<'_, PendingUpdate>,
    ) -> Result<(), String> {
        let lifecycle_lock = state.lifecycle_lock();
        let _lifecycle_guard = lifecycle_lock.lock().await;
        let background_work_lock = state.background_work_lock();
        let _background_work_guard = background_work_lock
            .try_lock()
            .map_err(|_| "cannot install update while operations are running".to_string())?;
        if state
            .db
            .has_in_flight_background_operations()
            .map_err(|e| e.to_string())?
        {
            return Err("cannot install update while operations are running".to_string());
        }
        if state
            .db
            .has_in_flight_lifecycle_operations()
            .map_err(|e| e.to_string())?
        {
            return Err("cannot install update while operations are running".to_string());
        }
        let update = {
            let mut pending = pending_update.0.lock().await;
            pending
                .take()
                .ok_or_else(|| "there is no pending update; check for updates first".to_string())?
        };

        shutdown_managed_installations(state.inner().clone())
            .await
            .map_err(|e| e.to_string())?;

        let mut started = false;
        update
            .download_and_install(
                |chunk_length, content_length| {
                    if !started {
                        emit_update_event(
                            &app,
                            UpdateEvent {
                                kind: "started".to_string(),
                                chunk_length: None,
                                content_length,
                            },
                        );
                        started = true;
                    }
                    emit_update_event(
                        &app,
                        UpdateEvent {
                            kind: "progress".to_string(),
                            chunk_length: Some(chunk_length),
                            content_length: None,
                        },
                    );
                },
                || {
                    emit_update_event(
                        &app,
                        UpdateEvent {
                            kind: "finished".to_string(),
                            chunk_length: None,
                            content_length: None,
                        },
                    );
                },
            )
            .await
            .map_err(|e| e.to_string())
    }
}

#[cfg(not(desktop))]
mod app_updates {
    use serde::Serialize;
    use tauri::{AppHandle, State};

    #[derive(Default)]
    pub struct PendingUpdate;

    #[derive(Serialize)]
    #[serde(rename_all = "camelCase")]
    pub struct UpdateMetadata {
        version: String,
        current_version: String,
    }

    #[derive(Serialize)]
    #[serde(rename_all = "camelCase")]
    pub struct UpdateCheckResult {
        enabled: bool,
        disabled_reason: Option<String>,
        update: Option<UpdateMetadata>,
    }

    #[tauri::command]
    pub async fn fetch_app_update(
        _app: AppHandle,
        _pending_update: State<'_, PendingUpdate>,
    ) -> Result<UpdateCheckResult, String> {
        Ok(UpdateCheckResult {
            enabled: false,
            disabled_reason: Some("Updater is only supported on desktop builds.".to_string()),
            update: None,
        })
    }

    #[tauri::command]
    pub async fn install_app_update(
        _app: AppHandle,
        _pending_update: State<'_, PendingUpdate>,
    ) -> Result<(), String> {
        Err("Updater is only supported on desktop builds.".to_string())
    }
}

async fn shutdown_managed_installations(state: AppState) -> AppResult<()> {
    let installations = match state.db.list_installations() {
        Ok(installations) => installations,
        Err(_) => {
            state.processes.shutdown_all().await;
            return Ok(());
        }
    };

    for installation in installations {
        if let Some(profile) = installation.launch_profile.as_ref() {
            if state
                .processes
                .stop(&installation.id, profile)
                .await
                .is_err()
            {
                if let Err(force_stop_error) = state.processes.force_stop(&installation.id).await {
                    return Err(AppError::Process(format!(
                        "failed to stop managed installation '{}' during app update handoff: {}",
                        installation.name, force_stop_error
                    )));
                }
            }
        } else {
            state
                .processes
                .force_stop(&installation.id)
                .await
                .map_err(|error| {
                    AppError::Process(format!(
                    "failed to force-stop managed installation '{}' during app update handoff: {}",
                    installation.name, error
                ))
                })?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod frontend_dependency_cleanup_tests {
    use super::*;

    #[tokio::test]
    async fn failed_sync_restores_generated_lockfile_before_checkpoint_switch() {
        struct TempRepo(PathBuf);
        impl Drop for TempRepo {
            fn drop(&mut self) {
                let _ = std::fs::remove_dir_all(&self.0);
            }
        }
        let repo = TempRepo(std::env::temp_dir().join(format!(
            "comfyui-patcher-frontend-rollback-{}",
            uuid::Uuid::new_v4()
        )));
        std::fs::create_dir_all(&repo.0).unwrap();
        let git = |args: &[&str]| {
            let output = std::process::Command::new("git")
                .args(args)
                .current_dir(&repo.0)
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "git {:?}: {}",
                args,
                String::from_utf8_lossy(&output.stderr)
            );
            String::from_utf8_lossy(&output.stdout).trim().to_owned()
        };
        git(&["init", "-b", "patcher/stack"]);
        git(&["config", "user.name", "Patcher Test"]);
        git(&["config", "user.email", "test@example.invalid"]);
        git(&["config", "commit.gpgsign", "false"]);
        let lockfile = repo.0.join("pnpm-lock.yaml");
        std::fs::write(&lockfile, "old lockfile\n").unwrap();
        git(&["add", "pnpm-lock.yaml"]);
        git(&["commit", "-m", "old"]);
        let old_head = git(&["rev-parse", "HEAD"]);
        std::fs::write(&lockfile, "new lockfile\n").unwrap();
        git(&["add", "pnpm-lock.yaml"]);
        git(&["commit", "-m", "new"]);
        std::fs::write(&lockfile, "generated lockfile\n").unwrap();
        assert!(switch_branch(&repo.0, "patcher/stack", Some(&old_head))
            .await
            .is_err());

        let result = finish_dependency_sync_with_cleanup(
            Err(AppError::Dependency("compiler failed".to_owned())),
            async {
                assert_eq!(
                    restore_frontend_lockfile_artifacts(&repo.0).await?,
                    vec!["pnpm-lock.yaml".to_owned()]
                );
                Ok(())
            },
        )
        .await;
        assert!(result.unwrap_err().to_string().contains("compiler failed"));
        switch_branch(&repo.0, "patcher/stack", Some(&old_head))
            .await
            .unwrap();
        assert_eq!(git(&["rev-parse", "HEAD"]), old_head);
        assert!(git(&["status", "--porcelain"]).is_empty());
    }

    #[tokio::test]
    async fn failed_sync_retains_cleanup_error_without_hiding_primary_error() {
        let result = finish_dependency_sync_with_cleanup(
            Err(AppError::Dependency("compiler failed".to_owned())),
            async { Err(AppError::Git("cleanup failed".to_owned())) },
        )
        .await
        .unwrap_err()
        .to_string();
        assert!(result.contains("compiler failed"));
        assert!(result.contains("cleanup failed"));
    }
}

#[cfg(test)]
mod overlay_selection_tests {
    use super::*;

    fn state() -> TrackedRepoState {
        let remote = "https://github.com/example/repo".to_string();
        TrackedRepoState {
            version: STACK_TRACKING_VERSION,
            base: TrackedBaseTarget {
                source_input: "main".to_string(),
                target_kind: TargetKind::Branch,
                canonical_repo_url: remote.clone(),
                checkout_ref: "main".to_string(),
                resolved_sha: None,
                summary_label: "branch main".to_string(),
            },
            overlays: (14..=16).map(|n| TrackedPrOverlay {
                id: format!("pr-{n}"),
                source_input: format!("{remote}/pull/{n}"),
                canonical_repo_url: remote.clone(),
                pr_number: n,
                pr_base_repo_url: remote.clone(),
                pr_base_ref: "main".to_string(),
                pr_head_repo_url: Some(remote.clone()),
                pr_head_ref: Some(format!("feature/{n}")),
                resolved_sha: None,
                summary_label: format!("PR #{n}"),
                position: (n - 14) as usize,
                enabled: true,
                last_apply_status: None,
                last_error: None,
            }).collect(),
            materialized_branch: Some(STACK_BRANCH_NAME.to_string()),
        }
    }

    fn request(current: &TrackedRepoState) -> ApplyRepoOverlaySelectionInput {
        ApplyRepoOverlaySelectionInput {
            repo_id: "repo".to_string(),
            expected_base_input: current.base.source_input.clone(),
            expected_overlays: current.overlays.iter().map(|overlay| ExpectedRepoOverlay {
                overlay_id: overlay.id.clone(),
                enabled: overlay.enabled,
            }).collect(),
            overlays: Vec::new(),
            dirty_repo_strategy: DirtyRepoStrategy::Stash,
            sync_dependencies: false,
        }
    }

    #[test]
    fn empty_selection_removes_all_without_intermediate_validation() {
        let current = state();
        let requested = request(&current);
        ensure_overlay_selection_is_current(&current, &requested).unwrap();
        assert!(select_existing_repo_overlays(&current, &requested.overlays).unwrap().is_empty());
    }

    #[test]
    fn stale_selection_detects_order_and_activation_changes() {
        let current = state();
        let requested = request(&current);
        let mut changed = current.clone();
        changed.overlays.swap(0, 1);
        assert!(ensure_overlay_selection_is_current(&changed, &requested).is_err());
        changed = current.clone();
        changed.overlays[0].enabled = false;
        assert!(ensure_overlay_selection_is_current(&changed, &requested).is_err());
    }

    #[test]
    fn selection_preserves_user_order_activation_and_original_state() {
        let current = state();
        let choices = [
            SelectedRepoOverlay {
                overlay_id: Some("pr-16".to_string()), source_input: None, enabled: false,
            },
            SelectedRepoOverlay {
                overlay_id: Some("pr-14".to_string()), source_input: None, enabled: true,
            },
        ];
        let selected = select_existing_repo_overlays(&current, &choices).unwrap()
            .into_iter().map(Option::unwrap).collect::<Vec<_>>();
        assert_eq!(selected.iter().map(|overlay| overlay.pr_number).collect::<Vec<_>>(), vec![16, 14]);
        assert!(!selected[0].enabled);
        assert!(selected[1].enabled);
        assert_eq!(current.overlays.len(), 3);
    }

    #[test]
    fn newly_staged_child_preserves_declared_parent_from_resolved_pr_metadata() {
        let remote = "https://github.com/example/repo";
        let resolved = |number: u64, base: &str, head: &str| ResolvedTarget {
            source_input: format!("{remote}/pull/{number}"),
            target_kind: TargetKind::Pr,
            canonical_repo_url: remote.to_string(),
            fetch_url: format!("{remote}.git"),
            checkout_ref: format!("patcher/pr-{number}"),
            resolved_sha: Some(format!("{number:040x}")),
            pr_number: Some(number),
            pr_base_repo_url: Some(remote.to_string()),
            pr_base_ref: Some(base.to_string()),
            pr_head_repo_url: Some(remote.to_string()),
            pr_head_ref: Some(head.to_string()),
            summary_label: format!("PR #{number}"),
            suggested_local_dir_name: "repo".to_string(),
        };
        let mut selected = state();
        selected.overlays = vec![
            make_tracked_overlay(&resolved(15, "main", "feature/parent"), 0).unwrap(),
            make_tracked_overlay(&resolved(16, "feature/parent", "feature/child"), 1).unwrap(),
        ];
        assert_eq!(selected.overlays[1].pr_base_ref, "feature/parent");
        validate_overlay_stack(&selected).unwrap();
        selected.overlays.remove(0);
        assert!(validate_overlay_stack(&selected).is_err());
    }

    #[test]
    fn stacked_dependency_can_be_removed_in_one_final_selection() {
        let mut current = state();
        current.overlays[1].pr_head_ref = Some("feature/parent".to_string());
        current.overlays[2].pr_base_ref = "feature/parent".to_string();
        validate_overlay_stack(&current).unwrap();

        let choose = |id: &str, enabled| SelectedRepoOverlay {
            overlay_id: Some(id.to_string()),
            source_input: None,
            enabled,
        };
        let mut intermediate = current.clone();
        intermediate.overlays = select_existing_repo_overlays(
            &current,
            &[choose("pr-14", true), choose("pr-15", false), choose("pr-16", true)],
        ).unwrap().into_iter().map(Option::unwrap).collect();
        assert!(validate_overlay_stack(&intermediate).is_err());

        let mut final_state = current.clone();
        final_state.overlays = select_existing_repo_overlays(
            &current, &[choose("pr-14", true)],
        ).unwrap().into_iter().map(Option::unwrap).collect();
        validate_overlay_stack(&final_state).unwrap();
        final_state.overlays.clear();
        validate_overlay_stack(&final_state).unwrap();
    }

    #[test]
    fn selection_input_uses_frontend_camel_case_shape() {
        let payload = serde_json::json!({
            "repoId": "repo",
            "expectedBaseInput": "main",
            "expectedOverlays": [{"overlayId": "pr-14", "enabled": true}],
            "overlays": [{"overlayId": null, "sourceInput": "https://github.com/example/repo/pull/20", "enabled": true}],
            "dirtyRepoStrategy": "stash",
            "syncDependencies": false
        });
        let input: ApplyRepoOverlaySelectionInput = serde_json::from_value(payload).unwrap();
        assert_eq!(input.expected_overlays[0].overlay_id, "pr-14");
        assert_eq!(input.overlays[0].overlay_id, None);
        assert_eq!(input.overlays[0].enabled, true);
    }

    #[test]
    fn malformed_unknown_and_duplicate_overlay_ids_are_rejected() {
        let current = state();
        let choice = |id: &str| SelectedRepoOverlay {
            overlay_id: Some(id.to_string()), source_input: None, enabled: true,
        };
        assert!(select_existing_repo_overlays(&current, &[choice("pr-14"), choice("pr-14")]).is_err());
        assert!(select_existing_repo_overlays(&current, &[choice("pr-99")]).is_err());
        assert!(select_existing_repo_overlays(&current, &[SelectedRepoOverlay {
            overlay_id: None, source_input: Some(" ".to_string()), enabled: true,
        }]).is_err());
    }
}

#[cfg(test)]
mod kitchen_management_tests {
    use super::*;

    #[test]
    fn kitchen_uses_official_upstream_before_a_checkout_exists() {
        assert_eq!(
            default_remote_for_repo_kind(&RepoKind::Kitchen),
            Some(kitchen::DEFAULT_KITCHEN_REPO_URL)
        );
        assert_eq!(default_remote_for_repo_kind(&RepoKind::Core), None);
        assert_eq!(default_remote_for_repo_kind(&RepoKind::Frontend), None);
        assert_eq!(default_remote_for_repo_kind(&RepoKind::CustomNode), None);
    }

    #[test]
    fn installation_wide_order_keeps_kitchen_after_python_dependency_repos() {
        assert!(
            installation_repo_priority(&RepoKind::Kitchen)
                > installation_repo_priority(&RepoKind::CustomNode)
        );
        assert!(
            installation_repo_priority(&RepoKind::Kitchen)
                > installation_repo_priority(&RepoKind::Core)
        );
    }

    #[test]
    fn managed_python_override_policy_is_immediate_only_for_single_python_repo_ops() {
        assert!(should_reassert_managed_kitchen_override(
            &RepoKind::Core,
            ManagedPythonOverrideMode::Immediate
        ));
        assert!(should_reassert_managed_kitchen_override(
            &RepoKind::CustomNode,
            ManagedPythonOverrideMode::Immediate
        ));
        assert!(!should_reassert_managed_kitchen_override(
            &RepoKind::Core,
            ManagedPythonOverrideMode::Deferred
        ));
        assert!(!should_reassert_managed_kitchen_override(
            &RepoKind::Kitchen,
            ManagedPythonOverrideMode::Immediate
        ));
    }

    #[test]
    fn failed_first_source_build_preserves_unchanged_unmanaged_runtime() {
        let previous = KitchenRuntimeProbe {
            distribution_present: true,
            installed_version: Some("0.2.33".to_string()),
            record_sha256: Some("record-a".to_string()),
            import_ok: true,
            ..Default::default()
        };
        let current = KitchenRuntimeProbe {
            probed_at: Some("later".to_string()),
            ..previous.clone()
        };
        assert!(should_preserve_kitchen_runtime(
            false,
            Some(&previous),
            &current
        ));
        assert!(!should_preserve_kitchen_runtime(
            true,
            Some(&previous),
            &current
        ));
        assert!(!should_preserve_kitchen_runtime(
            false, None, &current
        ));
        let changed = KitchenRuntimeProbe {
            record_sha256: Some("record-b".to_string()),
            ..current
        };
        assert!(!should_preserve_kitchen_runtime(
            false,
            Some(&previous),
            &changed
        ));
    }

    #[test]
    fn kitchen_untrack_preserves_runtime_but_remove_and_disable_restore_comfyui_requirement() {
        assert!(kitchen_lifecycle_requires_comfy_restore(
            &RepoKind::Kitchen,
            true,
            &OperationKind::UninstallRepo
        ));
        assert!(kitchen_lifecycle_requires_comfy_restore(
            &RepoKind::Kitchen,
            true,
            &OperationKind::DisableRepo
        ));
        assert!(!kitchen_lifecycle_requires_comfy_restore(
            &RepoKind::Kitchen,
            true,
            &OperationKind::UntrackRepo
        ));
        assert!(!kitchen_lifecycle_requires_comfy_restore(
            &RepoKind::Kitchen,
            false,
            &OperationKind::UninstallRepo
        ));
    }
}

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    let app = tauri::Builder::default()
        .plugin(tauri_plugin_process::init())
        .setup(|app| {
            #[cfg(desktop)]
            app.handle()
                .plugin(tauri_plugin_updater::Builder::new().build())
                .map_err(|e| -> Box<dyn std::error::Error> { Box::new(e) })?;

            let state = AppState::new(app.handle())?;
            app.manage(state);
            app.manage(app_updates::PendingUpdate::default());
            Ok(())
        })
        .invoke_handler(tauri::generate_handler![
            register_installation,
            save_installation,
            delete_installation,
            list_installations,
            get_installation_detail,
            reconcile_installation,
            list_manager_custom_nodes,
            adopt_tracked_custom_nodes,
            resolve_target,
            preview_repo_target,
            preview_tracked_repo_update,
            patch_core,
            install_or_patch_frontend,
            install_or_patch_kitchen,
            get_kitchen_build_settings,
            save_kitchen_build_settings,
            manage_kitchen_build_cache,
            restore_comfy_managed_kitchen,
            install_or_patch_custom_node,
            set_repo_base_target,
            add_repo_overlay,
            apply_repo_overlay_selection,
            set_repo_overlay_enabled,
            remove_repo_overlay,
            move_repo_overlay,
            update_repo,
            update_all,
            rematerialize_tracked_repos,
            rollback_repo,
            restore_checkpoint,
            compare_checkpoint,
            uninstall_repo,
            disable_repo,
            untrack_repo,
            start_installation,
            stop_installation,
            restart_installation,
            list_operations,
            get_operation_log,
            list_checkpoints,
            app_updates::fetch_app_update,
            app_updates::install_app_update,
        ])
        .build(tauri::generate_context!())
        .expect("error while building ComfyUI Patcher");

    app.run(|app_handle, event| {
        if let tauri::RunEvent::ExitRequested { .. } = event {
            let state = app_handle.state::<AppState>().inner().clone();
            tauri::async_runtime::block_on(async move {
                let _ = shutdown_managed_installations(state).await;
            });
        }
    });
}
