//! Cache only filter names, not repository/project routing or general config.
use std::path::Path;
use std::time::Duration;

/// `None` means the caller must enumerate the effective config with includes.
/// Git still performs that enumeration for linked worktrees, gitfiles, bare
/// repos, ancestor discovery, and *any* include/extension, even inactive ones.
#[cfg(not(unix))]
pub(crate) fn discover(_: &Path, _: Duration) -> Result<Option<Vec<String>>, String> {
    Ok(None)
}

#[cfg(unix)]
mod unix {
    use super::*;
    use std::collections::VecDeque;
    use std::ffi::OsString;
    use std::fs::{self, Metadata};
    use std::io::Read as _;
    use std::os::unix::{
        ffi::OsStrExt as _,
        fs::{MetadataExt as _, OpenOptionsExt as _},
    };
    use std::path::PathBuf;
    use std::sync::Mutex;
    use std::time::Instant;

    const CONFIG_CAP: usize = 128 * 1024;
    const ENTRY_CAP: usize = 16;

    // Internal commands explicitly suppress system/global config and strip
    // inherited GIT_* overrides. The only cacheable source is a regular local
    // config file at a verified ordinary checkout root. Check directory/file
    // identity as well as contents; timestamps alone cannot validate a hit.
    #[derive(PartialEq, Eq)]
    struct Stamp(u64, u64, u32, u32, i64, i64);

    impl From<Metadata> for Stamp {
        fn from(meta: Metadata) -> Self {
            Self(
                meta.dev(),
                meta.ino(),
                meta.mode(),
                meta.uid(),
                meta.ctime(),
                meta.ctime_nsec(),
            )
        }
    }

    #[derive(PartialEq, Eq)]
    struct Snapshot {
        cwd: PathBuf,
        path_env: OsString,
        executable: (PathBuf, Stamp),
        directories: [Stamp; 4],
        head: Stamp,
        config: Stamp,
        digest: String,
    }

    fn regular(path: &Path, cap: u64) -> Option<Stamp> {
        let metadata = fs::symlink_metadata(path).ok()?;
        (metadata.is_file() && metadata.len() <= cap).then(|| metadata.into())
    }

    fn accessible(path: &Path, mode: libc::c_int) -> Option<()> {
        let path = std::ffi::CString::new(path.as_os_str().as_bytes()).ok()?;
        (unsafe { libc::access(path.as_ptr(), mode) } == 0).then_some(())
    }

    fn git_executable(path_env: &std::ffi::OsStr) -> Option<(PathBuf, Stamp)> {
        for directory in std::env::split_paths(path_env) {
            // Relative/empty PATH entries are cwd-sensitive across platforms.
            if !directory.is_absolute() {
                return None;
            }
            let path = directory.join("git");
            match fs::metadata(&path) {
                Ok(meta) if meta.is_file() && accessible(&path, libc::X_OK).is_some() => {
                    return Some((path, meta.into()));
                }
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                _ => return None,
            }
        }
        None
    }

    fn directory(path: &Path) -> Option<Stamp> {
        let metadata = fs::symlink_metadata(path).ok()?;
        if !metadata.is_dir() {
            return None;
        }
        // Git's discovery checks that the object and ref directories are
        // searchable. Do not reuse a result for inaccessible layouts.
        accessible(path, libc::X_OK)?;
        Some(metadata.into())
    }

    fn snapshot(cwd: &Path) -> Option<Snapshot> {
        let path_env = std::env::var_os("PATH")?;
        let executable = git_executable(&path_env)?;
        if !cwd.is_absolute() || cwd.canonicalize().ok()? != cwd {
            return None;
        }
        let git = cwd.join(".git");
        let directories = [
            directory(cwd)?,
            directory(&git)?,
            directory(&git.join("objects"))?,
            directory(&git.join("refs"))?,
        ];
        if !fs::symlink_metadata(git.join("commondir"))
            .is_err_and(|e| e.kind() == std::io::ErrorKind::NotFound)
        {
            return None;
        }
        let head_path = git.join("HEAD");
        let head = regular(&head_path, 4096)?;
        accessible(&head_path, libc::R_OK)?;
        let config_path = git.join("config");
        let config = regular(&config_path, CONFIG_CAP as u64)?;
        // Do not block on a FIFO swapped into place after the metadata check.
        let file = fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(&config_path)
            .ok()?;
        if Stamp::from(file.metadata().ok()?) != config {
            return None;
        }
        let mut bytes = Vec::new();
        (&file)
            .take(CONFIG_CAP as u64 + 1)
            .read_to_end(&mut bytes)
            .ok()?;
        if bytes.len() > CONFIG_CAP || config != regular(&config_path, CONFIG_CAP as u64)? {
            return None;
        }
        Some(Snapshot {
            cwd: cwd.to_owned(),
            path_env,
            executable,
            directories,
            head,
            config,
            digest: crate::sha256_hex_bytes(&bytes),
        })
    }

