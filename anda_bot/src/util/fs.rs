use anda_core::BoxError;
use std::io;
use std::path::Path;

/// Writes `content` to `path` via an owner-only (`0600`) temp file in the same
/// directory and atomic rename, cleaning up the temp file on error. When `sync`
/// is true, fsyncs the temp file before renaming so a power loss cannot leave a
/// truncated file.
pub async fn write_file_atomically(
    path: &Path,
    content: &[u8],
    sync: bool,
) -> Result<(), BoxError> {
    use tokio::io::AsyncWriteExt;

    let file_name = path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("file");
    let temp_path = path.with_file_name(format!(".{file_name}.{}.tmp", ic_auth_types::Xid::new()));

    let result = async {
        let mut options = tokio::fs::OpenOptions::new();
        options.create_new(true).write(true);
        #[cfg(unix)]
        options.mode(0o600);
        let mut file = options.open(&temp_path).await?;
        file.write_all(content).await?;
        // Tokio may still be writing the last buffer on a blocking thread.
        // Wait for its result before publishing the file, even without fsync.
        file.flush().await?;
        if sync {
            file.sync_all().await?;
        }
        drop(file);
        tokio::fs::rename(&temp_path, path).await
    }
    .await;

    if result.is_err() {
        let _ = tokio::fs::remove_file(&temp_path).await;
    }
    Ok(result?)
}

#[tokio::test]
async fn atomic_replacement_is_readable_on_return_with_or_without_sync() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("state.json");
    for sync in [true, false] {
        let bytes = vec![u8::from(sync); 1024 * 1024];
        write_file_atomically(&path, &bytes, sync).await.unwrap();
        assert!(std::fs::read(&path).unwrap() == bytes);
    }
    assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);
}

/// Tightens a secrets-bearing file (config.yaml, backups, …) to owner-only
/// access (0600).
pub fn restrict_secret_file_permissions(path: &Path) -> io::Result<()> {
    restrict_to_owner(path, 0o600)
}

/// Tightens a secrets-bearing directory (mcp_credentials/, …) to owner-only
/// access (0700).
pub fn restrict_secret_dir_permissions(path: &Path) -> io::Result<()> {
    restrict_to_owner(path, 0o700)
}

/// Sets `mode` when `path` has any group/other bits. No-op otherwise, so
/// repeated calls on startup are cheap.
#[cfg(unix)]
fn restrict_to_owner(path: &Path, mode: u32) -> io::Result<()> {
    use std::os::unix::fs::PermissionsExt;

    let mut permissions = std::fs::metadata(path)?.permissions();
    if permissions.mode() & 0o077 != 0 {
        permissions.set_mode(mode);
        std::fs::set_permissions(path, permissions)?;
    }
    Ok(())
}

/// Windows ACLs default to per-user profile protection under the home
/// directory; there is no direct mode-bits equivalent to tighten.
#[cfg(not(unix))]
fn restrict_to_owner(_path: &Path, _mode: u32) -> io::Result<()> {
    Ok(())
}

/// Reduces an untrusted name (an IM attachment file name, a message id, a URL
/// segment) to a single path component that is safe to join onto a directory.
///
/// Keeps alphanumerics in any script (so `报告.pdf` keeps its name and
/// extension), `.`, `-` and `_`; every other character — path separators,
/// `..`, spaces, control and formatting characters included — collapses into
/// a single `_`. The result is capped at about 96 bytes (whole characters
/// only) and stripped of leading/trailing `.`, `-` and `_`, so a sanitized
/// name is never `.` or `..`.
///
/// `fallback` is returned verbatim when nothing usable survives, so pass a
/// literal. Passing `""` is the deliberate way to ask for "no usable
/// component" and does return an empty string — `stored_attachment_name`
/// relies on that; every other caller should pass a non-empty default.
pub fn sanitize_path_component(value: &str, fallback: &str) -> String {
    let mut sanitized = String::with_capacity(value.len().min(96));
    for ch in value.trim().chars() {
        if ch.is_alphanumeric() || matches!(ch, '.' | '-' | '_') {
            sanitized.push(ch);
        } else if !sanitized.ends_with('_') {
            sanitized.push('_');
        }
        if sanitized.len() >= 96 {
            break;
        }
    }

    let sanitized = sanitized.trim_matches(['.', '-', '_']).to_string();
    if sanitized.is_empty() {
        fallback.to_string()
    } else {
        sanitized
    }
}

#[cfg(test)]
mod path_component_tests {
    use super::sanitize_path_component;

    #[test]
    fn keeps_safe_ascii_and_collapses_separators() {
        assert_eq!(
            sanitize_path_component(" report-01.json ", "fallback"),
            "report-01.json"
        );
        assert_eq!(
            sanitize_path_component("hello world.txt", "media.bin"),
            "hello_world.txt"
        );
        assert_eq!(
            sanitize_path_component("../奇怪 文件?.png", "fallback"),
            "奇怪_文件_.png"
        );
        assert_eq!(sanitize_path_component("报告.pdf", "fallback"), "报告.pdf");
        assert_eq!(sanitize_path_component("a/../b", "fallback"), "a_.._b");
        // A right-to-left override cannot disguise the extension.
        assert_eq!(
            sanitize_path_component("\u{202e}gpj.exe", "fallback"),
            "gpj.exe"
        );
    }

    #[test]
    fn traversal_and_unusable_names_fall_back() {
        assert_eq!(sanitize_path_component("../../", "media.bin"), "media.bin");
        assert_eq!(
            sanitize_path_component("***", "fallback.bin"),
            "fallback.bin"
        );
        assert_eq!(sanitize_path_component("", "fallback.bin"), "fallback.bin");
        // `stored_attachment_name` passes an empty fallback to mean "no usable
        // component" and branches on the empty result.
        assert_eq!(sanitize_path_component("***", ""), "");
    }

    #[test]
    fn long_names_are_capped() {
        assert_eq!(
            sanitize_path_component(&"a".repeat(128), "fallback"),
            "a".repeat(96)
        );
        // Multi-byte characters are never split.
        assert_eq!(
            sanitize_path_component(&"文".repeat(64), "fallback"),
            "文".repeat(32)
        );
    }
}

// Every test here exercises the Unix permission-bit path; the Windows
// implementation is a no-op, so the whole module is Unix-only.
#[cfg(all(test, unix))]
mod tests {
    use super::*;

    #[test]
    fn restrict_secret_file_permissions_removes_group_and_other_bits() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.yaml");
        std::fs::write(&path, "model:\n").unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();

        restrict_secret_file_permissions(&path).unwrap();

        let mode = std::fs::metadata(&path).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);

        // Idempotent on an already-tight file.
        restrict_secret_file_permissions(&path).unwrap();
        let mode = std::fs::metadata(&path).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
    }

    #[test]
    fn restrict_secret_dir_permissions_removes_group_and_other_bits() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("credentials");
        std::fs::create_dir(&path).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();

        restrict_secret_dir_permissions(&path).unwrap();

        let mode = std::fs::metadata(&path).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o700);
    }

    // The Windows no-op returns Ok(()) even for a missing path, so expecting
    // an error here is Unix-only (see the module cfg above).
    #[test]
    fn restrict_secret_file_permissions_errors_on_missing_file() {
        let dir = tempfile::tempdir().unwrap();
        let missing = dir.path().join("missing.yaml");
        assert!(restrict_secret_file_permissions(&missing).is_err());
    }
}
