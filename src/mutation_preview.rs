use crate::session::{
    canonicalize_mutation_parent_path, canonicalize_mutation_path,
    read_regular_file_bytes_with_limit, replace_file_atomically,
};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

const MUTATION_MAX_BYTES: usize = 16 * 1024 * 1024;
const PREVIEW_DIFF_CAP: usize = 4096;
const PREVIEW_DIFF_LINE_BUDGET: usize = 1_024;
const PREVIEW_TRUNCATION_MARKER: &str = "... (preview truncated)";
const MATCH_DISPLAY_LIMIT: usize = 8;
const MATCH_LINE_MAX_BYTES: usize = 192;
static TEMP_ORDINAL: AtomicU64 = AtomicU64::new(0);

#[derive(Debug, Clone, PartialEq, Eq)]
enum ExpectedFile {
    Missing,
    Regular(FileFingerprint),
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct FileFingerprint {
    len: u64,
    modified_ns: Option<u128>,
    sha256: [u8; 32],
    mode: Option<u32>,
    #[cfg(unix)]
    device: u64,
    #[cfg(unix)]
    inode: u64,
    #[cfg(unix)]
    changed: (i64, i64),
}

#[derive(Debug, Clone)]
pub(crate) struct PreparedMutation {
    requested_path: String,
    path: PathBuf,
    expected: ExpectedFile,
    before: Vec<u8>,
    after: Vec<u8>,
}

impl PreparedMutation {
    pub(crate) fn path(&self) -> &Path {
        &self.path
    }

    pub(crate) fn is_new_file(&self) -> bool {
        matches!(self.expected, ExpectedFile::Missing)
    }

    pub(crate) fn before_text(&self) -> &str {
        std::str::from_utf8(&self.before).expect("native text mutation prepared from UTF-8")
    }

    pub(crate) fn after_text(&self) -> &str {
        std::str::from_utf8(&self.after).expect("native text mutation prepared from UTF-8")
    }

    /// Rewrite pending content before preview/approval/apply so the user
    /// reviews and the disk receives the same bytes. The before-image and
    /// expected fingerprint are untouched.
    pub(crate) fn rewrite_after_text(&mut self, rewrite: impl FnOnce(&str) -> String) {
        self.after = rewrite(self.after_text()).into_bytes();
    }

