use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::io::{self, BufRead as _, Read as _, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};
use std::sync::{Mutex, OnceLock};

use crate::{
    DEFAULT_SYSTEM, LATEST_LOG_ARCHIVE_MAX, LATEST_LOG_CAP, LATEST_SESSION_NAME, LOG_DETAIL_CAP,
    PACK_RUNTIME_FORMAT_VERSION, PROVIDER_REASONING_ROUTE_FORMAT_VERSION, ReasoningMode,
    SEAT_FORMAT_VERSION, SEAT_TRANSITIONAL_FORMAT_VERSION, SESSION_FORMAT_VERSION,
    SESSION_STATE_LOCK_NAME, SessionHeader, ThinkingEffort, byte_prefix_at_char_boundary,
    byte_suffix_at_char_boundary, cap_bytes_with_hint,
};

pub(crate) fn user_home_dir() -> PathBuf {
    #[cfg(windows)]
    let home = std::env::var("USERPROFILE")
        .or_else(|_| std::env::var("HOME"))
        .unwrap_or_else(|_| ".".to_string());
    #[cfg(not(windows))]
    let home = std::env::var("HOME")
        .or_else(|_| std::env::var("USERPROFILE"))
        .unwrap_or_else(|_| ".".to_string());
    PathBuf::from(home)
}

pub(crate) fn expand_user_path(path: &str) -> PathBuf {
    if path == "~" {
        return user_home_dir();
    }
    if let Some(rest) = path.strip_prefix("~/").or_else(|| path.strip_prefix("~\\")) {
        return user_home_dir().join(rest);
    }
    PathBuf::from(path)
}

pub(crate) fn dext_state_dir() -> PathBuf {
    if let Ok(p) = std::env::var("DEXT_HOME") {
        return PathBuf::from(p);
    }
    // Unit tests that skip DEXT_HOME must never touch the real user state
    // directory: live test agents would otherwise leak project/session
    // residue into ~/.dext/projects. Give the test process one throwaway
    // home under the OS temp root instead.
    #[cfg(test)]
    {
        test_process_state_dir()
    }
    #[cfg(not(test))]
    {
        user_home_dir().join(".dext")
    }
}

#[cfg(test)]
fn test_process_state_dir() -> PathBuf {
    static DIR: std::sync::OnceLock<PathBuf> = std::sync::OnceLock::new();
    DIR.get_or_init(|| {
        // Match temp_test_dir: a fixed OS temp root, not TMPDIR, so parallel
        // tests that override and then clean their own TMPDIR cannot relocate
        // or delete the shared test state home mid-run.
        #[cfg(unix)]
        let temp_root = PathBuf::from("/tmp");
        #[cfg(not(unix))]
        let temp_root = std::env::temp_dir();
        let dir = temp_root.join(format!("dext-test-home-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("create test state home");
        std::fs::canonicalize(&dir).expect("canonical test state home")
    })
    .clone()
}

#[test]
fn shared_test_state_home_is_canonical() {
    let dir = test_process_state_dir();
    assert_eq!(dir, std::fs::canonicalize(&dir).unwrap());
}

fn canonicalize_with_missing_ancestors(path: &Path) -> std::result::Result<PathBuf, String> {
    let mut missing = Vec::new();
    let mut current = path;
    loop {
        match std::fs::symlink_metadata(current) {
            Ok(_) => {
                let mut resolved = std::fs::canonicalize(current).map_err(|error| {
                    format!(
                        "cannot resolve existing path component {}: {error}",
                        current.display()
                    )
                })?;
                for segment in missing.iter().rev() {
                    resolved.push(segment);
                }
                return Ok(resolved);
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                let name = current.file_name().ok_or_else(|| {
                    format!("path has no resolvable filename: {}", current.display())
                })?;
                missing.push(name.to_os_string());
                current = current
                    .parent()
                    .ok_or_else(|| format!("path has no parent: {}", current.display()))?;
            }
            Err(error) => {
                return Err(format!(
                    "cannot inspect path component {}: {error}",
                    current.display()
                ));
            }
        }
    }
}

fn dext_global_pack_path_allowed(
    path: &Path,
    minimum_components: usize,
    require_pack_marker: bool,
) -> bool {
    let dext_home = dext_state_dir();
    let shelves = canonicalize_with_missing_ancestors(&dext_home.join("shelves"))
        .unwrap_or_else(|_| canonicalize_or_clone(&dext_home.join("shelves")));
    let Ok(relative) = path.strip_prefix(&shelves) else {
        return false;
    };
    let components = relative.components().collect::<Vec<_>>();
    let shape_matches = components.len() >= minimum_components
        && matches!(components.first(), Some(std::path::Component::Normal(_)))
        && matches!(
            components.get(1),
            Some(std::path::Component::Normal(component)) if *component == "packs"
        );
    if !shape_matches || !require_pack_marker {
        return shape_matches;
    }
    let (Some(std::path::Component::Normal(shelf)), Some(std::path::Component::Normal(pack))) =
        (components.first(), components.get(2))
    else {
        return false;
    };
    std::fs::symlink_metadata(shelves.join(shelf).join("packs").join(pack).join("PACK.md"))
        .is_ok_and(|metadata| metadata.is_file())
}

pub(crate) fn canonicalize_read_tool_path(
    root: &Path,
    user_path: &str,
) -> std::result::Result<PathBuf, String> {
    let root = canonicalize_or_clone(root);
    let expanded = expand_user_path(user_path);
    let candidate = if expanded.is_absolute() {
        expanded
    } else {
        root.join(expanded)
    };
    canonicalize_with_missing_ancestors(&candidate)
}

pub(crate) fn canonicalize_pack_scaffold_path(
    root: &Path,
    user_path: &str,
) -> std::result::Result<PathBuf, String> {
    canonicalize_write_path(root, user_path, 3, false)
}

pub(crate) fn canonicalize_mutation_path(
    root: &Path,
    user_path: &str,
) -> std::result::Result<PathBuf, String> {
    canonicalize_write_path(root, user_path, 4, true)
}

pub(crate) fn canonicalize_mutation_parent_path(
    root: &Path,
    user_path: &str,
) -> std::result::Result<PathBuf, String> {
    canonicalize_write_path(root, user_path, 3, true)
}

fn canonicalize_write_path(
    root: &Path,
    user_path: &str,
    minimum_pack_components: usize,
    require_pack_marker: bool,
) -> std::result::Result<PathBuf, String> {
    let root = canonicalize_or_clone(root);
    let write_scope = project_scope_root(&root);
    let expanded = expand_user_path(user_path);
    let candidate = if expanded.is_absolute() {
        expanded
    } else {
        root.join(expanded)
    };
    let canonical = canonicalize_with_missing_ancestors(&candidate)?;
    if canonical.starts_with(&write_scope)
        || dext_global_pack_path_allowed(&canonical, minimum_pack_components, require_pack_marker)
    {
        Ok(canonical)
    } else {
        Err(format!(
            "path outside sandbox or Dext global pack roots (active write scope {}): {}. Use `/sandbox PATH` to change the active scope in-session",
            write_scope.display(),
            canonical.display()
        ))
    }
}

pub(crate) fn open_regular_file(path: &Path) -> io::Result<(std::fs::File, std::fs::Metadata)> {
    if !regular_session_metadata(&std::fs::symlink_metadata(path)?) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "not a regular file",
        ));
    }
    open_checked_regular_file(path)
}

