use std::fs;
use std::io;
use std::path::{Component, Path, PathBuf};

pub const MAX_TEXT_FILE_BYTES: u64 = 2 * 1024 * 1024;
pub const MAX_MEMORY_BYTES: usize = 64 * 1024;

const HIDDEN_DIRECTORY_NAMES: &[&str] = &[
    ".git",
    ".hg",
    ".svn",
    ".relay",
    "node_modules",
    ".next",
    ".nuxt",
    ".venv",
    "venv",
    "__pycache__",
];

/// Usually generated output, but also legitimate source folder names
/// (`src/build`, `docs/dist`). Callers decide with git's ignore rules.
const OUTPUT_DIRECTORY_NAMES: &[&str] = &["target", "dist", "build"];

pub fn is_link_or_reparse_point(path: &Path) -> Result<bool, String> {
    let metadata = fs::symlink_metadata(path)
        .map_err(|error| format!("Could not inspect project path: {error}"))?;
    if metadata.file_type().is_symlink() {
        return Ok(true);
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        use windows_sys::Win32::Storage::FileSystem::FILE_ATTRIBUTE_REPARSE_POINT;
        if metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Canonicalize a folder selected by the user. The final directory itself must
/// be a real directory rather than a symlink or Windows reparse point.
pub fn canonicalize_selected_root(path: &Path) -> Result<PathBuf, String> {
    if !path.is_absolute() {
        return Err("Choose an absolute project folder path".into());
    }
    if is_link_or_reparse_point(path)? {
        return Err("The selected project folder cannot be a symbolic link or reparse point".into());
    }
    let canonical = fs::canonicalize(path)
        .map_err(|error| format!("Could not open that project folder: {error}"))?;
    if !canonical.is_dir() {
        return Err("The selected project path is not a folder".into());
    }
    Ok(canonical)
}

/// Verify a path already stored as the canonical project root. Comparing the
/// canonical target with the stored value detects a replaced parent link or a
/// moved folder instead of silently retargeting the project ID.
pub fn verify_registered_root(path: &Path) -> Result<PathBuf, String> {
    if is_link_or_reparse_point(path)? {
        return Err("The active project folder was replaced by a symbolic link or reparse point".into());
    }
    let canonical = fs::canonicalize(path)
        .map_err(|error| format!("The active project folder is unavailable: {error}"))?;
    if !canonical.is_dir() {
        return Err("The active project path is not a folder".into());
    }
    #[cfg(windows)]
    let same_path = canonical
        .to_string_lossy()
        .eq_ignore_ascii_case(&path.to_string_lossy());
    #[cfg(not(windows))]
    let same_path = canonical == path;
    if !same_path {
        return Err("The active project folder moved or changed. Reopen it to confirm its new location.".into());
    }
    Ok(canonical)
}

/// Resolve a project-relative path without following symlinks. The project root is
/// canonicalized separately from user input so a UI-supplied path can never widen scope.
pub fn resolve_project_path(
    root: &Path,
    relative: &str,
    allow_missing_final: bool,
) -> Result<PathBuf, String> {
    if relative.trim().is_empty() {
        return Err("A project-relative file path is required".into());
    }
    if relative.contains('\0') {
        return Err("The path contains an invalid character".into());
    }

    let supplied = Path::new(relative);
    if supplied.is_absolute() {
        return Err("Absolute paths are outside the active project".into());
    }

    let mut parts = Vec::new();
    for component in supplied.components() {
        match component {
            Component::Normal(value) => parts.push(value.to_os_string()),
            Component::CurDir => {}
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => {
                return Err("Parent and absolute path segments are not allowed".into());
            }
        }
    }
    if parts.is_empty() {
        return Err("The project root is not a file".into());
    }

    let canonical_root = verify_registered_root(root)?;
    let mut cursor = canonical_root.clone();
    for (index, part) in parts.iter().enumerate() {
        cursor.push(part);
        let is_final = index + 1 == parts.len();
        match fs::symlink_metadata(&cursor) {
            Ok(metadata) => {
                if metadata.file_type().is_symlink() {
                    return Err("This action does not follow symbolic links".into());
                }
                #[cfg(windows)]
                {
                    use std::os::windows::fs::MetadataExt;
                    use windows_sys::Win32::Storage::FileSystem::FILE_ATTRIBUTE_REPARSE_POINT;
                    if metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
                        return Err("This action does not follow reparse points".into());
                    }
                }
                if !is_final && !metadata.is_dir() {
                    return Err("A path segment is not a directory".into());
                }
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound && is_final && allow_missing_final => {
                // The parent segments were already checked and must exist.
            }
            Err(error) => return Err(format!("Could not access project path: {error}")),
        }
    }

    if !cursor.starts_with(&canonical_root) {
        return Err("The path is outside the active project".into());
    }
    if cursor.exists() {
        let canonical_target = fs::canonicalize(&cursor)
            .map_err(|error| format!("Could not resolve project path: {error}"))?;
        if !canonical_target.starts_with(&canonical_root) {
            return Err("The path resolves outside the active project".into());
        }
    }
    Ok(cursor)
}

pub fn should_hide_relative_path(relative: &Path) -> bool {
    let components: Vec<String> = relative
        .components()
        .filter_map(|component| match component {
            Component::Normal(value) => Some(value.to_string_lossy().to_lowercase()),
            _ => None,
        })
        .collect();
    if components.is_empty() {
        return true;
    }

    for directory in components.iter().take(components.len().saturating_sub(1)) {
        if HIDDEN_DIRECTORY_NAMES.contains(&directory.as_str()) {
            return true;
        }
    }
    let file_name = components.last().expect("non-empty components");
    is_sensitive_name(file_name)
}

pub fn is_hidden_directory_name(name: &str) -> bool {
    HIDDEN_DIRECTORY_NAMES.contains(&name.to_lowercase().as_str())
}

pub fn is_output_directory_name(name: &str) -> bool {
    OUTPUT_DIRECTORY_NAMES.contains(&name.to_lowercase().as_str())
}

pub fn is_excluded_root(relative: &Path) -> bool {
    relative.components().any(|component| match component {
        Component::Normal(value) => {
            let value = value.to_string_lossy().to_lowercase();
            HIDDEN_DIRECTORY_NAMES.contains(&value.as_str())
                || OUTPUT_DIRECTORY_NAMES.contains(&value.as_str())
                || is_sensitive_name(&value)
        }
        _ => true,
    })
}

pub fn is_sensitive_name(name: &str) -> bool {
    let name = name.to_lowercase();
    // Names that only mention "secret"/"credential" are protected when they look
    // like data or config files, not when they are source code (SecretsPanel.tsx).
    let extension = name.rsplit_once('.').map(|(_, extension)| extension).unwrap_or("");
    let data_like = matches!(
        extension,
        "" | "json" | "yaml" | "yml" | "toml" | "ini" | "cfg" | "conf" | "txt" | "env"
            | "properties" | "xml" | "csv" | "kdbx" | "db" | "sqlite" | "enc"
    );
    name == ".env"
        || name.starts_with(".env.")
        || (data_like && (name.contains("credential") || name.contains("secret")))
        || name == "id_rsa"
        || name == "id_ed25519"
        || name.ends_with(".pem")
        || name.ends_with(".p12")
        || name.ends_with(".pfx")
        || name.ends_with(".key")
        || name == "token"
        || name == "tokens.json"
}

/// True when a provider tool-call payload names a hidden or sensitive project
/// path (for example `.env` or `.git/config`). Only path-like keys are checked,
/// so ordinary prompt text is never mistaken for a path.
pub fn value_touches_sensitive_path(value: &serde_json::Value) -> bool {
    fn path_is_sensitive(text: &str) -> bool {
        let text = text.strip_prefix("file://").unwrap_or(text);
        let components: Vec<String> = text
            .split(|character| character == '/' || character == '\\')
            .filter(|part| !part.is_empty() && *part != "." && *part != "..")
            .map(|part| part.to_lowercase())
            .collect();
        let Some((last, parents)) = components.split_last() else {
            return false;
        };
        parents.iter().any(|part| is_hidden_directory_name(part))
            || is_hidden_directory_name(last)
            || is_sensitive_name(last)
    }
    fn walk(value: &serde_json::Value, in_path_key: bool) -> bool {
        match value {
            serde_json::Value::String(text) => in_path_key && path_is_sensitive(text),
            serde_json::Value::Array(items) => items.iter().any(|item| walk(item, in_path_key)),
            serde_json::Value::Object(map) => map.iter().any(|(key, item)| {
                let key = key.to_lowercase();
                let path_like = matches!(
                    key.as_str(),
                    "path" | "paths" | "file" | "files" | "filepath" | "file_path"
                        | "filename" | "uri" | "locations" | "target" | "source" | "destination"
                );
                walk(item, in_path_key || path_like)
            }),
            _ => false,
        }
    }
    walk(value, false)
}

/// True when a read or search can be approved without asking: every path it
/// names stays inside the project. A read that names no path is not approved.
pub fn read_stays_in_project(value: &serde_json::Value, root: &Path, is_search: bool) -> bool {
    fn walk<'a>(value: &'a serde_json::Value, key: &str, found: &mut Vec<(bool, &'a str)>) {
        match value {
            serde_json::Value::String(text) => match key {
                "path" | "paths" | "file" | "files" | "filepath" | "file_path" | "filename"
                | "absolute_path" | "notebook_path" | "directory" | "dir" | "cwd" | "uri"
                | "locations" | "target" | "source" | "destination" => found.push((true, text)),
                // Search patterns are only checked for escaping the project.
                "pattern" | "glob" => found.push((false, text)),
                _ => {}
            },
            serde_json::Value::Array(items) => items.iter().for_each(|item| walk(item, key, found)),
            serde_json::Value::Object(map) => map
                .iter()
                .for_each(|(name, item)| walk(item, &name.to_lowercase(), found)),
            _ => {}
        }
    }
    fn normalized(path: &str) -> String {
        let path = path.replace('\\', "/");
        let path = path.strip_prefix("//?/").unwrap_or(&path);
        path.trim_end_matches('/').to_lowercase()
    }
    fn inside(text: &str, root: &Path) -> bool {
        let text = text.strip_prefix("file:///").filter(|rest| rest.contains(':')).unwrap_or(text);
        let text = text.strip_prefix("file://").unwrap_or(text);
        let unified = text.replace('\\', "/");
        if unified.starts_with('~') || unified.split('/').any(|part| part == "..") {
            return false;
        }
        let rooted = unified.starts_with('/') || unified.as_bytes().get(1) == Some(&b':');
        let full = if rooted { PathBuf::from(text) } else { root.join(text) };
        // Follow links so a junction inside the project cannot lead outside it.
        let (full, base) = match (full.canonicalize(), root.canonicalize()) {
            (Ok(full), Ok(base)) => (full, base),
            _ => (full, root.to_path_buf()),
        };
        let full = normalized(&full.to_string_lossy());
        let base = normalized(&base.to_string_lossy());
        full == base || full.starts_with(&format!("{base}/"))
    }

    let mut found = Vec::new();
    walk(value, "", &mut found);
    let names_a_path = found.iter().any(|(is_path, _)| *is_path);
    (is_search || names_a_path) && found.iter().all(|(_, text)| inside(text, root))
}

/// AWS access key IDs (`AKIA` + 16 upper-case letters/digits) and Google API
/// keys (`AIza` + 35 URL-safe characters). Matching the real shape, case
/// sensitively, avoids flagging ordinary words such as "Nakia".
fn contains_cloud_key_shape(content: &str) -> bool {
    fn has_shape(content: &str, prefix: &str, length: usize, allowed: fn(char) -> bool) -> bool {
        content.match_indices(prefix).any(|(index, _)| {
            let rest = &content[index + prefix.len()..];
            let body: Vec<char> = rest.chars().take(length).collect();
            body.len() == length && body.iter().all(|character| allowed(*character))
        })
    }
    has_shape(content, "AKIA", 16, |c| c.is_ascii_uppercase() || c.is_ascii_digit())
        || has_shape(content, "AIza", 35, |c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
}

pub fn contains_high_confidence_secret(content: &str) -> bool {
    let lower = content.to_lowercase();
    let token_markers = [
        "-----begin private key-----",
        "-----begin rsa private key-----",
        "-----begin openssh private key-----",
        "github_pat_",
        "ghp_",
        "gho_",
        "sk-ant-api",
        "sk-proj-",
        "sk-live-",
        "sk_live_",
        "rk_live_",
        "xoxb-",
        "xoxb_",
    ];
    if token_markers.iter().any(|marker| lower.contains(marker)) {
        return true;
    }
    if contains_cloud_key_shape(content) {
        return true;
    }

    lower.lines().any(|line| {
        let line = line.trim();
        let (left, value, equals_assignment) = if let Some((left, value)) = line.split_once('=') {
            (left, value, true)
        } else if let Some((left, value)) = line.split_once(':') {
            (left, value, false)
        } else {
            return false;
        };
        if !equals_assignment
            && ["const ", "let ", "var ", "export "]
                .iter()
                .any(|prefix| line.starts_with(prefix))
        {
            return false;
        }
        // Remove declaration/type syntax so `const API_KEY: string = ...`,
        // `export API_KEY=...`, and `let password = ...` are treated alike.
        let left = left.split(':').next().unwrap_or(left);
        let key: String = left
            .chars()
            .filter(|character| character.is_ascii_alphanumeric())
            .collect();
        let key_like = [
            "apikey",
            "accesskey",
            "accesstoken",
            "refreshtoken",
            "password",
            "passwd",
            "clientsecret",
            "secretaccesskey",
            "secretkey",
            "privatekey",
            "token",
        ]
        .iter()
        .any(|suffix| key.ends_with(suffix));
        let value = value
            .trim()
            .trim_end_matches(|character| character == ';' || character == ',')
            .trim();
        let value_lower = value.to_lowercase();
        let empty_value = value.is_empty()
            || matches!(value_lower.as_str(), "\"\"" | "''" | "null" | "none" | "undefined");
        let environment_reference = [
            "process.env",
            "std::env",
            "env::var",
            "os.getenv",
            "getenv(",
            "$",
        ]
        .iter()
        .any(|marker| value_lower.starts_with(marker));
        key_like && !empty_value && !environment_reference
    })
}

pub fn reject_sensitive_project_file(relative: &Path) -> Result<(), String> {
    if should_hide_relative_path(relative) {
        return Err("This file is excluded from agent context for safety".into());
    }
    Ok(())
}

pub fn replace_file_atomically(source: &Path, destination: &Path) -> io::Result<()> {
    #[cfg(windows)]
    {
        use std::iter::once;
        use std::os::windows::ffi::OsStrExt;
        use windows_sys::Win32::Storage::FileSystem::{MoveFileExW, MOVEFILE_REPLACE_EXISTING, MOVEFILE_WRITE_THROUGH};

        let source: Vec<u16> = source.as_os_str().encode_wide().chain(once(0)).collect();
        let destination: Vec<u16> = destination.as_os_str().encode_wide().chain(once(0)).collect();
        let result = unsafe {
            MoveFileExW(
                source.as_ptr(),
                destination.as_ptr(),
                MOVEFILE_REPLACE_EXISTING | MOVEFILE_WRITE_THROUGH,
            )
        };
        if result == 0 {
            Err(io::Error::last_os_error())
        } else {
            Ok(())
        }
    }
    #[cfg(not(windows))]
    {
        fs::rename(source, destination)
    }
}


#[cfg(test)]
mod tests {
    use super::*;

    struct TempProject(PathBuf);

    impl TempProject {
        fn new() -> Self {
            let path = std::env::temp_dir().join(format!("relay-security-{}", uuid::Uuid::new_v4()));
            fs::create_dir_all(&path).expect("create temporary test project");
            Self(fs::canonicalize(path).expect("canonicalize temporary test project"))
        }
    }

    impl Drop for TempProject {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn hidden_directory_names_are_case_insensitive() {
        assert!(is_hidden_directory_name(".git"));
        assert!(is_hidden_directory_name(".GIT"));
        assert!(is_hidden_directory_name("node_modules"));
        assert!(!is_hidden_directory_name("src"));
    }

    #[test]
    fn output_folder_names_are_not_blanket_hidden() {
        assert!(!should_hide_relative_path(Path::new("src/build/index.ts")));
        assert!(!should_hide_relative_path(Path::new("dist/app.js")));
        assert!(is_output_directory_name("Target"));
        assert!(should_hide_relative_path(Path::new("web/node_modules/x.js")));
        assert!(is_excluded_root(Path::new("build")));
    }

    #[test]
    fn project_path_resolution_rejects_traversal_and_accepts_scoped_files() {
        let project = TempProject::new();
        fs::create_dir(project.0.join("src")).expect("create source folder");
        assert!(resolve_project_path(&project.0, "../outside.txt", true).is_err());
        assert!(resolve_project_path(&project.0, "src/../../outside.txt", true).is_err());
        assert_eq!(
            resolve_project_path(&project.0, "src/main.rs", true).expect("resolve scoped file"),
            project.0.join("src/main.rs")
        );
    }

    #[test]
    fn high_confidence_secret_patterns_are_detected() {
        assert!(contains_high_confidence_secret("GITHUB_TOKEN=ghp_abcdefghijklmnopqrstuvwxyz"));
        assert!(contains_high_confidence_secret("const API_KEY = \\\"private-value\\\""));
        assert!(!contains_high_confidence_secret("API_KEY=process.env.API_KEY"));
        assert!(!contains_high_confidence_secret("const label = \\\"public demo\\\""));
    }

    #[test]
    fn secret_scanner_matches_real_key_shapes_only() {
        assert!(contains_high_confidence_secret("id = AKIAABCDEFGHIJKLMNOP"));
        assert!(contains_high_confidence_secret("k = AIzaSyA1234567890abcdefghijklmnopqrstuv"));
        assert!(!contains_high_confidence_secret("Nakia and Malaikia met Aizawa"));
    }

    #[test]
    fn source_files_named_after_secrets_are_not_hidden() {
        assert!(is_sensitive_name("secrets.json"));
        assert!(is_sensitive_name("credentials"));
        assert!(!is_sensitive_name("SecretsPanel.tsx"));
        assert!(!is_sensitive_name("credential_form.rs"));
        assert!(is_sensitive_name("server.key"));
    }

    #[test]
    fn provider_payloads_naming_secret_paths_are_detected() {
        use serde_json::json;
        assert!(value_touches_sensitive_path(&json!({"rawInput": {"path": "C:\\proj\\.env"}})));
        assert!(value_touches_sensitive_path(&json!({"locations": [{"path": "/p/.git/config"}]})));
        assert!(value_touches_sensitive_path(&json!({"file_path": "keys/server.pem"})));
        assert!(!value_touches_sensitive_path(&json!({"rawInput": {"path": "src/App.tsx"}})));
        assert!(!value_touches_sensitive_path(&json!({"rawInput": {"command": "echo .env"}})));
    }

    #[test]
    fn atomic_replacement_replaces_existing_project_file() {
        let project = TempProject::new();
        let source = project.0.join(".relay-save.tmp");
        let destination = project.0.join("file.txt");
        fs::write(&source, "new contents").expect("write replacement");
        fs::write(&destination, "old contents").expect("write original");
        replace_file_atomically(&source, &destination).expect("atomically replace file");
        assert_eq!(fs::read_to_string(destination).expect("read replaced file"), "new contents");
        assert!(!source.exists());
    }
}

#[cfg(test)]
mod read_scope_tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn only_reads_inside_the_project_are_auto_approved() {
        let root = Path::new("C:/proj");
        let read = |value: serde_json::Value| read_stays_in_project(&value, root, false);
        assert!(read(json!({"rawInput": {"file_path": "src/main.rs"}})));
        assert!(read(json!({"locations": [{"path": "C:\\proj\\src\\a.ts"}]})));
        assert!(!read(json!({"rawInput": {"file_path": "C:/Users/me/.npmrc"}})));
        assert!(!read(json!({"rawInput": {"file_path": "../secrets.txt"}})));
        assert!(!read(json!({"rawInput": {"file_path": "C:/proj-other/a.ts"}})));
        assert!(!read(json!({"rawInput": {}})));
        assert!(read_stays_in_project(&json!({"rawInput": {"pattern": "fn main"}}), root, true));
        assert!(!read_stays_in_project(&json!({"rawInput": {"pattern": "C:/Users/**"}}), root, true));
    }
}