    fn config_keys(output: &crate::InternalCommandOutput) -> Option<(Vec<u8>, bool)> {
        if !output.success() {
            return None;
        }
        let mut fields = output.stdout.strip_suffix(b"\0")?.split(|b| *b == 0);
        let mut keys = Vec::with_capacity(output.stdout.len());
        let mut seen_local = false;
        let mut cacheable = output.stderr.is_empty();
        while let Some(scope) = fields.next() {
            let origin = fields.next()?;
            let key = fields.next()?;
            match (scope, origin) {
                (b"local", b"file:.git/config") => seen_local = true,
                (b"command", b"command line:") => {}
                _ => cacheable = false,
            }
            let lower = std::str::from_utf8(key).ok()?.to_ascii_lowercase();
            // Let Git handle includes, HEAD/ref state, gitdir patterns,
            // remote URLs, and worktree config, even for inactive includes.
            if lower.starts_with("include.")
                || lower.starts_with("includeif.")
                || lower.starts_with("extensions.")
            {
                cacheable = false;
            }
            keys.extend_from_slice(key);
            keys.push(0);
        }
        Some((keys, seen_local && cacheable))
    }

    static CACHE: Mutex<VecDeque<(Snapshot, Vec<String>)>> = Mutex::new(VecDeque::new());

    pub(super) fn discover(cwd: &Path, timeout: Duration) -> Result<Option<Vec<String>>, String> {
        let started = Instant::now();
        let Some(before) = snapshot(cwd) else {
            return Ok(None);
        };
        if let Ok(mut cache) = CACHE.lock()
            && let Some(i) = cache.iter().position(|(key, _)| key.cwd == cwd)
            && let Some((key, drivers)) = cache.remove(i)
            && key == before
        {
            let result = drivers.clone();
            cache.push_back((key, drivers));
            return Ok(Some(result));
        }

        let args = [
            "config",
            "--includes",
            "--show-scope",
            "--show-origin",
            "--null",
            "--name-only",
            "--list",
        ];
        let remaining = timeout.saturating_sub(started.elapsed());
        if remaining.is_zero() {
            return Err("git config enumeration timed out".to_string());
        }
        let Ok(output) = crate::run_internal_command_limited(
            crate::internal_git_command(cwd, &args, &[]),
            "git config origins",
            remaining,
        ) else {
            return Ok(None);
        };
        let Some((keys, cacheable)) = config_keys(&output) else {
            return Ok(None);
        };
        let drivers = crate::git_filter_drivers_from_output(&crate::InternalCommandOutput {
            stdout: keys,
            stderr: Vec::new(),
            code: 0,
        })?;
        if !cacheable {
            return Ok(Some(drivers));
        }
        // A successful `git config` alone does not prove discovery selected
        // this checkout (e.g. a damaged .git directory inside another repo).
        let remaining = timeout.saturating_sub(started.elapsed());
        if remaining.is_zero() {
            return Err("git config enumeration timed out".to_string());
        }
        let Ok(gitdir) = crate::run_internal_command_limited(
            crate::internal_git_command(cwd, &["rev-parse", "--absolute-git-dir"], &[]),
            "git config checkout",
            remaining,
        ) else {
            return Ok(Some(drivers));
        };
        let expected = cwd.join(".git");
        if !gitdir.success()
            || gitdir.stdout.strip_suffix(b"\n") != Some(expected.as_os_str().as_bytes())
        {
            return Ok(Some(drivers));
        }
        if snapshot(cwd).as_ref() != Some(&before) {
            // The layout/config changed during discovery. Enumerate again.
            return Ok(None);
        }
        if let Ok(mut cache) = CACHE.lock() {
            cache.retain(|(key, _)| key.cwd != cwd);
            if cache.len() == ENTRY_CAP {
                cache.pop_front();
            }
            cache.push_back((before, drivers.clone()));
        }
        Ok(Some(drivers))
    }

