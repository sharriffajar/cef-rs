//! OS-aware CEF runtime environment helpers and the shared CEF directory resolution order.

use std::path::{Path, PathBuf};

#[cfg(unix)]
pub use super::unix::cef_platform::*;
#[cfg(windows)]
pub use super::windows::cef_platform::*;

/// Returns the ordered auto-detection candidates used when neither `--cef-dir` nor `CEF_PATH`
/// is explicitly provided:
///
/// 1. `<exe_dir>/cef-runtime` (bundled runtime next to the executable)
/// 2. `./cef-runtime` (bundled runtime in the current working directory, e.g. Windows zip)
/// 3. `<exe_dir>` itself (CEF libraries placed next to `cef-rs-worker`)
/// 4. `./.cef/<platform>` (existing source/download default)
/// 5. `<exe_dir>/.cef/<platform>` (platform default relative to the executable)
pub fn cef_dir_candidates(exe_dir: &Path, cwd: &Path, default_subdir: &str) -> Vec<PathBuf> {
    let mut candidates = Vec::new();
    let mut push_unique = |candidate: PathBuf| {
        if !candidate.as_os_str().is_empty() && !candidates.contains(&candidate) {
            candidates.push(candidate);
        }
    };
    push_unique(exe_dir.join("cef-runtime"));
    push_unique(cwd.join("cef-runtime"));
    push_unique(exe_dir.to_path_buf());
    let platform_default = PathBuf::from(".cef").join(default_subdir);
    push_unique(cwd.join(&platform_default));
    push_unique(exe_dir.join(&platform_default));
    candidates
}

/// Pure CEF directory resolver used by both `doctor --json` and render orchestration.
///
/// Explicit `--cef-dir` and non-empty `CEF_PATH` always win without validation so callers can
/// surface a precise "CEF runtime missing inside <path>" error. Without either override, the first
/// auto-detection candidate that actually contains a CEF runtime library is returned.
pub fn resolve_cef_dir_in(
    explicit: Option<&Path>,
    env_cef_path: Option<&Path>,
    exe_dir: &Path,
    cwd: &Path,
    default_subdir: &str,
    has_cef_library: impl Fn(&Path) -> bool,
) -> Option<PathBuf> {
    if let Some(dir) = explicit {
        return Some(dir.to_path_buf());
    }
    if let Some(path) = env_cef_path.filter(|p| !p.as_os_str().is_empty()) {
        return Some(path.to_path_buf());
    }
    cef_dir_candidates(exe_dir, cwd, default_subdir)
        .into_iter()
        .find(|candidate| has_cef_library(candidate))
}

