use crate::errors::{AppError, AppResult};
use crate::execution::{
    output_command, output_command_bounded, parse_wsl_unc_path, CommandBounds,
};
use crate::models::{DirtyRepoStrategy, RepoActionPreviewCommit, RepoActionPreviewFile};
use regex::Regex;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::path::{Component, Path, PathBuf};
use std::process::Output;
use std::time::Duration;

const OVERLAY_BASE_REF_ROOT: &str = "refs/patcher/overlay-bases";
const OVERLAY_HEAD_REF_ROOT: &str = "refs/patcher/overlay-heads";
const PULL_REQUEST_REF_ROOT: &str = "refs/patcher/pull-requests";

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RepoStatus {
    pub head_sha: Option<String>,
    pub branch: Option<String>,
    pub is_detached: bool,
    pub is_dirty: bool,
    pub changed_files: Vec<String>,
    pub tracked_changed_files: Vec<String>,
    pub untracked_files: Vec<String>,
    pub origin_url: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct StatusEntry {
    code: String,
    paths: Vec<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct StatusBranchMetadata {
    branch: Option<String>,
    is_detached: bool,
}

fn parse_status_entries(output: &str) -> Vec<StatusEntry> {
    let mut entries = Vec::new();
    for line in output.lines() {
        if line.starts_with("## ") || line.len() < 4 {
            continue;
        }
        let code = line[..2].to_string();
        let path = line[3..].trim();
        if path.is_empty() {
            continue;
        }
        if code.starts_with('R') || code.starts_with('C') {
            if let Some((old_path, new_path)) = path.split_once(" -> ") {
                let old_path = old_path.trim();
                let new_path = new_path.trim();
                let paths = [old_path, new_path]
                    .into_iter()
                    .filter(|value| !value.is_empty())
                    .map(|value| value.to_string())
                    .collect::<Vec<_>>();
                if !paths.is_empty() {
                    entries.push(StatusEntry { code, paths });
                }
                continue;
            }
        }
        entries.push(StatusEntry {
            code,
            paths: vec![path.to_string()],
        });
    }
    entries
}

fn normalize_status_path(path: &str) -> String {
    path.replace('\\', "/")
        .trim_start_matches("./")
        .to_string()
}

fn parse_status_branch_metadata(output: &str) -> StatusBranchMetadata {
    let mut metadata = StatusBranchMetadata::default();
    for line in output.lines() {
        let Some(summary) = line.strip_prefix("## ") else {
            continue;
        };
        let branch_summary = summary.split("...").next().unwrap_or(summary).trim();
        if branch_summary.eq_ignore_ascii_case("HEAD (no branch)")
            || branch_summary.eq_ignore_ascii_case("HEAD")
        {
            metadata.branch = None;
            metadata.is_detached = true;
            continue;
        }
        if let Some(branch) = branch_summary.strip_prefix("No commits yet on ") {
            metadata.branch = Some(branch.trim().to_string());
            metadata.is_detached = false;
            continue;
        }
        if let Some(branch) = branch_summary.strip_prefix("Initial commit on ") {
            metadata.branch = Some(branch.trim().to_string());
            metadata.is_detached = false;
            continue;
        }
        metadata.branch = Some(branch_summary.to_string());
        metadata.is_detached = false;
    }
    metadata
}

fn is_ignorable_generated_untracked_path(path: &str) -> bool {
    let normalized = normalize_status_path(path);
    let trimmed = normalized.trim_matches('/');
    if trimmed.is_empty() {
        return false;
    }

    trimmed == "__pycache__"
        || trimmed == ".patcher-build"
        || trimmed.starts_with(".patcher-build/")
        || trimmed.starts_with("__pycache__/")
        || trimmed.contains("/__pycache__/")
        || trimmed.ends_with("/__pycache__")
        || trimmed.ends_with(".pyc")
        || trimmed.ends_with(".pyo")
}

fn filter_meaningful_status_entries(entries: Vec<StatusEntry>) -> Vec<StatusEntry> {
    entries
        .into_iter()
        .filter(|entry| {
            !(entry.code == "??"
                && entry
                    .paths
                    .iter()
                    .all(|path| is_ignorable_generated_untracked_path(path)))
        })
        .collect()
}

const NETWORK_GIT_ENV: &[(&str, &str)] = &[
    ("GIT_TERMINAL_PROMPT", "0"),
    ("GIT_HTTP_LOW_SPEED_LIMIT", "1"),
    ("GIT_HTTP_LOW_SPEED_TIME", "120"),
];

fn network_git_limit(args: &[String]) -> Option<Duration> {
    let minutes = match args.first()?.as_str() {
        "ls-remote" => 3,
        "fetch" => 30,
        "clone" | "submodule" => 60,
        _ => return None,
    };
    Some(Duration::from_secs(minutes * 60))
}

/// Network commands have no user interface to wait for: fail on credential
/// prompts and stalled transfers instead of holding the repository lock.
async fn git_output(args: &[String], cwd: Option<&Path>) -> AppResult<Output> {
    let Some(limit) = network_git_limit(args) else {
        return Ok(output_command("git", args, cwd).await?);
    };
    let bounds = CommandBounds {
        env: NETWORK_GIT_ENV,
        limit,
    };
    output_command_bounded("git", args, cwd, bounds)
        .await
        .map_err(|error| AppError::Git(format!("{}\n{error}", args.join(" "))))
}

async fn run_git_owned(path: &Path, args: &[String]) -> AppResult<String> {
    let output = git_output(args, Some(path)).await?;
    if !output.status.success() {
        return Err(AppError::Git(format!(
            "{}\n{}",
            args.join(" "),
            String::from_utf8_lossy(&output.stderr)
        )));
    }
    Ok(String::from_utf8_lossy(&output.stdout).trim().to_string())
}

pub async fn run_git(path: &Path, args: &[&str]) -> AppResult<String> {
    let args_vec: Vec<String> = args.iter().map(|value| (*value).to_string()).collect();
    let output = git_output(&args_vec, Some(path)).await?;
    if !output.status.success() {
        return Err(AppError::Git(format!(
            "{}\n{}",
            args.join(" "),
            String::from_utf8_lossy(&output.stderr)
        )));
    }
    Ok(String::from_utf8_lossy(&output.stdout).trim().to_string())
}

async fn run_git_raw(path: &Path, args: &[&str]) -> AppResult<String> {
    let args_vec: Vec<String> = args.iter().map(|value| (*value).to_string()).collect();
    let output = git_output(&args_vec, Some(path)).await?;
    if !output.status.success() {
        return Err(AppError::Git(format!(
            "{}\n{}",
            args.join(" "),
            String::from_utf8_lossy(&output.stderr)
        )));
    }
    Ok(String::from_utf8_lossy(&output.stdout).to_string())
}

pub async fn checkout_paths(path: &Path, paths: &[String]) -> AppResult<()> {
    if paths.is_empty() {
        return Ok(());
    }
    let mut args = vec!["checkout".to_string(), "--".to_string()];
    args.extend(paths.iter().cloned());
    run_git_owned(path, &args).await?;
    Ok(())
}

pub async fn clean_untracked_paths(path: &Path, paths: &[String]) -> AppResult<()> {
    if paths.is_empty() {
        return Ok(());
    }
    let mut args = vec!["clean".to_string(), "-f".to_string(), "--".to_string()];
    args.extend(paths.iter().cloned());
    run_git_owned(path, &args).await?;
    Ok(())
}

pub async fn run_git_allow_fail(path: &Path, args: &[&str]) -> AppResult<Option<String>> {
    let args_vec: Vec<String> = args.iter().map(|value| (*value).to_string()).collect();
    let output = git_output(&args_vec, Some(path)).await?;
    if !output.status.success() {
        return Ok(None);
    }
    Ok(Some(
        String::from_utf8_lossy(&output.stdout).trim().to_string(),
    ))
}

async fn run_git_no_cwd(args: &[&str]) -> AppResult<String> {
    let args_vec: Vec<String> = args.iter().map(|value| (*value).to_string()).collect();
    let output = git_output(&args_vec, None).await?;
    if !output.status.success() {
        return Err(AppError::Git(format!(
            "{}\n{}",
            args.join(" "),
            String::from_utf8_lossy(&output.stderr)
        )));
    }
    Ok(String::from_utf8_lossy(&output.stdout).trim().to_string())
}

pub async fn inspect_repo(path: &Path) -> AppResult<RepoStatus> {
    let head_sha = run_git_allow_fail(path, &["rev-parse", "HEAD"]).await?;
    let status = run_git(path, &["status", "--porcelain", "--branch"]).await?;
    let branch_metadata = parse_status_branch_metadata(&status);
    let status_entries = filter_meaningful_status_entries(parse_status_entries(&status));
    let untracked_output =
        run_git_raw(path, &["ls-files", "--others", "--exclude-standard", "-z"]).await?;
    let untracked_files: Vec<String> = untracked_output
        .split('\0')
        .filter(|path| !path.is_empty())
        .map(normalize_status_path)
        .filter(|path| !is_ignorable_generated_untracked_path(path))
        .collect();
    let tracked_changed_files: Vec<String> = status_entries
        .iter()
        .filter(|entry| entry.code != "??")
        .flat_map(|entry| entry.paths.iter().cloned())
        .collect();
    let mut changed_files = tracked_changed_files.clone();
    changed_files.extend(untracked_files.iter().cloned());
    let origin_url = origin_remote(path).await?;
    Ok(RepoStatus {
        head_sha,
        branch: branch_metadata.branch.clone(),
        is_detached: branch_metadata.is_detached,
        is_dirty: !changed_files.is_empty(),
        changed_files,
        tracked_changed_files,
        untracked_files,
        origin_url,
    })
}

/// Reads only the canonical `origin` URL, without the cost of [`inspect_repo`].
pub async fn origin_remote(path: &Path) -> AppResult<Option<String>> {
    Ok(run_git_allow_fail(path, &["remote", "get-url", "origin"])
        .await?
        .and_then(|value| canonicalize_remote(&value)))
}

pub async fn rev_parse(path: &Path, rev: &str) -> AppResult<Option<String>> {
    run_git_allow_fail(path, &["rev-parse", rev]).await
}

pub async fn merge_base(path: &Path, left: &str, right: &str) -> AppResult<Option<String>> {
    run_git_allow_fail(path, &["merge-base", left, right]).await
}

/// Checks ancestry against the selected integration base, not against a PR's
/// historical declared base branch (which can be an older, merged PR head).
pub async fn ref_is_ancestor_of(
    path: &Path,
    ancestor_ref: &str,
    descendant_ref: &str,
) -> AppResult<bool> {
    let ancestor_sha = rev_parse(path, ancestor_ref).await?.ok_or_else(|| {
        AppError::Conflict(format!("cannot resolve overlay head {ancestor_ref}"))
    })?;
    Ok(merge_base(path, descendant_ref, &ancestor_sha)
        .await?
        .as_deref()
        == Some(ancestor_sha.as_str()))
}

fn parse_overlay_pr_number(reference: &str) -> Option<u64> {
    let trimmed = reference.trim();
    for prefix in [
        "patcher/pr-",
        "refs/heads/patcher/pr-",
        "refs/patcher/previews/pr-",
    ] {
        if let Some(number) = trimmed.strip_prefix(prefix) {
            if !number.is_empty() && number.chars().all(|char| char.is_ascii_digit()) {
                return number.parse().ok();
            }
        }
    }
    None
}

/// Patcher-owned ref which holds the most recently fetched head of a PR.
pub fn pull_request_head_ref(pr_number: u64) -> String {
    format!("refs/patcher/previews/pr-{pr_number}")
}

fn pull_request_merge_ref(pr_number: u64) -> String {
    format!("{PULL_REQUEST_REF_ROOT}/{pr_number}/merge")
}

fn overlay_base_ref(pr_number: u64) -> String {
    format!("{OVERLAY_BASE_REF_ROOT}/{pr_number}")
}

fn overlay_head_ref(pr_number: u64) -> String {
    format!("{OVERLAY_HEAD_REF_ROOT}/{pr_number}")
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FetchedPullRequest {
    pub number: u64,
    pub head_sha: String,
    /// Base commit of GitHub's test merge, if that merge is for `head_sha`.
    pub test_merge_base_sha: Option<String>,
    /// Whether the stored overlay base snapshot belongs to `head_sha`.
    pub has_base_snapshot: bool,
}

/// Runs the same fetch as [`fetch_origin`] and also fetches the head and
/// GitHub test-merge refs of the given PRs over the same connection.
///
/// Refspecs on the command line replace the configured refspecs, so the
/// configured ones are repeated. Passing the PR refspecs as `-c` configuration
/// instead is not possible: Git applies it to submodule fetches too. A PR without a
/// head ref fails the fetch. The pattern for the test merge can match nothing,
/// because GitHub removes that ref when a PR closes or has conflicts.
pub async fn fetch_origin_with_pull_requests(
    path: &Path,
    pr_numbers: &[u64],
) -> AppResult<Vec<FetchedPullRequest>> {
    if pr_numbers.is_empty() {
        fetch_origin(path).await?;
        return Ok(Vec::new());
    }
    let mut args = ["fetch", "--prune", "--tags", "origin"]
        .map(ToOwned::to_owned)
        .to_vec();
    let configured = run_git_allow_fail(path, &["config", "--get-all", "remote.origin.fetch"])
        .await?
        .unwrap_or_default();
    args.extend(configured.lines().map(ToOwned::to_owned));
    for number in pr_numbers {
        args.push(format!(
            "+refs/pull/{number}/head:{}",
            pull_request_head_ref(*number)
        ));
        args.push(format!(
            "+refs/pull/{number}/merge*:{}*",
            pull_request_merge_ref(*number)
        ));
    }
    run_git_owned(path, &args).await?;
    record_overlay_snapshots(path, pr_numbers).await
}

/// Captures the parents of each fetched test merge. The first parent records
/// the declared base branch and the second must be exactly the fetched head.
///
/// GitHub removes pull/N/merge after a PR closes. A previously captured
/// snapshot is still authoritative if it names the exact fetched head. A
/// snapshot for any other head is deleted.
async fn record_overlay_snapshots(
    path: &Path,
    pr_numbers: &[u64],
) -> AppResult<Vec<FetchedPullRequest>> {
    let mut args = vec![
        "for-each-ref".to_string(),
        "--format=%(refname) %(objectname) %(parent)".to_string(),
    ];
    for number in pr_numbers {
        args.extend([
            pull_request_head_ref(*number),
            pull_request_merge_ref(*number),
            overlay_base_ref(*number),
            overlay_head_ref(*number),
        ]);
    }
    let listing = run_git_owned(path, &args).await?;
    let refs = listing
        .lines()
        .filter_map(|line| {
            let mut fields = line.split_whitespace();
            Some((fields.next()?, fields.collect::<Vec<_>>()))
        })
        .collect::<HashMap<_, _>>();
    let commit = |reference: &str| refs.get(reference).and_then(|fields| fields.first().copied());

    let mut pull_requests = Vec::with_capacity(pr_numbers.len());
    for &number in pr_numbers {
        let base_ref = overlay_base_ref(number);
        let head_ref = overlay_head_ref(number);
        let head_sha = commit(&pull_request_head_ref(number)).ok_or_else(|| {
            AppError::Conflict(format!("cannot resolve the fetched head of PR #{number}"))
        })?;
        let test_merge_base_sha = match refs.get(pull_request_merge_ref(number).as_str()) {
            Some(fields) => match fields.as_slice() {
                [_, base, head] if *head == head_sha => Some(*base),
                _ => None,
            },
            None => None,
        };
        let stored = (commit(&base_ref), commit(&head_ref));
        let has_base_snapshot = if let Some(base_sha) = test_merge_base_sha {
            if stored != (Some(base_sha), Some(head_sha)) {
                run_git(path, &["update-ref", &base_ref, base_sha]).await?;
                run_git(path, &["update-ref", &head_ref, head_sha]).await?;
            }
            true
        } else if stored.0.is_some() && stored.1 == Some(head_sha) {
            true
        } else {
            for (reference, value) in [(&base_ref, stored.0), (&head_ref, stored.1)] {
                if value.is_some() {
                    run_git(path, &["update-ref", "-d", reference]).await?;
                }
            }
            false
        };
        pull_requests.push(FetchedPullRequest {
            number,
            head_sha: head_sha.to_string(),
            test_merge_base_sha: test_merge_base_sha.map(ToOwned::to_owned),
            has_base_snapshot,
        });
    }
    Ok(pull_requests)
}

/// Moves the local `patcher/pr-N` branches to the already fetched PR heads.
async fn update_pull_request_branches(path: &Path, pr_numbers: &[u64]) -> AppResult<()> {
    if pr_numbers.is_empty() {
        return Ok(());
    }
    let mut args = ["fetch", "--force", "--no-tags", "--no-recurse-submodules", "."]
        .map(ToOwned::to_owned)
        .to_vec();
    args.extend(pr_numbers.iter().map(|number| {
        format!("{}:refs/heads/patcher/pr-{number}", pull_request_head_ref(*number))
    }));
    run_git_owned(path, &args).await?;
    Ok(())
}


/**
 * Recover an overlay whose GitHub test-merge ref is absent or stale.
 *
 * The declared PR base branch is fetched independently so that the PR's
 * feature delta can be computed from its merge-base with that branch. Never
 * use the tracked stack's (potentially older) base as the diff origin: doing
 * so could import newer upstream commits from the PR head.
 *
 * A verified test-merge snapshot remains authoritative when available.
 * If the declared branch has disappeared or shares no history with the PR
 * head, retain the existing fail-closed behavior.
 */
pub async fn overlay_snapshot_matches_head(
    path: &Path,
    pr_number: u64,
    incoming_head_ref: &str,
) -> AppResult<bool> {
    let incoming_sha = rev_parse(path, incoming_head_ref).await?.ok_or_else(|| {
        AppError::Conflict(format!("cannot resolve PR #{pr_number} head {incoming_head_ref}"))
    })?;
    Ok(
        rev_parse(path, &overlay_head_ref(pr_number)).await?.as_deref()
            == Some(incoming_sha.as_str())
            && rev_parse(path, &overlay_base_ref(pr_number)).await?.is_some()
    )
}

pub async fn recover_overlay_snapshot_from_declared_base(
    path: &Path,
    remote: &str,
    pr_number: u64,
    incoming_head_ref: &str,
    declared_base_ref: &str,
) -> AppResult<()> {
    let incoming_sha = rev_parse(path, incoming_head_ref).await?.ok_or_else(|| {
        AppError::Conflict(format!("cannot resolve PR #{pr_number} head {incoming_head_ref}"))
    })?;
    let head_snapshot_ref = overlay_head_ref(pr_number);
    let base_snapshot_ref = overlay_base_ref(pr_number);
    if overlay_snapshot_matches_head(path, pr_number, incoming_head_ref).await? {
        return Ok(());
    }

    // Use a Patcher-owned ref so an unrelated concurrent fetch cannot change
    // FETCH_HEAD between the base fetch and the ancestry check.
    let candidate_ref = format!("refs/patcher/overlay-recovery-bases/{pr_number}");
    let refspec = format!("refs/heads/{declared_base_ref}:{candidate_ref}");
    run_git(path, &["fetch", "--force", remote, &refspec])
        .await
        .map_err(|error| AppError::Conflict(format!(
            "cannot recover PR #{pr_number} overlay: its declared base branch '{declared_base_ref}' could not be fetched: {error}"
        )))?;
    let base_sha = rev_parse(path, &candidate_ref).await?.ok_or_else(|| {
        AppError::Conflict(format!(
            "cannot recover PR #{pr_number} overlay: fetched declared base '{declared_base_ref}' has no commit"
        ))
    })?;
    if merge_base(path, &base_sha, &incoming_sha).await?.is_none() {
        return Err(AppError::Conflict(format!(
            "cannot recover PR #{pr_number} overlay: its head shares no history with declared base '{declared_base_ref}'"
        )));
    }
    // Do not store a proof for a head which changed while fetching the base.
    if rev_parse(path, incoming_head_ref).await?.as_deref() != Some(incoming_sha.as_str()) {
        return Err(AppError::Conflict(format!(
            "PR #{pr_number} head changed during base-snapshot recovery; retry the stack operation"
        )));
    }

    // Write the base first: an interrupted update cannot leave a matching
    // head marker paired with a missing base snapshot.
    run_git(path, &["update-ref", &base_snapshot_ref, &base_sha]).await?;
    run_git(path, &["update-ref", &head_snapshot_ref, &incoming_sha]).await?;
    Ok(())
}

async fn validated_overlay_base_head(path: &Path, incoming_head: &str) -> AppResult<Option<String>> {
    let Some(pr_number) = parse_overlay_pr_number(incoming_head) else {
        return Ok(None);
    };
    let incoming_sha = rev_parse(path, incoming_head).await?.ok_or_else(|| {
        AppError::Conflict(format!(
            "cannot resolve PR #{pr_number} overlay head {incoming_head}"
        ))
    })?;
    let snapshot_head_ref = overlay_head_ref(pr_number);
    let snapshot_base_ref = overlay_base_ref(pr_number);
    let snapshot_head_sha = rev_parse(path, &snapshot_head_ref).await?;
    let snapshot_base_sha = rev_parse(path, &snapshot_base_ref).await?;

    match (snapshot_head_sha, snapshot_base_sha) {
        (Some(snapshot_head_sha), Some(snapshot_base_sha)) if snapshot_head_sha == incoming_sha => {
            Ok(Some(snapshot_base_sha))
        }
        _ => Err(AppError::Conflict(format!(
            "cannot safely apply PR #{pr_number} as an overlay because its exact base snapshot is unavailable or stale for head {incoming_sha}; refusing to merge the PR head ancestry into the tracked base"
        ))),
    }
}

async fn overlay_diff_base(path: &Path, head: &str) -> AppResult<Option<String>> {
    let Some(base_head) = validated_overlay_base_head(path, head).await? else {
        return Ok(None);
    };
    merge_base(path, &base_head, head).await?.map(Some).ok_or_else(|| {
        AppError::Conflict(format!(
            "overlay head {head} has no merge base with its captured declared-base snapshot {base_head}"
        ))
    })
}

pub async fn commits_between(
    path: &Path,
    base: &str,
    head: &str,
    limit: usize,
) -> AppResult<Vec<RepoActionPreviewCommit>> {
    if base == head {
        return Ok(Vec::new());
    }
    let limit_flag = format!("--max-count={limit}");
    let range = format!("{base}..{head}");
    let output = run_git(
        path,
        &["log", "--format=%H%x09%s", &limit_flag, &range],
    )
    .await?;
    Ok(output
        .lines()
        .filter_map(|line| {
            let (sha, subject) = line.split_once('\t')?;
            Some(RepoActionPreviewCommit {
                sha: sha.to_string(),
                subject: subject.to_string(),
            })
        })
        .collect())
}

pub async fn diff_name_status(
    path: &Path,
    base: &str,
    head: &str,
) -> AppResult<Vec<RepoActionPreviewFile>> {
    if base == head {
        return Ok(Vec::new());
    }
    // A merged PR head already reachable from the selected base writes no
    // additional paths. This remains provable without GitHub's test-merge ref.
    if parse_overlay_pr_number(head).is_some() {
        if let Some(head_sha) = rev_parse(path, head).await? {
            if merge_base(path, base, &head_sha).await?.as_deref() == Some(head_sha.as_str()) {
                return Ok(Vec::new());
            }
        }
    }
    let effective_base = match overlay_diff_base(path, head).await? {
        Some(branch_point) => branch_point,
        None => base.to_string(),
    };
    let range = format!("{effective_base}..{head}");
    let output = run_git(path, &["diff", "--name-status", &range]).await?;
    Ok(output
        .lines()
        .filter_map(|line| {
            let mut parts = line.split('\t');
            let status = parts.next()?.trim();
            let path = parts.next_back()?.trim();
            Some(RepoActionPreviewFile {
                status: status.to_string(),
                path: path.to_string(),
            })
        })
        .collect())
}

pub async fn preview_merge_conflicts(
    path: &Path,
    current_head: &str,
    incoming_head: &str,
) -> AppResult<Vec<String>> {
    let Some(base) = merge_base(path, current_head, incoming_head).await? else {
        return Ok(Vec::new());
    };
    let output = output_command(
        "git",
        &[
            "merge-tree".to_string(),
            format!("{base}^{{tree}}"),
            current_head.to_string(),
            incoming_head.to_string(),
        ],
        Some(path),
    )
    .await?;
    if !output.status.success() && output.stdout.is_empty() {
        return Err(AppError::Git(
            String::from_utf8_lossy(&output.stderr).to_string(),
        ));
    }
    let output = String::from_utf8_lossy(&output.stdout).to_string();
    let mut conflicts = Vec::new();
    for line in output.lines() {
        if let Some(path) = line.trim().strip_prefix("CONFLICT (contents): Merge conflict in ") {
            conflicts.push(path.trim().to_string());
        }
    }
    conflicts.sort();
    conflicts.dedup();
    Ok(conflicts)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StackSynthesis {
    Clean { commit: String },
    Conflicts { overlay_index: usize, files: Vec<String> },
}

/// One step of a stack: the ref to apply and its commit message.
#[derive(Debug, Clone)]
pub struct StackStep {
    pub head_ref: String,
    pub message: String,
}

async fn remove_temporary_worktree(
    repo_path: &Path,
    relative_worktree: &str,
    absolute_worktree: &Path,
) -> AppResult<()> {
    let removed = run_git_allow_fail(
        repo_path,
        &["worktree", "remove", "--force", relative_worktree],
    )
    .await?;
    if removed.is_none() {
        let _ = std::fs::remove_dir_all(absolute_worktree);
    }
    let pruned = run_git_allow_fail(repo_path, &["worktree", "prune"]).await?;
    if absolute_worktree.exists() || pruned.is_none() {
        return Err(AppError::Git(format!(
            "failed to clean temporary preflight worktree {relative_worktree}"
        )));
    }
    Ok(())
}

fn combine_preview_cleanup_error(primary: AppError, cleanup: AppError) -> AppError {
    AppError::Git(format!(
        "{primary}; temporary preflight cleanup also failed: {cleanup}"
    ))
}

async fn with_temporary_preview_worktree<T, F, Fut>(
    path: &Path,
    current_head: &str,
    operation: F,
) -> AppResult<T>
where
    F: FnOnce(PathBuf) -> Fut,
    Fut: std::future::Future<Output = AppResult<T>>,
{
    let parent = path.parent().ok_or_else(|| {
        AppError::Git("repository path has no parent for temporary preflight worktree".to_string())
    })?;
    let worktree_name = format!(
        ".comfyui-patcher-preflight-{}",
        uuid::Uuid::new_v4().simple()
    );
    let relative_worktree = format!("../{worktree_name}");
    let absolute_worktree = parent.join(&worktree_name);

    if let Err(error) = run_git(
        path,
        &[
            "worktree",
            "add",
            "--detach",
            "--force",
            &relative_worktree,
            current_head,
        ],
    )
    .await
    {
        let _ = std::fs::remove_dir_all(&absolute_worktree);
        let _ = run_git_allow_fail(path, &["worktree", "prune"]).await;
        return Err(error);
    }

    let result = operation(absolute_worktree.clone()).await;
    let cleanup =
        remove_temporary_worktree(path, &relative_worktree, &absolute_worktree).await;
    match (result, cleanup) {
        (Ok(result), Ok(())) => Ok(result),
        (Err(error), Ok(())) => Err(error),
        (Ok(_), Err(cleanup_error)) => Err(cleanup_error),
        (Err(error), Err(cleanup_error)) => {
            Err(combine_preview_cleanup_error(error, cleanup_error))
        }
    }
}

/// Builds the complete stack on `base_head` in one temporary worktree.
///
/// The managed checkout is not changed. The resulting commit is the exact stack
/// to check out, so a verified stack does not have to be merged a second time.
pub async fn synthesize_stack(
    path: &Path,
    base_head: &str,
    steps: &[StackStep],
    on_step: &(dyn Fn(usize) + Send + Sync),
) -> AppResult<StackSynthesis> {
    with_temporary_preview_worktree(path, base_head, |worktree| async move {
        for (overlay_index, step) in steps.iter().enumerate() {
            on_step(overlay_index);
            if let Err(error) = merge_no_ff(&worktree, &step.head_ref, &step.message).await {
                return match unmerged_paths(&worktree).await {
                    Ok(files) if !files.is_empty() => Ok(StackSynthesis::Conflicts {
                        overlay_index,
                        files,
                    }),
                    Ok(_) => Err(error),
                    Err(paths_error) => Err(AppError::Git(format!(
                        "{error}; additionally failed to inspect unmerged paths: {paths_error}"
                    ))),
                };
            }
        }
        Ok(StackSynthesis::Clean {
            commit: run_git(&worktree, &["rev-parse", "HEAD"]).await?,
        })
    })
    .await
}

/// Applies only the changes introduced by an overlay branch relative to its
/// declared base snapshot, then records those changes as a single-parent
/// synthetic commit on the current stack.
///
/// This intentionally does not merge `incoming_head`. Merging a PR head would
/// make every upstream commit reachable from that PR a parent of `patcher/stack`,
/// which can silently advance a pinned/tracked base to newer upstream code.
pub async fn apply_overlay_delta(
    path: &Path,
    declared_base_head: &str,
    incoming_head: &str,
    message: &str,
) -> AppResult<()> {
    let Some(branch_point) = merge_base(path, declared_base_head, incoming_head).await? else {
        return Err(AppError::Conflict(format!(
            "overlay head {incoming_head} has no merge base with its declared base {declared_base_head}"
        )));
    };

    let patch = run_git_raw(
        path,
        &[
            "diff",
            "--binary",
            "--full-index",
            "--find-renames",
            &branch_point,
            incoming_head,
            "--",
        ],
    )
    .await?;

    if !patch.is_empty() {
        let patch_name = format!(
            ".comfyui-patcher-overlay-{}.patch",
            uuid::Uuid::new_v4().simple()
        );
        let patch_path = path.join(&patch_name);
        std::fs::write(&patch_path, patch.as_bytes())?;
        let apply_result = run_git(
            path,
            &["apply", "--3way", "--index", "--", &patch_name],
        )
        .await;
        let cleanup_result = std::fs::remove_file(&patch_path);

        if let Err(apply_error) = apply_result {
            return match cleanup_result {
                Ok(()) => Err(apply_error),
                Err(cleanup_error) => Err(AppError::Git(format!(
                    "{apply_error}; additionally failed to remove temporary overlay patch {}: {cleanup_error}",
                    patch_path.to_string_lossy()
                ))),
            };
        }
        if let Err(cleanup_error) = cleanup_result {
            return Err(AppError::Io(format!(
                "failed to remove temporary overlay patch {}: {cleanup_error}",
                patch_path.to_string_lossy()
            )));
        }
    }

    run_git(
        path,
        &[
            "-c",
            "user.name=ComfyUI Patcher",
            "-c",
            "user.email=patcher@local.invalid",
            "commit",
            "--no-verify",
            "--allow-empty",
            "-m",
            message,
        ],
    )
    .await?;
    Ok(())
}

pub async fn unmerged_paths(path: &Path) -> AppResult<Vec<String>> {
    let output = run_git(path, &["diff", "--name-only", "--diff-filter=U"]).await?;
    let mut files = output
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .map(ToOwned::to_owned)
        .collect::<Vec<_>>();
    files.sort();
    files.dedup();
    Ok(files)
}

pub fn canonicalize_remote(input: &str) -> Option<String> {
    let input = input.trim();
    if input.is_empty() {
        return None;
    }

    if let Some(caps) = Regex::new(r"^git@github\.com:(?P<owner>[^/]+)/(?P<repo>[^/]+?)(?:\.git)?$")
        .unwrap()
        .captures(input)
    {
        let owner = caps.name("owner")?.as_str().to_ascii_lowercase();
        let repo = caps.name("repo")?.as_str().to_ascii_lowercase();
        return Some(format!("https://github.com/{owner}/{repo}"));
    }

    let parsed = url::Url::parse(input).ok()?;
    if parsed.host_str()?.eq_ignore_ascii_case("github.com") {
        let segments: Vec<_> = parsed
            .path_segments()?
            .filter(|segment| !segment.is_empty())
            .collect();
        if segments.len() >= 2 {
            let owner = segments[0].to_ascii_lowercase();
            let repo = segments[1].trim_end_matches(".git").to_ascii_lowercase();
            return Some(format!("https://github.com/{owner}/{repo}"));
        }
    }
    None
}

pub async fn ensure_clean_or_apply_strategy(
    path: &Path,
    strategy: &DirtyRepoStrategy,
) -> AppResult<Option<String>> {
    let status = inspect_repo(path).await?;
    if !status.is_dirty {
        return Ok(None);
    }
    match strategy {
        DirtyRepoStrategy::Abort => Err(AppError::Conflict(
            "repository has local changes".to_string(),
        )),
        DirtyRepoStrategy::HardReset => {
            run_git(path, &["reset", "--hard"]).await?;
            run_git(path, &["clean", "-fd"]).await?;
            Ok(None)
        }
        DirtyRepoStrategy::Stash => {
            let out = run_git(
                path,
                &["stash", "push", "-u", "-m", "comfyui-patcher-auto-stash"],
            )
            .await?;
            if out.contains("No local changes") {
                Ok(None)
            } else {
                let stash_id = run_git(path, &["rev-parse", "--verify", "stash@{0}"]).await?;
                if stash_id.is_empty() {
                    Err(AppError::Git(
                        "git stash push succeeded but no stash entry could be resolved".to_string(),
                    ))
                } else {
                    Ok(Some(stash_id))
                }
            }
        }
    }
}

pub async fn clone_repo(url: &str, dest: &Path) -> AppResult<()> {
    let parent = dest
        .parent()
        .ok_or_else(|| AppError::InvalidInput("destination has no parent".to_string()))?;
    std::fs::create_dir_all(parent)?;
    let dir_name = dest
        .file_name()
        .and_then(|value| value.to_str())
        .ok_or_else(|| AppError::InvalidInput("destination has no final directory name".to_string()))?;
    let args = vec!["clone".to_string(), url.to_string(), dir_name.to_string()];
    let output = git_output(&args, Some(parent)).await?;
    if !output.status.success() {
        return Err(AppError::Git(
            String::from_utf8_lossy(&output.stderr).to_string(),
        ));
    }
    Ok(())
}

pub async fn fetch_origin(path: &Path) -> AppResult<()> {
    run_git(path, &["fetch", "--prune", "--tags", "origin"]).await?;
    Ok(())
}

pub async fn fetch_refspec(path: &Path, remote: &str, refspec: &str) -> AppResult<()> {
    run_git(path, &["fetch", remote, refspec]).await?;
    Ok(())
}

pub async fn remote_branches_pointing_at(
    path: &Path,
    remote: &str,
    sha: &str,
) -> AppResult<Vec<String>> {
    let refs_root = format!("refs/remotes/{remote}");
    let output = run_git(
        path,
        &[
            "for-each-ref",
            "--format=%(refname:short)",
            "--points-at",
            sha,
            &refs_root,
        ],
    )
    .await?;
    let prefix = format!("{remote}/");
    let mut branches = output
        .lines()
        .filter_map(|line| line.trim().strip_prefix(&prefix))
        .filter(|branch| !branch.is_empty() && *branch != "HEAD")
        .map(ToOwned::to_owned)
        .collect::<Vec<_>>();
    branches.sort();
    branches.dedup();
    Ok(branches)
}

/// Applies an incoming target to the current checkout without fast-forwarding.
///
/// For Patcher-owned PR refs this is deliberately *not* a Git merge. The PR's
/// exact captured declared-base snapshot is used to compute its branch-point
/// delta, which is applied to the current stack and committed as a single-parent
/// synthetic commit. That keeps the tracked base authoritative even when the PR
/// branch itself contains newer upstream commits. Non-PR callers retain the
/// legacy `git merge --no-ff` behavior.
pub async fn merge_no_ff(path: &Path, target: &str, message: &str) -> AppResult<()> {
    if let Some(pr_number) = parse_overlay_pr_number(target) {
        let incoming_sha = rev_parse(path, target).await?.ok_or_else(|| {
            AppError::Conflict(format!("cannot resolve PR #{pr_number} overlay head {target}"))
        })?;
        // When the selected base already contains the exact PR head, the
        // overlay is redundant. Do not demand an ephemeral test-merge snapshot
        // or synthesize a commit that could resurrect reverted changes.
        if merge_base(path, "HEAD", &incoming_sha).await?.as_deref()
            == Some(incoming_sha.as_str())
        {
            return Ok(());
        }
        let base_head = validated_overlay_base_head(path, target)
            .await?
            .ok_or_else(|| {
                AppError::Conflict(format!(
                    "cannot resolve captured base snapshot for PR #{pr_number}"
                ))
            })?;
        let provenance_message = format!(
            "{message}\n\nPatcher-Overlay-PR: {pr_number}\nPatcher-Overlay-Base-Snapshot: {base_head}\nPatcher-Overlay-Head: {incoming_sha}"
        );
        return apply_overlay_delta(path, &base_head, target, &provenance_message).await;
    }

    run_git(
        path,
        &[
            "-c",
            "user.name=ComfyUI Patcher",
            "-c",
            "user.email=patcher@local.invalid",
            "merge",
            "--no-ff",
            "--no-edit",
            "-m",
            message,
            target,
        ],
    )
    .await?;
    Ok(())
}

pub async fn switch_branch(path: &Path, branch: &str, start_point: Option<&str>) -> AppResult<()> {
    match start_point {
        Some(start) => run_git(path, &["switch", "-C", branch, start]).await?,
        None => run_git(path, &["switch", branch]).await?,
    };
    Ok(())
}

/// Checks out a synthesized stack on `branch` in one step.
///
/// The upstream is informational. Setting it can fail when the configured
/// refspec does not cover the base branch, so that result is not an error.
pub async fn checkout_stack(
    path: &Path,
    branch: &str,
    stack_head: &str,
    upstream: &str,
    pr_numbers: &[u64],
) -> AppResult<()> {
    switch_branch(path, branch, Some(stack_head)).await?;
    reset_hard(path, stack_head).await?;
    let upstream_arg = format!("--set-upstream-to={upstream}");
    let _ = run_git_allow_fail(path, &["branch", &upstream_arg, branch]).await?;
    update_pull_request_branches(path, pr_numbers).await
}

pub async fn switch_detached(path: &Path, target: &str) -> AppResult<()> {
    run_git(path, &["switch", "--detach", target]).await?;
    Ok(())
}

pub async fn reset_hard(path: &Path, target: &str) -> AppResult<()> {
    run_git(path, &["reset", "--hard", target]).await?;
    Ok(())
}

pub async fn submodule_update(path: &Path) -> AppResult<()> {
    run_git(path, &["submodule", "update", "--init", "--recursive"]).await?;
    Ok(())
}

#[derive(Debug, Default, PartialEq, Eq)]
pub struct RetiredSubmoduleCleanup {
    pub removed: Vec<String>,
    pub kept_with_local_files: Vec<String>,
}

/// Git leaves a populated submodule directory behind when the new revision no
/// longer contains that submodule. Only the checkout is removed: its repository
/// under the superproject's Git directory keeps all commits, refs and stashes.
pub async fn remove_retired_submodule_checkouts(
    path: &Path,
) -> AppResult<RetiredSubmoduleCleanup> {
    let mut cleanup = RetiredSubmoduleCleanup::default();
    for entry in inspect_repo(path).await?.untracked_files {
        let Some(relative) = entry.strip_suffix('/') else {
            continue;
        };
        if !is_absorbed_submodule_checkout(path, relative).await? {
            continue;
        }
        if submodule_checkout_has_local_files(path, relative).await? {
            cleanup.kept_with_local_files.push(relative.to_string());
            continue;
        }
        run_git(
            path,
            &["--literal-pathspecs", "clean", "-ffdxq", "--", relative],
        )
        .await?;
        cleanup.removed.push(relative.to_string());
    }
    Ok(cleanup)
}

async fn is_absorbed_submodule_checkout(path: &Path, relative: &str) -> AppResult<bool> {
    const LOCATION: [&str; 5] = [
        "rev-parse",
        "--path-format=absolute",
        "--show-toplevel",
        "--git-dir",
        "--git-common-dir",
    ];
    let parent = run_git(path, &LOCATION).await?;
    let mut args = vec!["-C", relative];
    args.extend(LOCATION);
    let Some(child) = run_git_allow_fail(path, &args).await? else {
        return Ok(false);
    };
    let (parent, child) = (
        parent.lines().collect::<Vec<_>>(),
        child.lines().collect::<Vec<_>>(),
    );
    let ([parent_root, parent_git_dir, _], [root, git_dir, common_dir]) =
        (parent.as_slice(), child.as_slice())
    else {
        return Ok(false);
    };
    Ok(*root == format!("{parent_root}/{relative}")
        && git_dir.starts_with(&format!("{parent_git_dir}/modules/"))
        && git_dir == common_dir)
}

async fn submodule_checkout_has_local_files(path: &Path, relative: &str) -> AppResult<bool> {
    let own = run_git(
        path,
        &[
            "-C",
            relative,
            "status",
            "--porcelain",
            "--untracked-files=all",
            "--ignored",
            "--ignore-submodules=none",
        ],
    )
    .await?;
    let nested = run_git(
        path,
        &[
            "-C",
            relative,
            "submodule",
            "--quiet",
            "foreach",
            "--recursive",
            "git status --porcelain --untracked-files=all --ignored --ignore-submodules=none",
        ],
    )
    .await?;
    Ok(!own.is_empty() || !nested.is_empty())
}

pub async fn ls_remote_head(path: &Path, name: &str) -> AppResult<bool> {
    let output = run_git(path, &["ls-remote", "--heads", "origin", name]).await?;
    Ok(!output.trim().is_empty())
}

pub async fn ls_remote_tag(path: &Path, name: &str) -> AppResult<bool> {
    let output = run_git(path, &["ls-remote", "--tags", "origin", name]).await?;
    Ok(!output.trim().is_empty())
}

pub async fn ls_remote_head_remote(remote: &str, name: &str) -> AppResult<bool> {
    let output = run_git_no_cwd(&["ls-remote", "--heads", remote, name]).await?;
    Ok(!output.trim().is_empty())
}

pub async fn ls_remote_tag_remote(remote: &str, name: &str) -> AppResult<bool> {
    let output = run_git_no_cwd(&["ls-remote", "--tags", remote, name]).await?;
    Ok(!output.trim().is_empty())
}

pub async fn ls_remote_default_branch_remote(remote: &str) -> AppResult<Option<String>> {
    let output = run_git_no_cwd(&["ls-remote", "--symref", remote, "HEAD"]).await?;
    Ok(parse_ls_remote_default_branch(&output))
}

fn parse_ls_remote_default_branch(output: &str) -> Option<String> {
    for line in output.lines() {
        let Some(rest) = line.strip_prefix("ref: refs/heads/") else {
            continue;
        };
        let (branch, head_name) = rest.split_once('\t')?;
        if head_name.trim() == "HEAD" && !branch.trim().is_empty() {
            return Some(branch.trim().to_string());
        }
    }
    None
}

fn stash_ref_from_list(stash_list: &str, stash_id: &str) -> Option<String> {
    if stash_id.starts_with("stash@{") {
        return Some(stash_id.to_string());
    }

    stash_list.lines().find_map(|line| {
        let mut parts = line.splitn(2, '\t');
        let sha = parts.next()?.trim();
        let stash_ref = parts.next()?.trim();
        (sha == stash_id && !stash_ref.is_empty()).then(|| stash_ref.to_string())
    })
}

pub async fn apply_stash(path: &Path, stash_id: &str) -> AppResult<()> {
    let stash_ref = resolve_stash_ref(path, stash_id).await?;
    let _ = run_git(path, &["stash", "pop", &stash_ref]).await?;
    Ok(())
}

async fn resolve_stash_ref(path: &Path, stash_id: &str) -> AppResult<String> {
    if stash_id.starts_with("stash@{") {
        return Ok(stash_id.to_string());
    }

    let stash_list = run_git(path, &["stash", "list", "--format=%H%x09%gd"]).await?;
    stash_ref_from_list(&stash_list, stash_id).ok_or_else(|| {
        AppError::Git(format!(
            "could not find saved stash entry for checkpoint stash {stash_id}"
        ))
    })
}

/// Reapplies a saved worktree without dropping its stash entry.
///
/// Applies by immutable commit ID and keeps the stash as a recovery entry.
/// Stash positions can shift concurrently, so callers must not later delete a
/// positional `stash@{n}` that was resolved before this apply.
pub async fn apply_stash_keep(path: &Path, stash_id: &str) -> AppResult<String> {
    let stash_commit = if stash_id.starts_with("stash@{") {
        run_git(path, &["rev-parse", "--verify", stash_id]).await?
    } else {
        stash_id.to_string()
    };
    let _ = run_git(path, &["stash", "apply", &stash_commit]).await?;
    Ok(stash_commit)
}

fn normalize_linux_path(input: &str) -> String {
    let normalized = input.replace('\\', "/");
    let trimmed = normalized.trim_end_matches('/');
    if trimmed.is_empty() {
        "/".to_string()
    } else {
        trimmed.to_string()
    }
}

fn canonicalize_wsl_linux_path(path: &Path) -> Option<(String, String)> {
    let parsed = parse_wsl_unc_path(path)?;
    let canonical_linux_path = std::fs::canonicalize(path)
        .ok()
        .as_deref()
        .and_then(parse_wsl_unc_path)
        .map(|value| normalize_linux_path(&value.linux_path))
        .unwrap_or_else(|| normalize_linux_path(&parsed.linux_path));
    Some((parsed.distro, canonical_linux_path))
}

fn canonicalize_wsl_repo_root_for_distro(distro: &str, repo_root: &str) -> String {
    let normalized_repo_root = normalize_linux_path(repo_root);
    let unc_path = if normalized_repo_root == "/" {
        format!(r"\\wsl.localhost\{distro}")
    } else {
        format!(
            r"\\wsl.localhost\{distro}\{}",
            normalized_repo_root
                .trim_start_matches('/')
                .replace('/', "\\")
        )
    };

    std::fs::canonicalize(Path::new(&unc_path))
        .ok()
        .as_deref()
        .and_then(parse_wsl_unc_path)
        .map(|value| normalize_linux_path(&value.linux_path))
        .unwrap_or(normalized_repo_root)
}

#[cfg(windows)]
fn normalize_native_path(path: &Path) -> String {
    path.to_string_lossy()
        .replace('\\', "/")
        .trim_end_matches('/')
        .to_ascii_lowercase()
}

#[cfg(not(windows))]
fn normalize_native_path(path: &Path) -> String {
    path.to_string_lossy().trim_end_matches('/').to_string()
}

pub async fn is_git_repo(path: &Path) -> bool {
    let Some(repo_root) = run_git_allow_fail(path, &["rev-parse", "--show-toplevel"])
        .await
        .ok()
        .flatten()
    else {
        return false;
    };

    if let Some((distro, canonical_linux_path)) = canonicalize_wsl_linux_path(path) {
        return canonical_linux_path == canonicalize_wsl_repo_root_for_distro(&distro, &repo_root);
    }

    let canonical_path = match std::fs::canonicalize(path) {
        Ok(path) => path,
        Err(_) => return false,
    };
    let repo_root_path = Path::new(&repo_root);
    if !repo_root_path.is_absolute() {
        return false;
    }
    let canonical_repo_root = match std::fs::canonicalize(repo_root_path) {
        Ok(path) => path,
        Err(_) => return false,
    };

    normalize_native_path(&canonical_path) == normalize_native_path(&canonical_repo_root)
}

pub fn validate_custom_node_dir_name(dir_name: &str) -> AppResult<String> {
    let trimmed = dir_name.trim();
    if trimmed.is_empty() {
        return Err(AppError::InvalidInput(
            "custom node directory name cannot be empty".to_string(),
        ));
    }

    let path = Path::new(trimmed);
    let mut components = path.components();
    match (components.next(), components.next()) {
        (Some(Component::Normal(name)), None) => Ok(name.to_string_lossy().into_owned()),
        _ => Err(AppError::InvalidInput(
            "custom node directory name must be a single folder name inside custom_nodes"
                .to_string(),
        )),
    }
}

pub fn join_custom_node_path(custom_nodes_dir: &Path, dir_name: &str) -> PathBuf {
    custom_nodes_dir.join(dir_name)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::Command;

    struct TestRepo(PathBuf);

    impl TestRepo {
        fn new() -> Self {
            let path = std::env::temp_dir().join(format!(
                "comfyui-patcher-git-test-{}",
                uuid::Uuid::new_v4()
            ));
            std::fs::create_dir_all(&path).unwrap();
            Self(path)
        }

        fn path(&self) -> &Path {
            &self.0
        }

        fn git(&self, args: &[&str]) -> String {
            let output = Command::new("git")
                .args(args)
                .current_dir(&self.0)
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "git {} failed: {}",
                args.join(" "),
                String::from_utf8_lossy(&output.stderr)
            );
            String::from_utf8_lossy(&output.stdout).trim().to_string()
        }

        fn git_succeeds(&self, args: &[&str]) -> bool {
            Command::new("git")
                .args(args)
                .current_dir(&self.0)
                .status()
                .unwrap()
                .success()
        }
    }

    impl Drop for TestRepo {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    async fn preview_step(
        path: &Path,
        base: &str,
        head_ref: &str,
    ) -> AppResult<StackSynthesis> {
        let step = StackStep {
            head_ref: head_ref.to_string(),
            message: "preview".to_string(),
        };
        synthesize_stack(path, base, &[step], &|_| {}).await
    }

    /// A remote with GitHub's `refs/pull/N/{head,merge}` layout and a clone.
    /// Every PR adds or changes the file with the given name on top of `main`.
    fn remote_with_pull_requests(pull_requests: &[(u64, &str)]) -> (TestRepo, TestRepo) {
        let remote = TestRepo::new();
        remote.git(&["init", "-q", "-b", "main"]);
        remote.git(&["config", "user.name", "Test"]);
        remote.git(&["config", "user.email", "test@example.invalid"]);
        remote.git(&["config", "commit.gpgsign", "false"]);
        commit_file(&remote, "base.txt", "base\n");
        for (number, file) in pull_requests {
            remote.git(&["switch", "-q", "--detach", "main"]);
            commit_file(&remote, file, &format!("{file} from {number}\n"));
            publish_pull_request(&remote, *number);
        }
        remote.git(&["switch", "-q", "main"]);

        let local = TestRepo::new();
        let source = remote.path().to_string_lossy().replace('\\', "/");
        local.git(&["clone", "-q", &source, "."]);
        (remote, local)
    }

    fn commit_file(repo: &TestRepo, file: &str, content: &str) -> String {
        std::fs::write(repo.path().join(file), content).unwrap();
        repo.git(&["add", file]);
        repo.git(&["commit", "-qm", file]);
        repo.git(&["rev-parse", "HEAD"])
    }

    /// Publishes HEAD as the PR head, with a test merge into `main`.
    fn publish_pull_request(remote: &TestRepo, number: u64) {
        let head = remote.git(&["rev-parse", "HEAD"]);
        remote.git(&["update-ref", &format!("refs/pull/{number}/head"), &head]);
        remote.git(&["switch", "-q", "--detach", "main"]);
        remote.git(&["merge", "-q", "--no-ff", "-m", "test merge", &head]);
        remote.git(&["update-ref", &format!("refs/pull/{number}/merge"), "HEAD"]);
    }

    fn stack_steps(numbers: &[u64]) -> Vec<StackStep> {
        numbers
            .iter()
            .map(|number| StackStep {
                head_ref: pull_request_head_ref(*number),
                message: format!("merge PR #{number}"),
            })
            .collect()
    }

    #[tokio::test]
    async fn stack_is_applied_offline_after_one_fetch() {
        let (remote, local) = remote_with_pull_requests(&[(3, "three.txt"), (31, "thirty.txt")]);
        let main = commit_file(&remote, "newer.txt", "newer\n");
        remote.git(&["branch", "added-later"]);

        let fetched = fetch_origin_with_pull_requests(local.path(), &[3, 31]).await.unwrap();
        assert_eq!(fetched.iter().map(|pr| pr.number).collect::<Vec<_>>(), [3, 31]);
        assert!(fetched.iter().all(|pr| pr.has_base_snapshot && pr.test_merge_base_sha.is_some()));
        assert_eq!(local.git(&["rev-parse", "origin/main"]), main);
        assert!(local.git_succeeds(&["rev-parse", "-q", "--verify", "origin/added-later"]));

        local.git(&["remote", "set-url", "origin", "missing-remote"]);
        let StackSynthesis::Clean { commit } =
            synthesize_stack(local.path(), &main, &stack_steps(&[3, 31]), &|_| {}).await.unwrap()
        else {
            panic!("the stack unexpectedly conflicts");
        };
        checkout_stack(local.path(), "patcher/stack", &commit, "origin/main", &[3, 31])
            .await
            .unwrap();

        assert_eq!(local.git(&["rev-parse", "patcher/stack"]), commit);
        assert_eq!(local.git(&["rev-parse", "HEAD~2"]), main);
        assert_eq!(local.git(&["rev-parse", "--abbrev-ref", "@{upstream}"]), "origin/main");
        for (number, file) in [(3, "three.txt"), (31, "thirty.txt")] {
            assert!(local.path().join(file).is_file());
            assert_eq!(
                local.git(&["rev-parse", &format!("patcher/pr-{number}")]),
                remote.git(&["rev-parse", &format!("refs/pull/{number}/head")])
            );
        }
        assert!(local.git(&["status", "--porcelain"]).is_empty());
    }

    #[tokio::test]
    async fn batched_fetch_follows_rewritten_heads_and_removed_test_merges() {
        let (remote, local) = remote_with_pull_requests(&[(3, "three.txt"), (31, "thirty.txt")]);
        fetch_origin_with_pull_requests(local.path(), &[3, 31]).await.unwrap();

        // PR 3 closes with an unchanged head. PR 31 is force-pushed and conflicts.
        remote.git(&["update-ref", "-d", "refs/pull/3/merge"]);
        remote.git(&["update-ref", "-d", "refs/pull/31/merge"]);
        remote.git(&["switch", "-q", "--detach", "main"]);
        let rewritten = commit_file(&remote, "rewritten.txt", "rewritten\n");
        remote.git(&["update-ref", "refs/pull/31/head", &rewritten]);

        let fetched = fetch_origin_with_pull_requests(local.path(), &[3, 31]).await.unwrap();
        assert!(fetched[0].has_base_snapshot);
        assert_eq!(fetched[0].test_merge_base_sha, None);
        assert_eq!(fetched[1].head_sha, rewritten);
        assert!(!fetched[1].has_base_snapshot);
        assert!(rev_parse(local.path(), &overlay_base_ref(31)).await.unwrap().is_none());
    }

    #[tokio::test]
    async fn test_merge_of_an_older_head_is_not_a_base_snapshot() {
        let (remote, local) = remote_with_pull_requests(&[(3, "three.txt")]);
        remote.git(&["switch", "-q", "--detach", "refs/pull/3/head"]);
        let moved = commit_file(&remote, "three.txt", "moved\n");
        remote.git(&["update-ref", "refs/pull/3/head", &moved]);

        let fetched = fetch_origin_with_pull_requests(local.path(), &[3]).await.unwrap();
        assert_eq!(fetched[0].head_sha, moved);
        assert_eq!(fetched[0].test_merge_base_sha, None);
        assert!(!fetched[0].has_base_snapshot);
    }

    #[tokio::test]
    async fn batched_fetch_reports_a_missing_pull_request() {
        let (_remote, local) = remote_with_pull_requests(&[(3, "three.txt")]);
        let error = fetch_origin_with_pull_requests(local.path(), &[3, 404]).await.unwrap_err();
        assert!(error.to_string().contains("refs/pull/404/head"));
    }

    #[tokio::test]
    async fn stack_conflict_names_the_conflicting_step_and_keeps_the_checkout() {
        let (_remote, local) =
            remote_with_pull_requests(&[(3, "three.txt"), (4, "same.txt"), (5, "same.txt")]);
        fetch_origin_with_pull_requests(local.path(), &[3, 4, 5]).await.unwrap();
        let head = local.git(&["rev-parse", "HEAD"]);

        let result =
            synthesize_stack(local.path(), "origin/main", &stack_steps(&[3, 4, 5]), &|_| {})
                .await
                .unwrap();
        assert_eq!(
            result,
            StackSynthesis::Conflicts {
                overlay_index: 2,
                files: vec!["same.txt".to_string()]
            }
        );
        assert_eq!(local.git(&["rev-parse", "HEAD"]), head);
        assert!(local.git(&["status", "--porcelain"]).is_empty());
        assert_eq!(local.git(&["worktree", "list"]).lines().count(), 1);
    }

    #[tokio::test]
    async fn stack_checkout_does_not_overwrite_untracked_files() {
        let (_remote, local) = remote_with_pull_requests(&[(3, "three.txt")]);
        fetch_origin_with_pull_requests(local.path(), &[3]).await.unwrap();
        let StackSynthesis::Clean { commit } =
            synthesize_stack(local.path(), "origin/main", &stack_steps(&[3]), &|_| {}).await.unwrap()
        else {
            panic!("the stack unexpectedly conflicts");
        };
        std::fs::write(local.path().join("three.txt"), "local").unwrap();

        assert!(checkout_stack(local.path(), "patcher/stack", &commit, "origin/main", &[3])
            .await
            .is_err());
        assert_eq!(std::fs::read_to_string(local.path().join("three.txt")).unwrap(), "local");
        assert_eq!(local.git(&["branch", "--show-current"]), "main");
    }

    #[tokio::test]
    async fn batched_fetch_updates_changed_submodules_and_prunes_branches() {
        let (remote, local) = remote_with_pull_requests(&[]);
        let library = TestRepo::new();
        library.git(&["init", "-q", "-b", "main"]);
        library.git(&["config", "user.name", "Test"]);
        library.git(&["config", "user.email", "test@example.invalid"]);
        library.git(&["config", "commit.gpgsign", "false"]);
        commit_file(&library, "library.txt", "one\n");
        let source = library.path().to_string_lossy().replace('\\', "/");
        remote.git(&["-c", "protocol.file.allow=always", "submodule", "add", "-q", &source, "lib"]);
        remote.git(&["commit", "-qm", "add submodule"]);
        remote.git(&["branch", "removed-later"]);
        local.git(&["pull", "-q", "--ff-only"]);
        local.git(&["-c", "protocol.file.allow=always", "submodule", "update", "-q", "--init"]);
        local.git(&["config", "protocol.file.allow", "always"]);
        local.git(&["config", "fetch.recurseSubmodules", "true"]);
        local.git(&["-C", "lib", "config", "protocol.file.allow", "always"]);

        let updated = commit_file(&library, "library.txt", "two\n");
        remote.git(&["switch", "-q", "--detach", "main"]);
        remote.git(&["update-index", "--cacheinfo", &format!("160000,{updated},lib")]);
        remote.git(&["commit", "-qm", "update submodule"]);
        let head = remote.git(&["rev-parse", "HEAD"]);
        remote.git(&["update-ref", "refs/pull/3/head", &head]);
        remote.git(&["branch", "-D", "removed-later"]);

        let fetched = fetch_origin_with_pull_requests(local.path(), &[3]).await.unwrap();
        assert_eq!(fetched[0].head_sha, head);
        assert!(local.git_succeeds(&["-C", "lib", "cat-file", "-e", &updated]));
        assert!(!local.git_succeeds(&["rev-parse", "-q", "--verify", "origin/removed-later"]));
    }

    const STACK_REMOTE: &str = "https://github.com/example/repo";

    /// Prepares `main` with the given PRs, each marked as enabled or disabled.
    async fn prepare(local: &TestRepo, overlays: &[(u64, bool)]) -> crate::StackPreparation {
        let overlays = overlays
            .iter()
            .map(|(number, enabled)| {
                serde_json::json!({
                    "id": format!("pr-{number}"),
                    "sourceInput": format!("{STACK_REMOTE}/pull/{number}"),
                    "canonicalRepoUrl": STACK_REMOTE,
                    "prNumber": number,
                    "prBaseRepoUrl": STACK_REMOTE,
                    "prBaseRef": "main",
                    "summaryLabel": format!("PR #{number}"),
                    "position": 0,
                    "enabled": enabled,
                })
            })
            .collect::<Vec<_>>();
        let tracked_state: crate::models::TrackedRepoState =
            serde_json::from_value(serde_json::json!({
                "version": 1,
                "base": {
                    "sourceInput": "main",
                    "targetKind": "branch",
                    "canonicalRepoUrl": STACK_REMOTE,
                    "checkoutRef": "main",
                    "summaryLabel": "branch main",
                },
                "overlays": overlays,
            }))
            .unwrap();
        let repo: crate::models::ManagedRepo = serde_json::from_value(serde_json::json!({
            "id": "repo",
            "installationId": "installation",
            "kind": "custom_node",
            "displayName": "repo",
            "localPath": local.path(),
            "canonicalRemote": STACK_REMOTE,
            "isDetached": false,
            "isDirty": false,
            "createdAt": "",
            "updatedAt": "",
        }))
        .unwrap();
        let base = crate::models::ResolvedTarget {
            source_input: "main".to_string(),
            target_kind: crate::models::TargetKind::Branch,
            canonical_repo_url: STACK_REMOTE.to_string(),
            fetch_url: format!("{STACK_REMOTE}.git"),
            checkout_ref: "main".to_string(),
            resolved_sha: None,
            pr_number: None,
            pr_base_repo_url: None,
            pr_base_ref: None,
            pr_head_repo_url: None,
            pr_head_ref: None,
            summary_label: "branch main".to_string(),
            suggested_local_dir_name: "repo".to_string(),
        };
        let github = crate::github::GithubClient::new(None).unwrap();
        crate::prepare_tracked_stack(&github, &repo, &tracked_state, base, &|_| {})
            .await
            .unwrap()
    }

    #[tokio::test]
    async fn prepared_stack_contains_enabled_overlays_and_guards_untracked_files() {
        let (_remote, local) = remote_with_pull_requests(&[(3, "three.txt"), (4, "four.txt")]);
        let crate::StackPreparation::Ready(prepared) =
            prepare(&local, &[(404, false), (3, true)]).await
        else {
            panic!("the stack unexpectedly conflicts");
        };
        assert_eq!(prepared.pull_requests.iter().map(|pr| pr.number).collect::<Vec<_>>(), [3]);
        assert_eq!(
            local.git(&["diff", "--name-only", "origin/main", &prepared.head]),
            "three.txt"
        );

        std::fs::write(local.path().join("four.txt"), "local").unwrap();
        let status = inspect_repo(local.path()).await.unwrap();
        crate::preflight_abort_strategy(local.path(), &prepared.head, &status).await.unwrap();
        std::fs::write(local.path().join("three.txt"), "local").unwrap();
        let status = inspect_repo(local.path()).await.unwrap();
        let error = crate::preflight_abort_strategy(local.path(), &prepared.head, &status)
            .await
            .unwrap_err()
            .to_string();
        assert!(error.contains("three.txt") && !error.contains("four.txt"));
    }

    #[tokio::test]
    async fn prepared_stack_reports_the_conflicting_pull_request_and_its_predecessors() {
        let (_remote, local) =
            remote_with_pull_requests(&[(3, "three.txt"), (4, "same.txt"), (5, "same.txt")]);
        let crate::StackPreparation::Conflict(conflict) =
            prepare(&local, &[(3, true), (4, true), (5, true)]).await
        else {
            panic!("the conflict was not detected");
        };
        assert_eq!((conflict.pr_number, conflict.prior_prs), (5, vec![3, 4]));
        assert_eq!(conflict.files, ["same.txt"]);
    }

    #[tokio::test]
    async fn prepared_stack_without_enabled_overlays_is_the_fetched_base() {
        let (remote, local) = remote_with_pull_requests(&[]);
        let main = commit_file(&remote, "newer.txt", "newer\n");
        let crate::StackPreparation::Ready(prepared) = prepare(&local, &[]).await else {
            panic!("a stack without overlays cannot conflict");
        };
        assert_eq!(rev_parse(local.path(), &prepared.head).await.unwrap(), Some(main));
        assert!(prepared.pull_requests.is_empty());
    }

    #[tokio::test]
    async fn installed_remotes_skip_plain_directories_and_checkouts_without_origin() {
        let custom_nodes = TestRepo::new();
        for (name, remote) in [
            ("https", Some("https://github.com/Example/First.git")),
            ("ssh", Some("git@github.com:example/second.git")),
            ("no-origin", None),
        ] {
            custom_nodes.git(&["init", "-q", name]);
            if let Some(remote) = remote {
                custom_nodes.git(&["-C", name, "remote", "add", "origin", remote]);
            }
        }
        std::fs::create_dir(custom_nodes.path().join("plain")).unwrap();
        std::fs::write(custom_nodes.path().join("single_file.py"), "").unwrap();

        let mut remotes = crate::installed_custom_node_remotes(custom_nodes.path())
            .await
            .unwrap()
            .into_iter()
            .map(|(path, remote)| (path.file_name().unwrap().to_owned(), remote))
            .collect::<Vec<_>>();
        remotes.sort();
        assert_eq!(
            remotes,
            [
                ("https".into(), "https://github.com/example/first".to_string()),
                ("ssh".into(), "https://github.com/example/second".to_string()),
            ]
        );
    }

    #[tokio::test]
    async fn broken_checkout_is_not_reported_as_its_parent_repository() {
        let parent = TestRepo::new();
        parent.git(&["init", "-q"]);
        std::fs::create_dir_all(parent.path().join("broken/.git")).unwrap();
        parent.git(&["init", "-q", "valid"]);

        let paths = vec![parent.path().join("broken"), parent.path().join("valid")];
        let inspected = crate::inspect_git_repos(paths.clone()).await;
        assert_eq!(inspected.iter().map(|(path, _)| path.clone()).collect::<Vec<_>>(), paths);
        assert!(matches!(inspected[0].1, Ok(None)));
        assert!(matches!(inspected[1].1, Ok(Some(_))));
    }

    fn repo_with_retired_submodule() -> (TestRepo, TestRepo, TestRepo) {
        let init = |repo: &TestRepo| {
            repo.git(&["init", "-q"]);
            repo.git(&["config", "user.name", "Test"]);
            repo.git(&["config", "user.email", "test@example.invalid"]);
            repo.git(&["config", "commit.gpgsign", "false"]);
        };
        let add = |repo: &TestRepo, source: &TestRepo, target: &str| {
            let source = source.path().to_string_lossy().replace('\\', "/");
            repo.git(&[
                "-c", "protocol.file.allow=always", "submodule", "add", "-q", &source, target,
            ]);
            repo.git(&["commit", "-qm", "add submodule"]);
        };
        let nested = TestRepo::new();
        init(&nested);
        std::fs::write(nested.path().join(".gitignore"), "*.log\n").unwrap();
        nested.git(&["add", "."]);
        nested.git(&["commit", "-qm", "nested"]);

        let library = TestRepo::new();
        init(&library);
        std::fs::write(library.path().join("kernel.o"), "tracked").unwrap();
        library.git(&["add", "."]);
        library.git(&["commit", "-qm", "library"]);
        add(&library, &nested, "deps/nested");

        let repo = TestRepo::new();
        init(&repo);
        std::fs::write(repo.path().join(".gitignore"), "*.o\n").unwrap();
        repo.git(&["add", "."]);
        repo.git(&["commit", "-qm", "base"]);
        add(&repo, &library, "third_party/library");
        repo.git(&[
            "-c", "protocol.file.allow=always", "submodule", "update", "-q", "--init", "--recursive",
        ]);
        repo.git(&["switch", "-q", "--detach", "HEAD~1"]);
        assert!(repo.path().join("third_party/library/.git").is_file());
        (repo, library, nested)
    }

    #[tokio::test]
    async fn retired_submodule_checkout_is_removed_and_recoverable() {
        let (repo, _library, _nested) = repo_with_retired_submodule();
        assert!(inspect_repo(repo.path()).await.unwrap().is_dirty);

        let cleanup = remove_retired_submodule_checkouts(repo.path()).await.unwrap();

        assert_eq!(cleanup.removed, ["third_party/library"]);
        assert!(!repo.path().join("third_party/library").exists());
        assert!(!inspect_repo(repo.path()).await.unwrap().is_dirty);

        repo.git(&["switch", "-q", "-"]);
        repo.git(&["submodule", "update", "-q", "--init", "--recursive"]);
        assert!(repo.path().join("third_party/library/kernel.o").is_file());
    }

    #[tokio::test]
    async fn retired_submodule_checkout_with_nested_ignored_file_is_kept() {
        let (repo, _library, _nested) = repo_with_retired_submodule();
        let local = repo.path().join("third_party/library/deps/nested/run.log");
        std::fs::write(&local, "local").unwrap();

        let cleanup = remove_retired_submodule_checkouts(repo.path()).await.unwrap();

        assert_eq!(cleanup.kept_with_local_files, ["third_party/library"]);
        assert!(cleanup.removed.is_empty());
        assert!(local.is_file());
    }

    #[tokio::test]
    async fn independent_clone_and_submodule_worktree_are_not_retired_submodules() {
        let (repo, library, _nested) = repo_with_retired_submodule();
        let source = library.path().to_string_lossy().replace('\\', "/");
        repo.git(&["clone", "-q", &source, "own-clone"]);
        repo.git(&[
            "-C", "third_party/library", "worktree", "add", "-q", "--detach", "../../own-worktree",
        ]);

        let cleanup = remove_retired_submodule_checkouts(repo.path()).await.unwrap();

        assert_eq!(cleanup.removed, ["third_party/library"]);
        assert!(repo.path().join("own-clone/kernel.o").is_file());
        assert!(repo.path().join("own-worktree/kernel.o").is_file());
    }

    #[tokio::test]
    async fn unresponsive_command_fails_at_its_limit() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let remote = format!("http://{}/stalled.git", listener.local_addr().unwrap());
        let started = std::time::Instant::now();
        let error = output_command_bounded(
            "git",
            &["ls-remote".to_string(), remote],
            None,
            CommandBounds {
                env: &[("NO_PROXY", "127.0.0.1"), ("no_proxy", "127.0.0.1")],
                limit: Duration::from_secs(2),
            },
        )
        .await
        .unwrap_err();
        assert_eq!(error.kind(), std::io::ErrorKind::TimedOut);
        assert!(started.elapsed() < Duration::from_secs(20));
    }

    #[test]
    fn ignores_patcher_build_artifacts_but_not_similar_user_paths() {
        assert!(is_ignorable_generated_untracked_path(".patcher-build"));
        assert!(is_ignorable_generated_untracked_path(
            ".patcher-build/operation-123/comfy_kitchen.whl"
        ));
        assert!(!is_ignorable_generated_untracked_path(
            ".patcher-builder/user-file.txt"
        ));
        assert!(!is_ignorable_generated_untracked_path(
            "nested/.patcher-build/user-file.txt"
        ));
    }

    #[test]
    fn accepts_single_directory_name() {
        assert_eq!(validate_custom_node_dir_name("foo-bar").unwrap(), "foo-bar");
        assert_eq!(validate_custom_node_dir_name(" foo ").unwrap(), "foo");
        assert_eq!(validate_custom_node_dir_name("foo/").unwrap(), "foo");
    }

    #[test]
    fn rejects_empty_directory_name() {
        assert!(matches!(
            validate_custom_node_dir_name("   "),
            Err(AppError::InvalidInput(_))
        ));
    }

    #[test]
    fn rejects_non_local_directory_name() {
        for invalid in ["../foo", "a/b", "."] {
            assert!(matches!(
                validate_custom_node_dir_name(invalid),
                Err(AppError::InvalidInput(_))
            ));
        }
    }

    #[cfg(windows)]
    #[test]
    fn rejects_windows_absolute_directory_name() {
        assert!(matches!(
            validate_custom_node_dir_name(r"C:\temp\foo"),
            Err(AppError::InvalidInput(_))
        ));
    }

    #[cfg(not(windows))]
    #[test]
    fn rejects_unix_absolute_directory_name() {
        assert!(matches!(
            validate_custom_node_dir_name("/tmp/foo"),
            Err(AppError::InvalidInput(_))
        ));
    }

    #[test]
    fn resolves_stash_ref_from_saved_sha() {
        let stash_list = "abc123\tstash@{0}\ndef456\tstash@{1}";
        assert_eq!(
            stash_ref_from_list(stash_list, "def456"),
            Some("stash@{1}".to_string())
        );
    }

    #[test]
    fn preserves_legacy_stash_refs() {
        assert_eq!(
            stash_ref_from_list("", "stash@{2}"),
            Some("stash@{2}".to_string())
        );
    }

    #[tokio::test]
    async fn reapply_stash_by_commit_keeps_recovery_entry() {
        let repo = TestRepo::new();
        repo.git(&["init"]);
        repo.git(&["config", "user.name", "ComfyUI Patcher Test"]);
        repo.git(&["config", "user.email", "patcher-test@local.invalid"]);
        std::fs::write(repo.path().join("config.ini"), "value=upstream\n").unwrap();
        repo.git(&["add", "config.ini"]);
        repo.git(&["commit", "-m", "initial"]);
        std::fs::write(repo.path().join("config.ini"), "value=local\n").unwrap();

        let stash_id = ensure_clean_or_apply_strategy(repo.path(), &DirtyRepoStrategy::Stash)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            std::fs::read_to_string(repo.path().join("config.ini"))
                .unwrap()
                .trim_end(),
            "value=upstream"
        );

        let stash_commit = apply_stash_keep(repo.path(), &stash_id).await.unwrap();
        assert_eq!(stash_commit, stash_id);
        assert_eq!(
            std::fs::read_to_string(repo.path().join("config.ini"))
                .unwrap()
                .trim_end(),
            "value=local"
        );
        assert!(!repo.git(&["stash", "list"]).is_empty());
    }

    #[tokio::test]
    async fn lists_remote_branches_pointing_at_commit_without_symbolic_head() {
        let repo = TestRepo::new();
        repo.git(&["init"]);
        repo.git(&["config", "user.name", "ComfyUI Patcher Test"]);
        repo.git(&["config", "user.email", "patcher-test@local.invalid"]);
        std::fs::write(repo.path().join("file.txt"), "value\n").unwrap();
        repo.git(&["add", "file.txt"]);
        repo.git(&["commit", "-m", "initial"]);
        let sha = repo.git(&["rev-parse", "HEAD"]);
        repo.git(&["update-ref", "refs/remotes/origin/main", &sha]);
        repo.git(&["update-ref", "refs/remotes/origin/feature/stack", &sha]);
        repo.git(&[
            "symbolic-ref",
            "refs/remotes/origin/HEAD",
            "refs/remotes/origin/main",
        ]);

        assert_eq!(
            remote_branches_pointing_at(repo.path(), "origin", &sha)
                .await
                .unwrap(),
            vec!["feature/stack".to_string(), "main".to_string()]
        );
    }

    #[tokio::test]
    async fn sequential_preview_uses_real_merge_and_preserves_managed_worktree() {
        let repo = TestRepo::new();
        repo.git(&["init"]);
        repo.git(&["config", "user.name", "ComfyUI Patcher Test"]);
        repo.git(&["config", "user.email", "patcher-test@local.invalid"]);

        std::fs::write(repo.path().join("file.txt"), "base\n").unwrap();
        repo.git(&["add", "file.txt"]);
        repo.git(&["commit", "-m", "base"]);
        let base = repo.git(&["rev-parse", "HEAD"]);

        repo.git(&["switch", "-c", "feature/a"]);
        std::fs::write(repo.path().join("file.txt"), "from-a\n").unwrap();
        repo.git(&["add", "file.txt"]);
        repo.git(&["commit", "-m", "feature a"]);
        let feature_a = repo.git(&["rev-parse", "HEAD"]);

        repo.git(&["switch", "--detach", &base]);
        repo.git(&["switch", "-c", "feature/b"]);
        std::fs::write(repo.path().join("file.txt"), "from-b\n").unwrap();
        repo.git(&["add", "file.txt"]);
        repo.git(&["commit", "-m", "feature b"]);
        let feature_b = repo.git(&["rev-parse", "HEAD"]);

        repo.git(&["switch", "--detach", &base]);
        let original_head = repo.git(&["rev-parse", "HEAD"]);

        let first = preview_step(repo.path(), &base, &feature_a)
            .await
            .unwrap();
        let accumulated = match first {
            StackSynthesis::Clean { commit: synthetic_commit } => synthetic_commit,
            StackSynthesis::Conflicts { files, .. } => {
                panic!("first merge unexpectedly conflicted: {files:?}")
            }
        };

        let second = preview_step(repo.path(), &accumulated, &feature_b)
            .await
            .unwrap();
        assert_eq!(
            second,
            StackSynthesis::Conflicts {
                overlay_index: 0,
                files: vec!["file.txt".to_string()]
            }
        );

        assert_eq!(repo.git(&["rev-parse", "HEAD"]), original_head);
        assert!(repo.git(&["status", "--porcelain"]).is_empty());
        let worktree_list = repo.git(&["worktree", "list", "--porcelain"]);
        assert_eq!(
            worktree_list
                .lines()
                .filter(|line| line.starts_with("worktree "))
                .count(),
            1
        );
    }

    #[tokio::test]
    async fn overlay_delta_does_not_import_newer_base_ancestry() {
        let repo = TestRepo::new();
        repo.git(&["init"]);
        repo.git(&["config", "user.name", "ComfyUI Patcher Test"]);
        repo.git(&["config", "user.email", "patcher-test@local.invalid"]);

        std::fs::write(repo.path().join("base.txt"), "base\n").unwrap();
        repo.git(&["add", "base.txt"]);
        repo.git(&["commit", "-m", "tracked base"]);
        let tracked_base = repo.git(&["rev-parse", "HEAD"]);

        std::fs::write(repo.path().join("upstream-only.txt"), "new upstream\n").unwrap();
        repo.git(&["add", "upstream-only.txt"]);
        repo.git(&["commit", "-m", "newer upstream"]);
        let live_base = repo.git(&["rev-parse", "HEAD"]);

        repo.git(&["switch", "-c", "feature"]);
        std::fs::write(repo.path().join("feature.txt"), "feature\n").unwrap();
        repo.git(&["add", "feature.txt"]);
        repo.git(&["commit", "-m", "feature change"]);
        let feature = repo.git(&["rev-parse", "HEAD"]);

        repo.git(&["switch", "--detach", &tracked_base]);
        apply_overlay_delta(repo.path(), &live_base, &feature, "apply feature delta")
            .await
            .unwrap();
        let materialized = repo.git(&["rev-parse", "HEAD"]);

        assert!(repo.path().join("feature.txt").is_file());
        assert!(!repo.path().join("upstream-only.txt").exists());
        assert!(!repo.git_succeeds(&[
            "merge-base",
            "--is-ancestor",
            &live_base,
            &materialized,
        ]));
    }

    #[tokio::test]
    async fn pr_merge_dispatch_uses_captured_base_snapshot_and_stays_single_parent() {
        let repo = TestRepo::new();
        repo.git(&["init"]);
        repo.git(&["config", "user.name", "ComfyUI Patcher Test"]);
        repo.git(&["config", "user.email", "patcher-test@local.invalid"]);

        std::fs::write(repo.path().join("base.txt"), "base\n").unwrap();
        repo.git(&["add", "base.txt"]);
        repo.git(&["commit", "-m", "tracked base"]);
        let tracked_base = repo.git(&["rev-parse", "HEAD"]);

        std::fs::write(repo.path().join("upstream-only.txt"), "new upstream\n").unwrap();
        repo.git(&["add", "upstream-only.txt"]);
        repo.git(&["commit", "-m", "newer upstream"]);
        let live_base = repo.git(&["rev-parse", "HEAD"]);

        repo.git(&["switch", "-c", "feature"]);
        std::fs::write(repo.path().join("feature.txt"), "feature\n").unwrap();
        repo.git(&["add", "feature.txt"]);
        repo.git(&["commit", "-m", "feature change"]);
        let feature = repo.git(&["rev-parse", "HEAD"]);
        repo.git(&["update-ref", "refs/patcher/previews/pr-7", &feature]);
        repo.git(&["update-ref", &overlay_head_ref(7), &feature]);
        repo.git(&["update-ref", &overlay_base_ref(7), &live_base]);

        repo.git(&["switch", "--detach", &tracked_base]);
        merge_no_ff(repo.path(), "refs/patcher/previews/pr-7", "apply PR #7")
            .await
            .unwrap();
        let materialized = repo.git(&["rev-parse", "HEAD"]);

        assert!(repo.path().join("feature.txt").is_file());
        assert!(!repo.path().join("upstream-only.txt").exists());
        assert_eq!(repo.git(&["rev-list", "--parents", "-n", "1", &materialized]).split_whitespace().count(), 2);
        assert!(!repo.git_succeeds(&[
            "merge-base",
            "--is-ancestor",
            &live_base,
            &materialized,
        ]));
        let message = repo.git(&["log", "-1", "--format=%B"]);
        assert!(message.contains("Patcher-Overlay-PR: 7"));
        assert!(message.contains(&format!("Patcher-Overlay-Head: {feature}")));
    }

    #[tokio::test]
    async fn pr_merge_dispatch_fails_closed_without_matching_base_snapshot() {
        let repo = TestRepo::new();
        repo.git(&["init"]);
        repo.git(&["config", "user.name", "ComfyUI Patcher Test"]);
        repo.git(&["config", "user.email", "patcher-test@local.invalid"]);
        std::fs::write(repo.path().join("file.txt"), "base\n").unwrap();
        repo.git(&["add", "file.txt"]);
        repo.git(&["commit", "-m", "base"]);
        let base = repo.git(&["rev-parse", "HEAD"]);
        repo.git(&["switch", "-c", "feature"]);
        std::fs::write(repo.path().join("feature.txt"), "feature\n").unwrap();
        repo.git(&["add", "feature.txt"]);
        repo.git(&["commit", "-m", "feature"]);
        let feature = repo.git(&["rev-parse", "HEAD"]);
        repo.git(&["update-ref", "refs/patcher/previews/pr-8", &feature]);
        repo.git(&["switch", "--detach", &base]);

        let error = merge_no_ff(repo.path(), "refs/patcher/previews/pr-8", "apply PR #8")
            .await
            .unwrap_err();
        assert!(error.to_string().contains("refusing to merge the PR head ancestry"));
        assert_eq!(repo.git(&["rev-parse", "HEAD"]), base);
        assert!(!repo.path().join("feature.txt").exists());
    }

    #[tokio::test]
    async fn overlay_diff_name_status_uses_branch_point_not_declared_base_tip() {
        let repo = TestRepo::new();
        repo.git(&["init"]);
        repo.git(&["config", "user.name", "ComfyUI Patcher Test"]);
        repo.git(&["config", "user.email", "patcher-test@local.invalid"]);
        std::fs::write(repo.path().join("base.txt"), "base\n").unwrap();
        repo.git(&["add", "base.txt"]);
        repo.git(&["commit", "-m", "base"]);
        std::fs::write(repo.path().join("upstream-only.txt"), "upstream\n").unwrap();
        repo.git(&["add", "upstream-only.txt"]);
        repo.git(&["commit", "-m", "upstream"]);
        let live_base = repo.git(&["rev-parse", "HEAD"]);
        repo.git(&["switch", "-c", "feature"]);
        std::fs::write(repo.path().join("feature.txt"), "feature\n").unwrap();
        repo.git(&["add", "feature.txt"]);
        repo.git(&["commit", "-m", "feature"]);
        let feature = repo.git(&["rev-parse", "HEAD"]);
        repo.git(&["update-ref", "refs/patcher/previews/pr-9", &feature]);
        repo.git(&["update-ref", &overlay_head_ref(9), &feature]);
        repo.git(&["update-ref", &overlay_base_ref(9), &live_base]);

        let changes = diff_name_status(repo.path(), &live_base, "refs/patcher/previews/pr-9")
            .await
            .unwrap();
        assert_eq!(changes.len(), 1);
        assert_eq!(changes[0].path, "feature.txt");
    }

    #[tokio::test]
    async fn sequential_overlay_preview_detects_conflict_without_touching_managed_worktree() {
        let repo = TestRepo::new();
        repo.git(&["init"]);
        repo.git(&["config", "user.name", "ComfyUI Patcher Test"]);
        repo.git(&["config", "user.email", "patcher-test@local.invalid"]);

        std::fs::write(repo.path().join("file.txt"), "base\n").unwrap();
        repo.git(&["add", "file.txt"]);
        repo.git(&["commit", "-m", "base"]);
        let base = repo.git(&["rev-parse", "HEAD"]);

        repo.git(&["switch", "-c", "feature"]);
        std::fs::write(repo.path().join("file.txt"), "feature\n").unwrap();
        repo.git(&["add", "file.txt"]);
        repo.git(&["commit", "-m", "feature"]);
        let feature = repo.git(&["rev-parse", "HEAD"]);

        repo.git(&["switch", "--detach", &base]);
        std::fs::write(repo.path().join("file.txt"), "earlier-overlay\n").unwrap();
        repo.git(&["add", "file.txt"]);
        repo.git(&["commit", "-m", "earlier overlay"]);
        let accumulated = repo.git(&["rev-parse", "HEAD"]);
        let original_head = accumulated.clone();

        repo.git(&["update-ref", &pull_request_head_ref(5), &feature]);
        repo.git(&["update-ref", &overlay_head_ref(5), &feature]);
        repo.git(&["update-ref", &overlay_base_ref(5), &base]);
        let preview = preview_step(repo.path(), &accumulated, &pull_request_head_ref(5))
            .await
            .unwrap();
        assert_eq!(
            preview,
            StackSynthesis::Conflicts {
                overlay_index: 0,
                files: vec!["file.txt".to_string()]
            }
        );
        assert_eq!(repo.git(&["rev-parse", "HEAD"]), original_head);
        assert!(repo.git(&["status", "--porcelain"]).is_empty());
    }


    #[tokio::test]
    async fn moved_pr_head_recovers_declared_base_without_importing_newer_upstream() {
        let repo = TestRepo::new();
        repo.git(&["init"]);
        repo.git(&["config", "user.name", "ComfyUI Patcher Test"]);
        repo.git(&["config", "user.email", "patcher-test@local.invalid"]);
        std::fs::write(repo.path().join("base.txt"), "base\n").unwrap();
        repo.git(&["add", "base.txt"]);
        repo.git(&["commit", "-m", "base"]);
        repo.git(&["branch", "-M", "main"]);
        let tracked_base = repo.git(&["rev-parse", "HEAD"]);

        repo.git(&["switch", "-c", "old-feature"]);
        std::fs::write(repo.path().join("old.txt"), "old\n").unwrap();
        repo.git(&["add", "old.txt"]);
        repo.git(&["commit", "-m", "old PR head"]);
        let old_head = repo.git(&["rev-parse", "HEAD"]);

        repo.git(&["switch", "main"]);
        std::fs::write(repo.path().join("upstream-only.txt"), "new upstream\n").unwrap();
        repo.git(&["add", "upstream-only.txt"]);
        repo.git(&["commit", "-m", "new upstream"]);
        let newer_base = repo.git(&["rev-parse", "HEAD"]);
        repo.git(&["switch", "-c", "rebased-feature"]);
        std::fs::write(repo.path().join("feature.txt"), "new feature\n").unwrap();
        repo.git(&["add", "feature.txt"]);
        repo.git(&["commit", "-m", "rebased feature"]);
        let new_head = repo.git(&["rev-parse", "HEAD"]);
        repo.git(&["update-ref", "refs/heads/patcher/pr-106", &new_head]);
        repo.git(&["update-ref", &overlay_base_ref(106), &tracked_base]);
        repo.git(&["update-ref", &overlay_head_ref(106), &old_head]);
        repo.git(&["remote", "add", "origin", repo.path().to_str().unwrap()]);
        repo.git(&["switch", "--detach", &tracked_base]);

        let error = merge_no_ff(repo.path(), "patcher/pr-106", "stale")
            .await
            .unwrap_err();
        assert!(error.to_string().contains("exact base snapshot"));
        recover_overlay_snapshot_from_declared_base(
            repo.path(), "origin", 106, "patcher/pr-106", "main",
        )
        .await
        .unwrap();
        assert_eq!(
            rev_parse(repo.path(), &overlay_base_ref(106)).await.unwrap(),
            Some(newer_base)
        );
        assert_eq!(
            rev_parse(repo.path(), &overlay_head_ref(106)).await.unwrap(),
            Some(new_head)
        );
        merge_no_ff(repo.path(), "patcher/pr-106", "recovered overlay")
            .await
            .unwrap();
        assert!(repo.path().join("feature.txt").is_file());
        assert!(!repo.path().join("upstream-only.txt").exists());
        assert!(!repo.path().join("old.txt").exists());
        assert!(repo.git(&["status", "--porcelain"]).is_empty());
    }

    #[tokio::test]
    async fn recovered_overlay_allows_unrelated_pr_to_follow_in_stack() {
        let repo = TestRepo::new();
        repo.git(&["init"]);
        repo.git(&["config", "user.name", "ComfyUI Patcher Test"]);
        repo.git(&["config", "user.email", "patcher-test@local.invalid"]);
        std::fs::write(repo.path().join("base.txt"), "base\n").unwrap();
        repo.git(&["add", "base.txt"]);
        repo.git(&["commit", "-m", "base"]);
        repo.git(&["branch", "-M", "main"]);
        let tracked_base = repo.git(&["rev-parse", "HEAD"]);
        repo.git(&["switch", "-c", "feature-one"]);
        std::fs::write(repo.path().join("first.txt"), "first\n").unwrap();
        repo.git(&["add", "first.txt"]);
        repo.git(&["commit", "-m", "first feature"]);
        let first_head = repo.git(&["rev-parse", "HEAD"]);
        repo.git(&["switch", "main"]);
        std::fs::write(repo.path().join("new-upstream.txt"), "upstream\n").unwrap();
        repo.git(&["add", "new-upstream.txt"]);
        repo.git(&["commit", "-m", "new main"]);
        repo.git(&["switch", "-c", "feature-two"]);
        std::fs::write(repo.path().join("second.txt"), "second\n").unwrap();
        repo.git(&["add", "second.txt"]);
        repo.git(&["commit", "-m", "second feature"]);
        let second_head = repo.git(&["rev-parse", "HEAD"]);
        repo.git(&["update-ref", "refs/heads/patcher/pr-106", &first_head]);
        repo.git(&["update-ref", "refs/heads/patcher/pr-107", &second_head]);
        repo.git(&["remote", "add", "origin", repo.path().to_str().unwrap()]);
        repo.git(&["switch", "--detach", &tracked_base]);

        for number in [106, 107] {
            let head_ref = format!("patcher/pr-{number}");
            recover_overlay_snapshot_from_declared_base(
                repo.path(), "origin", number, &head_ref, "main",
            )
            .await
            .unwrap();
            merge_no_ff(repo.path(), &head_ref, "stack overlay")
                .await
                .unwrap();
        }
        assert!(repo.path().join("first.txt").is_file());
        assert!(repo.path().join("second.txt").is_file());
        assert!(!repo.path().join("new-upstream.txt").exists());
    }

    #[tokio::test]
    async fn recovery_fails_closed_when_declared_base_is_gone() {
        let repo = TestRepo::new();
        repo.git(&["init"]);
        repo.git(&["config", "user.name", "ComfyUI Patcher Test"]);
        repo.git(&["config", "user.email", "patcher-test@local.invalid"]);
        std::fs::write(repo.path().join("base.txt"), "base\n").unwrap();
        repo.git(&["add", "base.txt"]);
        repo.git(&["commit", "-m", "base"]);
        let original_head = repo.git(&["rev-parse", "HEAD"]);
        repo.git(&["branch", "-M", "main"]);
        repo.git(&["update-ref", "refs/heads/patcher/pr-108", &original_head]);
        repo.git(&["remote", "add", "origin", repo.path().to_str().unwrap()]);
        let error = recover_overlay_snapshot_from_declared_base(
            repo.path(), "origin", 108, "patcher/pr-108", "deleted-parent",
        )
        .await
        .unwrap_err();
        assert!(error.to_string().contains("declared base branch"));
        assert!(rev_parse(repo.path(), &overlay_head_ref(108)).await.unwrap().is_none());
        assert!(rev_parse(repo.path(), &overlay_base_ref(108)).await.unwrap().is_none());
        assert_eq!(repo.git(&["rev-parse", "HEAD"]), original_head);
        assert!(repo.git(&["status", "--porcelain"]).is_empty());
    }

    #[tokio::test]
    async fn merged_pr_without_test_merge_snapshot_is_noop_in_preview_and_materialization() {
        let repo = TestRepo::new();
        repo.git(&["init"]);
        repo.git(&["config", "user.name", "ComfyUI Patcher Test"]);
        repo.git(&["config", "user.email", "patcher-test@local.invalid"]);
        std::fs::write(repo.path().join("base.txt"), "base\n").unwrap();
        repo.git(&["add", "base.txt"]);
        repo.git(&["commit", "-m", "base"]);
        let base = repo.git(&["rev-parse", "HEAD"]);

        repo.git(&["switch", "-c", "feature"]);
        std::fs::write(repo.path().join("feature.txt"), "merged change\n").unwrap();
        repo.git(&["add", "feature.txt"]);
        repo.git(&["commit", "-m", "feature"]);
        let feature = repo.git(&["rev-parse", "HEAD"]);
        repo.git(&["update-ref", "refs/heads/patcher/pr-39", &feature]);

        repo.git(&["switch", "--detach", &base]);
        repo.git(&["switch", "-c", "upstream-after-merge"]);
        repo.git(&["merge", "--no-ff", "-m", "merge PR #39", &feature]);
        let merged_main = repo.git(&["rev-parse", "HEAD"]);

        // GitHub no longer offers pull/39/merge; no overlay snapshot exists.
        assert!(rev_parse(repo.path(), &overlay_base_ref(39)).await.unwrap().is_none());
        let preview = preview_step(repo.path(), &merged_main, "patcher/pr-39")
            .await
            .unwrap();
        assert_eq!(
            preview,
            StackSynthesis::Clean {
                commit: merged_main.clone()
            }
        );
        assert!(diff_name_status(repo.path(), &merged_main, "patcher/pr-39")
            .await
            .unwrap()
            .is_empty());

        merge_no_ff(repo.path(), "patcher/pr-39", "redundant merged overlay")
            .await
            .unwrap();
        assert_eq!(repo.git(&["rev-parse", "HEAD"]), merged_main);
        assert!(repo.git(&["status", "--porcelain"]).is_empty());

        // Retiring one merged overlay must still allow a different, open PR
        // to be previewed and applied in the same stack.
        repo.git(&["switch", "-c", "unmerged-feature"]);
        std::fs::write(repo.path().join("open.txt"), "still-open change\n").unwrap();
        repo.git(&["add", "open.txt"]);
        repo.git(&["commit", "-m", "still open"]);
        let open_head = repo.git(&["rev-parse", "HEAD"]);
        repo.git(&["update-ref", "refs/heads/patcher/pr-41", &open_head]);
        repo.git(&["update-ref", &overlay_head_ref(41), &open_head]);
        repo.git(&["update-ref", &overlay_base_ref(41), &merged_main]);
        repo.git(&["switch", "--detach", &merged_main]);

        let after_merged = match preview_step(repo.path(), &merged_main, "patcher/pr-39")
            .await
            .unwrap()
        {
            StackSynthesis::Clean { commit: synthetic_commit } => synthetic_commit,
            other => panic!("merged PR unexpectedly conflicted: {other:?}"),
        };
        assert!(matches!(
            preview_step(repo.path(), &after_merged, "patcher/pr-41")
                .await
                .unwrap(),
            StackSynthesis::Clean { .. }
        ));
        merge_no_ff(repo.path(), "patcher/pr-39", "redundant merged overlay")
            .await
            .unwrap();
        merge_no_ff(repo.path(), "patcher/pr-41", "apply open overlay")
            .await
            .unwrap();
        assert!(repo.path().join("open.txt").is_file());
        assert!(repo.git(&["status", "--porcelain"]).is_empty());
    }

    #[tokio::test]
    async fn merged_child_is_integrated_even_when_not_in_historical_parent_branch() {
        let repo = TestRepo::new();
        repo.git(&["init"]);
        repo.git(&["config", "user.name", "ComfyUI Patcher Test"]);
        repo.git(&["config", "user.email", "patcher-test@local.invalid"]);
        std::fs::write(repo.path().join("file.txt"), "base\n").unwrap();
        repo.git(&["add", "file.txt"]);
        repo.git(&["commit", "-m", "base"]);

        repo.git(&["switch", "-c", "parent"]);
        std::fs::write(repo.path().join("parent.txt"), "parent\n").unwrap();
        repo.git(&["add", "parent.txt"]);
        repo.git(&["commit", "-m", "parent"]);
        let parent = repo.git(&["rev-parse", "HEAD"]);

        repo.git(&["switch", "-c", "child"]);
        std::fs::write(repo.path().join("child.txt"), "child\n").unwrap();
        repo.git(&["add", "child.txt"]);
        repo.git(&["commit", "-m", "child"]);
        let child = repo.git(&["rev-parse", "HEAD"]);
        repo.git(&["update-ref", "refs/heads/patcher/pr-41", &child]);

        // Current main has absorbed the child, but its declared parent tip
        // remains behind. GitHub's test-merge snapshot is no longer available.
        repo.git(&["switch", "-c", "updated-main"]);
        assert!(!ref_is_ancestor_of(repo.path(), "patcher/pr-41", &parent)
            .await
            .unwrap());
        assert!(ref_is_ancestor_of(repo.path(), "patcher/pr-41", "HEAD")
            .await
            .unwrap());
        assert!(rev_parse(repo.path(), &overlay_base_ref(41))
            .await
            .unwrap()
            .is_none());
    }

    #[tokio::test]
    async fn closed_pr_keeps_only_snapshot_matching_fetched_head() {
        let repo = TestRepo::new();
        repo.git(&["init"]);
        repo.git(&["config", "user.name", "ComfyUI Patcher Test"]);
        repo.git(&["config", "user.email", "patcher-test@local.invalid"]);
        std::fs::write(repo.path().join("base.txt"), "base\n").unwrap();
        repo.git(&["add", "base.txt"]);
        repo.git(&["commit", "-m", "base"]);
        let base = repo.git(&["rev-parse", "HEAD"]);
        repo.git(&["switch", "-c", "feature"]);
        std::fs::write(repo.path().join("feature.txt"), "feature\n").unwrap();
        repo.git(&["add", "feature.txt"]);
        repo.git(&["commit", "-m", "feature"]);
        let head = repo.git(&["rev-parse", "HEAD"]);

        let fetched_head_ref = "refs/patcher/previews/pr-39";
        repo.git(&["update-ref", fetched_head_ref, &head]);
        repo.git(&["update-ref", &overlay_head_ref(39), &head]);
        repo.git(&["update-ref", &overlay_base_ref(39), &base]);
        // No fetched test merge exists: GitHub removed the ref.
        assert!(record_overlay_snapshots(repo.path(), &[39]).await.unwrap()[0].has_base_snapshot);
        assert_eq!(
            rev_parse(repo.path(), &overlay_base_ref(39)).await.unwrap(),
            Some(base.clone())
        );
        assert_eq!(
            rev_parse(repo.path(), &overlay_head_ref(39)).await.unwrap(),
            Some(head)
        );

        std::fs::write(repo.path().join("feature.txt"), "new head\n").unwrap();
        repo.git(&["add", "feature.txt"]);
        repo.git(&["commit", "-m", "force-pushed head"]);
        let changed_head = repo.git(&["rev-parse", "HEAD"]);
        repo.git(&["update-ref", fetched_head_ref, &changed_head]);
        assert!(!record_overlay_snapshots(repo.path(), &[39]).await.unwrap()[0].has_base_snapshot);
        assert!(rev_parse(repo.path(), &overlay_base_ref(39)).await.unwrap().is_none());
        assert!(rev_parse(repo.path(), &overlay_head_ref(39)).await.unwrap().is_none());
    }

    #[test]
    fn parses_ls_remote_default_branch() {
        let output = "ref: refs/heads/main\tHEAD\n0123456789abcdef\tHEAD";
        assert_eq!(
            parse_ls_remote_default_branch(output),
            Some("main".to_string())
        );
    }

    #[test]
    fn ignores_missing_ls_remote_default_branch() {
        let output = "0123456789abcdef\tHEAD";
        assert_eq!(parse_ls_remote_default_branch(output), None);
    }

    #[test]
    fn parses_status_branch_metadata_for_named_branch() {
        let metadata = parse_status_branch_metadata("## main...origin/main\n M src/lib.rs\n");
        assert_eq!(metadata.branch.as_deref(), Some("main"));
        assert!(!metadata.is_detached);
    }

    #[test]
    fn parses_status_branch_metadata_for_detached_head() {
        let metadata = parse_status_branch_metadata("## HEAD (no branch)\n M src/lib.rs\n");
        assert_eq!(metadata.branch, None);
        assert!(metadata.is_detached);
    }

    #[test]
    fn status_entries_ignore_branch_header_lines() {
        let entries = parse_status_entries(
            "## main...origin/main\n M src/lib.rs\n?? __pycache__/mod.pyc\n",
        );

        assert_eq!(entries.len(), 2);
        assert_eq!(entries[0].paths, vec!["src/lib.rs".to_string()]);
        assert_eq!(entries[1].paths, vec!["__pycache__/mod.pyc".to_string()]);
    }

    #[test]
    fn parse_status_entries_splits_rename_and_copy_only() {
        let output = "R  old/path.py -> new/path.py\nC  src/a.py -> src/b.py\n?? literal -> arrow.py";
        let entries = parse_status_entries(output);
        assert_eq!(entries.len(), 3);
        assert_eq!(entries[0].code, "R ");
        assert_eq!(
            entries[0].paths,
            vec!["old/path.py".to_string(), "new/path.py".to_string()]
        );
        assert_eq!(entries[1].code, "C ");
        assert_eq!(
            entries[1].paths,
            vec!["src/a.py".to_string(), "src/b.py".to_string()]
        );
        assert_eq!(entries[2].code, "??");
        assert_eq!(entries[2].paths, vec!["literal -> arrow.py".to_string()]);
    }

    #[test]
    fn normalize_status_path_normalizes_slashes_and_dot_prefix() {
        assert_eq!(
            normalize_status_path(r".\foo\__pycache__\x.pyc"),
            "foo/__pycache__/x.pyc".to_string()
        );
    }

    #[test]
    fn filter_meaningful_status_entries_drops_only_fully_ignorable_untracked_entries() {
        let entries = vec![
            StatusEntry {
                code: "??".to_string(),
                paths: vec!["__pycache__/x.pyc".to_string()],
            },
            StatusEntry {
                code: "??".to_string(),
                paths: vec!["foo.py".to_string()],
            },
            StatusEntry {
                code: "??".to_string(),
                paths: vec!["__pycache__/x.pyc".to_string(), "foo.py".to_string()],
            },
            StatusEntry {
                code: " M".to_string(),
                paths: vec!["__pycache__/tracked.pyc".to_string()],
            },
        ];

        let filtered = filter_meaningful_status_entries(entries);
        assert_eq!(filtered.len(), 3);
        assert_eq!(filtered[0].paths, vec!["foo.py".to_string()]);
        assert_eq!(
            filtered[1].paths,
            vec!["__pycache__/x.pyc".to_string(), "foo.py".to_string()]
        );
        assert_eq!(
            filtered[2].paths,
            vec!["__pycache__/tracked.pyc".to_string()]
        );
    }
}
