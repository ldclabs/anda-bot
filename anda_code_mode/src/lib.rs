//! Isolated Python Code Mode tool orchestrator and local shell command risk classifier.

pub mod shell_policy;

#[cfg(feature = "python")]
mod code_mode;
#[cfg(feature = "python")]
pub use code_mode::*;

#[cfg(feature = "python")]
pub(crate) fn hash(bytes: &[u8]) -> String {
    use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
    use sha3::{Digest, Sha3_384};
    URL_SAFE_NO_PAD.encode(Sha3_384::digest(bytes))
}

#[cfg(feature = "python")]
pub(crate) async fn write_file_atomically(
    path: &std::path::Path,
    content: &[u8],
    sync: bool,
) -> Result<(), anda_core::BoxError> {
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