/// Shared process-level CEF directory resolver for `doctor --json` and `render`/`render-frame`.
pub fn resolve_cef_dir(explicit: Option<&Path>) -> Option<PathBuf> {
    let exe_dir = std::env::current_exe()
        .ok()
        .and_then(|path| path.parent().map(Path::to_path_buf))
        .unwrap_or_else(|| PathBuf::from("."));
    let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    let env_cef_path = std::env::var_os("CEF_PATH")
        .map(PathBuf::from)
        .filter(|path| !path.as_os_str().is_empty());
    resolve_cef_dir_in(
        explicit,
        env_cef_path.as_deref(),
        &exe_dir,
        &cwd,
        default_cef_subdir(),
        cef_library_present,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cef_dir_candidates_follow_bundled_then_exe_then_platform_default_order() {
        let root = tempfile::tempdir().unwrap();
        let exe_dir = root.path().join("app");
        let cwd = root.path().join("work");
        std::fs::create_dir_all(&exe_dir).unwrap();
        std::fs::create_dir_all(&cwd).unwrap();

        let candidates = cef_dir_candidates(&exe_dir, &cwd, "linux64");
        assert_eq!(
            candidates,
            vec![
                exe_dir.join("cef-runtime"),
                cwd.join("cef-runtime"),
                exe_dir.clone(),
                cwd.join(".cef/linux64"),
                exe_dir.join(".cef/linux64"),
            ]
        );
    }

    #[test]
    fn resolve_cef_dir_prefers_exe_cef_runtime_over_cwd_and_other_candidates() {
        let root = tempfile::tempdir().unwrap();
        let exe_dir = root.path().join("app");
        let cwd = root.path().join("work");
        for dir in [
            exe_dir.join("cef-runtime"),
            cwd.join("cef-runtime"),
            exe_dir.clone(),
            cwd.join(".cef/linux64"),
            exe_dir.join(".cef/linux64"),
        ] {
            std::fs::create_dir_all(&dir).unwrap();
            std::fs::write(dir.join("marker"), b"x").unwrap();
        }
        let has_cef = |dir: &Path| dir.join("marker").is_file();
        let resolved = resolve_cef_dir_in(None, None, &exe_dir, &cwd, "linux64", has_cef).unwrap();
        assert_eq!(resolved, exe_dir.join("cef-runtime"));
    }

    #[test]
    fn resolve_cef_dir_skips_bundled_dirs_without_library_and_checks_exe_then_cef_default() {
        let root = tempfile::tempdir().unwrap();
        let exe_dir = root.path().join("app");
        let cwd = root.path().join("work");
        std::fs::create_dir_all(exe_dir.join("cef-runtime")).unwrap(); // empty, not valid CEF
        std::fs::create_dir_all(cwd.join("cef-runtime")).unwrap();
        std::fs::write(cwd.join("cef-runtime/marker"), b"x").unwrap();
        let has_cef = |dir: &Path| dir.join("marker").is_file();
        let resolved = resolve_cef_dir_in(None, None, &exe_dir, &cwd, "linux64", has_cef).unwrap();
        assert_eq!(resolved, cwd.join("cef-runtime"));

        // Without cef-runtime, `<exe_dir>` itself (libraries next to worker) wins over `.cef/*`.
        std::fs::remove_file(cwd.join("cef-runtime/marker")).unwrap();
        std::fs::write(exe_dir.join("marker"), b"x").unwrap();
        std::fs::create_dir_all(cwd.join(".cef/linux64")).unwrap();
        std::fs::write(cwd.join(".cef/linux64/marker"), b"x").unwrap();
        let resolved = resolve_cef_dir_in(None, None, &exe_dir, &cwd, "linux64", has_cef).unwrap();
        assert_eq!(resolved, exe_dir);

        // Without a library next to the executable, existing `./.cef/<platform>` is used.
        std::fs::remove_file(exe_dir.join("marker")).unwrap();
        let resolved = resolve_cef_dir_in(None, None, &exe_dir, &cwd, "linux64", has_cef).unwrap();
        assert_eq!(resolved, cwd.join(".cef/linux64"));

        // Finally `<exe_dir>/.cef/<platform>` is also searched.
        std::fs::remove_file(cwd.join(".cef/linux64/marker")).unwrap();
        std::fs::create_dir_all(exe_dir.join(".cef/linux64")).unwrap();
        std::fs::write(exe_dir.join(".cef/linux64/marker"), b"x").unwrap();
        let resolved = resolve_cef_dir_in(None, None, &exe_dir, &cwd, "linux64", has_cef).unwrap();
        assert_eq!(resolved, exe_dir.join(".cef/linux64"));
    }

    #[test]
    fn resolve_cef_dir_returns_none_when_no_candidate_contains_cef() {
        let root = tempfile::tempdir().unwrap();
        let exe_dir = root.path().join("app");
        let cwd = root.path().join("work");
        std::fs::create_dir_all(exe_dir.join("cef-runtime")).unwrap();
        std::fs::create_dir_all(cwd.join("cef-runtime")).unwrap();
        let resolved = resolve_cef_dir_in(None, None, &exe_dir, &cwd, "windows64", |_| false);
        assert_eq!(resolved, None);
    }

    #[test]
    fn resolve_cef_dir_explicit_and_env_overrides_win_without_validation() {
        let root = tempfile::tempdir().unwrap();
        let exe_dir = root.path().join("app");
        let cwd = root.path().join("work");
        let explicit = root.path().join("custom-explicit");
        let env_path = root.path().join("custom-env");
        assert_eq!(
            resolve_cef_dir_in(
                Some(&explicit),
                Some(&env_path),
                &exe_dir,
                &cwd,
                "linux64",
                |_| { false }
            ),
            Some(explicit)
        );
        assert_eq!(
            resolve_cef_dir_in(None, Some(&env_path), &exe_dir, &cwd, "linux64", |_| false),
            Some(env_path)
        );
        assert_eq!(
            resolve_cef_dir_in(None, Some(Path::new("")), &exe_dir, &cwd, "linux64", |_| {
                false
            }),
            None
        );
    }
}