    pub(crate) fn preview(&self) -> MutationPreview {
        compute_preview(
            self.path.clone(),
            self.before_text(),
            self.after_text(),
            self.is_new_file(),
        )
    }
}

pub(crate) struct MutationPreview {
    pub(crate) path: PathBuf,
    pub(crate) is_new_file: bool,
    pub(crate) added: usize,
    pub(crate) removed: usize,
    pub(crate) diff: String,
    pub(crate) truncated: bool,
}

pub(crate) struct MultiEdit {
    pub(crate) old_string: String,
    pub(crate) new_string: String,
    pub(crate) replace_all: bool,
}

pub(crate) fn prepare_tool_mutation(
    name: &str,
    input: &Value,
    root: &Path,
) -> Result<Option<PreparedMutation>, String> {
    match name {
        "write_file" => {
            let path = input["path"].as_str().ok_or("missing path")?;
            let content = input["content"].as_str().ok_or("missing content")?;
            prepare_write_file(root, path, content).map(Some)
        }
        "edit_file" => {
            let path = input["path"].as_str().ok_or("missing path")?;
            let old = input["old_string"].as_str().ok_or("missing old_string")?;
            let new = input["new_string"].as_str().ok_or("missing new_string")?;
            prepare_edit_file(root, path, old, new).map(Some)
        }
        "multi_edit" => {
            let path = input["path"].as_str().ok_or("missing path")?;
            let edits = input["edits"].as_array().ok_or("missing edits array")?;
            let edits = edits
                .iter()
                .enumerate()
                .map(|(index, edit)| {
                    Ok(MultiEdit {
                        old_string: edit["old_string"]
                            .as_str()
                            .ok_or_else(|| format!("edit[{index}]: missing old_string"))?
                            .to_string(),
                        new_string: edit["new_string"]
                            .as_str()
                            .ok_or_else(|| format!("edit[{index}]: missing new_string"))?
                            .to_string(),
                        replace_all: edit["replace_all"].as_bool().unwrap_or(false),
                    })
                })
                .collect::<Result<Vec<_>, String>>()?;
            prepare_multi_edit(root, path, &edits).map(Some)
        }
        _ => Ok(None),
    }
}

pub(crate) fn prepare_write_file(
    root: &Path,
    path_str: &str,
    content: &str,
) -> Result<PreparedMutation, String> {
    check_mutation_size(content.len())?;
    let path = canonicalize_mutation_path(root, path_str)?;
    let (expected, before) = capture_expected(&path)?;
    std::str::from_utf8(&before)
        .map_err(|error| format!("failed to read {} as UTF-8: {error}", path.display()))?;
    Ok(PreparedMutation {
        requested_path: path_str.to_string(),
        path,
        expected,
        before,
        after: content.as_bytes().to_vec(),
    })
}

fn explain_old_string_not_found(path: &Path, content: &str, old: &str) -> String {
    let base = format!("old_string not found in {}", path.display());
    if (content.contains("\r\n") || old.contains("\r\n"))
        && content
            .replace("\r\n", "\n")
            .contains(&old.replace("\r\n", "\n"))
    {
        return format!("{base} (line-ending mismatch: match found after normalizing CRLF to LF)");
    }
    let first_nonempty = old
        .lines()
        .map(str::trim)
        .find(|line| !line.is_empty())
        .unwrap_or("");
    if first_nonempty.len() >= 4 {
        let mut near = Vec::new();
        for (idx, line) in content.lines().enumerate() {
            if line.trim().contains(first_nonempty) {
                near.push(format!("L{}: {}", idx + 1, line.trim()));
                if near.len() >= 3 {
                    break;
                }
            }
        }
        if !near.is_empty() {
            return format!(
                "{base} (possible whitespace/indentation mismatch; similar line(s): {})",
                near.join(" | ")
            );
        }
    }
    base
}

pub(crate) fn prepare_edit_file(
    root: &Path,
    path_str: &str,
    old: &str,
    new: &str,
) -> Result<PreparedMutation, String> {
    let path = canonicalize_mutation_path(root, path_str)?;
    let (expected, before) = capture_expected(&path)?;
    if matches!(expected, ExpectedFile::Missing) {
        return Err(format!("failed to read {}: file not found", path.display()));
    }
    let content = std::str::from_utf8(&before)
        .map_err(|error| format!("failed to read {} as UTF-8: {error}", path.display()))?;
    let count = content.matches(old).count();
    if count == 0 {
        return Err(explain_old_string_not_found(&path, content, old));
    }
    if count > 1 {
        return Err(render_match_locations(&path, root, content, old, count));
    }
    check_replacement_size(content.len(), old, new, 1)?;
    let after = content.replacen(old, new, 1).into_bytes();
    Ok(PreparedMutation {
        requested_path: path_str.to_string(),
        path,
        expected,
        before,
        after,
    })
}

pub(crate) fn prepare_multi_edit(
    root: &Path,
    path_str: &str,
    edits: &[MultiEdit],
) -> Result<PreparedMutation, String> {
    if edits.is_empty() {
        return Err("multi_edit requires at least one edit".to_string());
    }
    let path = canonicalize_mutation_path(root, path_str)?;
    let (expected, before) = capture_expected(&path)?;
    if matches!(expected, ExpectedFile::Missing) {
        return Err(format!("failed to read {}: file not found", path.display()));
    }
    let before_text = std::str::from_utf8(&before)
        .map_err(|error| format!("failed to read {} as UTF-8: {error}", path.display()))?;
    let mut content = before_text.to_string();
    for (index, edit) in edits.iter().enumerate() {
        if edit.old_string.is_empty() {
            return Err(format!("edit[{index}]: old_string must not be empty"));
        }
        if edit.replace_all {
            let count = content.matches(&edit.old_string).count();
            if count == 0 {
                return Err(format!(
                    "edit[{index}]: {}",
                    explain_old_string_not_found(&path, &content, &edit.old_string)
                ));
            }
            check_replacement_size(content.len(), &edit.old_string, &edit.new_string, count)?;
            content = content.replace(&edit.old_string, &edit.new_string);
        } else {
            let count = content.matches(&edit.old_string).count();
            if count == 0 {
                return Err(format!(
                    "edit[{index}]: {}",
                    explain_old_string_not_found(&path, &content, &edit.old_string)
                ));
            }
            if count > 1 {
                return Err(format!(
                    "edit[{index}]: {}",
                    render_match_locations(&path, root, &content, &edit.old_string, count)
                ));
            }
            check_replacement_size(content.len(), &edit.old_string, &edit.new_string, 1)?;
            content = content.replacen(&edit.old_string, &edit.new_string, 1);
        }
    }
    Ok(PreparedMutation {
        requested_path: path_str.to_string(),
        path,
        expected,
        before,
        after: content.into_bytes(),
    })
}

pub(crate) fn apply_prepared_mutation(
    root: &Path,
    prepared: &PreparedMutation,
) -> Result<(), String> {
    apply_prepared_mutation_with_hook(root, prepared, |_| Ok(()))
}

fn apply_prepared_mutation_with_hook(
    root: &Path,
    prepared: &PreparedMutation,
    before_replace: impl FnOnce(&Path) -> Result<(), String>,
) -> Result<(), String> {
    check_mutation_size(prepared.after.len())?;
    let parent = prepared
        .path
        .parent()
        .ok_or_else(|| format!("mutation path has no parent: {}", prepared.path.display()))?;
    validate_destination(root, prepared)?;
    if !prepared.is_new_file() && prepared.before == prepared.after {
        return Ok(());
    }
    if ensure_parent_directories(root, prepared, parent)? {
        validate_destination(root, prepared)?;
    }

    let temp = create_temp_file(parent, &prepared.path, &prepared.expected)?;
    let write_result = (|| -> Result<(), String> {
        let mut file = temp.1;
        file.write_all(&prepared.after)
            .map_err(|error| format!("writing mutation temp {}: {error}", temp.0.display()))?;
        apply_preserved_permissions(&file, &prepared.expected)?;
        file.sync_all()
            .map_err(|error| format!("syncing mutation temp {}: {error}", temp.0.display()))?;
        drop(file);

        before_replace(&temp.0)?;
        validate_destination(root, prepared)?;
        replace_file_atomically(&temp.0, &prepared.path).map_err(|error| {
            format!(
                "atomically replacing {} from {}: {error}",
                prepared.path.display(),
                temp.0.display()
            )
        })?;
        sync_parent_best_effort(parent);
        Ok(())
    })();
    if write_result.is_err() {
        let _ = std::fs::remove_file(&temp.0);
    }
    write_result
}

#[cfg(test)]
pub(crate) fn fail_prepared_mutation_before_replace(
    root: &Path,
    prepared: &PreparedMutation,
) -> Result<(), String> {
    apply_prepared_mutation_with_hook(root, prepared, |_| {
        Err("injected pre-replacement failure".to_string())
    })
}

fn check_mutation_size(len: usize) -> Result<(), String> {
    if len > MUTATION_MAX_BYTES {
        return Err(format!(
            "mutation content exceeds the {MUTATION_MAX_BYTES} byte limit"
        ));
    }
    Ok(())
}

fn check_replacement_size(len: usize, old: &str, new: &str, count: usize) -> Result<(), String> {
    check_mutation_size(
        len.saturating_add(new.len().saturating_sub(old.len()).saturating_mul(count)),
    )
}

fn capture_expected(path: &Path) -> Result<(ExpectedFile, Vec<u8>), String> {
    let metadata = match std::fs::symlink_metadata(path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Ok((ExpectedFile::Missing, Vec::new()));
        }
        Err(error) => return Err(format!("cannot inspect {}: {error}", path.display())),
    };
    if metadata.file_type().is_symlink() {
        return Err(format!(
            "mutation destination is a symlink: {}",
            path.display()
        ));
    }
    if !metadata.is_file() {
        return Err(format!(
            "mutation destination is not a regular file: {}",
            path.display()
        ));
    }