fn open_checked_regular_file(path: &Path) -> io::Result<(std::fs::File, std::fs::Metadata)> {
    let mut options = std::fs::OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt as _;
        use windows_sys::Win32::Storage::FileSystem::FILE_FLAG_OPEN_REPARSE_POINT;
        options.custom_flags(FILE_FLAG_OPEN_REPARSE_POINT);
    }
    let file = options.open(path)?;
    let metadata = file.metadata()?;
    if !regular_session_metadata(&metadata) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "not a regular file",
        ));
    }
    Ok((file, metadata))
}

fn read_file_bytes_with_limit(
    path: &Path,
    max_bytes: usize,
    interrupt: Option<&AtomicBool>,
    label: &str,
) -> std::result::Result<(Vec<u8>, std::fs::Metadata), String> {
    let metadata = std::fs::symlink_metadata(path).map_err(|error| format!("{error}"))?;
    if !regular_session_metadata(&metadata) {
        return Err(format!(
            "{} is not a regular file; expected a regular non-symlink file",
            path.display()
        ));
    }
    if metadata.len() > max_bytes as u64 {
        return Err(format!(
            "{} exceeds the {label} {max_bytes} byte limit (input limit)",
            path.display()
        ));
    }
    let (mut file, opened) = open_checked_regular_file(path).map_err(|error| error.to_string())?;
    if opened.len() > max_bytes as u64 {
        return Err(format!(
            "{} changed or exceeds the {label} {max_bytes} byte limit (input limit)",
            path.display()
        ));
    }
    let mut bytes = Vec::with_capacity(metadata.len() as usize);
    let mut chunk = [0u8; 16 * 1024];
    loop {
        if interrupt.is_some_and(|interrupt| interrupt.load(Ordering::Relaxed)) {
            return Err(format!("{label} interrupted by user"));
        }
        let read = file.read(&mut chunk).map_err(|error| format!("{error}"))?;
        if read == 0 {
            break;
        }
        if bytes.len().saturating_add(read) > max_bytes {
            return Err(format!(
                "{} grew beyond the {label} {max_bytes} byte limit (input limit)",
                path.display()
            ));
        }
        bytes.extend_from_slice(&chunk[..read]);
    }
    Ok((bytes, opened))
}

pub(crate) fn read_regular_file_bytes_with_limit(
    path: &Path,
    max_bytes: usize,
    interrupt: Option<&AtomicBool>,
    label: &str,
) -> std::result::Result<(Vec<u8>, std::fs::Metadata), String> {
    read_file_bytes_with_limit(path, max_bytes, interrupt, label)
}

pub(crate) fn named_sessions_dir_for_root(root: &Path) -> PathBuf {
    if let Ok(p) = std::env::var("DEXT_SESSIONS_DIR") {
        return PathBuf::from(p);
    }
    project_state_dir(root).join("sessions")
}

pub(crate) fn session_state_dir(root: &Path, session_id: &str) -> PathBuf {
    latest_sessions_dir(root).join(session_id)
}

pub(crate) fn canonicalize_or_clone(path: &Path) -> PathBuf {
    std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf())
}

fn git_toplevel(root: &Path) -> Option<PathBuf> {
    let out = crate::run_internal_git_command(root, &["rev-parse", "--show-toplevel"]).ok()?;
    if !out.success() {
        return None;
    }
    let top = String::from_utf8_lossy(&out.stdout).trim().to_string();
    if top.is_empty() {
        return None;
    }
    std::fs::canonicalize(top).ok()
}

pub(crate) fn project_scope_root(root: &Path) -> PathBuf {
    git_toplevel(root).unwrap_or_else(|| canonicalize_or_clone(root))
}

fn slugify_project_component(s: &str) -> String {
    let mut out = String::new();
    let mut last_was_sep = false;
    for ch in s.chars() {
        if ch.is_ascii_alphanumeric() {
            out.push(ch.to_ascii_lowercase());
            last_was_sep = false;
        } else if !last_was_sep && !out.is_empty() {
            out.push('-');
            last_was_sep = true;
        }
    }
    while out.ends_with('-') {
        out.pop();
    }
    if out.is_empty() {
        "project".to_string()
    } else {
        out
    }
}

fn stable_hash64(s: &str) -> u64 {
    let mut hash = 0xcbf29ce484222325u64;
    for b in s.as_bytes() {
        hash ^= u64::from(*b);
        hash = hash.wrapping_mul(0x100000001b3);
    }
    hash
}

fn stable_hash64_hex(s: &str) -> String {
    format!("{:016x}", stable_hash64(s))
}

pub(crate) fn project_key(root: &Path) -> String {
    let scoped_root = project_scope_root(root);
    let basis = if cfg!(windows) {
        scoped_root.to_string_lossy().to_lowercase()
    } else {
        scoped_root.to_string_lossy().to_string()
    };
    let label = scoped_root
        .file_name()
        .and_then(|s| s.to_str())
        .map(slugify_project_component)
        .unwrap_or_else(|| "project".to_string());
    format!("{label}-{}", stable_hash64_hex(&basis))
}

pub(crate) fn project_state_dir(root: &Path) -> PathBuf {
    dext_state_dir().join("projects").join(project_key(root))
}

pub(crate) fn latest_sessions_dir(root: &Path) -> PathBuf {
    if let Ok(p) = std::env::var("DEXT_SESSIONS_DIR") {
        return PathBuf::from(p);
    }
    project_state_dir(root).join("sessions")
}

#[cfg(test)]
pub(crate) fn logs_dir(root: &Path) -> PathBuf {
    if let Ok(p) = std::env::var("DEXT_LOGS_DIR") {
        return PathBuf::from(p);
    }
    project_state_dir(root).join("logs")
}

#[cfg(test)]
pub(crate) fn latest_log_path(root: &Path) -> PathBuf {
    logs_dir(root).join("latest.log")
}

pub(crate) fn project_latest_session_path(root: &Path) -> PathBuf {
    latest_sessions_dir(root).join(format!("{LATEST_SESSION_NAME}.jsonl"))
}

