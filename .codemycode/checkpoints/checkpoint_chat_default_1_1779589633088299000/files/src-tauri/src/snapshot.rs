use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

const MAX_FILE_BYTES: u64 = 2 * 1024 * 1024;
const MAX_TOTAL_BYTES: u64 = 100 * 1024 * 1024;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SnapshotFile {
    pub relative_path: String,
    pub byte_count: u64,
    pub sha256: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SnapshotManifest {
    pub id: String,
    pub created_at_unix: u64,
    pub files: Vec<SnapshotFile>,
    pub skipped: Vec<String>,
}

#[derive(Debug, Clone)]
pub struct SnapshotResult {
    pub id: String,
    pub path: PathBuf,
    pub file_count: i64,
    pub byte_count: i64,
}

fn now_nanos() -> u128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_nanos())
        .unwrap_or_default()
}

fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs())
        .unwrap_or_default()
}

fn should_skip_name(name: &str) -> bool {
    matches!(
        name,
        ".git"
            | ".codemycode"
            | "node_modules"
            | "target"
            | "dist"
            | "build"
            | ".next"
            | ".cache"
            | ".DS_Store"
    )
}

fn workspace_root(workspace: &Path) -> Result<PathBuf, String> {
    workspace
        .canonicalize()
        .map_err(|e| format!("Failed to resolve workspace path: {}", e))
}

fn relative_path(root: &Path, path: &Path) -> Result<String, String> {
    path.strip_prefix(root)
        .map_err(|_| "Path is outside the workspace.".to_string())
        .map(|path| path.to_string_lossy().replace('\\', "/"))
}

fn collect_files(root: &Path, current: &Path, files: &mut Vec<PathBuf>) -> Result<(), String> {
    let entries =
        fs::read_dir(current).map_err(|e| format!("Failed to read workspace directory: {}", e))?;

    for entry in entries {
        let entry = entry.map_err(|e| e.to_string())?;
        let path = entry.path();
        let name = entry.file_name().to_string_lossy().to_string();
        if should_skip_name(&name) {
            continue;
        }

        if path.is_dir() {
            collect_files(root, &path, files)?;
        } else if path.is_file() {
            let canonical = path
                .canonicalize()
                .map_err(|e| format!("Failed to resolve file path: {}", e))?;
            if canonical.starts_with(root) {
                files.push(canonical);
            }
        }
    }

    Ok(())
}

fn copy_file(src: &Path, dst: &Path) -> Result<u64, String> {
    if let Some(parent) = dst.parent() {
        fs::create_dir_all(parent)
            .map_err(|e| format!("Failed to create snapshot directory: {}", e))?;
    }
    fs::copy(src, dst).map_err(|e| format!("Failed to copy snapshot file: {}", e))
}

fn sha256_hex(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    digest.iter().map(|byte| format!("{:02x}", byte)).collect()
}

pub fn create_checkpoint(
    workspace: &Path,
    chat_id: &str,
    turn_id: i64,
    kind: &str,
) -> Result<SnapshotResult, String> {
    let root = workspace_root(workspace)?;
    let id = format!("checkpoint_{}_{}_{}", chat_id, turn_id, now_nanos());
    let checkpoint_dir = root.join(".codemycode").join("checkpoints").join(&id);
    let files_dir = checkpoint_dir.join("files");
    fs::create_dir_all(&files_dir)
        .map_err(|e| format!("Failed to create checkpoint directory: {}", e))?;

    let mut workspace_files = Vec::new();
    collect_files(&root, &root, &mut workspace_files)?;
    workspace_files.sort();

    let mut manifest = SnapshotManifest {
        id: id.clone(),
        created_at_unix: now_secs(),
        files: Vec::new(),
        skipped: Vec::new(),
    };
    let mut total_bytes = 0u64;

    for file in workspace_files {
        let metadata =
            fs::metadata(&file).map_err(|e| format!("Failed to read file metadata: {}", e))?;
        let rel = relative_path(&root, &file)?;

        if metadata.len() > MAX_FILE_BYTES {
            manifest
                .skipped
                .push(format!("{}: file over {} bytes", rel, MAX_FILE_BYTES));
            continue;
        }
        if total_bytes.saturating_add(metadata.len()) > MAX_TOTAL_BYTES {
            manifest.skipped.push(format!(
                "{}: snapshot total over {} bytes",
                rel, MAX_TOTAL_BYTES
            ));
            continue;
        }

        let bytes =
            fs::read(&file).map_err(|e| format!("Failed to read file for checkpoint: {}", e))?;
        let target = files_dir.join(&rel);
        copy_file(&file, &target)?;
        total_bytes = total_bytes.saturating_add(metadata.len());
        manifest.files.push(SnapshotFile {
            relative_path: rel,
            byte_count: metadata.len(),
            sha256: sha256_hex(&bytes),
        });
    }

    let manifest_json = serde_json::to_string_pretty(&manifest)
        .map_err(|e| format!("Failed to serialize checkpoint manifest: {}", e))?;
    fs::write(checkpoint_dir.join("manifest.json"), manifest_json)
        .map_err(|e| format!("Failed to write checkpoint manifest: {}", e))?;
    fs::write(checkpoint_dir.join("kind.txt"), kind)
        .map_err(|e| format!("Failed to write checkpoint metadata: {}", e))?;

    Ok(SnapshotResult {
        id,
        path: checkpoint_dir,
        file_count: manifest.files.len() as i64,
        byte_count: total_bytes as i64,
    })
}

