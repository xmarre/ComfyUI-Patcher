use chrono::Utc;
use regex::Regex;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use tokio::sync::Semaphore;
use tokio::task::JoinSet;
use uuid::Uuid;

pub fn now_rfc3339() -> String {
    Utc::now().to_rfc3339()
}

pub fn new_id() -> String {
    Uuid::new_v4().to_string()
}

/// Runs `operation` for all items, at most `limit` at a time. The results have
/// the order of the items.
pub async fn run_concurrently<T, R, F, Fut>(items: Vec<T>, limit: usize, operation: F) -> Vec<R>
where
    F: Fn(T) -> Fut,
    Fut: Future<Output = R> + Send + 'static,
    R: Send + 'static,
{
    let semaphore = Arc::new(Semaphore::new(limit));
    let mut tasks = JoinSet::new();
    for (index, item) in items.into_iter().enumerate() {
        let semaphore = semaphore.clone();
        let future = operation(item);
        tasks.spawn(async move {
            let _permit = semaphore.acquire_owned().await.expect("semaphore stays open");
            (index, future.await)
        });
    }
    let mut results = tasks.join_all().await;
    results.sort_by_key(|(index, _)| *index);
    results.into_iter().map(|(_, result)| result).collect()
}

pub fn slugify(name: &str) -> String {
    let lower = name.trim().to_lowercase();
    let re = Regex::new(r"[^a-z0-9._-]+").unwrap();
    let compact = re.replace_all(&lower, "-");
    compact.trim_matches('-').to_string()
}

pub fn detect_env_kind(python_exe: &Path) -> String {
    let lower = python_exe.to_string_lossy().to_lowercase();
    if lower.contains("conda") || lower.contains("miniconda") {
        "conda".to_string()
    } else if lower.contains("venv") || lower.contains(".venv") {
        "venv".to_string()
    } else if lower.ends_with("python") || lower.ends_with("python.exe") {
        "system".to_string()
    } else {
        "unknown".to_string()
    }
}

pub fn infer_python(root: &Path) -> Option<PathBuf> {
    let candidates = [
        root.join("venv/bin/python"),
        root.join(".venv/bin/python"),
        root.join("python_embeded/python.exe"),
        root.join("python_embedded/python.exe"),
        root.join("venv/Scripts/python.exe"),
        root.join(".venv/Scripts/python.exe"),
    ];
    for path in candidates {
        if path.exists() {
            return Some(path);
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::Duration;

    #[tokio::test]
    async fn concurrent_results_keep_item_order_within_the_limit() {
        let running = Arc::new(AtomicUsize::new(0));
        let peak = Arc::new(AtomicUsize::new(0));
        let results = run_concurrently((0..12u64).collect(), 4, |item| {
            let (running, peak) = (running.clone(), peak.clone());
            async move {
                peak.fetch_max(running.fetch_add(1, Ordering::SeqCst) + 1, Ordering::SeqCst);
                tokio::time::sleep(Duration::from_millis(24 - 2 * item)).await;
                running.fetch_sub(1, Ordering::SeqCst);
                item
            }
        })
        .await;
        assert_eq!(results, (0..12).collect::<Vec<_>>());
        assert_eq!(peak.load(Ordering::SeqCst), 4);
    }
}
