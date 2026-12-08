use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::HashSet;
use std::fs;
use std::path::{Component, Path, PathBuf};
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
    is_sensitive_name(name)
        || matches!(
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

fn is_sensitive_name(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    if matches!(
        lower.as_str(),
        ".env.example" | ".env.sample" | ".env.template"
    ) {
        return false;
    }
    lower == ".env"
        || lower.starts_with(".env.")
        || matches!(
            lower.as_str(),
            ".netrc"
                | ".npmrc"
                | ".pypirc"
                | "credentials"
                | "credentials.json"
                | "secrets.json"
                | "secrets.yml"
                | "secrets.yaml"
                | "id_rsa"
                | "id_ed25519"
        )
        || ["pem", "key", "p12", "pfx"]
            .iter()
            .any(|extension| lower.ends_with(&format!(".{}", extension)))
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

fn validate_snapshot_relative_path(relative_path: &str) -> Result<(), String> {
    if relative_path.trim().is_empty() {
        return Err("Snapshot path cannot be empty.".to_string());
    }
    let path = Path::new(relative_path);
    if path.is_absolute() {
        return Err("Snapshot path cannot be absolute.".to_string());
    }
    if path.components().any(|component| {
        matches!(
            component,
            Component::ParentDir | Component::RootDir | Component::Prefix(_)
        )
    }) {
        return Err(format!("Snapshot path is not safe: {}", relative_path));
    }
    Ok(())
}

fn checkpoint_dir(workspace: &Path, checkpoint_path: &Path) -> Result<PathBuf, String> {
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
    Ok(checkpoint_dir)
}

fn read_manifest(checkpoint_dir: &Path) -> Result<SnapshotManifest, String> {
    let manifest_path = checkpoint_dir.join("manifest.json");
    let manifest_text = fs::read_to_string(&manifest_path)
        .map_err(|e| format!("Failed to read checkpoint manifest: {}", e))?;
    let manifest: SnapshotManifest = serde_json::from_str(&manifest_text)
        .map_err(|e| format!("Failed to parse checkpoint manifest: {}", e))?;
    for file in &manifest.files {
        validate_snapshot_relative_path(&file.relative_path)?;
    }
    Ok(manifest)
}

fn collect_files(root: &Path, current: &Path, files: &mut Vec<PathBuf>) -> Result<(), String> {
    let entries =
        fs::read_dir(current).map_err(|e| format!("Failed to read workspace directory: {}", e))?;

    for entry in entries {
        let entry = entry.map_err(|e| e.to_string())?;
        let path = entry.path();
        let name = entry.file_name().to_string_lossy().to_string();
        let file_type = entry
            .file_type()
            .map_err(|e| format!("Failed to inspect workspace entry: {}", e))?;
        if should_skip_name(&name) || file_type.is_symlink() {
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
    // Chat ids are user-controlled at the IPC boundary. Keep them out of filesystem path
    // components even when the database originated in an older, less strict version.
    let chat_digest = sha256_hex(chat_id.as_bytes());
    let id = format!(
        "checkpoint_{}_{}_{}",
        &chat_digest[..16],
        turn_id,
        now_nanos()
    );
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
    let checkpoint_dir = checkpoint_dir(workspace, checkpoint_path)?;
    let manifest = read_manifest(&checkpoint_dir)?;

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

pub fn list_checkpoint_files(
    workspace: &Path,
    checkpoint_path: &Path,
) -> Result<Vec<SnapshotFile>, String> {
    let checkpoint_dir = checkpoint_dir(workspace, checkpoint_path)?;
    let mut files = read_manifest(&checkpoint_dir)?.files;
    files.sort_by(|a, b| a.relative_path.cmp(&b.relative_path));
    Ok(files)
}

pub fn restore_checkpoint_file(
    workspace: &Path,
    checkpoint_path: &Path,
    relative_path: &str,
) -> Result<(), String> {
    validate_snapshot_relative_path(relative_path)?;
    let root = workspace_root(workspace)?;
    let checkpoint_dir = checkpoint_dir(workspace, checkpoint_path)?;
    let manifest = read_manifest(&checkpoint_dir)?;
    let file = manifest
        .files
        .into_iter()
        .find(|file| file.relative_path == relative_path)
        .ok_or_else(|| format!("File is not present in checkpoint: {}", relative_path))?;

    let source = checkpoint_dir.join("files").join(&file.relative_path);
    let bytes = fs::read(&source).map_err(|e| format!("Failed to read checkpoint file: {}", e))?;
    let found_hash = sha256_hex(&bytes);
    if found_hash != file.sha256 {
        return Err(format!(
            "Checkpoint file hash mismatch: {}",
            file.relative_path
        ));
    }

    let target = root.join(&file.relative_path);
    if let Some(parent) = target.parent() {
        fs::create_dir_all(parent)
            .map_err(|e| format!("Failed to create restored file directory: {}", e))?;
    }
    fs::write(&target, bytes).map_err(|e| format!("Failed to restore checkpoint file: {}", e))?;
    Ok(())
}

pub fn delete_workspace_file(workspace: &Path, relative_path: &str) -> Result<(), String> {
    validate_snapshot_relative_path(relative_path)?;
    let root = workspace_root(workspace)?;
    let target = root.join(relative_path);
    if !target.exists() {
        return Ok(());
    }
    let canonical = target
        .canonicalize()
        .map_err(|e| format!("Failed to resolve workspace file: {}", e))?;
    if !canonical.starts_with(&root) {
        return Err("Refusing to delete a file outside the workspace.".to_string());
    }
    if canonical.is_dir() {
        return Err("Refusing to delete a directory during file restore.".to_string());
    }
    fs::remove_file(canonical).map_err(|e| format!("Failed to delete workspace file: {}", e))
}

#[cfg(test)]
mod tests {
    use super::{
        create_checkpoint, delete_workspace_file, list_checkpoint_files, restore_checkpoint,
        restore_checkpoint_file,
    };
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

    #[test]
    fn checkpoint_never_uses_a_chat_identifier_as_a_path_component() {
        let root = temp_workspace("opaque-chat-id");
        fs::create_dir_all(root.join("src")).unwrap();
        fs::write(root.join("src/app.txt"), "safe").unwrap();

        let checkpoint = create_checkpoint(&root, "../../escaped", 1, "after").unwrap();
        let checkpoints_root = root.join(".codemycode/checkpoints").canonicalize().unwrap();
        let checkpoint_path = checkpoint.path.canonicalize().unwrap();

        assert!(checkpoint_path.starts_with(checkpoints_root));
        assert!(!checkpoint.id.contains(".."));
        assert!(!checkpoint.id.contains('/'));

        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn checkpoint_restores_one_file_without_removing_other_changes() {
        let root = temp_workspace("single-file-restore");
        fs::create_dir_all(root.join("src")).unwrap();
        fs::write(root.join("src/app.txt"), "one").unwrap();
        fs::write(root.join("src/keep.txt"), "keep").unwrap();

        let checkpoint = create_checkpoint(&root, "chat", 1, "after").unwrap();
        fs::write(root.join("src/app.txt"), "two").unwrap();
        fs::write(root.join("src/keep.txt"), "changed").unwrap();
        fs::write(root.join("src/extra.txt"), "extra").unwrap();

        let files = list_checkpoint_files(&root, &checkpoint.path).unwrap();
        assert!(files.iter().any(|file| file.relative_path == "src/app.txt"));

        restore_checkpoint_file(&root, &checkpoint.path, "src/app.txt").unwrap();

        assert_eq!(fs::read_to_string(root.join("src/app.txt")).unwrap(), "one");
        assert_eq!(
            fs::read_to_string(root.join("src/keep.txt")).unwrap(),
            "changed"
        );
        assert_eq!(
            fs::read_to_string(root.join("src/extra.txt")).unwrap(),
            "extra"
        );

        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn checkpoint_delete_workspace_file_is_scoped_to_workspace() {
        let root = temp_workspace("delete-one-file");
        fs::create_dir_all(root.join("src")).unwrap();
        fs::write(root.join("src/generated.txt"), "generated").unwrap();

        delete_workspace_file(&root, "src/generated.txt").unwrap();

        assert!(!root.join("src/generated.txt").exists());
        assert!(delete_workspace_file(&root, "../outside.txt").is_err());

        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn checkpoint_excludes_common_secret_files_but_keeps_templates() {
        let root = temp_workspace("secret-exclusion");
        fs::create_dir_all(root.join("config")).unwrap();
        fs::write(root.join(".env"), "TOKEN=real-secret").unwrap();
        fs::write(root.join(".env.example"), "TOKEN=example").unwrap();
        fs::write(root.join("config/private.pem"), "private-key").unwrap();
        fs::write(root.join("config/app.toml"), "safe=true").unwrap();

        let checkpoint = create_checkpoint(&root, "chat", 1, "after").unwrap();
        let files = list_checkpoint_files(&root, &checkpoint.path).unwrap();
        let names = files
            .iter()
            .map(|file| file.relative_path.as_str())
            .collect::<Vec<_>>();

        assert!(!names.contains(&".env"));
        assert!(!names.contains(&"config/private.pem"));
        assert!(names.contains(&".env.example"));
        assert!(names.contains(&"config/app.toml"));

        fs::remove_dir_all(root).unwrap();
    }
}