    #[cfg(test)]
    mod tests {
        use super::*;
        use crate::main_tests::{git_ok, temp_test_dir};

        #[test]
        fn filter_cache_reuses_plain_config_and_invalidates_before_status_and_includes() {
            let _env = crate::test_env_lock();
            let root = temp_test_dir("filter-cache-invalidation")
                .canonicalize()
                .unwrap();
            let verify = |args: &[&str]| git_ok(&root, args);
            let discover = || {
                crate::internal_git_filter_drivers_with_timeout(&root, Duration::from_secs(5))
                    .unwrap()
            };
            let cached = || CACHE.lock().unwrap().iter().any(|(key, _)| key.cwd == root);
            verify(&["init", "-q"]);
            fs::write(root.join("data.txt"), "base\n").unwrap();
            verify(&["add", "data.txt"]);
            assert!(discover().is_empty());
            assert!(cached(), "plain repo must populate the cache");
            assert!(discover().is_empty());

            fs::write(root.join(".gitattributes"), "data.txt filter=watch\n").unwrap();
            fs::write(root.join("data.txt"), "modified\n").unwrap();
            // Harmless sentinel: prove status refresh still suppresses clean.
            verify(&["config", "filter.watch.clean", "touch filter-ran; cat"]);
            verify(&["config", "filter.watch.required", "true"]);
            let status =
                crate::run_internal_git_command(&root, &["status", "--porcelain"]).unwrap();
            assert!(status.success());
            assert!(!root.join("filter-ran").exists());
            assert_eq!(discover(), ["watch"]);
            assert!(cached());

            verify(&["config", "--remove-section", "filter.watch"]);
            verify(&["config", "include.path", "extra.cfg"]);
            assert!(discover().is_empty());
            assert!(!cached(), "even a missing include prevents a hit");
            let included = root.join(".git/extra.cfg");
            fs::write(&included, "[filter \"first\"]\nclean = cat\n").unwrap();
            assert_eq!(discover(), ["first"]);
            fs::write(&included, "[filter \"other\"]\nclean = cat\n").unwrap();
            assert_eq!(discover(), ["other"]);
            assert!(!cached());
            fs::remove_dir_all(root).unwrap();
        }

        #[test]
        fn filter_cache_resolves_conditional_includes_and_worktree_config_via_git() {
            let _env = crate::test_env_lock();
            let root = temp_test_dir("filter-cache-conditional")
                .canonicalize()
                .unwrap();
            let verify = |args: &[&str]| git_ok(&root, args);
            let discover = |cwd: &Path| {
                crate::internal_git_filter_drivers_with_timeout(cwd, Duration::from_secs(5))
                    .unwrap()
            };
            verify(&["init", "-q"]);
            verify(&["symbolic-ref", "HEAD", "refs/heads/initial"]);
            verify(&[
                "config",
                "includeIf.onbranch:enabled.path",
                "conditional.cfg",
            ]);
            fs::write(
                root.join(".git/conditional.cfg"),
                "[filter \"branch\"]\nprocess = cat\n",
            )
            .unwrap();
            assert!(discover(&root).is_empty());
            verify(&["symbolic-ref", "HEAD", "refs/heads/enabled"]);
            assert_eq!(discover(&root), ["branch"]);
            verify(&["config", "extensions.worktreeConfig", "true"]);
            verify(&["config", "--worktree", "filter.extra.required", "true"]);
            assert_eq!(discover(&root), ["branch", "extra"]);
            assert!(!CACHE.lock().unwrap().iter().any(|(key, _)| key.cwd == root));
            fs::remove_dir_all(root).unwrap();
        }
    }
}

#[cfg(unix)]
pub(crate) fn discover(cwd: &Path, timeout: Duration) -> Result<Option<Vec<String>>, String> {
    unix::discover(cwd, timeout)
}