    let (bytes, file_metadata) =
        read_regular_file_bytes_with_limit(path, MUTATION_MAX_BYTES, None, "mutation target")
            .map_err(|error| format!("failed to read {}: {error}", path.display()))?;
    let sha256 = Sha256::digest(&bytes).into();
    let expected_fingerprint = fingerprint(&file_metadata, sha256);
    let current = std::fs::symlink_metadata(path)
        .map_err(|error| format!("file changed while preparing {}: {error}", path.display()))?;
    if current.file_type().is_symlink()
        || !current.is_file()
        || bytes.len() as u64 != file_metadata.len()
        || fingerprint(&metadata, sha256) != expected_fingerprint
        || fingerprint(&current, sha256) != expected_fingerprint
    {
        return Err(format!(
            "file changed while preparing {}; re-read and retry",
            path.display()
        ));
    }
    Ok((ExpectedFile::Regular(expected_fingerprint), bytes))
}

fn ensure_parent_directories(
    root: &Path,
    prepared: &PreparedMutation,
    parent: &Path,
) -> Result<bool, String> {
    let mut missing = Vec::new();
    let mut cursor = parent;
    loop {
        match std::fs::symlink_metadata(cursor) {
            Ok(metadata) => {
                if metadata.file_type().is_symlink() || !metadata.is_dir() {
                    return Err(stale_error(
                        prepared,
                        &format!(
                            "parent component is not a real directory: {}",
                            cursor.display()
                        ),
                    ));
                }
                let resolved = canonicalize_mutation_parent_path(root, &cursor.to_string_lossy())
                    .map_err(|error| {
                    stale_error(
                        prepared,
                        &format!(
                            "parent component no longer resolves safely ({}): {error}",
                            cursor.display()
                        ),
                    )
                })?;
                if resolved != cursor {
                    return Err(stale_error(
                        prepared,
                        &format!("parent component changed: {}", cursor.display()),
                    ));
                }
                break;
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                let name = cursor.file_name().ok_or_else(|| {
                    stale_error(
                        prepared,
                        &format!("parent path has no directory name: {}", cursor.display()),
                    )
                })?;
                missing.push(name.to_os_string());
                cursor = cursor.parent().ok_or_else(|| {
                    stale_error(
                        prepared,
                        &format!("parent path has no existing ancestor: {}", parent.display()),
                    )
                })?;
            }
            Err(error) => {
                return Err(stale_error(
                    prepared,
                    &format!(
                        "cannot inspect parent component {}: {error}",
                        cursor.display()
                    ),
                ));
            }
        }
    }

    let changed = !missing.is_empty();
    let mut current = cursor.to_path_buf();
    for name in missing.into_iter().rev() {
        current.push(name);
        match std::fs::create_dir(&current) {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(error) => {
                return Err(format!(
                    "creating parent directory {}: {error}",
                    current.display()
                ));
            }
        }
        let metadata = std::fs::symlink_metadata(&current).map_err(|error| {
            stale_error(
                prepared,
                &format!(
                    "cannot inspect created parent directory {}: {error}",
                    current.display()
                ),
            )
        })?;
        if metadata.file_type().is_symlink() || !metadata.is_dir() {
            return Err(stale_error(
                prepared,
                &format!(
                    "created parent component is not a real directory: {}",
                    current.display()
                ),
            ));
        }
        let resolved = canonicalize_mutation_parent_path(root, &current.to_string_lossy())
            .map_err(|error| {
                stale_error(
                    prepared,
                    &format!(
                        "created parent component does not resolve safely ({}): {error}",
                        current.display()
                    ),
                )
            })?;
        if resolved != current {
            return Err(stale_error(
                prepared,
                &format!("created parent component changed: {}", current.display()),
            ));
        }
    }
    Ok(changed)
}