pub(crate) fn latest_session_path(root: &Path) -> PathBuf {
    let dir = latest_sessions_dir(root);
    let leaf = format!("{LATEST_SESSION_NAME}.jsonl");
    let legacy = dir.join(&leaf);
    let mut newest = session_file_modified(&legacy)
        .flatten()
        .map(|time| (time, legacy.clone()));
    if let Ok(entries) = std::fs::read_dir(&dir) {
        for entry in entries.flatten() {
            if !entry.file_type().is_ok_and(|kind| kind.is_dir()) {
                continue;
            }
            let path = entry.path().join(&leaf);
            consider_latest_session(&mut newest, &path, session_file_modified(&path).flatten());
        }
    }

    newest.map(|(_, path)| path).unwrap_or(legacy)
}

/// Outer `None` means the path is not a discoverable file; inner `None` means no timestamp.
pub(crate) fn session_file_modified(path: &Path) -> Option<Option<std::time::SystemTime>> {
    let meta = std::fs::symlink_metadata(path).ok()?;
    regular_session_metadata(&meta).then(|| meta.modified().ok())
}

pub(crate) fn consider_latest_session(
    newest: &mut Option<(std::time::SystemTime, PathBuf)>,
    path: &Path,
    modified: Option<std::time::SystemTime>,
) {
    if let Some(time) = modified
        && newest.as_ref().is_none_or(|(current, current_path)| {
            if time != *current {
                return time > *current;
            }
            // On ties, prefer a per-session autosave to the legacy project file.
            match path
                .components()
                .count()
                .cmp(&current_path.components().count())
            {
                std::cmp::Ordering::Equal => path < current_path.as_path(),
                order => order.is_gt(),
            }
        })
    {
        *newest = Some((time, path.to_path_buf()));
    }
}

pub(crate) fn session_latest_session_path(root: &Path, session_id: &str) -> PathBuf {
    session_state_dir(root, session_id).join(format!("{LATEST_SESSION_NAME}.jsonl"))
}

pub(crate) fn session_latest_log_path(root: &Path, session_id: &str) -> PathBuf {
    if let Ok(p) = std::env::var("DEXT_LOGS_DIR") {
        return PathBuf::from(p).join(session_id).join("latest.log");
    }
    session_state_dir(root, session_id).join("latest.log")
}

pub(crate) fn session_artifacts_dir(root: &Path, session_id: &str) -> PathBuf {
    session_state_dir(root, session_id).join("artifacts")
}

#[cfg(unix)]
pub(crate) fn session_sudo_dir(root: &Path, session_id: &str) -> PathBuf {
    session_state_dir(root, session_id).join("sudo")
}

#[cfg(unix)]
pub(crate) fn session_git_auth_dir(root: &Path, session_id: &str) -> PathBuf {
    session_state_dir(root, session_id).join("git-auth")
}

pub(crate) fn session_todo_path(root: &Path, session_id: &str) -> PathBuf {
    session_state_dir(root, session_id).join("DEXT.todo.json")
}

fn temp_swap_path(path: &Path) -> PathBuf {
    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    use std::sync::atomic::{AtomicU64, Ordering};
    static SEQUENCE: AtomicU64 = AtomicU64::new(0);
    let sequence = SEQUENCE.fetch_add(1, Ordering::Relaxed);
    path.with_file_name(format!(
        ".dext-swap-{}-{stamp}-{sequence}",
        std::process::id()
    ))
}

#[cfg(windows)]
pub(crate) fn replace_file_atomically(from: &Path, to: &Path) -> io::Result<()> {
    use std::os::windows::ffi::OsStrExt;

    const MOVEFILE_REPLACE_EXISTING: u32 = 0x1;
    const MOVEFILE_WRITE_THROUGH: u32 = 0x8;

    unsafe extern "system" {
        fn MoveFileExW(existing: *const u16, new: *const u16, flags: u32) -> i32;
    }

    fn wide(path: &Path) -> Vec<u16> {
        path.as_os_str()
            .encode_wide()
            .chain(std::iter::once(0))
            .collect()
    }

    let from_w = wide(from);
    let to_w = wide(to);
    let ok = unsafe {
        MoveFileExW(
            from_w.as_ptr(),
            to_w.as_ptr(),
            MOVEFILE_REPLACE_EXISTING | MOVEFILE_WRITE_THROUGH,
        )
    };
    if ok == 0 {
        let error = io::Error::last_os_error();
        if error.raw_os_error() == Some(5) {
            if std::fs::symlink_metadata(to)?.permissions().readonly() {
                return Err(error);
            }
            // Rust's handle-based rename supports readers that share deletion;
            // the legacy MoveFileEx path rejects an open destination instead.
            std::fs::rename(from, to)
        } else {
            Err(error)
        }
    } else {
        Ok(())
    }
}

#[cfg(not(windows))]
pub(crate) fn replace_file_atomically(from: &Path, to: &Path) -> io::Result<()> {
    std::fs::rename(from, to)
}

fn atomic_write_bytes_with_mode(
    path: &Path,
    data: &[u8],
    secret: bool,
    permissions: Option<&std::fs::Permissions>,
) -> io::Result<()> {
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        std::fs::create_dir_all(parent)?;
    }
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    if secret {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    #[cfg(not(unix))]
    let _ = secret;
    for _ in 0..16 {
        let tmp = temp_swap_path(path);
        let mut file = match options.open(&tmp) {
            Ok(file) => file,
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(error) => return Err(error),
        };
        let write_result = (move || -> io::Result<()> {
            #[cfg(unix)]
            if secret {
                use std::os::unix::fs::PermissionsExt;
                file.set_permissions(std::fs::Permissions::from_mode(0o600))?;
            }
            file.write_all(data)?;
            if let Some(permissions) = permissions {
                file.set_permissions(permissions.clone())?;
            }
            file.sync_all()?;
            drop(file);
            Ok(())
        })()
        .and_then(|()| replace_file_atomically(&tmp, path));
        if write_result.is_err() {
            let _ = std::fs::remove_file(&tmp);
        }
        return write_result;
    }
    Err(io::Error::new(
        io::ErrorKind::AlreadyExists,
        "could not allocate session swap file",
    ))
}

pub(crate) fn atomic_write_bytes(path: &Path, data: &[u8]) -> io::Result<()> {
    atomic_write_bytes_with_mode(path, data, false, None)
}

pub(crate) fn atomic_write_bytes_with_permissions(
    path: &Path,
    data: &[u8],
    permissions: &std::fs::Permissions,
) -> io::Result<()> {
    atomic_write_bytes_with_mode(path, data, false, Some(permissions))
}

pub(crate) fn atomic_write_secret(path: &Path, data: &[u8]) -> io::Result<()> {
    atomic_write_bytes_with_mode(path, data, true, None)
}

fn log_detail(s: &str) -> String {
    cap_bytes_with_hint(
        s.replace('\r', "\\r").replace('\n', "\\n"),
        LOG_DETAIL_CAP,
        "log detail truncated.",
    )
}