pub fn restore_checkpoint(workspace: &Path, checkpoint_path: &Path) -> Result<(), String> {
    let root = workspace_root(workspace)?;
    let checkpoint_dir = checkpoint_path
        .canonicalize()
        .map_err(|e| format!("Failed to resolve checkpoint path: {}", e))?;
    let codemycode_dir = root
        .join(".codemycode")
        .canonicalize()
        .map_err(|e| format!("Failed to resolve .codemycode directory: {}", e))?;
    if !checkpoint_dir.starts_with(&codemycode_dir) {
        return Err("Checkpoint path is outside the workspace snapshot store.".to_string());
    }

    let manifest_path = checkpoint_dir.join("manifest.json");
    let manifest_text = fs::read_to_string(&manifest_path)
        .map_err(|e| format!("Failed to read checkpoint manifest: {}", e))?;
    let manifest: SnapshotManifest = serde_json::from_str(&manifest_text)
        .map_err(|e| format!("Failed to parse checkpoint manifest: {}", e))?;

    let mut expected: HashSet<String> = manifest
        .files
        .iter()
        .map(|file| file.relative_path.clone())
        .collect();
    for skipped in &manifest.skipped {
        if let Some((path, _reason)) = skipped.split_once(':') {
            expected.insert(path.to_string());
        }
    }

    let mut current_files = Vec::new();
    collect_files(&root, &root, &mut current_files)?;
    for current in current_files {
        let rel = relative_path(&root, &current)?;
        if !expected.contains(&rel) {
            fs::remove_file(&current)
                .map_err(|e| format!("Failed to remove file during checkpoint restore: {}", e))?;
        }
    }

    for file in manifest.files {
        let source = checkpoint_dir.join("files").join(&file.relative_path);
        let target = root.join(&file.relative_path);
        let bytes =
            fs::read(&source).map_err(|e| format!("Failed to read checkpoint file: {}", e))?;
        let found_hash = sha256_hex(&bytes);
        if found_hash != file.sha256 {
            return Err(format!(
                "Checkpoint file hash mismatch: {}",
                file.relative_path
            ));
        }
        if let Some(parent) = target.parent() {
            fs::create_dir_all(parent)
                .map_err(|e| format!("Failed to create restored file directory: {}", e))?;
        }
        fs::write(&target, bytes)
            .map_err(|e| format!("Failed to restore checkpoint file: {}", e))?;
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{create_checkpoint, restore_checkpoint};
    use std::fs;

    fn temp_workspace(name: &str) -> std::path::PathBuf {
        std::env::temp_dir().join(format!(
            "codemycode-snapshot-{}-{}",
            name,
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ))
    }

    #[test]
    fn checkpoint_restores_files_and_removes_new_files() {
        let root = temp_workspace("restore");
        fs::create_dir_all(root.join("src")).unwrap();
        fs::write(root.join("src/app.txt"), "one").unwrap();

        let checkpoint = create_checkpoint(&root, "chat", 1, "after").unwrap();
        fs::write(root.join("src/app.txt"), "two").unwrap();
        fs::write(root.join("src/extra.txt"), "extra").unwrap();

        restore_checkpoint(&root, &checkpoint.path).unwrap();

        assert_eq!(fs::read_to_string(root.join("src/app.txt")).unwrap(), "one");
        assert!(!root.join("src/extra.txt").exists());

        fs::remove_dir_all(root).unwrap();
    }
}