fn validate_destination(root: &Path, prepared: &PreparedMutation) -> Result<(), String> {
    let resolved = canonicalize_mutation_path(root, &prepared.requested_path).map_err(|error| {
        stale_error(
            prepared,
            &format!("the destination path no longer resolves safely: {error}"),
        )
    })?;
    if resolved != prepared.path {
        return Err(stale_error(
            prepared,
            "the resolved destination path changed",
        ));
    }
    let current = capture_expected(&prepared.path)
        .map_err(|error| stale_error(prepared, &format!("destination is unsafe: {error}")))?;
    if current.0 != prepared.expected {
        return Err(stale_error(
            prepared,
            "the destination existence, type, length, modification identity, permissions, or content changed",
        ));
    }
    Ok(())
}

fn stale_error(prepared: &PreparedMutation, reason: &str) -> String {
    format!(
        "stale file state for {}: {reason}; nothing was written. Re-read the file and retry the mutation.",
        prepared.path.display()
    )
}

fn fingerprint(metadata: &std::fs::Metadata, sha256: [u8; 32]) -> FileFingerprint {
    #[cfg(unix)]
    use std::os::unix::fs::{MetadataExt, PermissionsExt};

    FileFingerprint {
        len: metadata.len(),
        modified_ns: metadata
            .modified()
            .ok()
            .and_then(|time| time.duration_since(std::time::UNIX_EPOCH).ok())
            .map(|duration| duration.as_nanos()),
        sha256,
        #[cfg(unix)]
        mode: Some(metadata.permissions().mode() & 0o777),
        #[cfg(not(unix))]
        mode: None,
        #[cfg(unix)]
        device: metadata.dev(),
        #[cfg(unix)]
        inode: metadata.ino(),
        #[cfg(unix)]
        changed: (metadata.ctime(), metadata.ctime_nsec()),
    }
}