pub(crate) fn unix_timestamp_secs() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

pub(crate) fn cap_latest_log_buffer(content: String) -> String {
    if content.len() <= LATEST_LOG_CAP {
        return content;
    }
    let notice = format!(
        "[{}] log_truncated kept latest {} of {} bytes in latest.log",
        unix_timestamp_secs(),
        LATEST_LOG_CAP,
        content.len()
    );
    let prefix = format!("{notice}\n");
    let budget = LATEST_LOG_CAP.saturating_sub(prefix.len());
    if budget == 0 {
        return byte_prefix_at_char_boundary(&prefix, LATEST_LOG_CAP).to_string();
    }
    let mut kept = byte_suffix_at_char_boundary(&content, budget);
    if let Some(pos) = kept.find('\n') {
        kept = &kept[pos + 1..];
    }
    format!("{prefix}{kept}")
}

fn log_archive_count() -> u32 {
    std::env::var("DEXT_LOG_ARCHIVES")
        .ok()
        .and_then(|v| v.parse::<u32>().ok())
        .map(|n| n.min(LATEST_LOG_ARCHIVE_MAX))
        .unwrap_or(0)
}

fn rotate_log_archives(path: &Path, current: &[u8], keep: u32) -> io::Result<()> {
    if keep == 0 {
        return Ok(());
    }
    for idx in (1..keep).rev() {
        let from = path.with_extension(format!("log.{idx}"));
        if !from.exists() {
            continue;
        }
        let to = path.with_extension(format!("log.{}", idx + 1));
        let _ = std::fs::remove_file(&to);
        let _ = std::fs::rename(&from, &to);
    }
    let first_archive = path.with_extension("log.1");
    let _ = std::fs::remove_file(&first_archive);
    atomic_write_secret(&first_archive, current)
}

pub(crate) fn append_log_line(path: &Path, line: &str) {
    let current_len = std::fs::metadata(path).map(|m| m.len()).unwrap_or(0) as usize;
    let needed = line.len() + 1;
    let projected = current_len + needed;

    if projected <= LATEST_LOG_CAP {
        if let Some(parent) = path.parent()
            && !parent.as_os_str().is_empty()
        {
            let _ = std::fs::create_dir_all(parent);
        }
        let mut options = std::fs::OpenOptions::new();
        options.create(true).append(true);
        // Log lines can embed command text and tool summaries; keep them
        // private like the transcript files.
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        if let Ok(mut f) = options.open(path) {
            let mut buf = String::with_capacity(needed);
            buf.push_str(line);
            buf.push('\n');
            if f.write_all(buf.as_bytes()).is_ok() {
                return;
            }
        }
    }

    let existing = std::fs::read(path).unwrap_or_default();
    let mut data = String::from_utf8_lossy(&existing).into_owned();
    if !data.is_empty() && !data.ends_with('\n') {
        data.push('\n');
    }
    data.push_str(line);
    data.push('\n');

    let archives = log_archive_count();
    if archives > 0 && data.len() > LATEST_LOG_CAP {
        match rotate_log_archives(path, &existing, archives) {
            Ok(()) => {
                let fresh = format!("{line}\n");
                let _ = atomic_write_secret(path, fresh.as_bytes());
                return;
            }
            Err(e) => {
                let notice = format!(
                    "[{}] log_archive_failed {}\n",
                    unix_timestamp_secs(),
                    log_detail(&format!("{e}"))
                );
                data.insert_str(0, &notice);
            }
        }
    }

    let data = cap_latest_log_buffer(data);
    let _ = atomic_write_secret(path, data.as_bytes());
}

pub(crate) fn append_log_event(path: &Path, event: &str, detail: &str) {
    append_log_line(
        path,
        &format!(
            "[{}] {} {}",
            unix_timestamp_secs(),
            event,
            log_detail(detail)
        ),
    );
}

pub(crate) fn session_state_lock_path(root: &Path, session_id: &str) -> PathBuf {
    session_state_dir(root, session_id).join(SESSION_STATE_LOCK_NAME)
}

fn unix_timestamp_nanos() -> u128 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos()
}

fn current_pid() -> u32 {
    std::process::id()
}

#[cfg(unix)]
pub(crate) fn process_is_running(pid: u32) -> bool {
    let Ok(pid) = libc::pid_t::try_from(pid) else {
        return false;
    };
    if pid <= 0 {
        return false;
    }
    let rc = unsafe { libc::kill(pid, 0) };
    rc == 0 || std::io::Error::last_os_error().raw_os_error() == Some(libc::EPERM)
}

#[cfg(windows)]
pub(crate) fn process_is_running(pid: u32) -> bool {
    use windows_sys::Win32::Foundation::{CloseHandle, ERROR_INVALID_PARAMETER, STILL_ACTIVE};
    use windows_sys::Win32::System::Threading::{
        GetExitCodeProcess, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION,
    };

    if pid == 0 {
        return false;
    }
    let process = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid) };
    if process.is_null() {
        // Only a nonexistent pid fails with ERROR_INVALID_PARAMETER. Any other
        // failure (ERROR_ACCESS_DENIED for another user's or a protected
        // process) means something owns that pid, so mirror the Unix EPERM
        // rule and keep the lock.
        return std::io::Error::last_os_error().raw_os_error()
            != Some(ERROR_INVALID_PARAMETER as i32);
    }
    let mut exit_code = 0u32;
    let queried = unsafe { GetExitCodeProcess(process, &mut exit_code) };
    unsafe {
        CloseHandle(process);
    }
    // An exited process whose handle someone still holds is openable but
    // reports its real exit code. Windows reserves 259 (STILL_ACTIVE) for
    // this query, so a process that exits with 259 reads as live.
    queried == 0 || exit_code == STILL_ACTIVE as u32
}

#[cfg(not(any(unix, windows)))]
pub(crate) fn process_is_running(pid: u32) -> bool {
    pid != 0
}

fn random_hex<const N: usize>() -> Option<String> {
    let mut bytes = [0u8; N];
    getrandom::fill(&mut bytes).ok()?;
    Some(bytes.iter().map(|b| format!("{b:02x}")).collect())
}

pub(crate) fn new_session_id() -> String {
    let random = random_hex::<6>()
        .unwrap_or_else(|| format!("{:012x}", unix_timestamp_nanos() & 0xffff_ffff_ffff));
    format!("{}-{}-{random}", unix_timestamp_secs(), current_pid())
}

/// A session id read back from a session header must be a plain directory
/// name in the `new_session_id` alphabet: no separators, dots, or traversal.
pub(crate) fn is_valid_session_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 64
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

const SESSION_LOCK_OPERATION_FILE: &str = "session-locks.operation.lock";
const SESSION_LOCK_OPERATION_WAIT: std::time::Duration = std::time::Duration::from_secs(5);

