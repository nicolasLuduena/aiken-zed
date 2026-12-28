use serde_json::Value;
use std::collections::BTreeSet;
use std::fs;
use std::path::{Component, Path, PathBuf};
use url::Url;

const IGNORED_DIRS: &[&str] = &[
    ".git",
    "build",
    "target",
    "node_modules",
    ".zed",
    ".cache",
    "dist",
    "out",
];

const MAX_DISCOVERY_DEPTH: usize = 6;

/// Normalize malformed `file:////path` URIs emitted by `aiken lsp` into valid `file:///path` URIs.
pub fn normalize_file_uri(uri: &str) -> String {
    if let Some(rest) = uri.strip_prefix("file:///") {
        let trimmed = rest.trim_start_matches('/');
        if trimmed.len() != rest.len() {
            return format!("file:///{trimmed}");
        }
    }
    uri.to_string()
}

/// Recursively normalize `uri`, `targetUri`, and map keys inside LSP responses
/// (Locations, LocationLinks, WorkspaceEdits).
pub fn normalize_uris_in_value(value: &mut Value) {
    match value {
        Value::Object(map) => {
            for key in ["uri", "targetUri"] {
                if let Some(Value::String(s)) = map.get_mut(key) {
                    let fixed = normalize_file_uri(s);
                    if fixed != *s {
                        *s = fixed;
                    }
                }
            }
            if let Some(Value::Object(changes)) = map.get_mut("changes") {
                let old = std::mem::take(changes);
                for (k, mut v) in old {
                    normalize_uris_in_value(&mut v);
                    changes.insert(normalize_file_uri(&k), v);
                }
            }
            for (_, v) in map.iter_mut() {
                normalize_uris_in_value(v);
            }
        }
        Value::Array(items) => {
            for item in items {
                normalize_uris_in_value(item);
            }
        }
        _ => {}
    }
}

/// Convert a `file://` URI into a filesystem path (handling `file:////` as well).
pub fn uri_to_path(uri: &str) -> Option<PathBuf> {
    let normalized = normalize_file_uri(uri);
    let url = Url::parse(&normalized).ok()?;
    if url.scheme() != "file" {
        return None;
    }
    url.to_file_path().ok()
}

/// Convert a filesystem path to a canonical `file:///` URI.
pub fn path_to_uri(path: &Path) -> Option<String> {
    let canonical = fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    Url::from_file_path(canonical).ok().map(|u| u.to_string())
}

/// Returns true if `path` lies inside `<anything>/build/packages/...`.
pub fn is_inside_build_packages(path: &Path) -> bool {
    let mut prev_build = false;
    for comp in path.components() {
        if let Component::Normal(os) = comp {
            if prev_build && os == "packages" {
                return true;
            }
            prev_build = os == "build";
        } else {
            prev_build = false;
        }
    }
    false
}

/// Returns true if `file_path` is inside `<project_root>/build/packages`.
pub fn is_dependency_file(file_path: &Path, project_root: &Path) -> bool {
    let canonical_file = fs::canonicalize(file_path).unwrap_or_else(|_| file_path.to_path_buf());
    let dep_root = project_root.join("build").join("packages");
    canonical_file.starts_with(dep_root) || is_inside_build_packages(&canonical_file)
}

/// Walk up from `file_path` to find the nearest owning Aiken project directory containing `aiken.toml`.
///
/// Dependencies fetched into `<project>/build/packages/<pkg>/aiken.toml` are skipped so that
/// dependency files resolve back to the owning project root instead of spawning a broken child
/// server inside `build/packages`.
pub fn find_project_root(file_path: &Path) -> Option<PathBuf> {
    let canonical = fs::canonicalize(file_path).unwrap_or_else(|_| file_path.to_path_buf());
    let mut current = if canonical.is_dir() {
        Some(canonical.as_path())
    } else {
        canonical.parent()
    };

    while let Some(dir) = current {
        if dir.join("aiken.toml").is_file() && !is_inside_build_packages(dir) {
            return Some(fs::canonicalize(dir).unwrap_or_else(|_| dir.to_path_buf()));
        }
        current = dir.parent();
    }

    None
}