fn create_temp_file(
    parent: &Path,
    destination: &Path,
    expected: &ExpectedFile,
) -> Result<(PathBuf, std::fs::File), String> {
    #[cfg(not(unix))]
    let _ = expected;
    let name = destination
        .file_name()
        .and_then(|value| value.to_str())
        .unwrap_or("mutation");
    for _ in 0..16 {
        let ordinal = TEMP_ORDINAL.fetch_add(1, Ordering::Relaxed);
        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let path = parent.join(format!(
            ".{name}.dext-tmp-{}-{stamp}-{ordinal}",
            std::process::id()
        ));
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            let mode = match expected {
                ExpectedFile::Regular(fingerprint) => fingerprint.mode.unwrap_or(0o600),
                ExpectedFile::Missing => 0o666,
            };
            options.mode(mode);
        }
        match options.open(&path) {
            Ok(file) => return Ok((path, file)),
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(error) => {
                return Err(format!(
                    "creating mutation temp in {}: {error}",
                    parent.display()
                ));
            }
        }
    }
    Err(format!(
        "could not allocate a unique mutation temp in {}",
        parent.display()
    ))
}

fn apply_preserved_permissions(
    file: &std::fs::File,
    expected: &ExpectedFile,
) -> Result<(), String> {
    #[cfg(unix)]
    if let ExpectedFile::Regular(fingerprint) = expected {
        use std::os::unix::fs::PermissionsExt;
        if let Some(mode) = fingerprint.mode {
            file.set_permissions(std::fs::Permissions::from_mode(mode & 0o777))
                .map_err(|error| format!("preserving destination permissions: {error}"))?;
        }
    }
    #[cfg(not(unix))]
    let _ = (file, expected);
    Ok(())
}

fn sync_parent_best_effort(parent: &Path) {
    #[cfg(unix)]
    if let Ok(directory) = std::fs::File::open(parent) {
        let _ = directory.sync_all();
    }
    #[cfg(not(unix))]
    let _ = parent;
}

fn render_match_locations(
    path: &Path,
    root: &Path,
    content: &str,
    old: &str,
    count: usize,
) -> String {
    let display = path.strip_prefix(root).unwrap_or(path).display();
    let mut output = format!(
        "old_string appears {count} times in {} — must be unique\n",
        path.display()
    );
    for (index, (byte_index, _)) in content
        .match_indices(old)
        .take(MATCH_DISPLAY_LIMIT)
        .enumerate()
    {
        let prefix = &content[..byte_index];
        let line = prefix.bytes().filter(|byte| *byte == b'\n').count() + 1;
        let line_start = prefix.rfind('\n').map_or(0, |position| position + 1);
        let column = content[line_start..byte_index].chars().count() + 1;
        let text = content[byte_index..]
            .split_once('\n')
            .map_or(&content[byte_index..], |(line, _)| line);
        let mut end = text.len().min(MATCH_LINE_MAX_BYTES);
        while !text.is_char_boundary(end) {
            end -= 1;
        }
        let suffix = if end < text.len() { "…" } else { "" };
        output.push_str(&format!(
            "match {}: {display}:{line}:{column}\n> {line}\t{}{suffix}\n",
            index + 1,
            &text[..end]
        ));
    }
    output
}

fn compute_preview(path: PathBuf, before: &str, after: &str, is_new_file: bool) -> MutationPreview {
    if before == after && !is_new_file {
        return MutationPreview {
            path,
            is_new_file: false,
            added: 0,
            removed: 0,
            diff: "(no changes)".to_string(),
            truncated: false,
        };
    }
    let diff = compute_simple_diff(before, after);
    MutationPreview {
        path,
        is_new_file,
        added: diff.added,
        removed: diff.removed,
        diff: diff.text,
        truncated: diff.truncated,
    }
}