fn session_lock_process_guard() -> &'static Mutex<()> {
    static LOCK: OnceLock<Mutex<()>> = OnceLock::new();
    LOCK.get_or_init(|| Mutex::new(()))
}

pub(crate) struct SessionLockOperationGuard {
    // Close the OS-exclusive handle before releasing the in-process mutex.
    _file: std::fs::File,
    _process_guard: std::sync::MutexGuard<'static, ()>,
}

impl SessionLockOperationGuard {
    pub(crate) fn acquire() -> Result<Self> {
        Self::acquire_at(&dext_state_dir().join(SESSION_LOCK_OPERATION_FILE))
    }

    pub(crate) fn acquire_at(path: &Path) -> Result<Self> {
        let process_guard = session_lock_process_guard()
            .lock()
            .map_err(|_| anyhow::anyhow!("session lock operation mutex poisoned"))?;
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let deadline = std::time::Instant::now() + SESSION_LOCK_OPERATION_WAIT;
        let file = loop {
            let mut options = std::fs::OpenOptions::new();
            options.read(true).write(true).create(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt as _;
                options.mode(0o600).custom_flags(libc::O_NOFOLLOW);
            }
            #[cfg(windows)]
            {
                use std::os::windows::fs::OpenOptionsExt as _;
                options.share_mode(0).custom_flags(0x0020_0000);
            }
            match options.open(path) {
                Ok(file) => break file,
                Err(error)
                    if cfg!(windows)
                        && std::time::Instant::now() < deadline
                        && (matches!(
                            error.kind(),
                            io::ErrorKind::PermissionDenied | io::ErrorKind::WouldBlock
                        ) || error.raw_os_error() == Some(32)) =>
                {
                    std::thread::sleep(std::time::Duration::from_millis(25));
                }
                Err(error) => {
                    return Err(error).with_context(|| {
                        format!("opening session lock operation file {}", path.display())
                    });
                }
            }
        };
        let metadata = file.metadata()?;
        if !metadata.is_file() {
            anyhow::bail!(
                "session lock operation path is not a regular file: {}",
                path.display()
            );
        }
        #[cfg(unix)]
        {
            use std::os::fd::AsRawFd as _;
            use std::os::unix::fs::{MetadataExt as _, PermissionsExt as _};
            if metadata.uid() != unsafe { libc::geteuid() } || metadata.nlink() != 1 {
                anyhow::bail!(
                    "session lock operation file is not owner-private: {}",
                    path.display()
                );
            }
            file.set_permissions(std::fs::Permissions::from_mode(0o600))?;
            loop {
                let result =
                    unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
                if result == 0 {
                    break;
                }
                let error = io::Error::last_os_error();
                if std::time::Instant::now() >= deadline
                    || error.kind() != io::ErrorKind::WouldBlock
                {
                    return Err(error)
                        .with_context(|| format!("locking session operations {}", path.display()));
                }
                std::thread::sleep(std::time::Duration::from_millis(25));
            }
        }
        Ok(Self {
            _process_guard: process_guard,
            _file: file,
        })
    }
}

#[cfg(unix)]
impl Drop for SessionLockOperationGuard {
    fn drop(&mut self) {
        use std::os::fd::AsRawFd as _;
        unsafe {
            let _ = libc::flock(self._file.as_raw_fd(), libc::LOCK_UN);
        }
    }
}

#[cfg(not(unix))]
impl Drop for SessionLockOperationGuard {
    fn drop(&mut self) {}
}

#[derive(Serialize, Deserialize)]
struct SessionStateLockRecord {
    token: String,
    pid: u32,
    acquired_at: u64,
    project_key: String,
    sandbox_root: String,
    session_id: String,
}

#[derive(Debug)]
pub(crate) struct SessionStateLock {
    pub(crate) path: PathBuf,
    token: String,
}

fn lock_cleanup_registry() -> &'static Mutex<Vec<(PathBuf, String)>> {
    static REGISTRY: OnceLock<Mutex<Vec<(PathBuf, String)>>> = OnceLock::new();
    REGISTRY.get_or_init(|| Mutex::new(Vec::new()))
}

const TUI_ACTIVE: u8 = 1;
const TUI_KEYBOARD_ENHANCED: u8 = 2;
const TUI_ALTERNATE_SCREEN: u8 = 4;
const TUI_SYNCHRONIZED_UPDATE: u8 = 8;
static TUI_MODES: AtomicU8 = AtomicU8::new(0);

pub(crate) fn mark_tui_active() {
    TUI_MODES.fetch_or(TUI_ACTIVE, Ordering::SeqCst);
}

pub(crate) fn mark_tui_keyboard_enhanced() {
    TUI_MODES.fetch_or(TUI_KEYBOARD_ENHANCED, Ordering::SeqCst);
}

pub(crate) fn mark_tui_alternate_screen() {
    TUI_MODES.fetch_or(TUI_ALTERNATE_SCREEN, Ordering::SeqCst);
}

pub(crate) fn leave_tui_alternate_screen() {
    let modes = TUI_MODES.load(Ordering::SeqCst);
    if modes & TUI_ALTERNATE_SCREEN == 0 {
        return;
    }
    let mut out = std::io::stdout();
    if modes & TUI_SYNCHRONIZED_UPDATE != 0
        && crossterm::execute!(out, crossterm::terminal::EndSynchronizedUpdate).is_ok()
    {
        mark_tui_synchronized_update(false);
    }
    if crossterm::execute!(out, crossterm::terminal::LeaveAlternateScreen).is_ok() {
        TUI_MODES.fetch_and(!TUI_ALTERNATE_SCREEN, Ordering::SeqCst);
    }
    let _ = crossterm::execute!(out, crossterm::cursor::Show);
}

pub(crate) fn mark_tui_synchronized_update(active: bool) {
    if active {
        TUI_MODES.fetch_or(TUI_SYNCHRONIZED_UPDATE, Ordering::SeqCst);
    } else {
        TUI_MODES.fetch_and(!TUI_SYNCHRONIZED_UPDATE, Ordering::SeqCst);
    }
}

fn restore_tui_output(mut out: impl Write, modes: u8) {
    if modes & TUI_SYNCHRONIZED_UPDATE != 0 {
        let _ = crossterm::execute!(out, crossterm::terminal::EndSynchronizedUpdate);
    }
    if modes & TUI_ALTERNATE_SCREEN != 0 {
        let _ = crossterm::execute!(out, crossterm::terminal::LeaveAlternateScreen);
    }
    // The keyboard protocol has separate stacks for the main and alternate screens.
    if modes & TUI_KEYBOARD_ENHANCED != 0 {
        let _ = crossterm::execute!(out, crossterm::event::PopKeyboardEnhancementFlags);
    }
    let _ = crossterm::execute!(
        out,
        crossterm::event::DisableBracketedPaste,
        crossterm::style::SetAttribute(crossterm::style::Attribute::Reset),
        crossterm::cursor::SetCursorStyle::DefaultUserShape,
        crossterm::cursor::Show,
        crossterm::cursor::MoveToColumn(0)
    );
    let _ = writeln!(out);
    let _ = out.flush();
}

