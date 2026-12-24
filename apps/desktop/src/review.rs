//! The Microsoft Store rating request. Only the Store package asks, after the daemon moved a
//! task to Done, at most once per version. The state is two lines in the app cache folder.

use std::path::Path;

/// Store review page of AIVory Code.
pub const LINK: &str = "ms-windows-store://review/?ProductId=9NG19Z8T9XR6";

/// The label of the button of the request.
pub const RATE: &str = "Rate in Microsoft Store";

const TEXT: &str =
    "Task done. A rating in the Microsoft Store helps other people find AIVory Code.";

/// Seconds between the first start and the first request.
const MIN_AGE: i64 = 24 * 60 * 60;

/// The request as a notice.
pub fn draft() -> crate::notice::Draft {
    crate::notice::Draft {
        kind: crate::notice::Kind::Review,
        text: TEXT.to_string(),
        help: Some(crate::notice::Help {
            label: RATE,
            url: LINK,
        }),
    }
}

/// True for a call that finished a task: `tasks/update` with the column Done.
pub fn is_success(method: &str, params: &serde_json::Value) -> bool {
    method == "tasks/update" && params.get("column").and_then(|c| c.as_str()) == Some("done")
}

/// The success-moment rule. `calm` is false in a demo, while a decision waits and while a
/// failure or another request shows.
pub fn should_ask(
    store_build: bool,
    calm: bool,
    now: i64,
    first_seen: Option<i64>,
    asked: Option<&str>,
    version: &str,
) -> bool {
    store_build
        && calm
        && first_seen.is_some_and(|first| now - first >= MIN_AGE)
        && asked != Some(version)
}

/// True when this binary runs from the Microsoft Store package.
pub fn store_build() -> bool {
    cfg!(windows)
        && std::env::current_exe().is_ok_and(|exe| {
            exe.components()
                .any(|c| c.as_os_str().eq_ignore_ascii_case("WindowsApps"))
        })
}

/// `(first_seen, asked_version)` of the state file.
fn load(path: &Path) -> (Option<i64>, Option<String>) {
    let text = std::fs::read_to_string(path).unwrap_or_default();
    let mut lines = text.lines();
    let first = lines.next().and_then(|l| l.parse().ok());
    let asked = lines.next().filter(|l| !l.is_empty()).map(str::to_string);
    (first, asked)
}

fn save(path: &Path, first: i64, asked: &str) -> bool {
    path.parent()
        .is_none_or(|dir| std::fs::create_dir_all(dir).is_ok())
        && std::fs::write(path, format!("{first}\n{asked}\n")).is_ok()
}

/// Record the first start. Later calls keep the first time.
pub fn remember_first_seen(path: &Path, now: i64) {
    if load(path).0.is_none() {
        // A write failure only delays the request to a later start.
        save(path, now, "");
    }
}

/// True when the request shows now. The version is recorded first, so it asks once.
pub fn take(path: &Path, store_build: bool, calm: bool, now: i64, version: &str) -> bool {
    let (first, asked) = load(path);
    if !should_ask(store_build, calm, now, first, asked.as_deref(), version) {
        return false;
    }
    first.is_some_and(|first| save(path, first, version))
}

/// The state file.
pub fn path() -> std::path::PathBuf {
    crate::compose::cache_base().join("review.txt")
}

#[cfg(test)]
mod tests {
    use super::*;

    const DAY: i64 = MIN_AGE;

    #[test]
    fn first_time_asks_second_time_does_not_until_a_new_version() {
        let dir = std::env::temp_dir().join(format!("aivory-review-{}", std::process::id()));
        let p = dir.join("review.txt");
        remember_first_seen(&p, 100);
        remember_first_seen(&p, 100 + DAY);
        assert!(take(&p, true, true, 100 + DAY, "1.0.0"));
        assert!(!take(&p, true, true, 100 + 9 * DAY, "1.0.0"));
        assert!(take(&p, true, true, 100 + 9 * DAY, "1.1.0"));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn too_early_not_calm_or_not_the_store_build_does_not_ask() {
        let ask = |store, calm, now, first| should_ask(store, calm, now, first, None, "1.0.0");
        assert!(ask(true, true, DAY, Some(0)));
        assert!(!ask(true, true, DAY - 1, Some(0)));
        assert!(!ask(true, false, DAY, Some(0)));
        assert!(!ask(false, true, DAY, Some(0)));
        assert!(!ask(true, true, DAY, None));
    }

    #[test]
    fn only_a_task_moved_to_done_is_a_success() {
        use aivory_protocol::TaskColumn;
        let done = serde_json::json!({ "column": TaskColumn::Done });
        assert!(is_success("tasks/update", &done));
        assert!(!is_success("tasks/create", &done));
        assert!(!is_success(
            "tasks/update",
            &serde_json::json!({ "column": "review" })
        ));
    }
}