/// Discover all Aiken projects (`aiken.toml`) under the given workspace root folders.
pub fn discover_workspace_projects(workspace_roots: &[PathBuf]) -> Vec<PathBuf> {
    let mut found = BTreeSet::new();
    for root in workspace_roots {
        let canonical = fs::canonicalize(root).unwrap_or_else(|_| root.clone());
        walk_for_projects(&canonical, 0, &mut found);
    }
    found.into_iter().collect()
}

fn walk_for_projects(dir: &Path, depth: usize, found: &mut BTreeSet<PathBuf>) {
    if depth > MAX_DISCOVERY_DEPTH {
        return;
    }

    if dir.join("aiken.toml").is_file() && !is_inside_build_packages(dir) {
        found.insert(dir.to_path_buf());
    }

    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };

    for entry in entries.flatten() {
        let path = entry.path();
        let Ok(file_type) = entry.file_type() else {
            continue;
        };
        if !file_type.is_dir() {
            continue;
        }
        if let Some(name) = path.file_name().and_then(|n| n.to_str()) {
            if IGNORED_DIRS.contains(&name) || name.starts_with('.') {
                continue;
            }
        }
        walk_for_projects(&path, depth + 1, found);
    }
}

/// Short human-friendly label for a project root (e.g. `packages/alpha` or `alpha`).
pub fn project_label(project_root: &Path, workspace_roots: &[PathBuf]) -> String {
    for ws in workspace_roots {
        let ws_canon = fs::canonicalize(ws).unwrap_or_else(|_| ws.clone());
        if let Ok(rel) = project_root.strip_prefix(&ws_canon) {
            let s = rel.to_string_lossy();
            if !s.is_empty() {
                return s.to_string();
            }
        }
    }
    project_root
        .file_name()
        .map(|n| n.to_string_lossy().to_string())
        .unwrap_or_else(|| "aiken".to_string())
}

/// Extract the workspace root folders from LSP `initialize` params.
pub fn extract_workspace_roots(init_params: &Value) -> Vec<PathBuf> {
    let mut roots = Vec::new();
    if let Some(folders) = init_params
        .get("workspaceFolders")
        .and_then(|v| v.as_array())
    {
        for folder in folders {
            if let Some(uri) = folder.get("uri").and_then(|u| u.as_str()) {
                if let Some(path) = uri_to_path(uri) {
                    roots.push(path);
                }
            }
        }
    }
    if roots.is_empty() {
        if let Some(uri) = init_params.get("rootUri").and_then(|u| u.as_str()) {
            if let Some(path) = uri_to_path(uri) {
                roots.push(path);
            }
        } else if let Some(root_path) = init_params.get("rootPath").and_then(|p| p.as_str()) {
            roots.push(PathBuf::from(root_path));
        }
    }
    roots
}

/// Extract a text document URI from standard LSP request/notification params.
pub fn extract_text_document_uri(params: &Value) -> Option<String> {
    params
        .get("textDocument")
        .and_then(|td| td.get("uri"))
        .and_then(|u| u.as_str())
        .map(normalize_file_uri)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn fixes_quadruple_slash_file_uri() {
        assert_eq!(
            normalize_file_uri("file:////home/batman/project/lib/foo.ak"),
            "file:///home/batman/project/lib/foo.ak"
        );
        assert_eq!(
            normalize_file_uri("file:///home/batman/project/lib/foo.ak"),
            "file:///home/batman/project/lib/foo.ak"
        );
    }

    #[test]
    fn normalizes_nested_location_uris() {
        let mut val = json!({
            "uri": "file:////tmp/a/lib/foo.ak",
            "range": { "start": { "line": 0, "character": 0 }, "end": { "line": 0, "character": 1 } }
        });
        normalize_uris_in_value(&mut val);
        assert_eq!(val["uri"], "file:///tmp/a/lib/foo.ak");
    }

    #[test]
    fn detects_build_packages_paths() {
        assert!(is_inside_build_packages(Path::new(
            "/repo/proj/build/packages/aiken-lang-stdlib/lib/aiken/crypto.ak"
        )));
        assert!(!is_inside_build_packages(Path::new(
            "/repo/proj/lib/aiken/crypto.ak"
        )));
    }
}