pub(crate) fn restore_tui_modes() {
    let modes = TUI_MODES.swap(0, Ordering::SeqCst);
    if modes & TUI_ACTIVE != 0 {
        restore_tui_output(std::io::stdout(), modes);
    }
}

#[cfg(all(test, unix))]
#[test]
fn terminal_cleanup_leaves_alternate_screen_before_popping_main_keyboard_mode() {
    let mut output = Vec::new();
    restore_tui_output(
        &mut output,
        TUI_ACTIVE | TUI_ALTERNATE_SCREEN | TUI_KEYBOARD_ENHANCED,
    );
    assert!(output.starts_with(b"\x1b[?1049l\x1b[<1u"));
    output.clear();
    restore_tui_output(&mut output, TUI_ACTIVE);
    assert!(!output.windows(5).any(|bytes| bytes == b"\x1b[<1u"));
}

fn remove_lock_file_and_empty_parent(path: &Path) -> bool {
    if std::fs::remove_file(path).is_err() {
        return false;
    }
    if let Some(parent) = path.parent() {
        let _ = std::fs::remove_dir(parent);
    }
    true
}

pub(crate) fn release_registered_locks() {
    let Ok(_operation_guard) = SessionLockOperationGuard::acquire() else {
        return;
    };
    let entries = {
        let Ok(mut entries) = lock_cleanup_registry().lock() else {
            return;
        };
        entries.drain(..).collect::<Vec<_>>()
    };
    for (path, token) in entries {
        let Ok(existing) = SessionStateLock::read_record(&path) else {
            continue;
        };
        if existing.token == token && existing.pid == current_pid() {
            let _ = remove_lock_file_and_empty_parent(&path);
        }
    }
}

fn register_lock_cleanup(path: &Path, token: &str) {
    if let Ok(mut entries) = lock_cleanup_registry().lock() {
        entries.push((path.to_path_buf(), token.to_string()));
    }
}

fn unregister_lock_cleanup(path: &Path, token: &str) {
    if let Ok(mut entries) = lock_cleanup_registry().lock() {
        entries.retain(|(p, t)| !(p == path && t == token));
    }
}

fn remove_stale_session_state_lock_if_matches_under_guard(
    path: &Path,
    expected_token: &str,
    expected_pid: u32,
) -> bool {
    let Ok(current) = SessionStateLock::read_record(path) else {
        return false;
    };
    if current.token != expected_token
        || current.pid != expected_pid
        || process_is_running(current.pid)
    {
        return false;
    }
    remove_lock_file_and_empty_parent(path)
}

pub(crate) fn remove_stale_session_state_lock_under_guard(
    _operation_guard: &SessionLockOperationGuard,
    path: &Path,
) -> bool {
    let Ok(existing) = SessionStateLock::read_record(path) else {
        return false;
    };
    if process_is_running(existing.pid) {
        return false;
    }
    remove_stale_session_state_lock_if_matches_under_guard(path, &existing.token, existing.pid)
}

#[cfg(test)]
pub(crate) fn remove_stale_session_state_lock_if_matches(
    path: &Path,
    expected_token: &str,
    expected_pid: u32,
) -> bool {
    let Ok(_operation_guard) = SessionLockOperationGuard::acquire() else {
        return false;
    };
    remove_stale_session_state_lock_if_matches_under_guard(path, expected_token, expected_pid)
}

pub(crate) fn session_state_lock_is_live(path: &Path) -> bool {
    SessionStateLock::read_record(path)
        .map(|record| process_is_running(record.pid))
        .unwrap_or(true)
}

impl SessionStateLock {
    fn read_record(path: &Path) -> Result<SessionStateLockRecord> {
        let content = std::fs::read_to_string(path)
            .with_context(|| format!("reading session state lock {}", path.display()))?;
        serde_json::from_str(&content)
            .with_context(|| format!("parsing session state lock {}", path.display()))
    }

    fn write_record(path: &Path, record: &SessionStateLockRecord) -> Result<()> {
        if let Some(parent) = path.parent() {
            if let Some(container) = parent.parent() {
                std::fs::create_dir_all(container)?;
            }
            let builder = std::fs::DirBuilder::new();
            #[cfg(unix)]
            let builder = {
                use std::os::unix::fs::DirBuilderExt as _;
                let mut builder = builder;
                builder.mode(0o700);
                builder
            };
            match builder.create(parent) {
                Ok(()) => {}
                Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
                Err(error) => return Err(error.into()),
            }
            if !std::fs::symlink_metadata(parent)?.is_dir() {
                anyhow::bail!(
                    "session state path is not a real directory: {}",
                    parent.display()
                );
            }
            #[cfg(unix)]
            {
                use std::os::unix::fs::{
                    MetadataExt as _, OpenOptionsExt as _, PermissionsExt as _,
                };
                let dir = std::fs::OpenOptions::new()
                    .read(true)
                    .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW)
                    .open(parent)?;
                let metadata = dir.metadata()?;
                if metadata.uid() != unsafe { libc::geteuid() } {
                    anyhow::bail!(
                        "session state directory must be owned by the current user: {}",
                        parent.display()
                    );
                }
                if metadata.mode() & 0o777 != 0o700 {
                    dir.set_permissions(std::fs::Permissions::from_mode(0o700))?;
                }
            }
        }
        let data = serde_json::to_vec(record)?;
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt as _;
            options.mode(0o600);
        }
        let mut file = options
            .open(path)
            .with_context(|| format!("creating session state lock {}", path.display()))?;
        let write_result = file.write_all(&data).and_then(|_| file.sync_all());
        drop(file);
        if let Err(e) = write_result {
            let _ = std::fs::remove_file(path);
            return Err(e)
                .with_context(|| format!("writing session state lock {}", path.display()));
        }
        Ok(())
    }

    pub(crate) fn acquire(root: &Path, session_id: &str) -> Result<Self> {
        let _operation_guard = SessionLockOperationGuard::acquire()?;
        let path = session_state_lock_path(root, session_id);
        let record = SessionStateLockRecord {
            token: format!("{}-{:x}", current_pid(), unix_timestamp_nanos()),
            pid: current_pid(),
            acquired_at: unix_timestamp_secs(),
            project_key: project_key(root),
            sandbox_root: root.display().to_string(),
            session_id: session_id.to_string(),
        };

        match Self::write_record(&path, &record) {
            Ok(()) => {
                register_lock_cleanup(&path, &record.token);
                Ok(Self {
                    path,
                    token: record.token,
                })
            }
            Err(e) => {
                let already_exists = e
                    .downcast_ref::<io::Error>()
                    .is_some_and(|ioe| ioe.kind() == io::ErrorKind::AlreadyExists);
                if !already_exists {
                    return Err(e);
                }
                match Self::read_record(&path) {
                    Ok(existing) if !process_is_running(existing.pid) => {
                        if !remove_stale_session_state_lock_if_matches_under_guard(
                            &path,
                            &existing.token,
                            existing.pid,
                        ) {
                            anyhow::bail!(
                                "session state lock changed while reclaiming: {}",
                                path.display()
                            );
                        }
                        Self::write_record(&path, &record)?;
                        register_lock_cleanup(&path, &record.token);
                        Ok(Self {
                            path,
                            token: record.token,
                        })
                    }
                    Ok(existing) => anyhow::bail!(
                        "dext session {} is already open for {} (pid {}, lock {})",
                        existing.session_id,
                        existing.sandbox_root,
                        existing.pid,
                        path.display(),
                    ),
                    Err(_) => anyhow::bail!(
                        "session state lock exists but could not be read: {}",
                        path.display()
                    ),
                }
            }
        }
    }
}