#[derive(Clone, Copy)]
enum DiffLine<'a> {
    Context(&'a str),
    Added(&'a str),
    Removed(&'a str),
}

struct SimpleDiff {
    text: String,
    added: usize,
    removed: usize,
    truncated: bool,
}

fn compute_simple_diff(before: &str, after: &str) -> SimpleDiff {
    let before_lines = before.split_inclusive('\n');
    let after_lines = after.split_inclusive('\n');
    let common_prefix = before_lines
        .clone()
        .zip(after_lines.clone())
        .take_while(|(before, after)| before == after)
        .count();
    let before_count = before_lines.clone().count();
    let after_count = after_lines.clone().count();
    let max_suffix = before_count.min(after_count).saturating_sub(common_prefix);
    let common_suffix = before_lines
        .clone()
        .rev()
        .zip(after_lines.clone().rev())
        .take(max_suffix)
        .take_while(|(before, after)| before == after)
        .count();
    let removed = before_count - common_prefix - common_suffix;
    let added = after_count - common_prefix - common_suffix;
    let mut before_lines = before_lines;
    let prefix = common_prefix
        .checked_sub(1)
        .and_then(|n| before_lines.nth(n));
    let before_changed = before_lines.clone().take(removed);
    let after_changed = after_lines.skip(common_prefix).take(added);
    let suffix = (common_suffix != 0)
        .then(|| before_lines.nth(removed))
        .flatten();
    let missing_newline_from = if !after.is_empty()
        && !after.ends_with('\n')
        && (before.is_empty() || before.ends_with('\n'))
    {
        Some("new content")
    } else if !before.is_empty()
        && !before.ends_with('\n')
        && (after.is_empty() || after.ends_with('\n'))
    {
        Some("old content")
    } else {
        None
    };
    if removed + added > PREVIEW_DIFF_LINE_BUDGET {
        let mut diff = SimpleDiff {
            text: String::new(),
            added,
            removed,
            truncated: false,
        };
        if let Some(line) = prefix {
            push_preview_diff_line(&mut diff, ' ', line);
        }
        for line in before_changed {
            push_preview_diff_line(&mut diff, '-', line);
        }
        for line in after_changed {
            push_preview_diff_line(&mut diff, '+', line);
        }
        if let Some(line) = suffix {
            push_preview_diff_line(&mut diff, ' ', line);
        }
        push_missing_newline(&mut diff, missing_newline_from);
        finish_preview_diff(&mut diff);
        return diff;
    }
    let before_changed: Vec<_> = before_changed.collect();
    let after_changed: Vec<_> = after_changed.collect();
    let mut operations = myers_diff(&before_changed, &after_changed);
    if let Some(line) = prefix {
        operations.insert(0, DiffLine::Context(line));
    }
    if let Some(line) = suffix {
        operations.push(DiffLine::Context(line));
    }

    let mut diff = SimpleDiff {
        text: String::new(),
        added: operations
            .iter()
            .filter(|line| matches!(line, DiffLine::Added(_)))
            .count(),
        removed: operations
            .iter()
            .filter(|line| matches!(line, DiffLine::Removed(_)))
            .count(),
        truncated: false,
    };
    for (index, operation) in operations.iter().enumerate() {
        let changed = !matches!(operation, DiffLine::Context(_));
        let adjacent_to_change = operations
            .get(index.wrapping_sub(1))
            .is_some_and(|line| !matches!(line, DiffLine::Context(_)))
            || operations
                .get(index + 1)
                .is_some_and(|line| !matches!(line, DiffLine::Context(_)));
        if changed || adjacent_to_change {
            match operation {
                DiffLine::Context(line) => push_preview_diff_line(&mut diff, ' ', line),
                DiffLine::Added(line) => push_preview_diff_line(&mut diff, '+', line),
                DiffLine::Removed(line) => push_preview_diff_line(&mut diff, '-', line),
            }
        }
    }

    push_missing_newline(&mut diff, missing_newline_from);
    finish_preview_diff(&mut diff);
    diff
}

fn push_missing_newline(diff: &mut SimpleDiff, missing: Option<&str>) {
    if let Some(source) = missing {
        push_preview_diff_line(diff, '\\', &format!(" No newline at end of {source}"));
    }
}

fn push_preview_diff_line(diff: &mut SimpleDiff, prefix: char, line: &str) {
    let (line, ending) = if let Some(text) = line.strip_suffix("\r\n") {
        (text, " ␍")
    } else if let Some(text) = line.strip_suffix('\r') {
        (text, " ␍ (no LF)")
    } else {
        (line.strip_suffix('\n').unwrap_or(line), "")
    };
    let needed = prefix
        .len_utf8()
        .saturating_add(line.len())
        .saturating_add(ending.len())
        .saturating_add(1);
    let reserved_cap = PREVIEW_DIFF_CAP.saturating_sub(PREVIEW_TRUNCATION_MARKER.len() + 1);
    if !diff.truncated && diff.text.len().saturating_add(needed) > PREVIEW_DIFF_CAP {
        diff.truncated = true;
        trim_preview_diff_front_lines(&mut diff.text, reserved_cap.saturating_sub(needed));
    }
    let cap = if diff.truncated {
        reserved_cap
    } else {
        PREVIEW_DIFF_CAP
    };
    if diff.text.len().saturating_add(needed) > cap {
        diff.truncated = true;
        return;
    }
    diff.text.push(prefix);
    diff.text.push_str(line);
    diff.text.push_str(ending);
    diff.text.push('\n');
}

fn trim_preview_diff_front_lines(text: &mut String, max_bytes: usize) {
    if text.len() <= max_bytes {
        return;
    }
    let mut start = text.len().saturating_sub(max_bytes);
    while start < text.len() && !text.is_char_boundary(start) {
        start += 1;
    }
    let drain_end = text[start..]
        .find('\n')
        .map_or(text.len(), |index| start + index + 1);
    text.drain(..drain_end);
}

fn truncate_preview_diff_lines(text: &mut String, max_bytes: usize) {
    if text.len() <= max_bytes {
        return;
    }
    let mut boundary = max_bytes;
    while boundary > 0 && !text.is_char_boundary(boundary) {
        boundary -= 1;
    }
    let line_end = text[..boundary].rfind('\n').map_or(0, |index| index + 1);
    text.truncate(line_end);
}

fn finish_preview_diff(diff: &mut SimpleDiff) {
    if !diff.truncated {
        return;
    }
    let max_text = PREVIEW_DIFF_CAP.saturating_sub(PREVIEW_TRUNCATION_MARKER.len() + 1);
    truncate_preview_diff_lines(&mut diff.text, max_text);
    if !diff.text.is_empty() && !diff.text.ends_with('\n') {
        diff.text.push('\n');
    }
    diff.text.push_str(PREVIEW_TRUNCATION_MARKER);
}

fn myers_diff<'a>(before: &[&'a str], after: &[&'a str]) -> Vec<DiffLine<'a>> {
    let max = before.len().saturating_add(after.len());
    if max == 0 {
        return Vec::new();
    }
    let offset = max as isize;
    let mut frontier = vec![0isize; max.saturating_mul(2).saturating_add(1)];
    let mut trace = Vec::new();
    let mut distance = 0usize;

    'search: for d in 0..=max {
        trace.push(frontier.clone());
        for diagonal in (-(d as isize)..=d as isize).step_by(2) {
            let index = (offset + diagonal) as usize;
            let mut x = if diagonal == -(d as isize)
                || (diagonal != d as isize && frontier[index - 1] < frontier[index + 1])
            {
                frontier[index + 1]
            } else {
                frontier[index - 1] + 1
            };
            let mut y = x - diagonal;
            while x < before.len() as isize
                && y < after.len() as isize
                && before[x as usize] == after[y as usize]
            {
                x += 1;
                y += 1;
            }
            frontier[index] = x;
            if x == before.len() as isize && y == after.len() as isize {
                distance = d;
                break 'search;
            }
        }
    }

    let mut x = before.len() as isize;
    let mut y = after.len() as isize;
    let mut reversed = Vec::with_capacity(max);
    for d in (1..=distance).rev() {
        let frontier = &trace[d];
        let diagonal = x - y;
        let index = (offset + diagonal) as usize;
        let previous_diagonal = if diagonal == -(d as isize)
            || (diagonal != d as isize && frontier[index - 1] < frontier[index + 1])
        {
            diagonal + 1
        } else {
            diagonal - 1
        };
        let previous_x = frontier[(offset + previous_diagonal) as usize];
        let previous_y = previous_x - previous_diagonal;
        while x > previous_x && y > previous_y {
            reversed.push(DiffLine::Context(before[(x - 1) as usize]));
            x -= 1;
            y -= 1;
        }
        if x == previous_x {
            reversed.push(DiffLine::Added(after[(y - 1) as usize]));
            y -= 1;
        } else {
            reversed.push(DiffLine::Removed(before[(x - 1) as usize]));
            x -= 1;
        }
    }
    while x > 0 && y > 0 {
        reversed.push(DiffLine::Context(before[(x - 1) as usize]));
        x -= 1;
        y -= 1;
    }
    while x > 0 {
        reversed.push(DiffLine::Removed(before[(x - 1) as usize]));
        x -= 1;
    }
    while y > 0 {
        reversed.push(DiffLine::Added(after[(y - 1) as usize]));
        y -= 1;
    }
    reversed.reverse();
    reversed
}

#[cfg(test)]
pub(crate) fn preview_write_file(
    root: &Path,
    path: &str,
    content: &str,
) -> Result<MutationPreview, String> {
    Ok(prepare_write_file(root, path, content)?.preview())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn preview_counts_line_ending_changes_and_bounds_ambiguous_match_samples() {
        let diff = compute_simple_diff("first\r\nsecond\n", "first\nsecond\n");
        assert_eq!((diff.added, diff.removed), (1, 1));
        assert!(diff.text.contains("-first ␍\n+first\n"), "{}", diff.text);
        assert!(!diff.text.contains("No newline"), "{}", diff.text);
        let source = "é".repeat(16_384);
        let output =
            render_match_locations(Path::new("test"), Path::new("."), &source, "é", 16_384);
        assert!(
            output.len() < 2048,
            "sample output had {} bytes",
            output.len()
        );
        assert!(output.contains('…'));
    }

    #[test]
    fn oversized_and_non_text_mutations_fail_before_preview() -> std::io::Result<()> {
        let temp = crate::sandbox::PrivateScratch::create().map_err(std::io::Error::other)?;
        let root = temp.path.canonicalize()?;
        let target = root.join("target");
        std::fs::File::create(&target)?.set_len(MUTATION_MAX_BYTES as u64 + 1)?;
        let error = prepare_write_file(&root, "target", "replacement").unwrap_err();
        assert!(error.contains("byte limit"), "{error}");
        std::fs::write(&target, [0xff])?;
        let error = prepare_write_file(&root, "target", "replacement").unwrap_err();
        assert!(error.contains("UTF-8"), "{error}");
        std::fs::write(&target, "a".repeat(8192))?;
        let error = prepare_multi_edit(
            &root,
            "target",
            &[MultiEdit {
                old_string: "a".into(),
                new_string: "b".repeat(4096),
                replace_all: true,
            }],
        )
        .unwrap_err();
        assert!(error.contains("byte limit"), "{error}");
        assert_eq!(std::fs::metadata(&target)?.len(), 8192);
        Ok(())
    }

    #[test]
    fn multi_edit_rejects_empty_and_edit_reports_mismatch_hints() -> std::io::Result<()> {
        let temp = crate::sandbox::PrivateScratch::create().map_err(std::io::Error::other)?;
        let root = temp.path.canonicalize()?;
        let target = root.join("sample.rs");
        std::fs::write(&target, "fn alpha() {\r\n    let x = 1;\r\n}\r\n")?;

        let err = prepare_multi_edit(&root, "sample.rs", &[]).unwrap_err();
        assert!(err.contains("at least one edit"), "{err}");

        let err = prepare_multi_edit(
            &root,
            "sample.rs",
            &[MultiEdit {
                old_string: String::new(),
                new_string: "X".into(),
                replace_all: true,
            }],
        )
        .unwrap_err();
        assert!(err.contains("must not be empty"), "{err}");

        let crlf_err =
            prepare_edit_file(&root, "sample.rs", "fn alpha() {\n    let x = 1;\n}", "x")
                .unwrap_err();
        assert!(crlf_err.contains("old_string not found"), "{crlf_err}");
        assert!(crlf_err.contains("line-ending mismatch"), "{crlf_err}");

        let indent_err =
            prepare_edit_file(&root, "sample.rs", "  let x = 1;\r\n  bad", "x").unwrap_err();
        assert!(indent_err.contains("L2"), "{indent_err}");
        Ok(())
    }
}