impl Drop for SessionStateLock {
    fn drop(&mut self) {
        unregister_lock_cleanup(&self.path, &self.token);
        let Ok(_operation_guard) = SessionLockOperationGuard::acquire() else {
            return;
        };
        let Ok(existing) = Self::read_record(&self.path) else {
            return;
        };
        if existing.token == self.token && existing.pid == current_pid() {
            let _ = remove_lock_file_and_empty_parent(&self.path);
        }
    }
}

pub(crate) fn validate_session_name(name: &str) -> Result<()> {
    if name.is_empty() {
        anyhow::bail!("session name cannot be empty");
    }
    if name == LATEST_SESSION_NAME {
        anyhow::bail!("'{LATEST_SESSION_NAME}' is reserved for the auto-saved latest session");
    }
    if !name
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'))
    {
        anyhow::bail!(
            "invalid session name '{name}' (use only ASCII letters, digits, '.', '_' or '-')"
        );
    }
    Ok(())
}

pub(crate) fn named_session_path_for_root(root: &Path, name: &str) -> Result<PathBuf> {
    validate_session_name(name)?;
    Ok(named_sessions_dir_for_root(root).join(format!("{name}.jsonl")))
}

#[derive(Clone)]
pub(crate) struct SessionRecord {
    pub(crate) name: String,
    pub(crate) path: PathBuf,
}

pub(crate) fn named_session_record(path: PathBuf) -> Option<SessionRecord> {
    if path.extension().and_then(|s| s.to_str()) != Some("jsonl") {
        return None;
    }
    let name = path.file_stem()?.to_str()?;
    if name == LATEST_SESSION_NAME || session_file_modified(&path).is_none() {
        return None;
    }
    Some(SessionRecord {
        name: name.to_string(),
        path,
    })
}

pub(crate) fn render_limited_csv(
    items: &[String],
    limit: usize,
    empty: &str,
    label: &str,
) -> String {
    if items.is_empty() {
        return empty.to_string();
    }
    let shown = items.len().min(limit);
    let mut out = items[..shown].join(", ");
    if items.len() > shown {
        out.push_str(&format!(
            ", … [{} more {label}; showing {shown}/{}]",
            items.len() - shown,
            items.len()
        ));
    }
    out
}

#[cfg(test)]
pub(crate) fn render_limited_lines(
    items: &[String],
    limit: usize,
    newest: bool,
    label: &str,
) -> String {
    if items.is_empty() {
        return "(none)".to_string();
    }
    let shown = items.len().min(limit);
    let start = if newest { items.len() - shown } else { 0 };
    let slice = &items[start..start + shown];
    let mut out = slice.join("\n");
    if items.len() > shown {
        let omitted = items.len() - shown;
        let direction = if newest { "earlier" } else { "later" };
        out.push_str(&format!(
            "\n… [{omitted} {direction} {label} omitted; showing {shown}/{}]",
            items.len()
        ));
    }
    out
}

pub(crate) const SESSION_HEADER_MAX_BYTES: usize = 256 * 1024;

fn regular_session_metadata(meta: &std::fs::Metadata) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt as _;
        if meta.file_attributes()
            & windows_sys::Win32::Storage::FileSystem::FILE_ATTRIBUTE_REPARSE_POINT
            != 0
        {
            return false;
        }
    }
    meta.is_file()
}

pub(crate) fn open_session_file(path: &Path) -> Result<std::fs::File> {
    match open_regular_file(path) {
        Ok((file, _)) => Ok(file),
        Err(error) if error.kind() == io::ErrorKind::InvalidInput => {
            anyhow::bail!("session path is not a regular file: {}", path.display());
        }
        Err(error) => Err(error).with_context(|| format!("opening session {}", path.display())),
    }
}

pub(crate) fn read_session_header_line<R: io::BufRead>(
    reader: &mut R,
    path: &Path,
) -> Result<String> {
    let mut line = String::new();
    let mut limited = io::Read::take(
        reader,
        u64::try_from(SESSION_HEADER_MAX_BYTES)
            .unwrap_or(u64::MAX)
            .saturating_add(2),
    );
    limited
        .read_line(&mut line)
        .with_context(|| format!("reading session header from {}", path.display()))?;
    if line.is_empty() {
        anyhow::bail!("empty session file: {}", path.display());
    }
    let content = line.strip_suffix('\n').unwrap_or(&line);
    let content = content.strip_suffix('\r').unwrap_or(content);
    if content.len() > SESSION_HEADER_MAX_BYTES {
        anyhow::bail!(
            "session header exceeds {SESSION_HEADER_MAX_BYTES} bytes: {}",
            path.display()
        );
    }
    Ok(line)
}

fn validate_session_header_accounting(header: &SessionHeader) -> Result<()> {
    if !header.usage.is_valid() {
        anyhow::bail!("session usage contains an invalid cost");
    }
    if header.budget_cap.is_some_and(|cap| !cap.is_valid()) {
        anyhow::bail!("session budget cap is invalid");
    }
    if let Some(seat) = &header.seat {
        crate::seats::validate_seat_ref(seat)?;
    }
    Ok(())
}

pub(crate) fn parse_session_header(line: &str) -> Result<SessionHeader> {
    if line.len() > SESSION_HEADER_MAX_BYTES {
        anyhow::bail!("session header exceeds {SESSION_HEADER_MAX_BYTES} bytes");
    }
    let meta: serde_json::Value = serde_json::from_str(line).context("bad session header")?;
    let object = meta
        .as_object()
        .context("session header must be a JSON object")?;
    let source_version = match object.get("version") {
        None => 1,
        Some(value) => value
            .as_u64()
            .and_then(|version| u32::try_from(version).ok())
            .context("session header version must be a positive integer")?,
    };
    if source_version == 0 || source_version > SESSION_FORMAT_VERSION {
        anyhow::bail!(
            "unsupported session format version {source_version} (supported: 1-{SESSION_FORMAT_VERSION})"
        );
    }

    if source_version < SEAT_TRANSITIONAL_FORMAT_VERSION && object.contains_key("seat") {
        anyhow::bail!("session Seat metadata is unsupported before format version 3");
    }
    if source_version < PACK_RUNTIME_FORMAT_VERSION {
        match object.get("active_pack_runtimes") {
            None | Some(serde_json::Value::Null) => {}
            Some(serde_json::Value::Array(runtimes)) if runtimes.is_empty() => {}
            Some(_) => {
                anyhow::bail!(
                    "session pack runtime metadata is unsupported before format version 5"
                )
            }
        }
    }

    match serde_json::from_value::<SessionHeader>(meta.clone()) {
        Ok(mut header) => {
            if !object.contains_key("context_mode_explicit")
                && header.context_mode != crate::ContextMode::Standard
            {
                header.context_mode_explicit = true;
            }
            if source_version >= PROVIDER_REASONING_ROUTE_FORMAT_VERSION {
                let route_hash = header.provenance.provider_route_hash.as_deref().context(
                    "session provider-reasoning format is missing route-bound provenance",
                )?;
                if route_hash.len() != 64
                    || !route_hash
                        .bytes()
                        .all(|byte| byte.is_ascii_hexdigit() && !byte.is_ascii_uppercase())
                {
                    anyhow::bail!("session provider route hash is not lowercase SHA-256");
                }
            }
            header.version = SESSION_FORMAT_VERSION;
            // A hostile or corrupt id must never become a state-dir name.
            header.session_id = header.session_id.filter(|id| is_valid_session_id(id));
            validate_session_header_accounting(&header)?;
            return Ok(header);
        }
        Err(error) if source_version >= SEAT_FORMAT_VERSION => {
            return Err(error).context("invalid current session header");
        }
        Err(_) => {}
    }

    let legacy_usage = if meta["usage"].is_null() {
        crate::Usage::default()
    } else {
        serde_json::from_value(meta["usage"].clone()).context("invalid legacy session usage")?
    };
    let legacy_budget_cap = if meta["budget_cap"].is_null() {
        None
    } else {
        Some(
            serde_json::from_value(meta["budget_cap"].clone())
                .context("invalid legacy session budget cap")?,
        )
    };
    let seat = match object.get("seat") {
        None | Some(serde_json::Value::Null) => None,
        Some(value) => {
            Some(serde_json::from_value(value.clone()).context("invalid session seat metadata")?)
        }
    };
    let header = SessionHeader {
        version: SESSION_FORMAT_VERSION,
        model: meta["model"].as_str().unwrap_or("glm-5.2[1m]").to_string(),
        system: meta["system"]
            .as_str()
            .unwrap_or(DEFAULT_SYSTEM)
            .to_string(),
        composed_system: meta["composed_system"].as_str().map(String::from),
        allowed: meta["allowed"]
            .as_array()
            .map(|arr| {
                arr.iter()
                    .filter_map(|v| v.as_str().map(String::from))
                    .collect()
            })
            .unwrap_or_default(),
        exposed_tools: meta["exposed_tools"]
            .as_array()
            .map(|arr| {
                arr.iter()
                    .filter_map(|v| v.as_str().map(String::from))
                    .collect()
            })
            .unwrap_or_default(),
        approval_required_tools: meta["approval_required_tools"]
            .as_array()
            .map(|arr| {
                arr.iter()
                    .filter_map(|v| v.as_str().map(String::from))
                    .collect()
            })
            .unwrap_or_default(),
        auto_approved_tools: meta["auto_approved_tools"]
            .as_array()
            .map(|arr| {
                arr.iter()
                    .filter_map(|v| v.as_str().map(String::from))
                    .collect()
            })
            .unwrap_or_default(),
        sandbox: meta["sandbox"].as_str().map(String::from),
        usage: legacy_usage,
        thinking_effort: meta["thinking_effort"]
            .as_str()
            .and_then(ThinkingEffort::parse)
            .unwrap_or_default(),
        reasoning_mode: meta["reasoning_mode"]
            .as_str()
            .and_then(ReasoningMode::parse)
            .unwrap_or_default(),
        compact_threshold_chars: meta["compact_threshold_chars"]
            .as_u64()
            .and_then(|v| usize::try_from(v).ok()),
        compact_threshold_percent: meta["compact_threshold_percent"]
            .as_u64()
            .and_then(|v| u8::try_from(v).ok()),
        background_compact: match object.get("background_compact") {
            None | Some(serde_json::Value::Null) => None,
            Some(value) => Some(
                value
                    .as_bool()
                    .context("background_compact must be a boolean")?,
            ),
        },
        approval_profile: meta["approval_profile"]
            .as_str()
            .and_then(crate::ApprovalProfile::parse)
            .unwrap_or_default(),
        approval_policy_source: serde_json::from_value(meta["approval_policy_source"].clone())
            .unwrap_or_default(),
        sandbox_profile: meta["sandbox_profile"]
            .as_str()
            .and_then(crate::SandboxProfile::parse)
            .unwrap_or_default(),
        budget_cap: legacy_budget_cap,
        context_mode: meta["context_mode"]
            .as_str()
            .and_then(crate::ContextMode::parse)
            .unwrap_or_default(),
        context_mode_explicit: meta["context_mode_explicit"].as_bool().unwrap_or_else(|| {
            meta["context_mode"]
                .as_str()
                .and_then(crate::ContextMode::parse)
                .is_some_and(|mode| mode != crate::ContextMode::Standard)
        }),
        tool_context_profile: meta["tool_context_profile"]
            .as_str()
            .and_then(crate::ToolContextProfile::parse)
            .unwrap_or_default(),
        tool_profile: meta["tool_profile"]
            .as_str()
            .and_then(crate::ToolProfile::parse)
            .unwrap_or_default(),
        provenance: serde_json::from_value(meta["provenance"].clone()).unwrap_or_default(),
        work_ledger: serde_json::from_value(meta["work_ledger"].clone()).unwrap_or_default(),
        seat,
        active_pack_runtimes: serde_json::from_value(meta["active_pack_runtimes"].clone())
            .unwrap_or_default(),
        provider_health: serde_json::from_value(meta["provider_health"].clone())
            .unwrap_or_default(),
        privacy: serde_json::from_value(meta["privacy"].clone()).unwrap_or_default(),
        session_id: meta["session_id"]
            .as_str()
            .filter(|id| is_valid_session_id(id))
            .map(String::from),
    };
    validate_session_header_accounting(&header)?;
    Ok(header)
}
